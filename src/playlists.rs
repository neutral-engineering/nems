//! Playlists of the local library's tracks, kept in SQLite at
//! `<library>/nems-metadata.db` ([`crate::library::METADATA_DB`]): the one
//! thing nems keeps beside the music, since the index is always rebuilt
//! from tags. The database is this module's; the zips that were imported
//! ([`crate::imports`]) are the one other thing in it, through [`read`] and
//! [`write`].
//!
//! An entry names its track by [`TrackKey`] (the hash of its path, the same
//! across rescans) and keeps a snapshot of it — path, title, artist, album,
//! length — so an entry whose file is gone still shows (unavailable), and
//! plays again once the file is back where it was.
//!
//! The database is only ever opened in a writable library, and only
//! created by the first request to make a playlist (or the first zip that
//! is imported): a request about a playlist that isn't there never makes
//! one, and a read-only library has none. Every change
//! is one transaction, which also reads the [`PlaylistSet`] browsing sees
//! (replaced whole once it commits, and `SystemUpdateID` moved). Another
//! nems on the same library is noticed (`PRAGMA data_version`) by the next
//! change or API read here. All of it blocks: run it off the async runtime.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, PoisonError, RwLock};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use rusqlite::{
    Connection, ErrorCode, MAIN_DB, OpenFlags, OptionalExtension, Transaction, TransactionBehavior,
    params,
};
use tracing::warn;

use crate::library::{Catalog, Fnv, Library, Node, Track, TrackKey, lock};
use crate::model::{EntryId, ObjectId, PlaylistId, PlaylistName};

/// Each step takes the schema from version `i` to `i + 1` (SQLite's
/// `PRAGMA user_version`; a new database is 0). Add steps; never edit one
/// that has shipped.
const MIGRATIONS: &[&str] = &[
    // 1: everything the database holds.
    concat!(
        // Playlists, and their entries in order. AUTOINCREMENT so an id is
        // never reused: a UI (or a control point) holding a deleted one must
        // not find someone else's playlist or entry under it.
        "CREATE TABLE playlists (
            id INTEGER PRIMARY KEY AUTOINCREMENT,
            name TEXT NOT NULL,
            created_at INTEGER NOT NULL,
            updated_at INTEGER NOT NULL
        );
        CREATE TABLE entries (
            id INTEGER PRIMARY KEY AUTOINCREMENT,
            playlist INTEGER NOT NULL REFERENCES playlists (id) ON DELETE CASCADE,
            position INTEGER NOT NULL,
            track_key TEXT NOT NULL,
            rel TEXT NOT NULL,
            title TEXT NOT NULL,
            artist TEXT,
            album TEXT,
            duration_ms INTEGER
        );
        CREATE INDEX entries_in_order ON entries (playlist, position);
        ",
        // The zips that went into the library, by fingerprint, and the
        // albums each one made (`crate::imports`).
        "CREATE TABLE imports (
            fingerprint TEXT PRIMARY KEY,
            filename TEXT NOT NULL,
            imported_at INTEGER NOT NULL
        ) WITHOUT ROWID;
        CREATE TABLE import_albums (
            fingerprint TEXT NOT NULL REFERENCES imports (fingerprint) ON DELETE CASCADE,
            position INTEGER NOT NULL,
            rel_dir TEXT NOT NULL,
            artist TEXT NOT NULL,
            title TEXT NOT NULL,
            PRIMARY KEY (fingerprint, position)
        ) WITHOUT ROWID;
        CREATE INDEX import_albums_at ON import_albums (rel_dir);
        ",
        // Paired Sleevenote players, cached local XXH3-64 track hashes, and
        // the two-way sync ledger (`crate::sleevenote`).
        "CREATE TABLE sleevenote_devices (
            device_id TEXT PRIMARY KEY,
            name TEXT NOT NULL,
            last_ip TEXT NOT NULL,
            http_port INTEGER NOT NULL,
            ftp_port INTEGER NOT NULL,
            use_https INTEGER NOT NULL,
            token TEXT NOT NULL,
            cert_sha256 TEXT,
            paired_at INTEGER NOT NULL,
            last_synced_at INTEGER
        ) WITHOUT ROWID;
        CREATE TABLE track_hashes (
            rel TEXT PRIMARY KEY,
            size INTEGER NOT NULL,
            mtime INTEGER NOT NULL,
            xxh3 TEXT NOT NULL
        ) WITHOUT ROWID;
        CREATE TABLE sleevenote_synced (
            device_id TEXT NOT NULL REFERENCES sleevenote_devices (device_id) ON DELETE CASCADE,
            remote_path TEXT NOT NULL,
            local_rel TEXT NOT NULL,
            size INTEGER NOT NULL,
            xxh3 TEXT NOT NULL,
            synced_at INTEGER NOT NULL,
            PRIMARY KEY (device_id, remote_path)
        ) WITHOUT ROWID;
        CREATE INDEX sleevenote_synced_local ON sleevenote_synced (device_id, local_rel);
        CREATE INDEX sleevenote_synced_hash ON sleevenote_synced (device_id, size, xxh3);
        ",
    ),
];

/// How long to wait on a lock another process holds (a second nems on the
/// same library: the TUI and a `serve`).
const BUSY_TIMEOUT: Duration = Duration::from_secs(5);
/// A playlist holds at most this many entries: what one request may make
/// the store do under its lock (`ids: ["0", "0", …]` is the whole library
/// again and again) is bounded.
pub const MAX_ENTRIES: usize = 50_000;

// ── Errors ───────────────────────────────────────────────────────────────────

/// Why a playlist call failed. Each maps to one HTTP status
/// (`server::playlist_status`).
#[derive(Debug, thiserror::Error)]
pub enum PlaylistError {
    #[error("no such playlist {0}")]
    NoSuchPlaylist(PlaylistId),
    /// An id to add that isn't an object of the local library.
    #[error("no such object {0} in the library")]
    NoSuchObject(ObjectId),
    #[error("entry {0} isn't in this playlist")]
    UnknownEntry(EntryId),
    #[error("entry {0} is listed twice")]
    DuplicateEntry(EntryId),
    #[error("a playlist holds at most {MAX_ENTRIES} entries")]
    TooMany,
    /// The library can't be written, so it has no playlists.
    #[error("{}", crate::ingest::read_only_text(.dir))]
    ReadOnly {
        dir: PathBuf,
        #[source]
        source: std::io::Error,
    },
    /// The database couldn't be opened this run (logged when it happened).
    #[error("playlists are unavailable: {0}")]
    Unavailable(String),
    #[error("the playlist database failed")]
    Db(#[from] rusqlite::Error),
}

impl PlaylistError {
    /// Whether this is the database being out of reach for now (another
    /// process holding it, a file that can't be written) rather than a
    /// fault: the HTTP API answers 503, as for a library it can't write.
    pub fn is_unavailable(&self) -> bool {
        match self {
            Self::ReadOnly { .. } | Self::Unavailable(_) => true,
            Self::Db(e) => matches!(
                e.sqlite_error_code(),
                Some(
                    ErrorCode::ReadOnly
                        | ErrorCode::CannotOpen
                        | ErrorCode::DatabaseBusy
                        | ErrorCode::DatabaseLocked
                )
            ),
            Self::NoSuchPlaylist(_)
            | Self::NoSuchObject(_)
            | Self::UnknownEntry(_)
            | Self::DuplicateEntry(_)
            | Self::TooMany => false,
        }
    }

    /// The error and each of its causes, for a person.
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

type Result<T> = std::result::Result<T, PlaylistError>;

/// Why a database couldn't be opened.
#[derive(Debug, thiserror::Error)]
enum OpenError {
    #[error(transparent)]
    Db(#[from] rusqlite::Error),
    #[error(
        "its schema is version {found}, and this nems knows up to {known}: a newer nems made it"
    )]
    Newer { found: i64, known: i64 },
    #[error("its schema version {0} isn't one")]
    BadVersion(i64),
    /// The file is there, but this process may only read it (made by
    /// another user): every change would fail.
    #[error("it is read-only to uid {}", crate::ingest::euid())]
    ReadOnly,
}

// ── What browsing reads ──────────────────────────────────────────────────────

/// Every playlist, in name order (case-insensitive, then oldest first): one
/// consistent snapshot of the database.
#[derive(Debug, Clone, Default)]
pub struct PlaylistSet {
    lists: Vec<SavedPlaylist>,
    /// Of what a browse shows (ids, names, entries in order); 0 when empty.
    fingerprint: u64,
}

impl PlaylistSet {
    fn new(mut lists: Vec<SavedPlaylist>) -> Self {
        lists.sort_by_cached_key(|p| (p.name.as_str().to_lowercase(), p.id));
        let fingerprint = if lists.is_empty() {
            0
        } else {
            let mut fp = Fnv::new();
            for p in &lists {
                fp = fp.u64(p.id.get() as u64).bytes(p.name.as_str().as_bytes());
                for e in &p.entries {
                    fp = fp.u64(e.id.get() as u64).bytes(e.rel.as_bytes());
                }
            }
            fp.0
        };
        Self { lists, fingerprint }
    }

    pub fn iter(&self) -> impl Iterator<Item = &SavedPlaylist> {
        self.lists.iter()
    }

    pub fn get(&self, id: PlaylistId) -> Option<&SavedPlaylist> {
        self.lists.iter().find(|p| p.id == id)
    }

    pub fn len(&self) -> usize {
        self.lists.len()
    }

    pub fn is_empty(&self) -> bool {
        self.lists.is_empty()
    }

    pub(crate) fn fingerprint(&self) -> u64 {
        self.fingerprint
    }
}

/// A playlist as stored.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SavedPlaylist {
    id: PlaylistId,
    name: PlaylistName,
    /// Unix seconds.
    updated_at: u64,
    /// In play order.
    entries: Vec<SavedEntry>,
}

impl SavedPlaylist {
    pub fn id(&self) -> PlaylistId {
        self.id
    }

    pub fn name(&self) -> &PlaylistName {
        &self.name
    }

    pub fn updated_at(&self) -> u64 {
        self.updated_at
    }

    pub fn entries(&self) -> &[SavedEntry] {
        &self.entries
    }

    pub fn entry(&self, id: EntryId) -> Option<&SavedEntry> {
        self.entries.iter().find(|e| e.id == id)
    }
}

/// One row of a playlist: the track it names, and what that track was
/// when it was added.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SavedEntry {
    id: EntryId,
    track: TrackKey,
    rel: String,
    title: String,
    artist: Option<String>,
    album: Option<String>,
    duration_ms: Option<u64>,
}

impl SavedEntry {
    pub fn id(&self) -> EntryId {
        self.id
    }

    pub fn track(&self) -> TrackKey {
        self.track
    }

    /// Library-relative, as the track's was.
    pub fn rel(&self) -> &str {
        &self.rel
    }

    pub fn title(&self) -> &str {
        &self.title
    }

    pub fn artist(&self) -> Option<&str> {
        self.artist.as_deref()
    }

    pub fn album(&self) -> Option<&str> {
        self.album.as_deref()
    }

    pub fn duration_ms(&self) -> Option<u64> {
        self.duration_ms
    }
}

// ── The store ────────────────────────────────────────────────────────────────

/// The database (once open) and the set browsing reads. One per library.
#[derive(Debug)]
pub struct Store {
    path: PathBuf,
    db: Mutex<Db>,
    set: RwLock<Arc<PlaylistSet>>,
}

enum Db {
    /// Not open: there's no database yet, or the library wasn't writable
    /// when it was looked for. The next change opens it, or creates it.
    Closed,
    Open(OpenDb),
    /// Unusable this run (corrupt, not a database, a newer nems's, not
    /// ours to write): why.
    Broken(String),
}

struct OpenDb {
    conn: Connection,
    /// `PRAGMA data_version` when the set was last read; `None` before the
    /// first read. It moves only when another connection commits.
    seen: Option<i64>,
}

impl std::fmt::Debug for Db {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Closed => f.write_str("Closed"),
            Self::Open(_) => f.write_str("Open"),
            Self::Broken(why) => f.debug_tuple("Broken").field(why).finish(),
        }
    }
}

impl Store {
    /// The store for the database at `path`. Nothing is opened yet.
    pub fn new(path: PathBuf) -> Self {
        Self {
            path,
            db: Mutex::new(Db::Closed),
            set: RwLock::new(Arc::new(PlaylistSet::default())),
        }
    }

    /// What browsing sees now.
    pub fn set(&self) -> Arc<PlaylistSet> {
        self.set
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }

    /// Whether there's no database to open: not open, and no file.
    fn absent(&self, db: &Db) -> bool {
        match db {
            Db::Closed => std::fs::symlink_metadata(&self.path).is_err(),
            Db::Open(_) | Db::Broken(_) => false,
        }
    }

    /// The database, opened (or created) if it isn't yet, and what browsing
    /// sees read again if anyone else committed since it last was.
    fn open<'a>(&self, db: &'a mut Db, library: &Library) -> Result<&'a mut OpenDb> {
        if let Db::Closed = db {
            *db = match open(&self.path) {
                Ok(conn) => Db::Open(OpenDb { conn, seen: None }),
                Err(e) => {
                    let why = format!("{} can't be used: {e}", self.path.display());
                    warn!(
                        "{why}; no playlists until it's fixed and {} restarts",
                        crate::NAME
                    );
                    Db::Broken(why)
                }
            };
        }
        match db {
            Db::Open(open) => {
                let now = data_version(&open.conn)?;
                if open.seen != Some(now) {
                    // One read transaction: both tables as of one moment.
                    let tx = open.conn.transaction()?;
                    let seen = data_version(&tx)?;
                    let set = read_all(&tx)?;
                    drop(tx);
                    open.seen = Some(seen);
                    self.install(set, library);
                }
                Ok(open)
            }
            Db::Broken(why) => Err(PlaylistError::Unavailable(why.clone())),
            Db::Closed => unreachable!("opened above"),
        }
    }

    /// Make `set` what browsing sees.
    fn install(&self, set: PlaylistSet, library: &Library) {
        let moved = set.fingerprint != self.set().fingerprint;
        *self.set.write().unwrap_or_else(PoisonError::into_inner) = Arc::new(set);
        if moved {
            library.moved();
        }
    }
}

fn data_version(conn: &Connection) -> rusqlite::Result<i64> {
    conn.pragma_query_value(None, "data_version", |r| r.get(0))
}

/// Pre-create a brand-new database file with mode `0600` before SQLite opens
/// it, so there is no window where a fresh DB (which may hold pairing tokens)
/// is world-readable under the default umask. No-op when the file already
/// exists.
#[cfg(unix)]
fn precreate_private(path: &Path) {
    use std::os::unix::fs::OpenOptionsExt;
    match std::fs::OpenOptions::new()
        .create_new(true)
        .write(true)
        .mode(0o600)
        .open(path)
    {
        Ok(_) => {}
        Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {}
        Err(e) => warn!("could not pre-create {} with 0600: {e}", path.display()),
    }
}

/// Strip world permission bits (`mode & !0o007`) on `path` and any SQLite
/// sidecar files (`-journal`, `-wal`, `-shm`) so they are never
/// world-readable, while preserving an intentional group-shared (`0660`) setup.
/// Fresh databases created by [`precreate_private`] start at `0600`.
#[cfg(unix)]
fn restrict_db_permissions(path: &Path) {
    use std::os::unix::fs::PermissionsExt;
    let mut candidates = vec![path.to_path_buf()];
    for suffix in ["-journal", "-wal", "-shm"] {
        let mut s = path.as_os_str().to_os_string();
        s.push(suffix);
        candidates.push(PathBuf::from(s));
    }
    for p in candidates {
        let meta = match std::fs::metadata(&p) {
            Ok(m) => m,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => continue,
            Err(e) => {
                warn!("could not stat {} to tighten permissions: {e}", p.display());
                continue;
            }
        };
        let cur = meta.permissions().mode() & 0o777;
        let next = cur & !0o007;
        if next != cur
            && let Err(e) = std::fs::set_permissions(&p, std::fs::Permissions::from_mode(next))
        {
            warn!("could not clear world permissions on {}: {e}", p.display());
        }
    }
}

/// Open (or create) the database and bring its schema up to date.
fn open(path: &Path) -> std::result::Result<Connection, OpenError> {
    #[cfg(unix)]
    precreate_private(path);
    let mut conn = Connection::open_with_flags(
        path,
        OpenFlags::SQLITE_OPEN_READ_WRITE
            | OpenFlags::SQLITE_OPEN_CREATE
            | OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )?;
    conn.busy_timeout(BUSY_TIMEOUT)?;
    // SQLite falls back to read-only, silently, on a file it can't write.
    if conn.is_readonly(MAIN_DB)? {
        return Err(OpenError::ReadOnly);
    }
    #[cfg(unix)]
    restrict_db_permissions(path);
    conn.pragma_update(None, "foreign_keys", true)?;
    migrate(&mut conn)?;
    #[cfg(unix)]
    restrict_db_permissions(path);
    Ok(conn)
}

fn migrate(conn: &mut Connection) -> std::result::Result<(), OpenError> {
    let known = MIGRATIONS.len() as i64;
    loop {
        // The version is read, and moved with its step, inside one write
        // transaction: a second nems opening the database at the same
        // moment waits, then finds the step done. A crash leaves both or
        // neither.
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let found: i64 = tx.pragma_query_value(None, "user_version", |r| r.get(0))?;
        let at = usize::try_from(found).map_err(|_| OpenError::BadVersion(found))?;
        if found > known {
            return Err(OpenError::Newer { found, known });
        }
        let Some(step) = MIGRATIONS.get(at) else {
            return Ok(());
        };
        tx.execute_batch(step)?;
        tx.pragma_update(None, "user_version", found + 1)?;
        tx.commit()?;
    }
}

/// Every playlist and its entries.
fn read_all(conn: &Connection) -> rusqlite::Result<PlaylistSet> {
    let mut lists = Vec::new();
    let mut at = HashMap::new();
    let mut stmt = conn.prepare("SELECT id, name, updated_at FROM playlists")?;
    let mut rows = stmt.query([])?;
    while let Some(row) = rows.next()? {
        let raw: String = row.get(1)?;
        let id: PlaylistId = row_id(row.get(0)?)?;
        at.insert(id, lists.len());
        lists.push(SavedPlaylist {
            id,
            // Only ever written validated; one edited by hand to something
            // that isn't a name still lists.
            name: PlaylistName::new(&raw)
                .unwrap_or_else(|_| PlaylistName::new("Untitled").expect("a name")),
            updated_at: u64::try_from(row.get::<_, i64>(2)?).unwrap_or(0),
            entries: Vec::new(),
        });
    }
    let mut stmt = conn.prepare(
        "SELECT id, playlist, track_key, rel, title, artist, album, duration_ms
         FROM entries ORDER BY playlist, position, id",
    )?;
    let mut rows = stmt.query([])?;
    while let Some(row) = rows.next()? {
        let playlist: PlaylistId = row_id(row.get(1)?)?;
        let key: String = row.get(2)?;
        let Ok(track) = key.parse::<TrackKey>() else {
            warn!("playlist {playlist}: skipping an entry with track key {key:?}");
            continue;
        };
        let entry = SavedEntry {
            id: row_id(row.get(0)?)?,
            track,
            rel: row.get(3)?,
            title: row.get(4)?,
            artist: row.get(5)?,
            album: row.get(6)?,
            duration_ms: row
                .get::<_, Option<i64>>(7)?
                .and_then(|d| u64::try_from(d).ok()),
        };
        if let Some(&i) = at.get(&playlist) {
            lists[i].entries.push(entry);
        }
    }
    Ok(PlaylistSet::new(lists))
}

/// A rowid as one of our ids (SQLite's are never 0 or negative).
fn row_id<T: TryFrom<i64, Error = String>>(n: i64) -> rusqlite::Result<T> {
    T::try_from(n).map_err(|e| {
        rusqlite::Error::FromSqlConversionFailure(0, rusqlite::types::Type::Integer, e.into())
    })
}

pub(crate) fn now() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| i64::try_from(d.as_secs()).unwrap_or(i64::MAX))
}

// ── Operations ───────────────────────────────────────────────────────────────

/// Whether a change found anything to change.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Changed {
    Yes,
    No,
}

/// How [`load`] went.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Load {
    /// The library can't be written: it has no playlists.
    ReadOnly,
    /// None yet: the first change makes the database.
    NoDatabase,
    Loaded {
        playlists: usize,
    },
}

/// Bring the playlists of a writable library up to date with its
/// database: at startup, and before an API read (a library that has become
/// writable, another nems's changes). Never creates a database.
pub fn load(library: &Library) -> Result<Load> {
    if library.check_writable().is_err() {
        return Ok(Load::ReadOnly);
    }
    let store = library.playlist_store();
    let mut db = lock(&store.db);
    if store.absent(&db) {
        return Ok(Load::NoDatabase);
    }
    store.open(&mut db, library)?;
    Ok(Load::Loaded {
        playlists: store.set().len(),
    })
}

/// What a change is to.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Target {
    New,
    Existing(PlaylistId),
}

/// Run `f` as one transaction on a writable library's database: committed
/// (with the set it leaves read in the same transaction, then installed,
/// and `SystemUpdateID` moved) when it changed something, rolled back when
/// it fails.
fn change<T>(
    library: &Library,
    target: Target,
    f: impl FnOnce(&Transaction<'_>, &Catalog) -> Result<(T, Changed)>,
) -> Result<T> {
    library
        .check_writable()
        .map_err(|source| PlaylistError::ReadOnly {
            dir: library.dir().to_path_buf(),
            source,
        })?;
    let store = library.playlist_store();
    let mut db = lock(&store.db);
    match target {
        // No database, no playlist: none is made to say so.
        Target::Existing(id) if store.absent(&db) => {
            return Err(PlaylistError::NoSuchPlaylist(id));
        }
        Target::Existing(_) | Target::New => {}
    }
    let open = store.open(&mut db, library)?;
    let tx = open
        .conn
        .transaction_with_behavior(TransactionBehavior::Immediate)?;
    let (value, changed) = f(&tx, &library.catalog())?;
    match changed {
        Changed::Yes => {
            let seen = data_version(&tx)?;
            let set = read_all(&tx)?;
            tx.commit()?;
            open.seen = Some(seen);
            store.install(set, library);
        }
        // Dropped, so rolled back: the `touch` that found the playlist
        // too, since nothing about it changed.
        Changed::No => {}
    }
    Ok(value)
}

/// Read a writable library's database with `f`, for what it keeps that
/// isn't playlists. `None` when there is nothing to read: the library can't
/// be written, or has no database (one is never made to be read).
pub(crate) fn read<T>(
    library: &Library,
    f: impl FnOnce(&Connection) -> rusqlite::Result<T>,
) -> Result<Option<T>> {
    if library.check_writable().is_err() {
        return Ok(None);
    }
    let store = library.playlist_store();
    let mut db = lock(&store.db);
    if store.absent(&db) {
        return Ok(None);
    }
    let open = store.open(&mut db, library)?;
    Ok(Some(f(&open.conn)?))
}

/// Run `f` as one transaction on a writable library's database, making the
/// database if there is none, for what it keeps that isn't playlists:
/// nothing `f` writes may be something a browse shows.
pub(crate) fn write<T>(
    library: &Library,
    f: impl FnOnce(&Transaction<'_>) -> rusqlite::Result<T>,
) -> Result<T> {
    library
        .check_writable()
        .map_err(|source| PlaylistError::ReadOnly {
            dir: library.dir().to_path_buf(),
            source,
        })?;
    let store = library.playlist_store();
    let mut db = lock(&store.db);
    let open = store.open(&mut db, library)?;
    let tx = open
        .conn
        .transaction_with_behavior(TransactionBehavior::Immediate)?;
    let value = f(&tx)?;
    tx.commit()?;
    Ok(value)
}

/// Every track the library ids name, in order: all of them, or the first
/// that names nothing. More than `room` of them is too many.
fn resolve<'a>(catalog: &'a Catalog, ids: &[ObjectId], room: usize) -> Result<Vec<&'a Track>> {
    let mut out = Vec::new();
    for id in ids {
        let tracks = Node::parse(&id.0)
            .and_then(|node| catalog.tracks_beneath(&node))
            .ok_or_else(|| PlaylistError::NoSuchObject(id.clone()))?;
        out.extend(tracks);
        if out.len() > room {
            return Err(PlaylistError::TooMany);
        }
    }
    Ok(out)
}

/// How many entries `id` has.
fn entry_count(tx: &Transaction<'_>, id: PlaylistId) -> Result<usize> {
    let n: i64 = tx.query_row(
        "SELECT COUNT(*) FROM entries WHERE playlist = ?1",
        [id.get()],
        |r| r.get(0),
    )?;
    Ok(usize::try_from(n).unwrap_or(usize::MAX))
}

/// Fails as [`PlaylistError::NoSuchPlaylist`] when there's no such row.
fn touch(tx: &Transaction<'_>, id: PlaylistId) -> Result<()> {
    let n = tx.execute(
        "UPDATE playlists SET updated_at = ?1 WHERE id = ?2",
        params![now(), id.get()],
    )?;
    if n == 0 {
        return Err(PlaylistError::NoSuchPlaylist(id));
    }
    Ok(())
}

fn append(
    tx: &Transaction<'_>,
    catalog: &Catalog,
    id: PlaylistId,
    tracks: &[&Track],
) -> Result<()> {
    let next: i64 = tx.query_row(
        "SELECT COALESCE(MAX(position) + 1, 0) FROM entries WHERE playlist = ?1",
        [id.get()],
        |r| r.get(0),
    )?;
    let mut insert = tx.prepare(
        "INSERT INTO entries (playlist, position, track_key, rel, title, artist, album, duration_ms)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
    )?;
    for (i, t) in tracks.iter().enumerate() {
        let album = catalog.index().album(&t.album).map(|a| a.title.as_str());
        insert.execute(params![
            id.get(),
            next + i as i64,
            t.key.to_string(),
            t.rel,
            t.title,
            t.artist,
            album,
            t.tags
                .duration_ms
                .map(|d| i64::try_from(d).unwrap_or(i64::MAX)),
        ])?;
    }
    Ok(())
}

/// A new playlist named `name`, holding what `ids` name (see [`add`]).
pub fn create(library: &Library, name: &PlaylistName, ids: &[ObjectId]) -> Result<PlaylistId> {
    change(library, Target::New, |tx, catalog| {
        let tracks = resolve(catalog, ids, MAX_ENTRIES)?;
        let at = now();
        tx.execute(
            "INSERT INTO playlists (name, created_at, updated_at) VALUES (?1, ?2, ?2)",
            params![name.as_str(), at],
        )?;
        let id = row_id(tx.last_insert_rowid())?;
        append(tx, catalog, id, &tracks)?;
        Ok((id, Changed::Yes))
    })
}

pub fn rename(library: &Library, id: PlaylistId, name: &PlaylistName) -> Result<()> {
    change(library, Target::Existing(id), |tx, _| {
        let old: Option<String> = tx
            .query_row(
                "SELECT name FROM playlists WHERE id = ?1",
                [id.get()],
                |r| r.get(0),
            )
            .optional()?;
        match old {
            None => Err(PlaylistError::NoSuchPlaylist(id)),
            Some(old) if old == name.as_str() => Ok(((), Changed::No)),
            Some(_) => {
                tx.execute(
                    "UPDATE playlists SET name = ?1 WHERE id = ?2",
                    params![name.as_str(), id.get()],
                )?;
                touch(tx, id)?;
                Ok(((), Changed::Yes))
            }
        }
    })
}

pub fn delete(library: &Library, id: PlaylistId) -> Result<()> {
    change(library, Target::Existing(id), |tx, _| {
        tx.execute("DELETE FROM entries WHERE playlist = ?1", [id.get()])?;
        match tx.execute("DELETE FROM playlists WHERE id = ?1", [id.get()])? {
            0 => Err(PlaylistError::NoSuchPlaylist(id)),
            _ => Ok(((), Changed::Yes)),
        }
    })
}

/// Append what `ids` name: a track itself; a container (an album, an
/// artist, a folder, another playlist) every track beneath it, in browse
/// order. An id that names nothing fails it all, before anything is added.
pub fn add(library: &Library, id: PlaylistId, ids: &[ObjectId]) -> Result<()> {
    change(library, Target::Existing(id), |tx, catalog| {
        touch(tx, id)?;
        let room = MAX_ENTRIES.saturating_sub(entry_count(tx, id)?);
        let tracks = resolve(catalog, ids, room)?;
        if tracks.is_empty() {
            return Ok(((), Changed::No));
        }
        append(tx, catalog, id, &tracks)?;
        Ok(((), Changed::Yes))
    })
}

/// Put the playlist's entries in `order`; any left out are removed. An
/// entry not in the playlist, or one listed twice, fails it all.
pub fn reorder(library: &Library, id: PlaylistId, order: &[EntryId]) -> Result<()> {
    change(library, Target::Existing(id), |tx, _| {
        touch(tx, id)?;
        let mut stmt =
            tx.prepare("SELECT id FROM entries WHERE playlist = ?1 ORDER BY position, id")?;
        let current: Vec<EntryId> = stmt
            .query_map([id.get()], |r| row_id(r.get(0)?))?
            .collect::<rusqlite::Result<_>>()?;
        let present: HashSet<EntryId> = current.iter().copied().collect();
        let mut seen = HashSet::new();
        for e in order {
            if !present.contains(e) {
                return Err(PlaylistError::UnknownEntry(*e));
            }
            if !seen.insert(*e) {
                return Err(PlaylistError::DuplicateEntry(*e));
            }
        }
        if current == order {
            return Ok(((), Changed::No));
        }
        for gone in current.iter().filter(|e| !seen.contains(e)) {
            tx.execute("DELETE FROM entries WHERE id = ?1", [gone.get()])?;
        }
        let mut place = tx.prepare("UPDATE entries SET position = ?1 WHERE id = ?2")?;
        for (i, e) in order.iter().enumerate() {
            place.execute(params![i as i64, e.get()])?;
        }
        Ok(((), Changed::Yes))
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn scratch(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "nems-playlists-{tag}-{}-{:x}",
            std::process::id(),
            crate::library::random_u128() as u64
        ));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn a_new_database_gets_the_whole_schema_and_a_version() {
        let dir = scratch("schema");
        let path = dir.join("db");
        let conn = open(&path).unwrap();
        let version: i64 = conn
            .pragma_query_value(None, "user_version", |r| r.get(0))
            .unwrap();
        assert_eq!(version, MIGRATIONS.len() as i64);
        drop(conn);
        // Opening again runs nothing twice.
        let conn = open(&path).unwrap();
        let tables: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM sqlite_master WHERE type = 'table'
                 AND name IN ('playlists', 'entries', 'imports', 'import_albums',
                 'sleevenote_devices', 'track_hashes', 'sleevenote_synced')",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(tables, 7);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn a_newer_or_foreign_database_is_refused_not_touched() {
        let dir = scratch("newer");
        let path = dir.join("db");
        {
            let conn = Connection::open(&path).unwrap();
            conn.pragma_update(None, "user_version", 99).unwrap();
        }
        let e = open(&path).unwrap_err();
        assert!(matches!(e, OpenError::Newer { found: 99, .. }), "{e:?}");
        let conn = Connection::open(&path).unwrap();
        let version: i64 = conn
            .pragma_query_value(None, "user_version", |r| r.get(0))
            .unwrap();
        assert_eq!(version, 99, "left as it was");

        let junk = dir.join("junk");
        std::fs::write(&junk, b"not a database, just bytes in a file of some size").unwrap();
        assert!(matches!(open(&junk), Err(OpenError::Db(_))));
        let _ = std::fs::remove_dir_all(dir);
    }

    #[cfg(unix)]
    #[test]
    fn database_and_sidecars_are_restricted_to_owner_only() {
        use std::os::unix::fs::PermissionsExt;

        let dir = scratch("perms");
        let path = dir.join("nems-metadata.db");

        // Verify `precreate_private` itself creates a 0-byte 0600 file before SQLite opens it.
        precreate_private(&path);
        let pre_meta = std::fs::metadata(&path).unwrap();
        assert_eq!(pre_meta.len(), 0);
        assert_eq!(
            pre_meta.permissions().mode() & 0o777,
            0o600,
            "precreated DB should be 0600"
        );

        let conn = open(&path).unwrap();
        let mode = std::fs::metadata(&path).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600, "fresh DB should be 0600, got {mode:04o}");
        drop(conn);

        // Existing world-readable DB and sidecars lose world bits on open.
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o644)).unwrap();
        let mut sidecars = Vec::new();
        for suffix in ["-wal", "-shm"] {
            let mut s = path.as_os_str().to_os_string();
            s.push(suffix);
            let p = PathBuf::from(s);
            std::fs::write(&p, b"").unwrap();
            std::fs::set_permissions(&p, std::fs::Permissions::from_mode(0o644)).unwrap();
            sidecars.push(p);
        }
        let conn = open(&path).unwrap();
        drop(conn);
        let mode = std::fs::metadata(&path).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o640, "world bits should be cleared, got {mode:04o}");
        for p in &sidecars {
            if p.exists() {
                let m = std::fs::metadata(p).unwrap().permissions().mode() & 0o777;
                assert_eq!(
                    m & 0o007,
                    0,
                    "sidecar {} should have no world bits, got {m:04o}",
                    p.display()
                );
            }
        }

        // An intentional group-shared (0660) DB keeps its group bits.
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o660)).unwrap();
        let conn = open(&path).unwrap();
        drop(conn);
        let mode = std::fs::metadata(&path).unwrap().permissions().mode() & 0o777;
        assert_eq!(
            mode, 0o660,
            "group-shared DB should stay 0660, got {mode:04o}"
        );
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn sets_are_in_name_order_and_empty_ones_fingerprint_to_zero() {
        assert_eq!(PlaylistSet::default().fingerprint(), 0);
        let p = |id: i64, name: &str| SavedPlaylist {
            id: PlaylistId::try_from(id).unwrap(),
            name: PlaylistName::new(name).unwrap(),
            updated_at: 0,
            entries: Vec::new(),
        };
        let set = PlaylistSet::new(vec![p(1, "beta"), p(2, "Alpha"), p(3, "alpha")]);
        let ids: Vec<i64> = set.iter().map(|p| p.id().get()).collect();
        assert_eq!(ids, [2, 3, 1]);
        assert_ne!(set.fingerprint(), 0);
        let renamed = PlaylistSet::new(vec![p(1, "gamma"), p(2, "Alpha"), p(3, "alpha")]);
        assert_ne!(set.fingerprint(), renamed.fingerprint());
    }
}
