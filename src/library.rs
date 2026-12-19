//! The local music library: a directory of albums, indexed from their tags,
//! browsed in-process by the controller and over SOAP by everyone else.
//!
//! Uploads lay it out as `<Artist>/<Album>/<NN> <Title>.<ext>` plus
//! `cover.<ext>`, but any nesting works: an album is one directory's tracks.
//! Nothing whose name starts with a dot is indexed, at any depth: that is
//! `.incoming` (uploads being unpacked), a container's `.state`, and the
//! `.DS_Store`s and `.Trashes` copied music brings along.
//!
//! Every id is a hash of a library-relative path (an artist's, of its name),
//! so ids survive rescans and restarts. Object ids are MiniDLNA-style `$`
//! paths (`albums$<album>$<track>`), so "this container holds the playing
//! track" is a prefix test. Playlists ([`crate::playlists`]) and the list
//! of imported zips ([`crate::imports`]) are all that is kept beside the
//! music, in [`METADATA_DB`]; a playlist's ids are the database's.

use std::cell::Cell;
use std::collections::{HashMap, HashSet};
use std::fmt;
use std::hash::{BuildHasher, Hasher};
use std::panic::AssertUnwindSafe;
use std::path::{Path, PathBuf};
use std::str::FromStr;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError, RwLock};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use lofty::config::ParseOptions;
use lofty::file::{AudioFile, TaggedFileExt};
use lofty::picture::{MimeType, PictureType};
use lofty::probe::Probe;
use lofty::tag::{Accessor, ItemKey, Tag};
use tokio::sync::watch;
use tracing::{debug, info, warn};

use crate::ingest::Uploads;
use crate::model::{BrowseEntry, EntryId, ObjectId, PlaylistId, UpnpClass};
use crate::playlists::{PlaylistSet, SavedEntry, SavedPlaylist, Store};

/// Directories nested deeper than this are not looked into.
const MAX_DEPTH: usize = 16;
/// How many albums "Recently Added" lists.
const RECENT: usize = 50;
/// Where uploads are unpacked, inside the library (same filesystem, so
/// placing an album is a rename). Dot-named: never indexed.
pub const INCOMING: &str = ".incoming";
/// The playlists' database (and the list of imported zips), at the
/// library's top level.
pub const METADATA_DB: &str = concat!(env!("CARGO_PKG_NAME"), "-metadata.db");

/// Whether a top-level name is the playlists' database or one of the
/// files SQLite keeps beside it, in any case (exFAT and Samba don't tell
/// case apart): never music, and never a name an upload may take.
pub fn is_metadata_file(name: &str) -> bool {
    let name = name.to_ascii_lowercase();
    name.strip_prefix(METADATA_DB)
        .is_some_and(|rest| matches!(rest, "" | "-journal" | "-wal" | "-shm"))
}

// ── Keys ─────────────────────────────────────────────────────────────────────

/// 64-bit FNV-1a: tiny, and the same on every run and every machine
/// (std's hasher is seeded per process). Ids and fingerprints use it.
#[derive(Debug, Clone, Copy)]
pub(crate) struct Fnv(pub(crate) u64);

impl Fnv {
    pub(crate) fn new() -> Self {
        Self(0xcbf2_9ce4_8422_2325)
    }

    pub(crate) fn bytes(mut self, b: &[u8]) -> Self {
        for &byte in b {
            self.0 ^= u64::from(byte);
            self.0 = self.0.wrapping_mul(0x0100_0000_01b3);
        }
        self
    }

    pub(crate) fn u64(self, v: u64) -> Self {
        self.bytes(&v.to_le_bytes())
    }
}

/// A stable 64-bit id: 16 lowercase hex digits in object ids and URLs.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
struct Key(u64);

impl Key {
    fn of(s: &str) -> Self {
        Self(Fnv::new().bytes(s.as_bytes()).0)
    }
}

impl fmt::Display for Key {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{:016x}", self.0)
    }
}

impl FromStr for Key {
    type Err = ();

    /// Exactly what `Display` writes, so every id has one spelling.
    fn from_str(s: &str) -> Result<Self, ()> {
        let canonical = s.len() == 16 && s.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'));
        if !canonical {
            return Err(());
        }
        u64::from_str_radix(s, 16).map(Self).map_err(|_| ())
    }
}

macro_rules! key_newtype {
    ($(#[$doc:meta])* $name:ident) => {
        $(#[$doc])*
        #[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
        pub struct $name(Key);

        impl fmt::Display for $name {
            fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                self.0.fmt(f)
            }
        }

        impl FromStr for $name {
            type Err = ();
            fn from_str(s: &str) -> Result<Self, ()> {
                s.parse().map(Self)
            }
        }
    };
}

key_newtype!(
    /// A track: the hash of its library-relative path.
    TrackKey
);
key_newtype!(
    /// An album: the hash of its directory's library-relative path.
    AlbumKey
);
key_newtype!(
    /// An artist: the hash of the name, case-folded.
    ArtistKey
);

impl TrackKey {
    pub fn of(rel: &str) -> Self {
        Self(Key::of(rel))
    }
}

impl AlbumKey {
    pub fn of(rel_dir: &str) -> Self {
        Self(Key::of(rel_dir))
    }
}

impl ArtistKey {
    pub fn of(name: &str) -> Self {
        Self(Key::of(&format!("artist:{}", name.trim().to_lowercase())))
    }
}

// ── Formats ──────────────────────────────────────────────────────────────────

/// Audio the library indexes and serves.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum AudioFormat {
    Flac,
    Mp3,
    /// MPEG-4 audio: AAC or ALAC in an `.m4a`.
    Mp4,
    /// Raw ADTS AAC.
    Aac,
    Vorbis,
    Opus,
    Wav,
    Aiff,
}

impl AudioFormat {
    pub const ALL: [AudioFormat; 8] = [
        Self::Flac,
        Self::Mp3,
        Self::Mp4,
        Self::Aac,
        Self::Vorbis,
        Self::Opus,
        Self::Wav,
        Self::Aiff,
    ];

    /// By file extension, any case.
    pub fn from_ext(ext: &str) -> Option<Self> {
        Some(match ext.to_ascii_lowercase().as_str() {
            "flac" => Self::Flac,
            "mp3" => Self::Mp3,
            "m4a" | "alac" => Self::Mp4,
            "aac" => Self::Aac,
            "ogg" | "oga" => Self::Vorbis,
            "opus" => Self::Opus,
            "wav" => Self::Wav,
            "aif" | "aiff" | "aifc" => Self::Aiff,
            _ => return None,
        })
    }

    /// What files of this format are named when we write them.
    pub fn ext(self) -> &'static str {
        match self {
            Self::Flac => "flac",
            Self::Mp3 => "mp3",
            Self::Mp4 => "m4a",
            Self::Aac => "aac",
            Self::Vorbis => "ogg",
            Self::Opus => "opus",
            Self::Wav => "wav",
            Self::Aiff => "aiff",
        }
    }

    pub fn mime(self) -> &'static str {
        match self {
            Self::Flac => "audio/flac",
            Self::Mp3 => "audio/mpeg",
            Self::Mp4 => "audio/mp4",
            Self::Aac => "audio/aac",
            Self::Vorbis | Self::Opus => "audio/ogg",
            Self::Wav => "audio/wav",
            Self::Aiff => "audio/aiff",
        }
    }

    /// The DLNA media profile, where one fits every file of the format.
    pub fn dlna_profile(self) -> Option<&'static str> {
        match self {
            Self::Mp3 => Some("MP3"),
            Self::Flac
            | Self::Mp4
            | Self::Aac
            | Self::Vorbis
            | Self::Opus
            | Self::Wav
            | Self::Aiff => None,
        }
    }
}

/// Cover art the library serves.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ImageFormat {
    Jpeg,
    Png,
}

impl ImageFormat {
    pub fn from_ext(ext: &str) -> Option<Self> {
        match ext.to_ascii_lowercase().as_str() {
            "jpg" | "jpeg" => Some(Self::Jpeg),
            "png" => Some(Self::Png),
            _ => None,
        }
    }

    pub fn ext(self) -> &'static str {
        match self {
            Self::Jpeg => "jpg",
            Self::Png => "png",
        }
    }

    pub fn mime(self) -> &'static str {
        match self {
            Self::Jpeg => "image/jpeg",
            Self::Png => "image/png",
        }
    }
}

/// A file name's extension, if it has one.
pub fn extension(name: &str) -> Option<&str> {
    let (stem, ext) = name.rsplit_once('.')?;
    (!stem.is_empty() && !ext.is_empty()).then_some(ext)
}

/// A file name without its extension.
pub fn stem(name: &str) -> &str {
    match name.rsplit_once('.') {
        Some((stem, _)) if !stem.is_empty() => stem,
        Some(_) | None => name,
    }
}

// ── Tags ─────────────────────────────────────────────────────────────────────

#[derive(Debug, thiserror::Error)]
pub enum TagError {
    #[error(transparent)]
    Lofty(#[from] lofty::error::FileParseError),
    /// lofty panicked on the file (a hostile or corrupt one): caught, so a
    /// scan carries on without it.
    #[error("the tag reader panicked: {0}")]
    Panicked(String),
}

thread_local! {
    /// Set while this thread runs a parser whose panics are caught.
    static CONTAINED: Cell<bool> = const { Cell::new(false) };
}

/// Whether the panicking thread is inside a tag parser whose panic will be
/// caught ([`read_tags`], [`embedded_picture`]): a panic hook should log it
/// and leave the program (and the terminal) alone.
pub fn panic_is_contained() -> bool {
    CONTAINED.with(Cell::get)
}

/// Run a parser that may panic on a hostile file, turning a panic into an
/// error rather than unwinding through a scan (and poisoning its lock).
fn contained<T>(f: impl FnOnce() -> T) -> Result<T, TagError> {
    CONTAINED.with(|c| c.set(true));
    let result = std::panic::catch_unwind(AssertUnwindSafe(f));
    CONTAINED.with(|c| c.set(false));
    result.map_err(|panic| {
        let text = panic
            .downcast_ref::<&str>()
            .map(|s| s.to_string())
            .or_else(|| panic.downcast_ref::<String>().cloned())
            .unwrap_or_else(|| "(no message)".to_string());
        TagError::Panicked(text)
    })
}

/// Tag text as the library keeps it: what XML 1.0 forbids (C0 controls but
/// tab and newlines, U+FFFE, U+FFFF; NUL too) never gets in, so one odd tag
/// can't make a whole DIDL page unparseable. Blank is `None`.
pub fn clean_text(s: &str) -> Option<String> {
    let s: String = s
        .chars()
        .filter_map(|c| match c {
            '\u{FFFE}' | '\u{FFFF}' => None,
            '\t' | '\n' | '\r' => Some(c),
            c if c < ' ' => Some(' '),
            c => Some(c),
        })
        .collect();
    let s = s.trim();
    (!s.is_empty()).then(|| s.to_string())
}

/// What a file's tags and stream say. Empty strings are `None`.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Tags {
    pub title: Option<String>,
    pub artist: Option<String>,
    pub album_artist: Option<String>,
    pub album: Option<String>,
    pub track: Option<u32>,
    pub disc: Option<u32>,
    pub disc_total: Option<u32>,
    /// `YYYY` or `YYYY-MM-DD`.
    pub date: Option<String>,
    pub genre: Option<String>,
    pub duration_ms: Option<u64>,
    pub sample_rate: Option<u32>,
    pub bit_depth: Option<u8>,
    pub channels: Option<u8>,
    pub bitrate_kbps: Option<u32>,
    /// Whether an embedded picture is there; `None` when not looked for.
    pub picture: Option<bool>,
}

/// Which parts of a file to read.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Pictures {
    /// Note whether there is one (the album has no cover file).
    Look,
    /// Don't load them: covers are megabytes, and a cover file wins anyway.
    Skip,
}

/// Read a file's tags and stream properties. Fails on anything lofty can't
/// parse as audio: a corrupt file, or a `.flac` that isn't one.
pub fn read_tags(path: &Path, pictures: Pictures) -> Result<Tags, TagError> {
    contained(|| read_tags_unguarded(path, pictures))?
}

fn read_tags_unguarded(path: &Path, pictures: Pictures) -> Result<Tags, TagError> {
    let look = match pictures {
        Pictures::Look => true,
        Pictures::Skip => false,
    };
    let file = Probe::open(path)
        .and_then(|p| p.guess_file_type().map_err(Into::into))
        .map(|p| p.options(ParseOptions::new().read_cover_art(look)))
        .and_then(|p| p.read())?;

    // The primary tag (ID3v2 on an MP3) first, then any others (ID3v1),
    // each field from the first that has it.
    let primary = file.primary_tag();
    let tags: Vec<&Tag> = primary
        .into_iter()
        .chain(
            file.tags()
                .iter()
                .filter(|t| primary.is_none_or(|p| p.tag_type() != t.tag_type())),
        )
        .collect();
    fn first<T>(tags: &[&Tag], f: impl Fn(&Tag) -> Option<T>) -> Option<T> {
        tags.iter().find_map(|t| f(t))
    }
    let props = file.properties();
    let duration = props.duration();
    Ok(Tags {
        title: first(&tags, |t| t.title().and_then(|s| clean_text(&s))),
        artist: first(&tags, |t| t.artist().and_then(|s| clean_text(&s))),
        album_artist: first(&tags, |t| {
            t.get_string(ItemKey::AlbumArtist).and_then(clean_text)
        }),
        album: first(&tags, |t| t.album().and_then(|s| clean_text(&s))),
        track: first(&tags, |t| t.track().filter(|n| *n > 0)),
        disc: first(&tags, |t| t.disk().filter(|n| *n > 0)),
        disc_total: first(&tags, |t| t.disk_total().filter(|n| *n > 0)),
        date: first(&tags, |t| {
            t.date().map(|d| match (d.month, d.day) {
                (Some(m), Some(day)) => format!("{:04}-{m:02}-{day:02}", d.year),
                (Some(_), None) | (None, Some(_) | None) => format!("{:04}", d.year),
            })
        }),
        genre: first(&tags, |t| t.genre().and_then(|s| clean_text(&s))),
        duration_ms: (!duration.is_zero()).then_some(duration.as_millis() as u64),
        sample_rate: props.sample_rate().filter(|r| *r > 0),
        bit_depth: props.bit_depth().filter(|b| *b > 0),
        channels: props.channels().filter(|c| *c > 0),
        bitrate_kbps: props.audio_bitrate().filter(|b| *b > 0),
        picture: look.then(|| tags.iter().any(|t| !t.pictures().is_empty())),
    })
}

/// The cover embedded in an audio file, if it has one we serve.
pub fn embedded_picture(path: &Path) -> Option<(ImageFormat, Vec<u8>)> {
    contained(|| embedded_picture_unguarded(path)).unwrap_or_else(|e| {
        warn!("no picture from {}: {e}", path.display());
        None
    })
}

fn embedded_picture_unguarded(path: &Path) -> Option<(ImageFormat, Vec<u8>)> {
    let file = lofty::read_from_path(path).ok()?;
    let mut pictures: Vec<_> = file
        .tags()
        .iter()
        .flat_map(|t| t.pictures())
        .filter_map(|p| {
            let format = match p.mime_type()? {
                MimeType::Jpeg => ImageFormat::Jpeg,
                MimeType::Png => ImageFormat::Png,
                _ => return None, // lofty's enum is non-exhaustive
            };
            Some((p.pic_type() == PictureType::CoverFront, format, p.data()))
        })
        .collect();
    // The front cover, else whichever comes first.
    pictures.sort_by_key(|(front, _, _)| !front);
    pictures
        .first()
        .map(|(_, format, data)| (*format, data.to_vec()))
}

/// Track number and title from a file name, for files without tags:
/// Bandcamp's `Artist - Album - 01 Title`, plain `01 Title`, or `Title`.
pub fn title_from_stem(stem: &str) -> (Option<u32>, String) {
    let segments: Vec<&str> = stem.split(" - ").collect();
    let numbered = |s: &str| -> Option<(u32, usize)> {
        let digits = s.bytes().take_while(u8::is_ascii_digit).count();
        let rest = s.get(digits..)?;
        let sep = rest.chars().next()?;
        ((1..=3).contains(&digits) && matches!(sep, ' ' | '.' | '_' | '-'))
            .then(|| {
                s[..digits]
                    .parse()
                    .ok()
                    .map(|n| (n, digits + sep.len_utf8()))
            })
            .flatten()
    };
    for (i, seg) in segments.iter().enumerate().rev() {
        if let Some((n, skip)) = numbered(seg) {
            let mut title = seg[skip..].trim_start_matches([' ', '-', '.']).to_string();
            for later in &segments[i + 1..] {
                title.push_str(" - ");
                title.push_str(later);
            }
            let title = title.trim().to_string();
            if !title.is_empty() {
                return (Some(n), title);
            }
        }
    }
    (None, stem.trim().to_string())
}

// ── The index ────────────────────────────────────────────────────────────────

#[derive(Debug, Clone, PartialEq)]
pub struct Track {
    pub key: TrackKey,
    pub album: AlbumKey,
    /// Library-relative, `/`-separated.
    pub rel: String,
    /// The file's own extension, lowercased: what its URL ends in.
    pub ext: String,
    pub format: AudioFormat,
    pub size: u64,
    /// Nanoseconds since the epoch, as a change detector.
    pub mtime: u64,
    pub tags: Tags,
    /// Tags, else the file name.
    pub title: String,
    pub number: Option<u32>,
    /// The track's own artist, else the album's.
    pub artist: String,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Album {
    pub key: AlbumKey,
    pub rel_dir: String,
    pub title: String,
    pub artist: String,
    pub artist_key: ArtistKey,
    pub date: Option<String>,
    pub genre: Option<String>,
    /// In play order: disc, then track number, then name.
    pub tracks: Vec<TrackKey>,
    pub art: Option<AlbumArt>,
    /// When it arrived (seconds): newest of the directory's change times.
    pub added: u64,
    pub bytes: u64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AlbumArt {
    /// `cover.jpg` and the like, next to the tracks.
    File {
        rel: String,
        format: ImageFormat,
        version: u64,
    },
    /// No cover file: the picture inside this track.
    Embedded { track: TrackKey, version: u64 },
}

impl AlbumArt {
    fn version(&self) -> u64 {
        match self {
            Self::File { version, .. } | Self::Embedded { version, .. } => *version,
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct Artist {
    pub key: ArtistKey,
    pub name: String,
    /// Oldest first, then by title.
    pub albums: Vec<AlbumKey>,
}

#[derive(Debug, Clone, Default)]
pub struct Index {
    tracks: HashMap<TrackKey, Track>,
    albums: HashMap<AlbumKey, Album>,
    artists: HashMap<ArtistKey, Artist>,
    album_order: Vec<AlbumKey>,
    artist_order: Vec<ArtistKey>,
    track_order: Vec<TrackKey>,
    recent: Vec<AlbumKey>,
    bytes: u64,
    /// Sum of the tracks' known durations, worked out as the index is built.
    duration_ms: u64,
    /// Changes whenever anything a browse shows does.
    fingerprint: u64,
}

impl Index {
    pub fn track(&self, key: &TrackKey) -> Option<&Track> {
        self.tracks.get(key)
    }

    pub fn album(&self, key: &AlbumKey) -> Option<&Album> {
        self.albums.get(key)
    }

    pub fn albums(&self) -> u64 {
        self.albums.len() as u64
    }

    pub fn tracks(&self) -> u64 {
        self.tracks.len() as u64
    }

    pub fn bytes(&self) -> u64 {
        self.bytes
    }

    pub fn artists(&self) -> u64 {
        self.artists.len() as u64
    }

    /// Total playing time of the tracks whose length is known.
    pub fn duration_ms(&self) -> u64 {
        self.duration_ms
    }

    /// The album whose directory is `rel_dir`, if it is indexed.
    pub fn album_at(&self, rel_dir: &str) -> Option<&Album> {
        self.albums.get(&AlbumKey::of(rel_dir))
    }

    /// Changes whenever anything a browse of the index shows does.
    pub fn fingerprint(&self) -> u64 {
        self.fingerprint
    }

    /// Every indexed track paired with its album, in album order.
    pub fn all_tracks(&self) -> Vec<(&Track, &Album)> {
        let mut out = Vec::with_capacity(self.tracks.len());
        for ak in &self.album_order {
            if let Some(album) = self.albums.get(ak) {
                for tk in &album.tracks {
                    if let Some(track) = self.tracks.get(tk) {
                        out.push((track, album));
                    }
                }
            }
        }
        out
    }

    fn tracks_of(&self, via: TrackVia, keys: &[TrackKey]) -> Vec<Object<'_>> {
        keys.iter()
            .filter_map(|k| {
                let track = self.tracks.get(k)?;
                let album = self.albums.get(&track.album)?;
                Some(Object::Track {
                    via: ItemVia::Library(via),
                    track,
                    album,
                })
            })
            .collect()
    }

    /// The album, if it is listed where `via` says.
    fn album_via(&self, via: AlbumVia, key: AlbumKey) -> Option<&Album> {
        let album = self.albums.get(&key)?;
        match via {
            // Recent is a view of Albums: an id that dropped off it still
            // names the album, so a UI holding one isn't stranded.
            AlbumVia::Albums | AlbumVia::Recent => Some(album),
            AlbumVia::Artist(artist) => (album.artist_key == artist).then_some(album),
        }
    }
}

// ── The catalog ──────────────────────────────────────────────────────────────

/// What a browse sees: the index and the playlists, each as of its latest
/// change. Cheap to take (two `Arc`s); hold one for a whole answer, so its
/// counts and listings agree.
#[derive(Debug, Clone)]
pub struct Catalog {
    index: Arc<Index>,
    playlists: Arc<PlaylistSet>,
}

impl Catalog {
    pub fn new(index: Arc<Index>, playlists: Arc<PlaylistSet>) -> Self {
        Self { index, playlists }
    }

    pub fn index(&self) -> &Index {
        &self.index
    }

    pub fn playlists(&self) -> &PlaylistSet {
        &self.playlists
    }

    /// The track `entry` names, while its file is in the library: the same
    /// key, and (so a hash collision can't stand in for it) the same path.
    pub fn resolve(&self, entry: &SavedEntry) -> Option<(&Track, &Album)> {
        let track = self
            .index
            .tracks
            .get(&entry.track())
            .filter(|t| t.rel == entry.rel())?;
        Some((track, self.index.albums.get(&track.album)?))
    }

    /// The object `node` names, if it exists.
    pub fn object(&self, node: &Node) -> Option<Object<'_>> {
        let index = &*self.index;
        Some(match *node {
            Node::Root => Object::Root,
            Node::Folder(folder) => Object::Folder(folder),
            Node::Artist(key) => Object::Artist(index.artists.get(&key)?),
            Node::Album(via, key) => Object::Album(via, index.album_via(via, key)?),
            Node::Track(via, key) => {
                let track = index.tracks.get(&key)?;
                let album = index.albums.get(&track.album)?;
                match via {
                    TrackVia::AllTracks => {}
                    TrackVia::Album(album_via, album_key) => {
                        index.album_via(album_via, album_key)?;
                        if track.album != album_key {
                            return None;
                        }
                    }
                }
                Object::Track {
                    via: ItemVia::Library(via),
                    track,
                    album,
                }
            }
            Node::Playlist(id) => Object::Playlist(self.playlists.get(id)?),
            Node::Entry(playlist, entry) => {
                let saved = self.playlists.get(playlist)?.entry(entry)?;
                let (track, album) = self.resolve(saved)?;
                Object::Track {
                    via: ItemVia::Playlist(playlist, entry),
                    track,
                    album,
                }
            }
        })
    }

    /// `node`'s direct children; `None` when there's no such object (an
    /// item has none).
    pub fn children(&self, node: &Node) -> Option<Vec<Object<'_>>> {
        let obj = self.object(node)?;
        let index = &*self.index;
        let albums = |via: AlbumVia, keys: &[AlbumKey]| -> Vec<Object<'_>> {
            keys.iter()
                .filter_map(|k| index.albums.get(k))
                .map(|a| Object::Album(via, a))
                .collect()
        };
        Some(match obj {
            Object::Root => Folder::ALL.into_iter().map(Object::Folder).collect(),
            Object::Folder(Folder::Albums) => albums(AlbumVia::Albums, &index.album_order),
            Object::Folder(Folder::Recent) => albums(AlbumVia::Recent, &index.recent),
            Object::Folder(Folder::Artists) => index
                .artist_order
                .iter()
                .filter_map(|k| index.artists.get(k))
                .map(Object::Artist)
                .collect(),
            Object::Folder(Folder::AllTracks) => {
                index.tracks_of(TrackVia::AllTracks, &index.track_order)
            }
            Object::Folder(Folder::Playlists) => {
                self.playlists.iter().map(Object::Playlist).collect()
            }
            Object::Artist(artist) => albums(AlbumVia::Artist(artist.key), &artist.albums),
            Object::Album(via, album) => {
                index.tracks_of(TrackVia::Album(via, album.key), &album.tracks)
            }
            // Entries whose file is gone are left out until it's back.
            Object::Playlist(p) => p
                .entries()
                .iter()
                .filter_map(|e| {
                    let (track, album) = self.resolve(e)?;
                    Some(Object::Track {
                        via: ItemVia::Playlist(p.id(), e.id()),
                        track,
                        album,
                    })
                })
                .collect(),
            Object::Track { .. } => Vec::new(),
        })
    }

    /// How many children `obj` has, without listing them.
    pub fn child_count(&self, obj: &Object<'_>) -> Option<u32> {
        let index = &*self.index;
        let n = match obj {
            Object::Root => Folder::ALL.len(),
            Object::Folder(Folder::Albums) => index.album_order.len(),
            Object::Folder(Folder::Artists) => index.artist_order.len(),
            Object::Folder(Folder::AllTracks) => index.track_order.len(),
            Object::Folder(Folder::Recent) => index.recent.len(),
            Object::Folder(Folder::Playlists) => self.playlists.len(),
            Object::Artist(a) => a.albums.len(),
            Object::Album(_, a) => a.tracks.len(),
            Object::Playlist(p) => p
                .entries()
                .iter()
                .filter(|e| self.resolve(e).is_some())
                .count(),
            Object::Track { .. } => return None,
        };
        Some(u32::try_from(n).unwrap_or(u32::MAX))
    }

    /// Every track `node` is or holds, in browse order (an artist's albums'
    /// tracks, a playlist's available entries); `None` when there's no
    /// such object. The root, whose folders each hold the whole library,
    /// is the library once: All Tracks.
    pub fn tracks_beneath(&self, node: &Node) -> Option<Vec<&Track>> {
        let node = match node {
            Node::Root => &Node::Folder(Folder::AllTracks),
            other => other,
        };
        let mut out = Vec::new();
        match self.object(node)? {
            Object::Track { track, .. } => out.push(track),
            Object::Root
            | Object::Folder(_)
            | Object::Artist(_)
            | Object::Album(..)
            | Object::Playlist(_) => self.collect_tracks(node, &mut out),
        }
        Some(out)
    }

    /// The tree is at most root → folder → artist → album → track deep, and
    /// a playlist holds only tracks: no cycles to guard against.
    fn collect_tracks<'a>(&'a self, node: &Node, out: &mut Vec<&'a Track>) {
        for child in self.children(node).unwrap_or_default() {
            match child {
                Object::Track { track, .. } => out.push(track),
                Object::Root
                | Object::Folder(_)
                | Object::Artist(_)
                | Object::Album(..)
                | Object::Playlist(_) => self.collect_tracks(&child.node(), out),
            }
        }
    }
}

// ── Object ids ───────────────────────────────────────────────────────────────

/// The top-level containers under the root.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Folder {
    Albums,
    Artists,
    AllTracks,
    Recent,
    Playlists,
}

impl Folder {
    pub const ALL: [Folder; 5] = [
        Self::Albums,
        Self::Artists,
        Self::AllTracks,
        Self::Recent,
        Self::Playlists,
    ];

    fn tag(self) -> &'static str {
        match self {
            Self::Albums => "albums",
            Self::Artists => "artists",
            Self::AllTracks => "tracks",
            Self::Recent => "recent",
            Self::Playlists => "playlists",
        }
    }

    pub fn title(self) -> &'static str {
        match self {
            Self::Albums => "Albums",
            Self::Artists => "Artists",
            Self::AllTracks => "All Tracks",
            Self::Recent => "Recently Added",
            Self::Playlists => "Playlists",
        }
    }
}

/// Which listing an album was reached through.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum AlbumVia {
    Albums,
    Artist(ArtistKey),
    Recent,
}

/// Which listing of the library a track was reached through.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum TrackVia {
    Album(AlbumVia, AlbumKey),
    AllTracks,
}

/// Where a track item is listed: in the library's own tree (its id names
/// the track), or as one entry of a playlist (its id names the entry, which
/// names the track).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ItemVia {
    Library(TrackVia),
    Playlist(PlaylistId, EntryId),
}

/// A ContentDirectory object of the local library, parsed from its id.
///
/// `0` → `albums`, `artists`, `tracks`, `recent`, `playlists`;
/// `albums$<album>$<track>`, `artists$<artist>$<album>$<track>`,
/// `tracks$<track>`, `recent$<album>$<track>`,
/// `playlists$<playlist>$<entry>`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Node {
    Root,
    Folder(Folder),
    Artist(ArtistKey),
    Album(AlbumVia, AlbumKey),
    Track(TrackVia, TrackKey),
    Playlist(PlaylistId),
    /// One row of a playlist, which may hold the same track twice.
    Entry(PlaylistId, EntryId),
}

impl Node {
    pub fn parse(id: &str) -> Option<Self> {
        let parts: Vec<&str> = id.split('$').collect();
        fn key<K: FromStr>(s: &str) -> Option<K> {
            s.parse().ok()
        }
        Some(match parts.as_slice() {
            ["0"] => Self::Root,
            [head, rest @ ..] => {
                let folder = Folder::ALL.into_iter().find(|f| f.tag() == *head)?;
                match (folder, rest) {
                    (f, []) => Self::Folder(f),
                    (Folder::Albums, [a]) => Self::Album(AlbumVia::Albums, key(a)?),
                    (Folder::Albums, [a, t]) => {
                        Self::Track(TrackVia::Album(AlbumVia::Albums, key(a)?), key(t)?)
                    }
                    (Folder::Recent, [a]) => Self::Album(AlbumVia::Recent, key(a)?),
                    (Folder::Recent, [a, t]) => {
                        Self::Track(TrackVia::Album(AlbumVia::Recent, key(a)?), key(t)?)
                    }
                    (Folder::Artists, [r]) => Self::Artist(key(r)?),
                    (Folder::Artists, [r, a]) => Self::Album(AlbumVia::Artist(key(r)?), key(a)?),
                    (Folder::Artists, [r, a, t]) => {
                        Self::Track(TrackVia::Album(AlbumVia::Artist(key(r)?), key(a)?), key(t)?)
                    }
                    (Folder::AllTracks, [t]) => Self::Track(TrackVia::AllTracks, key(t)?),
                    (Folder::Playlists, [p]) => Self::Playlist(key(p)?),
                    (Folder::Playlists, [p, e]) => Self::Entry(key(p)?, key(e)?),
                    (
                        Folder::Albums
                        | Folder::Recent
                        | Folder::Artists
                        | Folder::AllTracks
                        | Folder::Playlists,
                        _,
                    ) => {
                        return None;
                    }
                }
            }
            [] => return None,
        })
    }

    pub fn id(&self) -> ObjectId {
        let album = |via: &AlbumVia, a: &AlbumKey| match via {
            AlbumVia::Albums => format!("albums${a}"),
            AlbumVia::Recent => format!("recent${a}"),
            AlbumVia::Artist(r) => format!("artists${r}${a}"),
        };
        ObjectId(match self {
            Self::Root => "0".into(),
            Self::Folder(f) => f.tag().into(),
            Self::Artist(r) => format!("artists${r}"),
            Self::Album(via, a) => album(via, a),
            Self::Track(TrackVia::AllTracks, t) => format!("tracks${t}"),
            Self::Track(TrackVia::Album(via, a), t) => format!("{}${t}", album(via, a)),
            Self::Playlist(p) => format!("playlists${p}"),
            Self::Entry(p, e) => format!("playlists${p}${e}"),
        })
    }

    /// The container this one is listed in; the root has none.
    pub fn parent(&self) -> Option<Node> {
        Some(match *self {
            Self::Root => return None,
            Self::Folder(_) => Self::Root,
            Self::Artist(_) => Self::Folder(Folder::Artists),
            Self::Album(AlbumVia::Albums, _) => Self::Folder(Folder::Albums),
            Self::Album(AlbumVia::Recent, _) => Self::Folder(Folder::Recent),
            Self::Album(AlbumVia::Artist(r), _) => Self::Artist(r),
            Self::Track(TrackVia::AllTracks, _) => Self::Folder(Folder::AllTracks),
            Self::Track(TrackVia::Album(via, a), _) => Self::Album(via, a),
            Self::Playlist(_) => Self::Folder(Folder::Playlists),
            Self::Entry(p, _) => Self::Playlist(p),
        })
    }

    /// The parent's id; `-1` for the root, as ContentDirectory has it.
    pub fn parent_id(&self) -> ObjectId {
        self.parent()
            .map_or_else(|| ObjectId("-1".into()), |p| p.id())
    }
}

/// One object of the library, with what describing it needs.
#[derive(Debug, Clone, Copy)]
pub enum Object<'a> {
    Root,
    Folder(Folder),
    Artist(&'a Artist),
    Album(AlbumVia, &'a Album),
    Playlist(&'a SavedPlaylist),
    Track {
        via: ItemVia,
        track: &'a Track,
        album: &'a Album,
    },
}

impl Object<'_> {
    pub fn node(&self) -> Node {
        match *self {
            Self::Root => Node::Root,
            Self::Folder(f) => Node::Folder(f),
            Self::Artist(a) => Node::Artist(a.key),
            Self::Album(via, a) => Node::Album(via, a.key),
            Self::Playlist(p) => Node::Playlist(p.id()),
            Self::Track {
                via: ItemVia::Library(via),
                track,
                ..
            } => Node::Track(via, track.key),
            Self::Track {
                via: ItemVia::Playlist(p, e),
                ..
            } => Node::Entry(p, e),
        }
    }

    pub fn title(&self) -> &str {
        match self {
            Self::Root => "root",
            Self::Folder(f) => f.title(),
            Self::Artist(a) => &a.name,
            Self::Album(_, a) => &a.title,
            Self::Playlist(p) => p.name().as_str(),
            Self::Track { track, .. } => &track.title,
        }
    }

    pub fn class(&self) -> UpnpClass {
        match self {
            Self::Root | Self::Folder(_) => UpnpClass::Folder,
            Self::Artist(_) => UpnpClass::Artist,
            Self::Album(..) => UpnpClass::Album,
            Self::Playlist(_) => UpnpClass::Playlist,
            Self::Track { .. } => UpnpClass::Track,
        }
    }

    /// The album whose art and details this object shows.
    pub fn album(&self) -> Option<&Album> {
        match self {
            Self::Root | Self::Folder(_) | Self::Artist(_) | Self::Playlist(_) => None,
            Self::Album(_, album) | Self::Track { album, .. } => Some(album),
        }
    }

    /// For the web API: art as a path on this server, which a browser
    /// reaches however it reached us (LAN, tailscale, localhost).
    pub fn entry(&self, catalog: &Catalog) -> BrowseEntry {
        let node = self.node();
        let art_url = self.album().and_then(art_path);
        match self {
            Self::Root
            | Self::Folder(_)
            | Self::Artist(_)
            | Self::Album(..)
            | Self::Playlist(_) => BrowseEntry::Container {
                id: node.id(),
                parent_id: node.parent_id(),
                title: self.title().to_string(),
                artist: self.album().map(|a| a.artist.clone()),
                art_url,
                child_count: catalog.child_count(self),
                class: self.class(),
            },
            Self::Track { track, album, .. } => BrowseEntry::Item {
                id: node.id(),
                parent_id: node.parent_id(),
                title: track.title.clone(),
                artist: Some(track.artist.clone()),
                album: Some(album.title.clone()),
                art_url,
                duration_ms: track.tags.duration_ms,
                class: UpnpClass::Track,
                playable: true,
            },
        }
    }
}

/// `/media/<track>.<ext>`: what a renderer fetches.
pub fn media_path(track: &Track) -> String {
    format!("/media/{}.{}", track.key, track.ext)
}

/// `/media/art/<album>?v=…`: the version changes with the picture, so it
/// can be cached for long.
pub fn art_path(album: &Album) -> Option<String> {
    let art = album.art.as_ref()?;
    Some(format!(
        "/media/art/{}?v={:x}",
        album.key,
        art.version() & 0xffff_ffff
    ))
}

/// What `/media/<name>` and `/media/art/<name>` refer to. Only an indexed
/// key ever reaches the filesystem; the extension is decoration.
pub fn parse_media_name<K: FromStr>(name: &str) -> Option<K> {
    let key = name.split_once('.').map_or(name, |(k, _)| k);
    key.parse().ok()
}

// ── Scanning ─────────────────────────────────────────────────────────────────

/// What a scan found, for the log.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct ScanReport {
    pub albums: u64,
    pub tracks: u64,
    pub unreadable: u64,
    /// Tags actually read (the rest were unchanged since the last scan).
    pub read: u64,
    pub changed: bool,
    pub took: Duration,
    pub end: ScanEnd,
}

/// How a scan ended.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum ScanEnd {
    /// The index is what's on disk now.
    #[default]
    Complete,
    /// [`Library::stop`] was called: the previous index stands.
    Stopped,
}

/// [`Library::stop`] was called: give up at the next safe point.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Stopped;

/// A lock whose holder panicked is still good: everything behind these
/// locks is replaced whole, never left half-written.
pub(crate) fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(PoisonError::into_inner)
}

/// The library: its directory, the current index, its playlists, and
/// `SystemUpdateID`.
pub struct Library {
    dir: PathBuf,
    index: RwLock<Arc<Index>>,
    playlists: Store,
    /// `SystemUpdateID`: derived from the index's and the playlists'
    /// fingerprints, so the same library has the same id across restarts;
    /// moved by every rescan or playlist change that changes anything.
    update_id: watch::Sender<u32>,
    scanned: Mutex<bool>,
    /// Held while uploads place albums, so two can't interleave.
    writes: Mutex<()>,
    /// Uploads in flight, and the disk space they have claimed.
    uploads: Uploads,
    /// Set by [`Self::stop`]: scans and uploads give up at the next safe
    /// point.
    stopping: AtomicBool,
}

impl fmt::Debug for Library {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Library")
            .field("dir", &self.dir)
            .finish_non_exhaustive()
    }
}

impl Library {
    /// A library at `dir`, empty until the first [`Self::rescan`]. Nothing
    /// is created on disk yet.
    pub fn new(dir: PathBuf) -> Self {
        Self {
            playlists: Store::new(dir.join(METADATA_DB)),
            dir,
            index: RwLock::new(Arc::new(Index::default())),
            update_id: watch::channel(1).0,
            scanned: Mutex::new(false),
            writes: Mutex::new(()),
            uploads: Uploads::new(crate::ingest::UPLOADS_AT_ONCE),
            stopping: AtomicBool::new(false),
        }
    }

    /// Shutting down: a scan in progress gives up (keeping the index it
    /// had), and an upload gives up before it starts placing albums (one
    /// placing finishes or rolls back: never half an album). Later ones
    /// return at once.
    pub fn stop(&self) {
        self.stopping.store(true, Ordering::SeqCst);
    }

    /// Whether [`Self::stop`] was called.
    pub fn stopping(&self) -> bool {
        self.stopping.load(Ordering::SeqCst)
    }

    /// `Err` once [`Self::stop`] was called.
    pub fn check_stop(&self) -> Result<(), Stopped> {
        if self.stopping() {
            Err(Stopped)
        } else {
            Ok(())
        }
    }

    /// Who may upload now, and how much disk they've claimed.
    pub fn uploads(&self) -> &Uploads {
        &self.uploads
    }

    pub fn dir(&self) -> &Path {
        &self.dir
    }

    pub fn incoming(&self) -> PathBuf {
        self.dir.join(INCOMING)
    }

    pub fn index(&self) -> Arc<Index> {
        self.index
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }

    /// The index and the playlists, as browsing sees them now.
    pub fn catalog(&self) -> Catalog {
        Catalog::new(self.index(), self.playlists.set())
    }

    pub(crate) fn playlist_store(&self) -> &Store {
        &self.playlists
    }

    pub fn system_update_id(&self) -> u32 {
        *self.update_id.borrow()
    }

    /// Something a browse shows changed: move `SystemUpdateID` to a
    /// function of what's in the library (so the same library has the same
    /// id after a restart), and in any case off the id it had.
    pub(crate) fn moved(&self) {
        // An empty set's fingerprint is 0: a library without playlists
        // keeps the id it had before there were any.
        let fp = self.index().fingerprint ^ self.playlists.set().fingerprint().rotate_left(17);
        let derived = ((fp as u32) ^ ((fp >> 32) as u32)).max(1);
        self.update_id.send_modify(|id| {
            *id = if derived == *id {
                id.wrapping_add(1).max(1)
            } else {
                derived
            };
        });
    }

    /// Changes of `SystemUpdateID`, for eventing.
    pub fn watch_updates(&self) -> watch::Receiver<u32> {
        self.update_id.subscribe()
    }

    /// Exclusive right to change what's on disk (uploads placing albums).
    pub fn write_lock(&self) -> MutexGuard<'_, ()> {
        lock(&self.writes)
    }

    pub fn path_of(&self, rel: &str) -> PathBuf {
        self.dir.join(rel)
    }

    /// Whether uploads can work: the library and its `.incoming` exist (or
    /// can be made) and a file can be created there. `Err` says why not.
    pub fn check_writable(&self) -> Result<(), std::io::Error> {
        // A name of its own per call: two `GET /api/library` at once
        // mustn't remove each other's probe.
        static PROBES: AtomicU64 = AtomicU64::new(0);
        let incoming = self.incoming();
        std::fs::create_dir_all(&incoming)?;
        let probe = incoming.join(format!(
            ".probe-{}-{}",
            std::process::id(),
            PROBES.fetch_add(1, Ordering::Relaxed)
        ));
        std::fs::write(&probe, b"")?;
        std::fs::remove_file(&probe)
    }

    /// Re-read the directory (blocking: run it off the async runtime).
    /// Files unchanged since the last scan keep their tags without being
    /// opened. Scans never overlap. After [`Self::stop`], gives up at the
    /// next directory or file and keeps the previous index.
    pub fn rescan(&self) -> ScanReport {
        let mut scanned = lock(&self.scanned);
        let started = std::time::Instant::now();
        let prev = self.index();
        let scan = walk(&self.dir, &self.stopping)
            .and_then(|dirs| build(&self.dir, dirs, &prev, &self.stopping));
        let (index, mut report) = match scan {
            Ok(done) => done,
            Err(Stopped) => {
                return ScanReport {
                    end: ScanEnd::Stopped,
                    took: started.elapsed(),
                    ..ScanReport::default()
                };
            }
        };
        report.changed = index.fingerprint != prev.fingerprint || !*scanned;
        *self.index.write().unwrap_or_else(PoisonError::into_inner) = Arc::new(index);
        // Playlists live apart from the index: a rescan neither loses nor
        // reorders them, it only changes which of their entries resolve.
        if report.changed {
            self.moved();
        }
        *scanned = true;
        report.took = started.elapsed();
        report
    }
}

/// One directory holding audio.
struct DirScan {
    rel: String,
    added: u64,
    files: Vec<FileScan>,
}

struct FileScan {
    name: String,
    rel: String,
    size: u64,
    mtime: u64,
    kind: FileKind,
}

#[derive(Debug, Clone, Copy)]
enum FileKind {
    Audio(AudioFormat),
    Image(ImageFormat),
}

fn nanos(t: std::io::Result<SystemTime>) -> u64 {
    t.ok()
        .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
        .map_or(0, |d| d.as_nanos() as u64)
}

/// When a directory arrived: its newest change time (a rename into place
/// changes it; `cp -p` keeps an old mtime but not the ctime).
fn added_secs(meta: &std::fs::Metadata) -> u64 {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        let ctime = u64::try_from(meta.ctime()).unwrap_or(0);
        ctime.max(nanos(meta.modified()) / 1_000_000_000)
    }
    #[cfg(not(unix))]
    {
        nanos(meta.modified()) / 1_000_000_000
    }
}

/// Every directory under `root` with audio in it. Follows symlinks (a
/// music folder linked in), never into the same directory twice; skips
/// everything dot-named, names that aren't UTF-8, and the playlists'
/// database (which no audio extension matches anyway).
fn walk(root: &Path, stop: &AtomicBool) -> Result<Vec<DirScan>, Stopped> {
    let mut out = Vec::new();
    let mut seen = HashSet::new();
    let mut stack = vec![(root.to_path_buf(), String::new(), 0usize)];
    while let Some((dir, rel, depth)) = stack.pop() {
        if stop.load(Ordering::SeqCst) {
            return Err(Stopped);
        }
        let Ok(meta) = std::fs::metadata(&dir) else {
            continue;
        };
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt;
            if !seen.insert((meta.dev(), meta.ino())) {
                continue;
            }
        }
        #[cfg(not(unix))]
        {
            if !seen.insert(dir.clone()) {
                continue;
            }
        }
        let entries = match std::fs::read_dir(&dir) {
            Ok(e) => e,
            Err(e) => {
                if depth > 0 || e.kind() != std::io::ErrorKind::NotFound {
                    warn!("can't read {}: {e}", dir.display());
                }
                continue;
            }
        };
        let mut files = Vec::new();
        for entry in entries.flatten() {
            let Some(name) = entry.file_name().to_str().map(str::to_string) else {
                debug!("skipping a non-UTF-8 name in {}", dir.display());
                continue;
            };
            if name.starts_with('.') || (depth == 0 && is_metadata_file(&name)) {
                continue;
            }
            let path = entry.path();
            let Ok(meta) = std::fs::metadata(&path) else {
                continue;
            };
            let child_rel = if rel.is_empty() {
                name.clone()
            } else {
                format!("{rel}/{name}")
            };
            if meta.is_dir() {
                if depth + 1 < MAX_DEPTH {
                    stack.push((path, child_rel, depth + 1));
                }
                continue;
            }
            if !meta.is_file() {
                continue;
            }
            let kind = match extension(&name) {
                Some(ext) => match (AudioFormat::from_ext(ext), ImageFormat::from_ext(ext)) {
                    (Some(a), _) => FileKind::Audio(a),
                    (None, Some(i)) => FileKind::Image(i),
                    (None, None) => continue,
                },
                None => continue,
            };
            files.push(FileScan {
                name,
                rel: child_rel,
                size: meta.len(),
                mtime: nanos(meta.modified()),
                kind,
            });
        }
        if files.iter().any(|f| matches!(f.kind, FileKind::Audio(_))) {
            files.sort_by(|a, b| a.name.cmp(&b.name));
            out.push(DirScan {
                rel,
                added: added_secs(&meta),
                files,
            });
        }
    }
    out.sort_by(|a, b| a.rel.cmp(&b.rel));
    Ok(out)
}

/// The image in a directory that is its cover: `cover.*`, `folder.*`,
/// `front.*`…, else the only image there.
fn pick_cover(files: &[FileScan]) -> Option<&FileScan> {
    let images: Vec<&FileScan> = files
        .iter()
        .filter(|f| matches!(f.kind, FileKind::Image(_)))
        .collect();
    const NAMES: [&str; 5] = ["cover", "folder", "front", "album", "albumart"];
    NAMES
        .iter()
        .find_map(|want| {
            images
                .iter()
                .find(|f| stem(&f.name).eq_ignore_ascii_case(want))
        })
        .copied()
        .or(match images.as_slice() {
            [only] => Some(*only),
            _ => None,
        })
}

/// The value most of `values` have (ties: the first seen).
fn most_common<'a>(values: impl Iterator<Item = &'a str>) -> Option<&'a str> {
    let mut counts: Vec<(&str, usize)> = Vec::new();
    for v in values {
        match counts.iter_mut().find(|(k, _)| k.eq_ignore_ascii_case(v)) {
            Some((_, n)) => *n += 1,
            None => counts.push((v, 1)),
        }
    }
    let best = counts.iter().map(|(_, n)| *n).max()?;
    counts.into_iter().find(|(_, n)| *n == best).map(|(v, _)| v)
}

fn build(
    root: &Path,
    dirs: Vec<DirScan>,
    prev: &Index,
    stop: &AtomicBool,
) -> Result<(Index, ScanReport), Stopped> {
    let mut report = ScanReport::default();
    let mut index = Index::default();
    let mut fp = Fnv::new();

    for dir in dirs {
        let album_key = AlbumKey::of(&dir.rel);
        if index.albums.contains_key(&album_key) {
            warn!("two albums hash alike; skipping {:?}", dir.rel);
            continue;
        }
        let cover = pick_cover(&dir.files);
        let pictures = match cover {
            Some(_) => Pictures::Skip,
            None => Pictures::Look,
        };
        let mut tracks: Vec<Track> = Vec::new();
        for f in &dir.files {
            let FileKind::Audio(format) = f.kind else {
                continue;
            };
            let key = TrackKey::of(&f.rel);
            if index.tracks.contains_key(&key) || tracks.iter().any(|t| t.key == key) {
                warn!("two tracks hash alike; skipping {:?}", f.rel);
                continue;
            }
            let reusable = prev.tracks.get(&key).filter(|t| {
                t.rel == f.rel
                    && t.size == f.size
                    && t.mtime == f.mtime
                    && match pictures {
                        Pictures::Skip => true,
                        Pictures::Look => t.tags.picture.is_some(),
                    }
            });
            let tags = match reusable {
                Some(t) => t.tags.clone(),
                None => {
                    if stop.load(Ordering::SeqCst) {
                        return Err(Stopped);
                    }
                    report.read += 1;
                    match read_tags(&root.join(&f.rel), pictures) {
                        Ok(tags) => tags,
                        Err(e) => {
                            report.unreadable += 1;
                            warn!("can't index {}: {e}", f.rel);
                            continue;
                        }
                    }
                }
            };
            let (number, title) = title_from_stem(stem(&f.name));
            tracks.push(Track {
                key,
                album: album_key,
                rel: f.rel.clone(),
                ext: extension(&f.name).unwrap_or("").to_ascii_lowercase(),
                format,
                size: f.size,
                mtime: f.mtime,
                title: tags.title.clone().unwrap_or(title),
                number: tags.track.or(number),
                artist: String::new(), // below, once the album's is known
                tags,
            });
        }
        if tracks.is_empty() {
            continue;
        }

        // The album, from what most of its tracks say, else its path.
        let dir_name = dir.rel.rsplit('/').next().filter(|n| !n.is_empty());
        let parent_name = dir
            .rel
            .rsplit_once('/')
            .and_then(|(p, _)| p.rsplit('/').next())
            .filter(|n| !n.is_empty());
        let title = most_common(tracks.iter().filter_map(|t| t.tags.album.as_deref()))
            .or(dir_name)
            .unwrap_or("Unknown Album")
            .to_string();
        let artists: HashSet<String> = tracks
            .iter()
            .filter_map(|t| t.tags.artist.as_deref())
            .map(str::to_lowercase)
            .collect();
        let artist = most_common(tracks.iter().filter_map(|t| t.tags.album_artist.as_deref()))
            .map(str::to_string)
            .or_else(|| match artists.len() {
                0 => None,
                1 => most_common(tracks.iter().filter_map(|t| t.tags.artist.as_deref()))
                    .map(str::to_string),
                _ => Some("Various Artists".to_string()),
            })
            .or_else(|| parent_name.map(str::to_string))
            .unwrap_or_else(|| "Unknown Artist".to_string());
        for t in &mut tracks {
            t.artist = t.tags.artist.clone().unwrap_or_else(|| artist.clone());
        }
        tracks.sort_by(|a, b| {
            let order = |t: &Track| (t.tags.disc.unwrap_or(1), t.number.unwrap_or(u32::MAX));
            order(a).cmp(&order(b)).then_with(|| a.rel.cmp(&b.rel))
        });

        let art = match cover {
            Some(f) => match f.kind {
                FileKind::Image(format) => Some(AlbumArt::File {
                    rel: f.rel.clone(),
                    format,
                    version: Fnv::new()
                        .bytes(f.rel.as_bytes())
                        .u64(f.size)
                        .u64(f.mtime)
                        .0,
                }),
                FileKind::Audio(_) => None,
            },
            None => tracks
                .iter()
                .find(|t| t.tags.picture == Some(true))
                .map(|t| AlbumArt::Embedded {
                    track: t.key,
                    version: Fnv::new()
                        .bytes(t.rel.as_bytes())
                        .u64(t.size)
                        .u64(t.mtime)
                        .0,
                }),
        };
        let artist_key = ArtistKey::of(&artist);
        let bytes = tracks.iter().map(|t| t.size).sum();
        let album = Album {
            key: album_key,
            rel_dir: dir.rel.clone(),
            date: most_common(tracks.iter().filter_map(|t| t.tags.date.as_deref()))
                .map(str::to_string),
            genre: most_common(tracks.iter().filter_map(|t| t.tags.genre.as_deref()))
                .map(str::to_string),
            title,
            artist: artist.clone(),
            artist_key,
            tracks: tracks.iter().map(|t| t.key).collect(),
            art,
            added: dir.added,
            bytes,
        };

        fp = fp.bytes(album.rel_dir.as_bytes()).u64(album.added);
        if let Some(art) = &album.art {
            fp = fp.u64(art.version());
        }
        for t in &tracks {
            fp = fp.bytes(t.rel.as_bytes()).u64(t.size).u64(t.mtime);
        }
        index
            .artists
            .entry(artist_key)
            .or_insert_with(|| Artist {
                key: artist_key,
                name: artist,
                albums: Vec::new(),
            })
            .albums
            .push(album_key);
        index.bytes += bytes;
        index.duration_ms += tracks
            .iter()
            .filter_map(|t| t.tags.duration_ms)
            .sum::<u64>();
        report.tracks += tracks.len() as u64;
        report.albums += 1;
        for t in tracks {
            index.tracks.insert(t.key, t);
        }
        index.albums.insert(album_key, album);
    }

    // Listings, each in a stable order.
    let lower = |s: &str| s.to_lowercase();
    let mut albums: Vec<&Album> = index.albums.values().collect();
    albums.sort_by(|a, b| {
        (lower(&a.title), lower(&a.artist), &a.rel_dir).cmp(&(
            lower(&b.title),
            lower(&b.artist),
            &b.rel_dir,
        ))
    });
    index.album_order = albums.iter().map(|a| a.key).collect();
    albums.sort_by(|a, b| {
        b.added
            .cmp(&a.added)
            .then_with(|| a.rel_dir.cmp(&b.rel_dir))
    });
    index.recent = albums.iter().take(RECENT).map(|a| a.key).collect();

    for artist in index.artists.values_mut() {
        artist.albums.sort_by(|a, b| {
            let key = |k: &AlbumKey| {
                index
                    .albums
                    .get(k)
                    .map(|a| (a.date.clone(), lower(&a.title)))
            };
            key(a).cmp(&key(b))
        });
    }
    let mut artists: Vec<&Artist> = index.artists.values().collect();
    artists.sort_by_key(|a| (lower(&a.name), a.key));
    index.artist_order = artists.iter().map(|a| a.key).collect();

    let mut tracks: Vec<&Track> = index.tracks.values().collect();
    let sort_key = |t: &Track| {
        let album = index.albums.get(&t.album);
        (
            album.map(|a| lower(&a.artist)),
            album.map(|a| lower(&a.title)),
            album.map(|a| a.rel_dir.clone()),
            t.tags.disc.unwrap_or(1),
            t.number.unwrap_or(u32::MAX),
            t.rel.clone(),
        )
    };
    tracks.sort_by_cached_key(|t| sort_key(t));
    index.track_order = tracks.iter().map(|t| t.key).collect();
    index.fingerprint = fp.0;
    Ok((index, report))
}

/// A random-enough 128 bits for a UDN: std's `RandomState` keys come from
/// the OS, mixed with the time and pid.
pub fn random_u128() -> u128 {
    let half = |salt: u64| {
        let mut h = std::collections::hash_map::RandomState::new().build_hasher();
        h.write_u64(salt);
        h.write_u128(nanos(Ok(SystemTime::now())).into());
        h.write_u32(std::process::id());
        h.finish()
    };
    (u128::from(half(1)) << 64) | u128::from(half(2))
}

/// `8-4-4-4-12` hex, as a UDN or SID wants it (version 4, RFC 4122
/// variant).
pub fn uuid_string(r: u128) -> String {
    let r = (r & !(0xf << 76) | (0x4 << 76)) & !(0x3 << 62) | (0x2 << 62);
    let h = format!("{r:032x}");
    format!(
        "{}-{}-{}-{}-{}",
        &h[0..8],
        &h[8..12],
        &h[12..16],
        &h[16..20],
        &h[20..32]
    )
}

/// Log what a scan found.
pub fn log_scan(dir: &Path, r: &ScanReport) {
    match r.end {
        ScanEnd::Complete => {}
        ScanEnd::Stopped => {
            info!("library {}: scan stopped (shutting down)", dir.display());
            return;
        }
    }
    info!(
        "library {}: {} albums, {} tracks ({} read, {} unreadable) in {:.1?}",
        dir.display(),
        r.albums,
        r.tracks,
        r.read,
        r.unreadable,
        r.took
    );
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn keys_are_fnv1a_and_have_one_spelling() {
        // FNV-1a's offset basis, and the published vector for "a".
        assert_eq!(Key::of("").0, 0xcbf2_9ce4_8422_2325);
        assert_eq!(Key::of("a").0, 0xaf63_dc4c_8601_ec8c);
        let k = TrackKey::of("Artist/Album/01 Song.flac");
        assert_eq!(k.to_string().parse::<TrackKey>(), Ok(k));
        for bad in [
            "",
            "123",
            "AF63DC4C8601EC8C",
            "af63dc4c8601ec8c0",
            "af63dc4c8601ec8g",
            "+f63dc4c8601ec8c",
        ] {
            assert!(bad.parse::<TrackKey>().is_err(), "{bad:?}");
        }
        assert_eq!(ArtistKey::of("Hush Band"), ArtistKey::of(" hush band "));
    }

    #[test]
    fn every_node_round_trips_through_its_id() {
        let a = AlbumKey::of("x/y");
        let t = TrackKey::of("x/y/1.flac");
        let r = ArtistKey::of("x");
        let p: PlaylistId = "7".parse().unwrap();
        let e: EntryId = "1234".parse().unwrap();
        let mut nodes = vec![Node::Root, Node::Artist(r)];
        nodes.extend(Folder::ALL.map(Node::Folder));
        for via in [AlbumVia::Albums, AlbumVia::Recent, AlbumVia::Artist(r)] {
            nodes.push(Node::Album(via, a));
            nodes.push(Node::Track(TrackVia::Album(via, a), t));
        }
        nodes.push(Node::Track(TrackVia::AllTracks, t));
        nodes.push(Node::Playlist(p));
        nodes.push(Node::Entry(p, e));
        for node in nodes {
            let id = node.id();
            assert_eq!(Node::parse(&id.0), Some(node), "{id}");
            // A child's id extends its parent's: the UIs' prefix marker.
            if let Some(parent) = node.parent().filter(|p| *p != Node::Root) {
                assert!(id.0.starts_with(&format!("{}$", parent.id())), "{id}");
            }
        }
        assert_eq!(Node::Root.parent_id(), ObjectId("-1".into()));
        for bad in [
            "",
            "1",
            "0$albums",
            "albums$",
            "albums$nothex",
            &format!("tracks${a}${t}"),
            &format!("artists${r}${a}${t}$x"),
            &format!("albums${}", a.to_string().to_uppercase()),
            "playlists$0",
            "playlists$07",
            "playlists$-7",
            "playlists$7$",
            "playlists$7$1$2",
            "playlists$1f",
            "playlists$7$x",
        ] {
            assert_eq!(Node::parse(bad), None, "{bad:?}");
        }
        assert_eq!(Node::Entry(p, e).id().0, "playlists$7$1234");
    }

    #[test]
    fn the_database_and_its_journals_are_spotted_in_any_case() {
        for name in [
            "nems-metadata.db",
            "nems-metadata.db-wal",
            "nems-metadata.db-shm",
            "nems-metadata.db-journal",
            "NEMS-Metadata.DB",
        ] {
            assert!(is_metadata_file(name), "{name}");
        }
        for name in [
            "nems-metadata.db_",
            "nems-metadata.dbx",
            "nems-metadata",
            "My nems-metadata.db",
        ] {
            assert!(!is_metadata_file(name), "{name}");
        }
    }

    #[test]
    fn titles_from_file_names() {
        assert_eq!(
            title_from_stem("Genevieve Artadi - GVA!!!!! - 01 Supersonic Faster"),
            (Some(1), "Supersonic Faster".into())
        );
        assert_eq!(
            title_from_stem(
                "Genevieve Artadi - GVA!!!!! - 06 Kick The Game Up (feat. Miku Nakamura, Kaz Skellington)"
            ),
            (
                Some(6),
                "Kick The Game Up (feat. Miku Nakamura, Kaz Skellington)".into()
            )
        );
        assert_eq!(
            title_from_stem("01 Song - Live"),
            (Some(1), "Song - Live".into())
        );
        assert_eq!(
            title_from_stem("10 Years - Album - 03 Song"),
            (Some(3), "Song".into())
        );
        assert_eq!(title_from_stem("02. Two"), (Some(2), "Two".into()));
        assert_eq!(title_from_stem("Hush"), (None, "Hush".into()));
        assert_eq!(title_from_stem("1999"), (None, "1999".into()));
    }

    #[test]
    fn formats_by_extension() {
        assert_eq!(AudioFormat::from_ext("FLAC"), Some(AudioFormat::Flac));
        assert_eq!(AudioFormat::from_ext("alac"), Some(AudioFormat::Mp4));
        assert_eq!(AudioFormat::from_ext("pdf"), None);
        assert_eq!(ImageFormat::from_ext("JPEG"), Some(ImageFormat::Jpeg));
        assert_eq!(extension("a.b.flac"), Some("flac"));
        assert_eq!(extension(".hidden"), None);
        assert_eq!(stem("01 Song.flac"), "01 Song");
        for f in AudioFormat::ALL {
            assert_eq!(AudioFormat::from_ext(f.ext()), Some(f));
            assert!(f.mime().starts_with("audio/"));
        }
        assert_eq!(
            parse_media_name::<TrackKey>("af63dc4c8601ec8c.flac"),
            Some(TrackKey(Key(0xaf63_dc4c_8601_ec8c)))
        );
        assert_eq!(parse_media_name::<TrackKey>("../../etc/passwd"), None);
    }

    #[test]
    fn tag_text_never_carries_what_xml_forbids() {
        assert_eq!(
            clean_text("Bad\u{1}Title\u{FFFF}"),
            Some("Bad Title".into())
        );
        assert_eq!(
            clean_text("a\0b\u{B}c\u{C}d\u{1F}e\u{FFFE}"),
            Some("a b c d e".into())
        );
        assert_eq!(clean_text("tab\tand\nline"), Some("tab\tand\nline".into()));
        assert_eq!(clean_text(" \u{1}\u{FFFF} "), None);
    }

    #[test]
    fn a_parser_panic_is_an_error_not_an_unwind() {
        let r: Result<(), TagError> = contained(|| panic!("lofty fell over"));
        assert!(
            matches!(&r, Err(TagError::Panicked(m)) if m == "lofty fell over"),
            "{r:?}"
        );
        assert!(contained(panic_is_contained).unwrap(), "flagged inside");
        assert!(!panic_is_contained(), "and not after");
    }

    #[test]
    fn a_poisoned_lock_does_not_wedge_later_scans() {
        let dir = std::env::temp_dir().join(format!(
            "nems-poison-{}-{:x}",
            std::process::id(),
            random_u128() as u64
        ));
        let lib = Library::new(dir.clone());
        // What a panic mid-scan used to leave behind.
        std::thread::scope(|s| {
            let scan = s.spawn(|| {
                let _scanning = lib.scanned.lock().unwrap();
                let _indexing = lib.index.write().unwrap();
                panic!("mid-scan");
            });
            assert!(scan.join().is_err());
        });
        assert!(lib.scanned.is_poisoned() && lib.index.is_poisoned());
        assert_eq!(lib.rescan().end, ScanEnd::Complete);
        assert_eq!(lib.index().albums(), 0);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn most_common_ignores_case_and_keeps_the_first_spelling() {
        let v = ["GVA!!!!!", "gva!!!!!", "Other"];
        assert_eq!(most_common(v.into_iter()), Some("GVA!!!!!"));
        assert_eq!(most_common(std::iter::empty()), None);
    }
}
