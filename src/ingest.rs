//! Uploads into the local library: a zip (a Bandcamp download) or one loose
//! audio file, as the raw request body.
//!
//! The body is streamed to `<library>/.incoming/job-…/upload`, never held in
//! memory, against a claim on the disk's free space that every upload in
//! flight counts ([`Uploads`]). A zip that went in before, and whose albums
//! are all still there, is refused by its fingerprint ([`crate::imports`])
//! before any of this. A zip is checked before anything is
//! unpacked: every end-of-central-directory record near its end (the
//! entry count and directory size each claims), then each entry's path (no
//! `..`, absolute paths, drive letters or symlinks, ever), declared size and
//! compression ratio, then the total; entries are unpacked under names *we*
//! choose, with every byte counted against what the entry declared. Tags
//! decide where each track goes (`<Artist>/<Album>/<NN> <Title>.<ext>`),
//! albums that land in the same directory are one album, each is assembled
//! in the job directory, and only then renamed into place.
//!
//! Placing is a transaction with a journal in the job directory: whatever
//! a replace moves aside stays in the job until every album is in place,
//! and a failure (or a crash, found at the next start) puts it all back.
//! The library never shows half an album, and never loses the old one.

use std::collections::{HashMap, HashSet};
use std::fmt;
use std::fs::File;
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use futures_util::{Stream, StreamExt};
use serde::{Deserialize, Serialize};
use tokio::io::AsyncWriteExt;
use tokio::sync::{OwnedSemaphorePermit, Semaphore, TryAcquireError};
use tracing::{debug, error, info, warn};

use crate::imports::{self, Fingerprint};
use crate::library::{
    self, AudioFormat, ImageFormat, Library, Pictures, Stopped, Tags, extension, lock, stem,
    title_from_stem,
};
use crate::model::{Conflict, SkipReason, Skipped};

/// Keep this much free on the library's filesystem after an upload.
const RESERVE: u64 = 64 * 1024 * 1024;
/// Path components are cut to this many bytes (filesystems allow 255).
const MAX_COMPONENT: usize = 180;
/// Uploads in flight at once. More are refused (503) rather than left
/// stalling with their bodies unread.
pub const UPLOADS_AT_ONCE: usize = 2;
/// A body without a declared length claims disk in steps of this much (one
/// `statvfs` per step).
const CLAIM_STEP: u64 = 8 * 1024 * 1024;
/// How much of a zip's end is searched for end-of-central-directory
/// records: the record and the longest comment, as the zip crate searches.
const END_WINDOW: u64 = 22 + 4 + (1 << 16);
/// Central-directory bytes allowed per permitted entry: 46 fixed, a long
/// name and generous extra fields.
const DIRECTORY_BYTES_PER_ENTRY: u64 = 4096;

/// What an upload may be.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Limits {
    /// Request body bytes.
    pub max_upload: u64,
    /// Entries in a zip (directories included).
    pub max_entries: u64,
    /// Bytes a zip may unpack to, all entries together.
    pub max_expanded: u64,
    /// Uncompressed ÷ compressed beyond which an entry is a bomb…
    pub max_ratio: u64,
    /// …once it is bigger than this. Audio barely compresses (FLAC and MP3
    /// already are), but a small silent file can, harmlessly.
    pub ratio_floor: u64,
    /// How long the body may go without a byte before the upload is given
    /// up (a stalled phone, a trickle meant to hold a slot). Per chunk, not
    /// for the whole body: a 1.5 GB album takes as long as it takes.
    pub body_idle: Duration,
}

impl Limits {
    /// The production limits for a maximum upload of `max_upload` bytes.
    pub fn for_upload(max_upload: u64) -> Self {
        Self {
            max_upload,
            max_entries: 2000,
            max_expanded: max_upload.saturating_mul(5) / 2,
            max_ratio: 100,
            ratio_floor: 1024 * 1024,
            body_idle: Duration::from_secs(60),
        }
    }
}

// ── Errors ───────────────────────────────────────────────────────────────────

/// Why an upload was refused. Each maps to one HTTP status
/// (`server::ingest_status`). [`Self::message`] is the whole story, causes
/// included.
#[derive(Debug, thiserror::Error)]
pub enum IngestError {
    /// The album (or, for a loose track, that track) is in the library
    /// already, or the zip itself was imported before and what it made is
    /// still there; `replace=true` replaces it.
    #[error("{}", conflict_text(.0))]
    Conflict(Conflict),
    #[error("the upload is larger than the {limit}-byte limit")]
    TooLarge { limit: u64 },
    #[error("unpacked, the zip would be larger than {limit} bytes")]
    Expanded { limit: u64 },
    #[error("the zip has {count} entries; at most {limit} are accepted")]
    TooManyEntries { count: u64, limit: u64 },
    /// The request's `Content-Type`, as sent.
    #[error(
        "Content-Type {0:?} isn't accepted: send application/zip, \
         application/x-zip-compressed, application/octet-stream or audio/*"
    )]
    ContentType(String),
    #[error("not a zip or an audio file nems knows")]
    NotMedia,
    #[error("no playable audio in the upload")]
    NoAudio { skipped: Vec<Skipped> },
    #[error("unreadable zip")]
    BadZip(#[source] ZipProblem),
    /// Too little room, as checked up front (`shortfall`), or as the disk
    /// said while writing (`source`).
    #[error("{}", no_space_text(.shortfall))]
    NoSpace {
        shortfall: Option<Shortfall>,
        #[source]
        source: Option<io::Error>,
    },
    /// The library can't be written: nems still browses and streams it.
    #[error("{}", read_only_text(.dir))]
    ReadOnly {
        dir: PathBuf,
        #[source]
        source: io::Error,
    },
    /// The client stopped sending.
    #[error("the upload was cut off")]
    Interrupted(#[source] Cutoff),
    /// [`UPLOADS_AT_ONCE`] are in flight already.
    #[error(
        "another upload is in progress ({UPLOADS_AT_ONCE} at a time); try again when it's done"
    )]
    Busy,
    /// nems is shutting down ([`Library::stop`]).
    #[error("nems is shutting down")]
    Stopping,
    #[error("{context}")]
    Io {
        context: String,
        #[source]
        source: io::Error,
    },
}

/// What an up-front space check found missing.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Shortfall {
    /// What this upload needs, the reserve included.
    pub needed: u64,
    /// What is free, less what other uploads in flight have claimed.
    pub available: u64,
}

/// Why a zip can't be read.
#[derive(Debug, thiserror::Error)]
pub enum ZipProblem {
    #[error("no end of central directory")]
    NoEnd,
    /// Two records that could each be the real one: what we checked might
    /// not be what the zip crate reads.
    #[error("more than one end-of-central-directory record")]
    AmbiguousEnd,
    #[error("its central directory claims {size} bytes; at most {limit} are accepted")]
    DirectoryTooLarge { size: u64, limit: u64 },
    #[error(transparent)]
    Read(io::Error),
    #[error(transparent)]
    Zip(zip::result::ZipError),
}

/// How an upload's body stopped coming.
#[derive(Debug, thiserror::Error)]
pub enum Cutoff {
    #[error("nothing arrived for {}s", .0.as_secs())]
    Idle(Duration),
    /// The connection failed or the client hung up.
    #[error(transparent)]
    Stream(Box<dyn std::error::Error + Send + Sync>),
}

fn conflict_text(c: &Conflict) -> String {
    match &c.track {
        Some(track) => format!("{track:?} is already in {} — {}", c.artist, c.title),
        None => format!("{} — {} is already in the library", c.artist, c.title),
    }
}

fn no_space_text(shortfall: &Option<Shortfall>) -> String {
    match shortfall {
        Some(s) => format!(
            "not enough disk space: {} bytes needed, {} free",
            s.needed, s.available
        ),
        None => "not enough disk space".to_string(),
    }
}

/// Why nothing can be written to the library at `dir`, and how to fix it.
pub fn read_only_text(dir: &Path) -> String {
    format!(
        "library {} is not writable by uid {uid} — chown -R {uid}:{uid} the host directory, \
         or run with --user; browsing and streaming still work",
        dir.display(),
        uid = euid(),
    )
}

impl IngestError {
    /// The error and each of its causes, for a person: `unreadable zip:
    /// invalid Zip archive: …`.
    pub fn message(&self) -> String {
        let mut out = self.to_string();
        let mut cause = std::error::Error::source(self);
        while let Some(c) = cause {
            out.push_str(": ");
            out.push_str(&c.to_string());
            cause = c.source();
        }
        out
    }
}

impl From<Stopped> for IngestError {
    fn from(Stopped: Stopped) -> Self {
        Self::Stopping
    }
}

/// For `map_err`: an I/O failure doing `context`. A full disk is
/// [`IngestError::NoSpace`], whatever was being done.
fn io_err(context: impl fmt::Display) -> impl FnOnce(io::Error) -> IngestError {
    move |source| match source.kind() {
        io::ErrorKind::StorageFull | io::ErrorKind::QuotaExceeded => IngestError::NoSpace {
            shortfall: None,
            source: Some(source),
        },
        _ => IngestError::Io {
            context: context.to_string(),
            source,
        },
    }
}

type Result<T> = std::result::Result<T, IngestError>;

/// Content types an upload may carry. None is CORS-"simple", so a page on
/// another site can't post one without a preflight we never grant.
pub fn check_content_type(ct: Option<&str>) -> Result<()> {
    let raw = ct.unwrap_or("");
    let mime = raw
        .split(';')
        .next()
        .unwrap_or("")
        .trim()
        .to_ascii_lowercase();
    let ok = matches!(
        mime.as_str(),
        "application/zip" | "application/x-zip-compressed" | "application/octet-stream"
    ) || mime
        .strip_prefix("audio/")
        .is_some_and(|sub| !sub.is_empty());
    if ok {
        Ok(())
    } else {
        Err(IngestError::ContentType(raw.to_string()))
    }
}

/// Bytes free for us on the filesystem holding `dir`.
pub fn available(dir: &Path) -> io::Result<u64> {
    let st = rustix::fs::statvfs(dir)?;
    Ok(st.f_bavail.saturating_mul(st.f_frsize))
}

/// What `uid` this process writes as, for telling someone to chown.
pub fn euid() -> u32 {
    rustix::process::geteuid().as_raw()
}

/// The message for a library that can't be written.
pub fn read_only_message(dir: &Path, e: &io::Error) -> String {
    format!("{} ({e})", read_only_text(dir))
}

/// A size in bytes: `4294967296`, `500M`, `4G`, `4GiB` (units are binary,
/// whichever way they're spelled).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ByteSize(pub u64);

impl std::str::FromStr for ByteSize {
    type Err = String;

    fn from_str(s: &str) -> std::result::Result<Self, String> {
        let s = s.trim();
        let digits = s.bytes().take_while(u8::is_ascii_digit).count();
        let (n, unit) = s.split_at(digits);
        let n: u64 = n.parse().map_err(|_| format!("not a size: {s:?}"))?;
        let shift = match unit.trim().to_ascii_lowercase().as_str() {
            "" | "b" => 0,
            "k" | "kb" | "kib" => 10,
            "m" | "mb" | "mib" => 20,
            "g" | "gb" | "gib" => 30,
            "t" | "tb" | "tib" => 40,
            other => return Err(format!("unknown unit {other:?} in {s:?}")),
        };
        n.checked_mul(1u64 << shift)
            .map(Self)
            .ok_or_else(|| format!("too large: {s:?}"))
    }
}

// ── Admission: turns and disk space ──────────────────────────────────────────

/// Uploads in flight: how many may be at once, and the disk space they
/// have claimed and not yet written. One per library.
#[derive(Debug)]
pub struct Uploads {
    slots: Arc<Semaphore>,
    /// Bytes claimed by uploads in flight and not yet written (what is
    /// written, `statvfs` already sees).
    claimed: Arc<Mutex<u64>>,
}

/// One upload's turn, held from its first byte to its last rename.
#[derive(Debug)]
pub struct Slot {
    _permit: OwnedSemaphorePermit,
}

impl Uploads {
    pub fn new(at_once: usize) -> Self {
        Self {
            slots: Arc::new(Semaphore::new(at_once)),
            claimed: Arc::new(Mutex::new(0)),
        }
    }

    /// A turn, unless [`UPLOADS_AT_ONCE`] uploads are in flight already.
    pub fn slot(&self) -> Result<Slot> {
        match self.slots.clone().try_acquire_owned() {
            Ok(permit) => Ok(Slot { _permit: permit }),
            Err(TryAcquireError::NoPermits) => Err(IngestError::Busy),
            // Never closed; were it, no more uploads would be taken.
            Err(TryAcquireError::Closed) => Err(IngestError::Stopping),
        }
    }

    /// Claim `bytes` of `dir`'s filesystem (plus the reserve), counting
    /// every other upload's claim.
    pub(crate) fn claim(&self, dir: &Path, bytes: u64) -> Result<Claim> {
        let mut claim = Claim {
            pool: self.claimed.clone(),
            left: 0,
        };
        claim.grow(dir, bytes)?;
        Ok(claim)
    }
}

/// Disk space an upload may still write. Given back as it is written (the
/// filesystem's free space shows it then) and, whatever is left, on drop.
#[derive(Debug)]
pub(crate) struct Claim {
    pool: Arc<Mutex<u64>>,
    left: u64,
}

impl Claim {
    /// Claim `more`, refused when it wouldn't fit beside every claim in
    /// flight and the reserve.
    fn grow(&mut self, dir: &Path, more: u64) -> Result<()> {
        let mut pool = lock(&self.pool);
        match available(dir) {
            Ok(free) => {
                let needed = more.saturating_add(RESERVE);
                let usable = free.saturating_sub(*pool);
                if usable < needed {
                    return Err(IngestError::NoSpace {
                        shortfall: Some(Shortfall {
                            needed,
                            available: usable,
                        }),
                        source: None,
                    });
                }
            }
            // Can't tell: the writes themselves will say.
            Err(e) => debug!("statvfs {}: {e}", dir.display()),
        }
        *pool = pool.saturating_add(more);
        self.left = self.left.saturating_add(more);
        Ok(())
    }

    /// `n` bytes are about to be written: claim more first if this goes
    /// past the claim, then count them as written.
    pub(crate) fn spend(&mut self, dir: &Path, n: u64) -> Result<()> {
        if n > self.left {
            self.grow(dir, (n - self.left).max(CLAIM_STEP))?;
        }
        self.left -= n;
        let mut pool = lock(&self.pool);
        *pool = pool.saturating_sub(n);
        Ok(())
    }
}

impl Drop for Claim {
    fn drop(&mut self) {
        let mut pool = lock(&self.pool);
        *pool = pool.saturating_sub(self.left);
    }
}

// ── The job ──────────────────────────────────────────────────────────────────

/// One upload's scratch directory under `.incoming`, with its turn and its
/// disk claim. Cleaned up by [`Self::close`], or failing that on drop (off
/// the async runtime: unlinking a multi-GB upload takes a while).
pub struct Job {
    /// The library's directory.
    root: PathBuf,
    dir: PathBuf,
    claim: Claim,
    _slot: Slot,
    cleanup: Cleanup,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Cleanup {
    Pending,
    Done,
}

impl Job {
    /// A fresh job directory for an upload of `declared` bytes (when the
    /// request says), whose disk space is claimed now. Fails as
    /// [`IngestError::ReadOnly`] when the library can't be written, and as
    /// [`IngestError::NoSpace`] when the upload won't fit.
    pub fn create(library: &Library, slot: Slot, declared: Option<u64>) -> Result<Self> {
        library.check_stop()?;
        library
            .check_writable()
            .map_err(|source| IngestError::ReadOnly {
                dir: library.dir().to_path_buf(),
                source,
            })?;
        let claim = library
            .uploads()
            .claim(library.dir(), declared.unwrap_or(0))?;
        let dir = library
            .incoming()
            .join(format!("job-{:032x}", library::random_u128()));
        std::fs::create_dir(&dir).map_err(io_err(dir.display()))?;
        Ok(Self {
            root: library.dir().to_path_buf(),
            dir,
            claim,
            _slot: slot,
            cleanup: Cleanup::Pending,
        })
    }

    fn upload_path(&self) -> PathBuf {
        self.dir.join("upload")
    }

    fn path(&self, name: &str) -> PathBuf {
        self.dir.join(name)
    }

    /// Done with it, now (blocking): an unfinished placement is put back,
    /// then the directory goes.
    pub fn close(mut self) {
        self.cleanup = Cleanup::Done;
        finish_job(&self.root, &self.dir);
    }
}

impl Drop for Job {
    fn drop(&mut self) {
        match self.cleanup {
            Cleanup::Done => {}
            Cleanup::Pending => {
                let (root, dir) = (self.root.clone(), self.dir.clone());
                match tokio::runtime::Handle::try_current() {
                    Ok(rt) => drop(rt.spawn_blocking(move || finish_job(&root, &dir))),
                    Err(_) => finish_job(&root, &dir),
                }
            }
        }
    }
}

/// Recover what crashed jobs left behind (at startup, before any upload):
/// albums a replace had moved aside go back, then the jobs go.
pub fn clean_incoming(library: &Library) {
    let Ok(entries) = std::fs::read_dir(library.incoming()) else {
        return;
    };
    for e in entries.flatten() {
        if e.file_name().to_string_lossy().starts_with("job-") {
            finish_job(library.dir(), &e.path());
        }
    }
}

/// Undo a placement the job didn't finish, then remove the job. If the
/// library can't be put back, the job (and what it holds) stays for the
/// next start to try again.
fn finish_job(root: &Path, dir: &Path) {
    match roll_back(root, dir) {
        Ok(()) => {
            if let Err(e) = std::fs::remove_dir_all(dir) {
                warn!("couldn't clean up {}: {e}", dir.display());
            }
        }
        Err(e) => error!(
            "couldn't put back what an upload moved aside ({e}); kept {} to try again at the \
             next start",
            dir.display()
        ),
    }
}

// ── The journal ──────────────────────────────────────────────────────────────

/// The job's record of what placing did to the library, one JSON object a
/// line, each synced before the step it announces.
const JOURNAL: &str = "journal";

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "op", rename_all = "snake_case")]
enum Record {
    /// About to move the library's `rel` to the job's `old-<n>`.
    Displacing { n: usize, rel: String },
    /// About to move something new (an album, a track) to `rel`, where
    /// nothing is (any old one was displaced first).
    Placing { rel: String },
    /// Every placement is done: what was displaced can go.
    Committed,
    /// Rolling back: what was placed at `rel` was taken out again.
    Removed { rel: String },
    /// Rolling back: `old-<n>` is back where it was.
    Restored { n: usize },
}

struct Journal {
    file: File,
}

impl Journal {
    fn open(job: &Path) -> io::Result<Self> {
        let file = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(job.join(JOURNAL))?;
        Ok(Self { file })
    }

    fn record(&mut self, r: &Record) -> io::Result<()> {
        let mut line = serde_json::to_vec(r).expect("a Record always serializes");
        line.push(b'\n');
        self.file.write_all(&line)?;
        self.file.sync_data()
    }

    /// What `job` recorded; nothing when it never started placing. A torn
    /// last line (a crash mid-write) is skipped: its step never ran.
    fn read(job: &Path) -> io::Result<Vec<Record>> {
        match std::fs::read_to_string(job.join(JOURNAL)) {
            Ok(text) => Ok(text
                .lines()
                .filter_map(|l| serde_json::from_str(l).ok())
                .collect()),
            Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(Vec::new()),
            Err(e) => Err(e),
        }
    }
}

/// Whether anything is at `p` (a dangling symlink counts).
fn occupied(p: &Path) -> bool {
    std::fs::symlink_metadata(p).is_ok()
}

/// Put the library back as it was before `job` started placing, unless it
/// committed: take out what was placed (newest first), then return what
/// was displaced. Each step is journaled, so running this again (after a
/// failure partway, or a crash) does only what is left.
fn roll_back(root: &Path, job: &Path) -> io::Result<()> {
    let records = Journal::read(job)?;
    if records.is_empty() || records.contains(&Record::Committed) {
        return Ok(());
    }
    let mut placing = Vec::new();
    let mut displacing = Vec::new();
    let mut removed = HashSet::new();
    let mut restored = HashSet::new();
    for r in &records {
        match r {
            Record::Displacing { n, rel } => displacing.push((*n, rel.as_str())),
            Record::Placing { rel } => placing.push(rel.as_str()),
            Record::Removed { rel } => {
                removed.insert(rel.as_str());
            }
            Record::Restored { n } => {
                restored.insert(*n);
            }
            Record::Committed => {}
        }
    }
    let aside = || job.join(format!("undo-{:016x}", library::random_u128() as u64));
    let mut journal = Journal::open(job)?;
    for rel in placing.into_iter().rev() {
        if removed.contains(rel) {
            continue;
        }
        let at = root.join(rel);
        if occupied(&at) {
            std::fs::rename(&at, aside())?;
        }
        journal.record(&Record::Removed { rel: rel.into() })?;
    }
    for (n, rel) in displacing.into_iter().rev() {
        if restored.contains(&n) {
            continue;
        }
        let old = job.join(format!("old-{n}"));
        // Not there: the job stopped before moving it; it never left.
        if occupied(&old) {
            let at = root.join(rel);
            // Whatever is in its place now came from this job.
            if occupied(&at) {
                std::fs::rename(&at, aside())?;
            }
            if let Some(parent) = at.parent() {
                std::fs::create_dir_all(parent)?;
            }
            std::fs::rename(&old, &at)?;
            info!("put {} back", at.display());
        }
        journal.record(&Record::Restored { n })?;
    }
    Ok(())
}

/// Placing an upload's albums: every move journaled first, so it can be
/// undone ([`roll_back`]) until [`Self::commit`].
struct Placement<'a> {
    root: &'a Path,
    job: &'a Path,
    journal: Journal,
    displaced: usize,
}

impl<'a> Placement<'a> {
    fn begin(root: &'a Path, job: &'a Path) -> Result<Self> {
        let journal = Journal::open(job).map_err(io_err("starting the journal"))?;
        Ok(Self {
            root,
            job,
            journal,
            displaced: 0,
        })
    }

    fn record(&mut self, r: &Record) -> Result<()> {
        self.journal
            .record(r)
            .map_err(io_err("writing the journal"))
    }

    /// Move the library's `rel` into the job, to be put back on failure
    /// and removed on success.
    fn displace(&mut self, rel: &str) -> Result<()> {
        let n = self.displaced;
        self.displaced += 1;
        self.record(&Record::Displacing { n, rel: rel.into() })?;
        rename(&self.root.join(rel), &self.job.join(format!("old-{n}")))
    }

    /// Move `from` (in the job) to the library's `rel`.
    fn place(&mut self, from: &Path, rel: &str) -> Result<()> {
        self.record(&Record::Placing { rel: rel.into() })?;
        rename(from, &self.root.join(rel))
    }

    fn commit(mut self) -> Result<()> {
        self.record(&Record::Committed)
    }
}

/// Stream the request body to the job's upload file, at most
/// `limits.max_upload` bytes, giving up after `limits.body_idle` without
/// one. Disk is claimed as it goes, beyond what the request declared.
pub async fn receive<S, B, E>(
    job: &mut Job,
    body: &mut S,
    limits: &Limits,
    library: &Library,
) -> Result<u64>
where
    S: Stream<Item = std::result::Result<B, E>> + Unpin,
    B: AsRef<[u8]>,
    E: Into<Box<dyn std::error::Error + Send + Sync>>,
{
    let path = job.upload_path();
    let file = tokio::fs::File::create(&path)
        .await
        .map_err(io_err(path.display()))?;
    let mut out = tokio::io::BufWriter::with_capacity(256 * 1024, file);
    let mut n: u64 = 0;
    loop {
        let next = tokio::time::timeout(limits.body_idle, body.next())
            .await
            .map_err(|_| IngestError::Interrupted(Cutoff::Idle(limits.body_idle)))?;
        let Some(chunk) = next else {
            break;
        };
        let chunk = chunk.map_err(|e| IngestError::Interrupted(Cutoff::Stream(e.into())))?;
        library.check_stop()?;
        let chunk = chunk.as_ref();
        n = n.saturating_add(chunk.len() as u64);
        if n > limits.max_upload {
            return Err(IngestError::TooLarge {
                limit: limits.max_upload,
            });
        }
        job.claim.spend(&job.dir, chunk.len() as u64)?;
        out.write_all(chunk)
            .await
            .map_err(io_err("writing the upload"))?;
    }
    out.flush().await.map_err(io_err("writing the upload"))?;
    Ok(n)
}

// ── What was uploaded ────────────────────────────────────────────────────────

/// What the upload is, by its bytes (and, for audio, failing that its name).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UploadKind {
    Zip,
    Audio(AudioFormat),
}

/// A zip by its signature; audio by its magic, or failing that its name.
/// The bytes win: an MP3 named `.flac` is stored (and served) as an MP3.
pub fn sniff(head: &[u8], filename: &str) -> Option<UploadKind> {
    if head.starts_with(b"PK\x03\x04") || head.starts_with(b"PK\x05\x06") {
        return Some(UploadKind::Zip);
    }
    sniff_audio(head)
        .or_else(|| extension(filename).and_then(AudioFormat::from_ext))
        .map(UploadKind::Audio)
}

/// An audio format by its first bytes, where it has a signature (raw AAC
/// doesn't).
pub fn sniff_audio(head: &[u8]) -> Option<AudioFormat> {
    let at = |i: usize, magic: &[u8]| head.get(i..i + magic.len()) == Some(magic);
    Some(if at(0, b"fLaC") {
        AudioFormat::Flac
    } else if at(0, b"ID3") || (head.len() >= 2 && head[0] == 0xFF && head[1] & 0xE6 == 0xE2) {
        AudioFormat::Mp3
    } else if at(4, b"ftyp") {
        AudioFormat::Mp4
    } else if at(0, b"OggS") {
        if head.windows(8).any(|w| w == b"OpusHead") {
            AudioFormat::Opus
        } else {
            AudioFormat::Vorbis
        }
    } else if at(0, b"RIFF") && at(8, b"WAVE") {
        AudioFormat::Wav
    } else if at(0, b"FORM") && (at(8, b"AIFF") || at(8, b"AIFC")) {
        AudioFormat::Aiff
    } else {
        return None;
    })
}

/// The first bytes of `path`, for sniffing.
fn head_of(path: &Path) -> io::Result<Vec<u8>> {
    let mut head = vec![0u8; 64];
    let n = File::open(path)?.read(&mut head)?;
    head.truncate(n);
    Ok(head)
}

/// What the upload was called says who and what, when tags don't:
/// `Artist - Album.zip`, `Artist - Album - 01 Title.flac`.
fn names_from_upload(filename: &str, kind: UploadKind) -> (Option<String>, Option<String>) {
    let s: Vec<&str> = stem(filename).split(" - ").map(str::trim).collect();
    let some = |v: &str| (!v.is_empty()).then(|| v.to_string());
    match (kind, s.as_slice()) {
        (UploadKind::Zip, [artist, rest @ ..]) if !rest.is_empty() => {
            (some(artist), some(&rest.join(" - ")))
        }
        (UploadKind::Audio(_), [artist, album, _, ..]) => (some(artist), some(album)),
        (UploadKind::Zip | UploadKind::Audio(_), _) => (None, None),
    }
}

// ── Zip entries ──────────────────────────────────────────────────────────────

/// Why a zip entry's name is never used as a path.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Unsafe {
    /// `/x`, `\x`
    Absolute,
    /// `C:\x`, `C:x`
    DriveLetter,
    /// `..` anywhere
    ParentDir,
    /// A NUL byte, or nothing at all.
    Malformed,
}

/// A zip entry name as path components, or why it isn't one. Backslashes
/// count as separators (Windows tools write them).
pub fn entry_path(name: &str) -> std::result::Result<Vec<String>, Unsafe> {
    if name.is_empty() || name.contains('\0') {
        return Err(Unsafe::Malformed);
    }
    let name = name.replace('\\', "/");
    if name.starts_with('/') {
        return Err(Unsafe::Absolute);
    }
    let b = name.as_bytes();
    if b.len() >= 2 && b[0].is_ascii_alphabetic() && b[1] == b':' {
        return Err(Unsafe::DriveLetter);
    }
    let mut parts = Vec::new();
    for c in name.split('/') {
        match c {
            "" | "." => {}
            ".." => return Err(Unsafe::ParentDir),
            c => parts.push(c.to_string()),
        }
    }
    if parts.is_empty() {
        return Err(Unsafe::Malformed);
    }
    Ok(parts)
}

/// macOS resource forks and hidden files: not music, and not worth a
/// mention.
pub fn is_junk(parts: &[String]) -> bool {
    parts
        .iter()
        .any(|p| p.starts_with('.') || p.eq_ignore_ascii_case("__MACOSX"))
}

/// An end-of-central-directory record near the end of a zip, as far as
/// the pre-check reads it (Zip64's values where it points to them).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct EndRecord {
    /// Where it starts in the file.
    at: u64,
    entries: u64,
    directory_size: u64,
    directory_offset: u64,
    comment_len: u64,
}

impl EndRecord {
    /// Whether this could be the real record: its comment ends inside the
    /// file and its directory before it.
    fn plausible(&self, file_len: u64) -> bool {
        self.at + 22 + self.comment_len <= file_len
            && (self.entries == 0
                || self.directory_offset.saturating_add(self.directory_size) <= self.at)
    }
}

/// Check what a zip's end says before the zip crate reads its central
/// directory. The crate tries every end record in the last 64 KiB, the
/// last first and then earlier ones, so every one is checked: none may
/// claim more entries than allowed or an oversized directory, and only one
/// may be plausible (a decoy in the comment can't hide a huge real one).
fn check_end_records<R: Read + Seek>(file: &mut R, limits: &Limits) -> Result<()> {
    let bad = |e: io::Error| IngestError::BadZip(ZipProblem::Read(e));
    let len = file.seek(SeekFrom::End(0)).map_err(bad)?;
    let tail_len = len.min(END_WINDOW);
    let start = len - tail_len;
    let mut tail = vec![0u8; tail_len as usize];
    file.seek(SeekFrom::Start(start)).map_err(bad)?;
    file.read_exact(&mut tail).map_err(bad)?;

    let records: Vec<EndRecord> = (0..tail.len().saturating_sub(21))
        .filter(|&i| tail[i..].starts_with(b"PK\x05\x06"))
        .map(|i| end_record(file, &tail[i..i + 22], start + i as u64))
        .collect();
    if records.is_empty() {
        return Err(IngestError::BadZip(ZipProblem::NoEnd));
    }
    let directory_limit = limits.max_entries.saturating_mul(DIRECTORY_BYTES_PER_ENTRY);
    for r in &records {
        if r.entries > limits.max_entries {
            return Err(IngestError::TooManyEntries {
                count: r.entries,
                limit: limits.max_entries,
            });
        }
        if r.directory_size > directory_limit {
            return Err(IngestError::BadZip(ZipProblem::DirectoryTooLarge {
                size: r.directory_size,
                limit: directory_limit,
            }));
        }
    }
    match records.iter().filter(|r| r.plausible(len)).count() {
        0 | 1 => Ok(()),
        _ => Err(IngestError::BadZip(ZipProblem::AmbiguousEnd)),
    }
}

/// Read the record whose 22 fixed bytes are `rec`, at `at`. Where it defers
/// to Zip64 and the Zip64 record can't be found, its own (saturated)
/// values stand: 65535 entries is more than any limit we allow.
fn end_record<R: Read + Seek>(file: &mut R, rec: &[u8], at: u64) -> EndRecord {
    let u16_at = |b: &[u8], i: usize| u64::from(u16::from_le_bytes([b[i], b[i + 1]]));
    let u32_at =
        |b: &[u8], i: usize| u64::from(u32::from_le_bytes([b[i], b[i + 1], b[i + 2], b[i + 3]]));
    let u64_at = |b: &[u8], i: usize| u64::from_le_bytes(b[i..i + 8].try_into().expect("8 bytes"));
    let mut r = EndRecord {
        at,
        entries: u16_at(rec, 10),
        directory_size: u32_at(rec, 12),
        directory_offset: u32_at(rec, 16),
        comment_len: u16_at(rec, 20),
    };
    let zip64 =
        r.entries == 0xFFFF || r.directory_size == 0xFFFF_FFFF || r.directory_offset == 0xFFFF_FFFF;
    if !zip64 || at < 20 {
        return r;
    }
    // The Zip64 locator sits just before the record and says where the
    // Zip64 end record is.
    let mut read_at = |pos: u64, buf: &mut [u8]| -> io::Result<()> {
        file.seek(SeekFrom::Start(pos))?;
        file.read_exact(buf)
    };
    let mut loc = [0u8; 20];
    if read_at(at - 20, &mut loc).is_err() || !loc.starts_with(b"PK\x06\x07") {
        return r;
    }
    let mut z64 = [0u8; 56];
    if read_at(u64_at(&loc, 8), &mut z64).is_err() || !z64.starts_with(b"PK\x06\x06") {
        return r;
    }
    r.entries = u64_at(&z64, 32);
    r.directory_size = u64_at(&z64, 40);
    r.directory_offset = u64_at(&z64, 48);
    r
}

/// A file taken out of the upload, under a name we chose.
#[derive(Debug)]
struct Staged {
    /// As the upload named it, for messages.
    source: String,
    /// Its directory inside the zip (empty at the root, or for a loose
    /// file), for matching covers to albums.
    zip_dir: String,
    path: PathBuf,
    kind: StagedKind,
}

#[derive(Debug, Clone, Copy)]
enum StagedKind {
    Audio(AudioFormat),
    Image(ImageFormat),
}

/// A planned entry, checked but not yet unpacked.
struct Planned {
    index: usize,
    source: String,
    zip_dir: String,
    kind: StagedKind,
    size: u64,
}

/// Check every entry, then unpack the audio and images into the job.
fn unzip(
    job: &mut Job,
    limits: &Limits,
    library: &Library,
    skipped: &mut Vec<Skipped>,
) -> Result<Vec<Staged>> {
    let bad = |e: zip::result::ZipError| IngestError::BadZip(ZipProblem::Zip(e));
    let path = job.upload_path();
    let mut file = File::open(&path).map_err(io_err(path.display()))?;
    check_end_records(&mut file, limits)?;
    file.seek(SeekFrom::Start(0))
        .map_err(io_err(path.display()))?;
    let mut zip = zip::ZipArchive::new(file).map_err(bad)?;
    let count = zip.len() as u64;
    if count > limits.max_entries {
        return Err(IngestError::TooManyEntries {
            count,
            limit: limits.max_entries,
        });
    }

    let mut plan = Vec::new();
    let mut total: u64 = 0;
    for index in 0..zip.len() {
        let entry = zip.by_index_raw(index).map_err(bad)?;
        let source = entry
            .name()
            .map(|n| n.into_owned())
            .unwrap_or_else(|_| String::from_utf8_lossy(entry.name_raw()).into_owned());
        let skip = |reason| Skipped {
            name: source.clone(),
            reason,
        };
        let parts = match entry_path(&source) {
            Ok(p) => p,
            Err(why) => {
                warn!("zip entry {source:?} refused: {why:?}");
                skipped.push(skip(SkipReason::UnsafePath));
                continue;
            }
        };
        if entry.is_symlink() || entry.enclosed_name().is_none() {
            warn!("zip entry {source:?} refused: a symlink or unenclosed path");
            skipped.push(skip(SkipReason::UnsafePath));
            continue;
        }
        if entry.is_dir() || is_junk(&parts) {
            continue;
        }
        let name = parts.last().expect("non-empty");
        let ext = extension(name).unwrap_or("");
        let kind = match (AudioFormat::from_ext(ext), ImageFormat::from_ext(ext)) {
            (Some(a), _) => StagedKind::Audio(a),
            (None, Some(i)) => StagedKind::Image(i),
            (None, None) => {
                skipped.push(skip(SkipReason::UnsupportedType));
                continue;
            }
        };
        let size = entry.size();
        let packed = entry.compressed_size().max(1);
        let bomb = size > limits.ratio_floor && size / packed > limits.max_ratio;
        if size > limits.max_upload || bomb {
            warn!("zip entry {source:?} refused: {size} bytes from {packed}");
            skipped.push(skip(SkipReason::TooLarge));
            continue;
        }
        if entry.encrypted() {
            skipped.push(skip(SkipReason::Unreadable));
            continue;
        }
        total = total.saturating_add(size);
        if total > limits.max_expanded {
            return Err(IngestError::Expanded {
                limit: limits.max_expanded,
            });
        }
        plan.push(Planned {
            index,
            source,
            zip_dir: parts[..parts.len() - 1].join("/"),
            kind,
            size,
        });
    }
    if !plan.iter().any(|p| matches!(p.kind, StagedKind::Audio(_))) {
        return Err(IngestError::NoAudio {
            skipped: std::mem::take(skipped),
        });
    }
    job.claim.grow(&job.dir, total)?;

    let out_dir = job.path("x");
    std::fs::create_dir(&out_dir).map_err(io_err(out_dir.display()))?;
    let mut staged = Vec::new();
    let mut buf = vec![0u8; 256 * 1024];
    for p in plan {
        library.check_stop()?;
        let ext = match p.kind {
            StagedKind::Audio(a) => a.ext(),
            StagedKind::Image(i) => i.ext(),
        };
        let dest = out_dir.join(format!("{:05}.{ext}", p.index));
        let mut entry = match zip.by_index(p.index) {
            Ok(e) => e,
            Err(e) => {
                warn!("zip entry {:?} unreadable: {e}", p.source);
                skipped.push(Skipped {
                    name: p.source,
                    reason: SkipReason::Unreadable,
                });
                continue;
            }
        };
        let mut out = File::create(&dest).map_err(io_err(dest.display()))?;
        // Count every byte: an entry that inflates past what it declared
        // is a bomb whatever its header says. The zip crate checks the CRC
        // at the end of the stream.
        let mut written: u64 = 0;
        let outcome = loop {
            match entry.read(&mut buf) {
                Ok(0) => break Ok(()),
                Ok(n) => {
                    written += n as u64;
                    if written > p.size {
                        break Err(SkipReason::TooLarge);
                    }
                    job.claim.spend(&job.dir, n as u64)?;
                    out.write_all(&buf[..n]).map_err(io_err(dest.display()))?;
                }
                Err(e) => {
                    debug!("zip entry {:?}: {e}", p.source);
                    break Err(SkipReason::Unreadable);
                }
            }
        };
        match outcome {
            Ok(()) => staged.push(Staged {
                source: p.source,
                zip_dir: p.zip_dir,
                path: dest,
                kind: p.kind,
            }),
            Err(reason) => {
                warn!("zip entry {:?} dropped: {reason:?}", p.source);
                drop(out);
                let _ = std::fs::remove_file(&dest);
                skipped.push(Skipped {
                    name: p.source,
                    reason,
                });
            }
        }
    }
    // The zip itself is no longer needed: give its space back.
    drop(zip);
    let _ = std::fs::remove_file(job.upload_path());
    Ok(staged)
}

// ── Planning albums ──────────────────────────────────────────────────────────

/// Names Windows won't create, whatever the extension (`CON`, `nul.txt`):
/// a library on a Samba share or an exFAT disk must not get one.
const RESERVED_NAMES: [&str; 22] = [
    "CON", "PRN", "AUX", "NUL", "COM1", "COM2", "COM3", "COM4", "COM5", "COM6", "COM7", "COM8",
    "COM9", "LPT1", "LPT2", "LPT3", "LPT4", "LPT5", "LPT6", "LPT7", "LPT8", "LPT9",
];

/// A path component that is safe on any filesystem we're likely to sit on
/// (ext4, a Samba share, exFAT on a USB disk): no separators or reserved
/// characters, no leading dots (hidden, and `..`), no trailing dots or
/// spaces, not a name Windows reserves, and not too long.
pub fn sanitize(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for c in s.chars() {
        match c {
            '/' | '\\' | ':' | '*' | '?' | '"' | '<' | '>' | '|' => out.push('_'),
            c if c.is_control() => out.push(' '),
            c => out.push(c),
        }
    }
    let collapsed = out.split_whitespace().collect::<Vec<_>>().join(" ");
    let mut s = collapsed
        .trim_start_matches(['.', ' '])
        .trim_end_matches(['.', ' '])
        .to_string();
    if s.len() > MAX_COMPONENT {
        let mut cut = MAX_COMPONENT;
        while !s.is_char_boundary(cut) {
            cut -= 1;
        }
        s.truncate(cut);
        s = s.trim_end_matches(['.', ' ']).to_string();
    }
    // `CON`, `con.txt`, `Nul .flac`: Windows reads the part before the
    // first dot, trailing spaces trimmed.
    let base_len = s.find('.').unwrap_or(s.len());
    let base = s[..base_len].trim_end_matches(' ');
    if RESERVED_NAMES.iter().any(|r| base.eq_ignore_ascii_case(r)) {
        s.insert(base.len(), '_');
    }
    if s.is_empty() { "_".to_string() } else { s }
}

/// A track with its tags, headed for an album.
struct Tagged {
    staged: usize,
    format: AudioFormat,
    tags: Tags,
    title: String,
    number: Option<u32>,
}

/// Tracks the tags put together, before the library is looked at.
struct Group {
    artist: String,
    title: String,
    tracks: Vec<Tagged>,
    cover: Option<usize>,
}

/// One album an upload adds, where it goes, and what its files are called.
struct PlannedAlbum {
    artist: String,
    title: String,
    /// The library's directories for it: existing ones matched in any case.
    artist_dir: String,
    album_dir: String,
    tracks: Vec<PlannedTrack>,
    cover: Option<usize>,
}

struct PlannedTrack {
    staged: usize,
    title: String,
    /// `NN Title.ext`, unique within the album.
    file: String,
}

impl PlannedAlbum {
    fn rel_dir(&self) -> String {
        format!("{}/{}", self.artist_dir, self.album_dir)
    }
}

/// Group tracks into albums by their tags: by album title, split by album
/// artist where tags give one.
fn group_tracks(
    staged: &[Staged],
    tagged: Vec<Tagged>,
    kind: UploadKind,
    filename: &str,
) -> Vec<Group> {
    let (name_artist, name_album) = names_from_upload(filename, kind);
    let mut groups: Vec<((String, String), Vec<Tagged>)> = Vec::new();
    for t in tagged {
        let album = t
            .tags
            .album
            .clone()
            .or_else(|| name_album.clone())
            .or_else(|| match kind {
                UploadKind::Audio(_) => Some(t.title.clone()),
                UploadKind::Zip => None,
            })
            .unwrap_or_else(|| "Unknown Album".to_string());
        let key = (
            album.to_lowercase(),
            t.tags
                .album_artist
                .clone()
                .unwrap_or_default()
                .to_lowercase(),
        );
        match groups.iter_mut().find(|(k, _)| *k == key) {
            Some((_, g)) => g.push(t),
            None => groups.push((key, vec![t])),
        }
    }

    let mut out = Vec::new();
    for (_, tracks) in groups {
        let first = &tracks[0];
        let title = first
            .tags
            .album
            .clone()
            .or_else(|| name_album.clone())
            .unwrap_or_else(|| match kind {
                UploadKind::Audio(_) => first.title.clone(),
                UploadKind::Zip => "Unknown Album".to_string(),
            });
        let mut artists: Vec<&str> = tracks
            .iter()
            .filter_map(|t| t.tags.artist.as_deref())
            .collect();
        artists.sort_unstable_by_key(|a| a.to_lowercase());
        artists.dedup_by_key(|a| a.to_lowercase());
        let artist = first
            .tags
            .album_artist
            .clone()
            .or_else(|| match artists.as_slice() {
                [] => None,
                [one] => Some(one.to_string()),
                [_, _, ..] => Some("Various Artists".to_string()),
            })
            .or_else(|| name_artist.clone())
            .unwrap_or_else(|| "Unknown Artist".to_string());

        // The cover: a cover-ish image beside the tracks, else at the zip's
        // root, else the only image there is.
        let track_dir = staged[first.staged].zip_dir.as_str();
        let images: Vec<usize> = staged
            .iter()
            .enumerate()
            .filter(|(_, s)| matches!(s.kind, StagedKind::Image(_)))
            .map(|(i, _)| i)
            .collect();
        let named = |dir: &str| {
            const NAMES: [&str; 5] = ["cover", "folder", "front", "album", "albumart"];
            NAMES.iter().find_map(|want| {
                images.iter().copied().find(|&i| {
                    let s = &staged[i];
                    s.zip_dir == dir
                        && stem(s.source.rsplit(['/', '\\']).next().unwrap_or(""))
                            .eq_ignore_ascii_case(want)
                })
            })
        };
        let cover = named(track_dir)
            .or_else(|| named(""))
            .or(match images.as_slice() {
                [only] => Some(*only),
                _ => None,
            });
        out.push(Group {
            artist,
            title,
            tracks,
            cover,
        });
    }
    out
}

/// Where each group goes in the library at `root`, matching existing
/// directories in any case. Groups that land in the same directory (tags
/// spelled two ways, titles that sanitize alike: `X/Y` and `X:Y`) are one
/// album: placed apart, the second would replace the first.
fn resolve(root: &Path, groups: Vec<Group>) -> Vec<PlannedAlbum> {
    let mut merged: Vec<(String, String, Group)> = Vec::new();
    for g in groups {
        let artist_dir = existing_or(root, &top_level(sanitize(&g.artist)));
        let album_dir = existing_or(&root.join(&artist_dir), &sanitize(&g.title));
        let same = |(a, b, _): &&mut (String, String, Group)| {
            a.to_lowercase() == artist_dir.to_lowercase()
                && b.to_lowercase() == album_dir.to_lowercase()
        };
        match merged.iter_mut().find(same) {
            Some((_, _, into)) => {
                into.tracks.extend(g.tracks);
                into.cover = into.cover.or(g.cover);
            }
            None => merged.push((artist_dir, album_dir, g)),
        }
    }
    merged
        .into_iter()
        .map(|(artist_dir, album_dir, g)| PlannedAlbum {
            artist: g.artist,
            title: g.title,
            artist_dir,
            album_dir,
            tracks: name_tracks(g.tracks),
            cover: g.cover,
        })
        .collect()
}

/// Order an album's tracks and name their files, `NN Title.ext` (`D-NN`
/// for several discs), unique in any case.
fn name_tracks(mut tracks: Vec<Tagged>) -> Vec<PlannedTrack> {
    tracks.sort_by_key(|t| {
        (
            t.tags.disc.unwrap_or(1),
            t.number.unwrap_or(u32::MAX),
            t.staged,
        )
    });
    let discs = tracks
        .iter()
        .any(|t| t.tags.disc.is_some_and(|d| d > 1) || t.tags.disc_total.is_some_and(|d| d > 1));
    let mut named: Vec<PlannedTrack> = Vec::new();
    for t in tracks {
        let base = match (discs, t.number) {
            (true, Some(n)) => format!("{}-{n:02} {}", t.tags.disc.unwrap_or(1), t.title),
            (false, Some(n)) => format!("{n:02} {}", t.title),
            (true | false, None) => t.title.clone(),
        };
        let base = sanitize(&base);
        let mut file = format!("{base}.{}", t.format.ext());
        let mut n = 2;
        while named
            .iter()
            .any(|have| stem(&have.file).eq_ignore_ascii_case(stem(&file)))
        {
            file = format!("{base} ({n}).{}", t.format.ext());
            n += 1;
        }
        named.push(PlannedTrack {
            staged: t.staged,
            title: t.title,
            file,
        });
    }
    named
}

// ── Placing ──────────────────────────────────────────────────────────────────

/// An album that went into the library.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Placed {
    pub artist: String,
    pub title: String,
    pub tracks: u64,
    /// Library-relative directory: its album id is the hash of this.
    pub rel_dir: String,
    pub replaced: bool,
}

/// What an upload did.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Outcome {
    pub albums: Vec<Placed>,
    pub skipped: Vec<Skipped>,
}

/// A name for a directory at the library's top level: never the playlists'
/// database or a file SQLite keeps beside it (an artist tagged
/// `nems-metadata.db` gets `nems-metadata.db_`).
fn top_level(name: String) -> String {
    if library::is_metadata_file(&name) {
        format!("{name}_")
    } else {
        name
    }
}

/// The existing child of `dir` named `name` in any case, else `name`.
fn existing_or(dir: &Path, name: &str) -> String {
    std::fs::read_dir(dir)
        .ok()
        .and_then(|entries| {
            entries.flatten().find_map(|e| {
                let n = e.file_name().into_string().ok()?;
                n.eq_ignore_ascii_case(name).then_some(n)
            })
        })
        .unwrap_or_else(|| name.to_string())
}

fn rename(from: &Path, to: &Path) -> Result<()> {
    std::fs::rename(from, to).map_err(io_err(format!("{} → {}", from.display(), to.display())))
}

fn mkdirs(dir: &Path) -> Result<()> {
    std::fs::create_dir_all(dir).map_err(io_err(dir.display()))
}

/// The zip this upload is, if it went into the library before and every
/// album it made is still there: said as the conflict it would be found to
/// be once unpacked. A list that can't be read never holds an upload up.
fn already_imported(library: &Library, fingerprint: Fingerprint, filename: &str) -> Result<()> {
    let import = match imports::find(library, fingerprint) {
        Ok(Some(import)) => import,
        Ok(None) => return Ok(()),
        Err(e) => {
            warn!(
                "couldn't look {filename:?} up among the imported zips: {}",
                e.message()
            );
            return Ok(());
        }
    };
    let Some(first) = import.albums.first() else {
        return Ok(());
    };
    info!(
        "{filename:?} was imported before (as {:?}, {fingerprint}): nothing unpacked",
        import.filename
    );
    Err(IngestError::Conflict(Conflict {
        artist: first.artist.clone(),
        title: first.title.clone(),
        track: None,
    }))
}

/// Unpack (or take) the upload, read its tags and put its albums in the
/// library, all of them or none. Blocking: run it off the async runtime.
/// A zip imported before is a conflict before it is unpacked (unless
/// `replace`); one that is placed is remembered.
/// Placing holds the library's write lock, so concurrent uploads can't
/// interleave; whenever placing began, the library is rescanned after,
/// success or not. After [`Library::stop`], gives up before placing.
pub fn ingest(
    library: &Library,
    job: &mut Job,
    filename: &str,
    replace: bool,
    limits: &Limits,
) -> Result<Outcome> {
    library.check_stop()?;
    let upload = job.upload_path();
    let head = head_of(&upload).map_err(io_err(upload.display()))?;
    let kind = sniff(&head, filename).ok_or(IngestError::NotMedia)?;
    // Now: unpacking removes the zip.
    let fingerprint = match kind {
        UploadKind::Zip => {
            let mut file = File::open(&upload).map_err(io_err(upload.display()))?;
            Some(Fingerprint::of_file(&mut file).map_err(io_err(upload.display()))?)
        }
        UploadKind::Audio(_) => None,
    };
    if let Some(fingerprint) = fingerprint
        && !replace
    {
        already_imported(library, fingerprint, filename)?;
    }
    let mut skipped = Vec::new();
    let staged = match kind {
        UploadKind::Zip => unzip(job, limits, library, &mut skipped)?,
        UploadKind::Audio(format) => vec![Staged {
            source: filename.to_string(),
            zip_dir: String::new(),
            path: upload,
            kind: StagedKind::Audio(format),
        }],
    };

    let mut tagged = Vec::new();
    for (i, s) in staged.iter().enumerate() {
        let StagedKind::Audio(named) = s.kind else {
            continue;
        };
        library.check_stop()?;
        // What the bytes are, not what the name says: the file is named
        // (and served) by it.
        let format = head_of(&s.path)
            .ok()
            .and_then(|h| sniff_audio(&h))
            .unwrap_or(named);
        match library::read_tags(&s.path, Pictures::Skip) {
            Ok(tags) => {
                let file_name = s.source.rsplit(['/', '\\']).next().unwrap_or(&s.source);
                let (number, title) = title_from_stem(stem(file_name));
                tagged.push(Tagged {
                    staged: i,
                    format,
                    title: tags.title.clone().unwrap_or(title),
                    number: tags.track.or(number),
                    tags,
                });
            }
            Err(e) => {
                warn!("{:?} isn't audio lofty can read: {e}", s.source);
                skipped.push(Skipped {
                    name: s.source.clone(),
                    reason: SkipReason::Unreadable,
                });
            }
        }
    }
    if tagged.is_empty() {
        return Err(IngestError::NoAudio { skipped });
    }
    let groups = group_tracks(&staged, tagged, kind, filename);

    let writing = library.write_lock();
    // Under the lock: once stop is asked, no placing begins.
    library.check_stop()?;
    let root = library.dir();
    let albums = resolve(root, groups);
    let used: Vec<usize> = albums.iter().filter_map(|a| a.cover).collect();
    for (i, s) in staged.iter().enumerate() {
        if matches!(s.kind, StagedKind::Image(_)) && !used.contains(&i) {
            skipped.push(Skipped {
                name: s.source.clone(),
                reason: SkipReason::UnsupportedType,
            });
        }
    }
    if !replace {
        check_conflicts(root, &albums, kind)?;
    }
    let builds = match kind {
        UploadKind::Zip => build_albums(job, &albums, &staged)?,
        UploadKind::Audio(_) => Vec::new(),
    };

    let placed = place(root, &job.dir, &albums, &builds, &staged, kind);
    if placed.is_err()
        && let Err(e) = roll_back(root, &job.dir)
    {
        error!(
            "a failed upload couldn't put the library back ({e}); {} is kept for the next start",
            job.dir.display()
        );
    }
    drop(writing);
    // Something moved, whatever the outcome: the index follows the disk.
    let report = library.rescan();
    library::log_scan(root, &report);
    let albums = placed?;
    if let Some(fingerprint) = fingerprint
        && let Err(e) = imports::record(library, fingerprint, filename, &albums)
    {
        // The album is in; only the next upload of this zip is slower.
        warn!(
            "{filename:?} is in, but couldn't be listed as imported: {}",
            e.message()
        );
    }
    Ok(Outcome { albums, skipped })
}

/// Refuse the upload if it would replace anything: an album that exists,
/// or (for a loose track) the same track in its album.
fn check_conflicts(root: &Path, albums: &[PlannedAlbum], kind: UploadKind) -> Result<()> {
    for a in albums {
        let dir = root.join(a.rel_dir());
        let clash = match kind {
            UploadKind::Zip => occupied(&dir).then_some(None),
            // A loose track joins its album, unless that track is there.
            UploadKind::Audio(_) => a
                .tracks
                .iter()
                .find(|t| has_stem(&dir, stem(&t.file)))
                .map(|t| Some(t.title.clone())),
        };
        if let Some(track) = clash {
            return Err(IngestError::Conflict(Conflict {
                artist: a.artist.clone(),
                title: a.title.clone(),
                track,
            }));
        }
    }
    Ok(())
}

/// Assemble each album of a zip in the job (`album-<i>`): its tracks under
/// their final names, and its cover.
fn build_albums(job: &Job, albums: &[PlannedAlbum], staged: &[Staged]) -> Result<Vec<PathBuf>> {
    let mut builds = Vec::new();
    for (i, a) in albums.iter().enumerate() {
        let build = job.path(&format!("album-{i}"));
        mkdirs(&build)?;
        for t in &a.tracks {
            rename(&staged[t.staged].path, &build.join(&t.file))?;
        }
        if let Some(c) = a.cover {
            let StagedKind::Image(format) = staged[c].kind else {
                unreachable!("covers are images");
            };
            let to = build.join(format!("cover.{}", format.ext()));
            // One zip's cover may serve several albums.
            std::fs::copy(&staged[c].path, &to).map_err(io_err(to.display()))?;
        }
        builds.push(build);
    }
    Ok(builds)
}

/// Move every album into the library and commit, or fail with the job's
/// journal saying what to undo.
fn place(
    root: &Path,
    job: &Path,
    albums: &[PlannedAlbum],
    builds: &[PathBuf],
    staged: &[Staged],
    kind: UploadKind,
) -> Result<Vec<Placed>> {
    let mut placement = Placement::begin(root, job)?;
    let mut placed = Vec::new();
    for (i, a) in albums.iter().enumerate() {
        let rel_dir = a.rel_dir();
        let target = root.join(&rel_dir);
        let replaced = match kind {
            UploadKind::Zip => {
                mkdirs(&root.join(&a.artist_dir))?;
                // Conflicts were checked, or replacing was asked for.
                let replaced = occupied(&target);
                if replaced {
                    placement.displace(&rel_dir)?;
                }
                placement.place(&builds[i], &rel_dir)?;
                replaced
            }
            UploadKind::Audio(_) => {
                mkdirs(&target)?;
                let mut replaced = false;
                for t in &a.tracks {
                    for old in audio_with_stem(&target, stem(&t.file)).collect::<Vec<_>>() {
                        placement.displace(&format!("{rel_dir}/{old}"))?;
                        replaced = true;
                    }
                    placement.place(&staged[t.staged].path, &format!("{rel_dir}/{}", t.file))?;
                }
                replaced
            }
        };
        info!(
            "added {:?} by {:?} ({} tracks) at {}{}",
            a.title,
            a.artist,
            a.tracks.len(),
            target.display(),
            if replaced {
                ", replacing the old one"
            } else {
                ""
            }
        );
        placed.push(Placed {
            artist: a.artist.clone(),
            title: a.title.clone(),
            tracks: a.tracks.len() as u64,
            rel_dir,
            replaced,
        });
    }
    placement.commit()?;
    Ok(placed)
}

/// Whether `dir` holds audio named `stem.<any audio ext>`.
fn has_stem(dir: &Path, want: &str) -> bool {
    audio_with_stem(dir, want).next().is_some()
}

/// The names of `dir`'s audio files named `stem.<any audio ext>`.
fn audio_with_stem<'a>(dir: &Path, want: &'a str) -> impl Iterator<Item = String> + 'a {
    std::fs::read_dir(dir)
        .into_iter()
        .flatten()
        .flatten()
        .filter_map(move |e| {
            let name = e.file_name().into_string().ok()?;
            let audio = extension(&name).and_then(AudioFormat::from_ext).is_some();
            (audio && stem(&name).eq_ignore_ascii_case(want)).then_some(name)
        })
}

/// Place one downloaded audio track (and optional cover image) from a
/// two-way sync job into the library without replacing any existing file.
/// Returns the library-relative path where the track landed. Blocking: run
/// off the async runtime. Does not rescan the library — callers rescan once
/// after a batch finishes.
pub fn place_synced_track(
    library: &Library,
    job: &Job,
    staged_audio: &Path,
    remote_filename: &str,
    fallback_artist: Option<&str>,
    fallback_album: Option<&str>,
    staged_cover: Option<(&Path, ImageFormat)>,
) -> Result<String> {
    library.check_stop()?;
    let head = head_of(staged_audio).map_err(io_err(staged_audio.display()))?;
    let format = sniff_audio(&head)
        .or_else(|| extension(remote_filename).and_then(AudioFormat::from_ext))
        .ok_or(IngestError::NotMedia)?;
    let tags = library::read_tags(staged_audio, Pictures::Skip).unwrap_or_default();
    let (file_num, file_title) = title_from_stem(stem(remote_filename));
    let title = tags.title.clone().unwrap_or(file_title);
    let number = tags.track.or(file_num);
    let artist = tags
        .album_artist
        .clone()
        .or_else(|| tags.artist.clone())
        .or_else(|| fallback_artist.map(str::to_string))
        .unwrap_or_else(|| "Unknown Artist".to_string());
    let album = tags
        .album
        .clone()
        .or_else(|| fallback_album.map(str::to_string))
        .unwrap_or_else(|| title.clone());

    let base = match (tags.disc.filter(|&d| d > 1), number) {
        (Some(d), Some(n)) => format!("{d}-{n:02} {title}"),
        (None, Some(n)) => format!("{n:02} {title}"),
        (_, None) => title,
    };
    let base = sanitize(&base);

    let writing = library.write_lock();
    library.check_stop()?;
    let root = library.dir();
    let artist_dir = existing_or(root, &top_level(sanitize(&artist)));
    let album_dir = existing_or(&root.join(&artist_dir), &sanitize(&album));
    let rel_dir = format!("{artist_dir}/{album_dir}");
    let target_dir = root.join(&rel_dir);
    mkdirs(&target_dir)?;

    let mut file = format!("{base}.{}", format.ext());
    let mut n = 2u32;
    while has_stem(&target_dir, stem(&file)) || occupied(&target_dir.join(&file)) {
        file = format!("{base} ({n}).{}", format.ext());
        n += 1;
    }
    let rel = format!("{rel_dir}/{file}");

    let mut placement = Placement::begin(root, &job.dir)?;
    let outcome = (|| -> Result<()> {
        placement.place(staged_audio, &rel)?;
        if let Some((cover_src, img_fmt)) = staged_cover {
            let has_cover = std::fs::read_dir(&target_dir)
                .ok()
                .into_iter()
                .flatten()
                .flatten()
                .any(|e| {
                    let name = e.file_name().to_string_lossy().into_owned();
                    extension(&name).and_then(ImageFormat::from_ext).is_some()
                        && matches!(
                            stem(&name).to_ascii_lowercase().as_str(),
                            "cover" | "folder" | "front" | "album" | "albumart"
                        )
                });
            if !has_cover {
                let cover_rel = format!("{rel_dir}/cover.{}", img_fmt.ext());
                if !occupied(&root.join(&cover_rel)) {
                    let staged_copy = job.path(&format!(
                        "cover-{:016x}.{}",
                        library::random_u128() as u64,
                        img_fmt.ext()
                    ));
                    std::fs::copy(cover_src, &staged_copy)
                        .map_err(io_err(staged_copy.display()))?;
                    placement.place(&staged_copy, &cover_rel)?;
                }
            }
        }
        placement.commit()
    })();
    if outcome.is_err()
        && let Err(e) = roll_back(root, &job.dir)
    {
        error!(
            "a failed sync placement couldn't put the library back ({e}); {} is kept for the next start",
            job.dir.display()
        );
    }
    drop(writing);
    outcome?;
    Ok(rel)
}

/// Atomically replace an existing library track at `existing_rel` with
/// `staged_audio` using a journaled placement under the library write lock.
/// Used by two-way sync when only the remote copy of a previously synced track
/// changed. Blocking: run off the async runtime.
pub fn replace_synced_track(
    library: &Library,
    job: &Job,
    staged_audio: &Path,
    existing_rel: &str,
) -> Result<()> {
    library.check_stop()?;
    let writing = library.write_lock();
    library.check_stop()?;
    let root = library.dir();
    let target = root.join(existing_rel);
    if let Some(parent) = target.parent() {
        mkdirs(parent)?;
    }
    let mut placement = Placement::begin(root, &job.dir)?;
    let outcome = (|| -> Result<()> {
        if occupied(&target) {
            placement.displace(existing_rel)?;
        }
        placement.place(staged_audio, existing_rel)?;
        placement.commit()
    })();
    if outcome.is_err()
        && let Err(e) = roll_back(root, &job.dir)
    {
        error!(
            "a failed sync replace couldn't put the library back ({e}); {} is kept for the next start",
            job.dir.display()
        );
    }
    drop(writing);
    outcome
}

/// A name for logs and `Skipped` that can't smuggle control characters.
pub fn printable(s: &str) -> String {
    s.chars()
        .map(|c| if c.is_control() { '?' } else { c })
        .collect()
}

/// Group `skipped` for a log line.
pub fn summarize(skipped: &[Skipped]) -> String {
    let mut counts: HashMap<SkipReason, usize> = HashMap::new();
    for s in skipped {
        *counts.entry(s.reason).or_default() += 1;
    }
    let mut parts: Vec<String> = counts
        .into_iter()
        .map(|(r, n)| format!("{n} {r:?}"))
        .collect();
    parts.sort();
    parts.join(", ")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn entry_paths_never_escape() {
        assert_eq!(
            entry_path("Artist - Album - 01 Song.flac"),
            Ok(vec!["Artist - Album - 01 Song.flac".to_string()])
        );
        assert_eq!(
            entry_path("dir/./sub//x.flac"),
            Ok(vec!["dir".into(), "sub".into(), "x.flac".into()])
        );
        assert_eq!(
            entry_path("dir\\x.flac"),
            Ok(vec!["dir".into(), "x.flac".into()])
        );
        assert_eq!(entry_path("../evil.flac"), Err(Unsafe::ParentDir));
        assert_eq!(entry_path("a/../../evil.flac"), Err(Unsafe::ParentDir));
        assert_eq!(
            entry_path("a/../b.flac"),
            Err(Unsafe::ParentDir),
            "no `..` at all"
        );
        assert_eq!(entry_path("..\\evil.flac"), Err(Unsafe::ParentDir));
        assert_eq!(entry_path("/etc/passwd"), Err(Unsafe::Absolute));
        assert_eq!(entry_path("\\evil.flac"), Err(Unsafe::Absolute));
        assert_eq!(entry_path("C:\\evil.flac"), Err(Unsafe::DriveLetter));
        assert_eq!(entry_path("c:evil.flac"), Err(Unsafe::DriveLetter));
        assert_eq!(entry_path("x\0.flac"), Err(Unsafe::Malformed));
        assert_eq!(entry_path(""), Err(Unsafe::Malformed));
        assert_eq!(entry_path("./"), Err(Unsafe::Malformed));
    }

    #[test]
    fn junk_is_macos_metadata_and_dotfiles() {
        let p = |s: &str| entry_path(s).unwrap();
        assert!(is_junk(&p("__MACOSX/._01 Song.flac")));
        assert!(is_junk(&p("Album/.DS_Store")));
        assert!(is_junk(&p("._cover.jpg")));
        assert!(!is_junk(&p("Album/cover.jpg")));
    }

    #[test]
    fn sanitized_names_are_one_safe_component() {
        assert_eq!(sanitize("GVA!!!!!"), "GVA!!!!!");
        assert_eq!(
            sanitize("Kick The Game Up (feat. Miku Nakamura, Kaz Skellington)"),
            "Kick The Game Up (feat. Miku Nakamura, Kaz Skellington)"
        );
        assert_eq!(sanitize("There's Always A Dream"), "There's Always A Dream");
        assert_eq!(sanitize("AC/DC"), "AC_DC");
        assert_eq!(sanitize("..\\.."), "_");
        assert_eq!(sanitize("../../etc"), "_.._etc");
        assert_eq!(sanitize(".hidden"), "hidden");
        assert_eq!(sanitize("What?  Why: \"x\" <y>|*"), "What_ Why_ _x_ _y___");
        assert_eq!(sanitize("trailing. "), "trailing");
        assert_eq!(sanitize("tab\there\n"), "tab here");
        assert_eq!(sanitize(""), "_");
        // Names Windows reserves, whatever the case or extension.
        assert_eq!(sanitize("CON"), "CON_");
        assert_eq!(sanitize("nul"), "nul_");
        assert_eq!(sanitize("con.txt"), "con_.txt");
        assert_eq!(sanitize("Com1"), "Com1_");
        assert_eq!(sanitize("LPT9.tar.gz"), "LPT9_.tar.gz");
        assert_eq!(sanitize("Aux .flac"), "Aux_ .flac");
        assert_eq!(sanitize("CONSOLE"), "CONSOLE", "only the whole name");
        assert_eq!(sanitize("COM10"), "COM10");
        assert_eq!(sanitize("01 Con"), "01 Con");
        let long = "é".repeat(200);
        let s = sanitize(&long);
        assert!(s.len() <= MAX_COMPONENT && s.chars().all(|c| c == 'é'));
    }

    #[test]
    fn an_artist_never_takes_the_playlist_databases_name() {
        for artist in [
            "nems-metadata.db",
            "NEMS-METADATA.DB-wal",
            "nems-metadata.db-journal",
        ] {
            let dir = top_level(sanitize(artist));
            assert!(!library::is_metadata_file(&dir), "{artist} → {dir}");
            assert!(dir.ends_with('_'), "{dir}");
        }
        assert_eq!(top_level(sanitize("Quiet Artist")), "Quiet Artist");
    }

    #[test]
    fn content_types() {
        for ok in [
            "application/zip",
            "application/x-zip-compressed",
            "application/octet-stream",
            "audio/flac",
            "audio/mpeg; charset=binary",
            "Application/ZIP",
        ] {
            assert!(check_content_type(Some(ok)).is_ok(), "{ok}");
        }
        for bad in [
            None,
            Some(""),
            Some("multipart/form-data; boundary=x"),
            Some("text/plain"),
            Some("application/x-www-form-urlencoded"),
            Some("audio/"),
            Some("video/mp4"),
        ] {
            assert!(
                matches!(check_content_type(bad), Err(IngestError::ContentType(_))),
                "{bad:?}"
            );
        }
    }

    #[test]
    fn sniffing() {
        assert_eq!(sniff(b"PK\x03\x04rest", "x.flac"), Some(UploadKind::Zip));
        assert_eq!(
            sniff(b"fLaC", "song"),
            Some(UploadKind::Audio(AudioFormat::Flac))
        );
        assert_eq!(
            sniff(b"ID3\x04", "song.bin"),
            Some(UploadKind::Audio(AudioFormat::Mp3))
        );
        assert_eq!(
            sniff(b"whatever", "song.MP3"),
            Some(UploadKind::Audio(AudioFormat::Mp3))
        );
        assert_eq!(sniff(b"%PDF-1.7", "booklet.pdf"), None);
        // The bytes win over the name: a WAV called .flac is a WAV.
        assert_eq!(
            sniff(b"RIFF\0\0\0\0WAVEfmt ", "song.flac"),
            Some(UploadKind::Audio(AudioFormat::Wav))
        );
        assert_eq!(
            sniff(b"ID3\x04", "song.flac"),
            Some(UploadKind::Audio(AudioFormat::Mp3))
        );
        assert_eq!(
            sniff(b"RIFF\0\0\0\0WAVEfmt ", "x"),
            Some(UploadKind::Audio(AudioFormat::Wav))
        );
    }

    #[test]
    fn byte_sizes() {
        let b = |s: &str| s.parse::<ByteSize>().map(|b| b.0);
        assert_eq!(b("4GiB"), Ok(4 << 30));
        assert_eq!(b("4G"), Ok(4 << 30));
        assert_eq!(b("500m"), Ok(500 << 20));
        assert_eq!(b("123"), Ok(123));
        assert_eq!(b(" 2 TB "), Ok(2 << 40));
        assert!(b("lots").is_err() && b("4PB").is_err() && b("99999999999T").is_err());
        assert_eq!(Limits::for_upload(4 << 30).max_expanded, 10 << 30);
    }

    #[test]
    fn upload_names() {
        assert_eq!(
            names_from_upload("Genevieve Artadi - GVA!!!!!.zip", UploadKind::Zip),
            (Some("Genevieve Artadi".into()), Some("GVA!!!!!".into()))
        );
        assert_eq!(
            names_from_upload("A - B - 03 C.flac", UploadKind::Audio(AudioFormat::Flac)),
            (Some("A".into()), Some("B".into()))
        );
        assert_eq!(
            names_from_upload("album.zip", UploadKind::Zip),
            (None, None)
        );
    }

    // ── End records ──────────────────────────────────────────────────────

    /// A zip of `n` tiny stored entries with the raw `comment`.
    fn zip_of(n: usize, comment: &[u8]) -> Vec<u8> {
        let mut w = zip::ZipWriter::new(io::Cursor::new(Vec::new()));
        let opts = zip::write::SimpleFileOptions::default()
            .compression_method(zip::CompressionMethod::Stored);
        for i in 0..n {
            w.start_file(format!("{i}.txt"), opts).unwrap();
            w.write_all(b"x").unwrap();
        }
        w.set_raw_comment(comment.into()).unwrap();
        w.finish().unwrap().into_inner()
    }

    /// An end-of-central-directory record with no comment of its own.
    fn end_record_bytes(entries: u16, directory_size: u32, directory_offset: u32) -> Vec<u8> {
        let mut r = b"PK\x05\x06".to_vec();
        r.extend_from_slice(&[0, 0, 0, 0]);
        r.extend_from_slice(&entries.to_le_bytes());
        r.extend_from_slice(&entries.to_le_bytes());
        r.extend_from_slice(&directory_size.to_le_bytes());
        r.extend_from_slice(&directory_offset.to_le_bytes());
        r.extend_from_slice(&[0, 0]);
        r
    }

    fn limits(max_entries: u64) -> Limits {
        Limits {
            max_entries,
            ..Limits::for_upload(1 << 20)
        }
    }

    fn check(zip: Vec<u8>, max_entries: u64) -> Result<()> {
        check_end_records(&mut io::Cursor::new(zip), &limits(max_entries))
    }

    #[test]
    fn a_decoy_end_record_cannot_hide_the_real_count() {
        assert!(check(zip_of(3, b""), 10).is_ok());
        assert!(matches!(
            check(zip_of(11, b""), 10),
            Err(IngestError::TooManyEntries { count: 11, .. })
        ));
        // The decoy (1 entry) is last; the zip crate falls back from it to
        // the real record (11), so the real one is checked too.
        let decoy = end_record_bytes(1, 46, 0);
        assert!(matches!(
            check(zip_of(11, &decoy), 10),
            Err(IngestError::TooManyEntries { count: 11, .. })
        ));
        // A decoy claiming more than allowed is refused just the same.
        assert!(matches!(
            check(zip_of(2, &end_record_bytes(60_000, 46, 0)), 10),
            Err(IngestError::TooManyEntries { count: 60_000, .. })
        ));
    }

    #[test]
    fn two_plausible_end_records_are_refused() {
        let decoy = end_record_bytes(1, 46, 0);
        assert!(matches!(
            check(zip_of(2, &decoy), 10),
            Err(IngestError::BadZip(ZipProblem::AmbiguousEnd))
        ));
        // A stray signature that can't be a record (its directory would
        // run past it) is no ambiguity.
        let stray = end_record_bytes(1, 46, 0x7FFF_FFFF);
        assert!(check(zip_of(2, &stray), 10).is_ok());
        assert!(matches!(
            check(b"not a zip at all".to_vec(), 10),
            Err(IngestError::BadZip(ZipProblem::NoEnd))
        ));
    }

    #[test]
    fn an_oversized_central_directory_is_refused() {
        let huge = end_record_bytes(1, 0xFFFF_FF00, 0);
        assert!(matches!(
            check(zip_of(2, &huge), 10),
            Err(IngestError::BadZip(ZipProblem::DirectoryTooLarge { .. }))
        ));
    }

    // ── Admission ────────────────────────────────────────────────────────

    struct TempDir(PathBuf);

    impl TempDir {
        fn new(tag: &str) -> Self {
            let dir = std::env::temp_dir().join(format!(
                "nems-ingest-{tag}-{}-{:x}",
                std::process::id(),
                library::random_u128() as u64
            ));
            std::fs::create_dir_all(&dir).unwrap();
            Self(dir)
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn uploads_take_turns() {
        let uploads = Uploads::new(2);
        let a = uploads.slot().unwrap();
        let _b = uploads.slot().unwrap();
        assert!(matches!(uploads.slot(), Err(IngestError::Busy)));
        drop(a);
        assert!(uploads.slot().is_ok());
    }

    #[test]
    fn claims_count_every_upload_in_flight() {
        let tmp = TempDir::new("claims");
        let free = available(&tmp.0).unwrap();
        assert!(free > 3 * RESERVE, "the test needs some room: {free}");
        let uploads = Uploads::new(2);
        let share = (free - RESERVE) / 3 * 2;
        let first = uploads.claim(&tmp.0, share).unwrap();
        // Each would fit alone; together they don't.
        let err = uploads.claim(&tmp.0, share).unwrap_err();
        assert!(
            matches!(
                err,
                IngestError::NoSpace {
                    shortfall: Some(Shortfall { needed, .. }),
                    source: None
                } if needed == share + RESERVE
            ),
            "{err:?}"
        );
        drop(first);
        let mut second = uploads.claim(&tmp.0, share).unwrap();
        // Writing gives the claim back as the disk takes it.
        second.spend(&tmp.0, share).unwrap();
        assert_eq!(*lock(&uploads.claimed), 0);
        // Beyond the claim, it claims more as it goes.
        second.spend(&tmp.0, 10).unwrap();
        assert_eq!(*lock(&uploads.claimed), CLAIM_STEP - 10);
        drop(second);
        assert_eq!(*lock(&uploads.claimed), 0);
    }

    #[test]
    fn a_full_disk_is_no_space_with_its_cause() {
        let full = io::Error::from(io::ErrorKind::StorageFull);
        let e = io_err("writing the upload")(full);
        assert!(
            matches!(
                &e,
                IngestError::NoSpace {
                    shortfall: None,
                    source: Some(_)
                }
            ),
            "{e:?}"
        );
        assert!(
            e.message().starts_with("not enough disk space: "),
            "{}",
            e.message()
        );
        let denied = io::Error::from(io::ErrorKind::PermissionDenied);
        let e = io_err("x/y")(denied);
        assert!(matches!(&e, IngestError::Io { context, .. } if context == "x/y"));
        assert!(std::error::Error::source(&e).is_some());
    }

    // ── Placing, and putting back ────────────────────────────────────────

    /// A library with `A/X/01 old.flac`, and an empty job directory.
    fn library_with_old_album(tmp: &TempDir) -> (Library, PathBuf) {
        let root = tmp.0.join("library");
        std::fs::create_dir_all(root.join("A/X")).unwrap();
        std::fs::write(root.join("A/X/01 old.flac"), b"old").unwrap();
        let library = Library::new(root);
        let job = library.incoming().join("job-test");
        std::fs::create_dir_all(&job).unwrap();
        (library, job)
    }

    /// A new album built in the job, as `build_albums` leaves it.
    fn new_album_in(job: &Path) -> PathBuf {
        let build = job.join("album-0");
        std::fs::create_dir_all(&build).unwrap();
        std::fs::write(build.join("01 new.flac"), b"new").unwrap();
        build
    }

    fn album_files(library: &Library) -> Vec<String> {
        let mut names: Vec<String> = std::fs::read_dir(library.dir().join("A/X"))
            .unwrap()
            .map(|e| e.unwrap().file_name().into_string().unwrap())
            .collect();
        names.sort();
        names
    }

    #[test]
    fn a_crash_mid_replace_is_undone_at_the_next_start() {
        let tmp = TempDir::new("crash");
        let (library, job) = library_with_old_album(&tmp);
        let build = new_album_in(&job);
        let mut p = Placement::begin(library.dir(), &job).unwrap();
        p.displace("A/X").unwrap();
        p.place(&build, "A/X").unwrap();
        // ...and the process dies before committing.
        drop(p);
        assert_eq!(album_files(&library), ["01 new.flac"]);

        clean_incoming(&library);
        assert_eq!(
            album_files(&library),
            ["01 old.flac"],
            "the old album is back"
        );
        assert!(!job.exists(), "and the job is gone");
    }

    #[test]
    fn a_crash_before_the_first_move_leaves_the_album_be() {
        let tmp = TempDir::new("early");
        let (library, job) = library_with_old_album(&tmp);
        // The intent was journaled; the rename never happened.
        let mut journal = Journal::open(&job).unwrap();
        journal
            .record(&Record::Displacing {
                n: 0,
                rel: "A/X".into(),
            })
            .unwrap();
        clean_incoming(&library);
        assert_eq!(album_files(&library), ["01 old.flac"]);
        assert!(!job.exists());
    }

    #[test]
    fn a_committed_replace_drops_the_old_album() {
        let tmp = TempDir::new("commit");
        let (library, job) = library_with_old_album(&tmp);
        let build = new_album_in(&job);
        let mut p = Placement::begin(library.dir(), &job).unwrap();
        p.displace("A/X").unwrap();
        p.place(&build, "A/X").unwrap();
        p.commit().unwrap();
        clean_incoming(&library);
        assert_eq!(album_files(&library), ["01 new.flac"]);
        assert!(!job.exists());
    }

    #[test]
    fn rolling_back_twice_is_rolling_back_once() {
        let tmp = TempDir::new("twice");
        let (library, job) = library_with_old_album(&tmp);
        let build = new_album_in(&job);
        let mut p = Placement::begin(library.dir(), &job).unwrap();
        p.displace("A/X").unwrap();
        p.place(&build, "A/X").unwrap();
        drop(p);
        roll_back(library.dir(), &job).unwrap();
        assert_eq!(album_files(&library), ["01 old.flac"]);
        roll_back(library.dir(), &job).unwrap();
        assert_eq!(
            album_files(&library),
            ["01 old.flac"],
            "not moved away again"
        );
        let restored = Journal::read(&job)
            .unwrap()
            .iter()
            .filter(|r| matches!(r, Record::Restored { .. }))
            .count();
        assert_eq!(restored, 1);
    }
}
