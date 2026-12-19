//! Types shared by the controller, the TUI and the web API.
//!
//! The serde form of everything here *is* the web contract (`www/` reads it
//! verbatim): renaming a field or variant is a breaking API change. Raw
//! device strings never get this far — `wiim`/`upnp` parse them into these
//! types at the boundary.
//!
//! The TypeScript for the contract, `www/src/lib/api.gen.ts`, is written from
//! these types by `build.rs` before it builds the site. For that, build.rs
//! compiles this file a second time, as a module of its own (so nothing here
//! may use the rest of the crate), and only there are the types
//! `ts_rs::TS`: `app_crate` is a cfg build.rs sets for the crate proper,
//! so `not(app_crate)` reads "in build.rs". ts-rs follows the serde
//! attributes; a type with a hand-written serde form (`Host`, `Volume`, the
//! row ids, `PlaylistName`) names its JSON type itself, with `ts(type = …)`.

use std::fmt;
use std::net::{IpAddr, SocketAddr};
use std::str::FromStr;

use serde::{Deserialize, Serialize};

// ── Identifiers ──────────────────────────────────────────────────────────────

/// A media server's UPnP UDN, e.g. `uuid:FF10A1B2-C3D4-…`. JSON: a string.
#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[cfg_attr(not(app_crate), derive(ts_rs::TS))]
#[serde(transparent)]
pub struct ServerId(pub String);

/// A ContentDirectory object id (`"0"` is the root; MiniDLNA ids look like
/// `1$7$1B$6`). JSON: a string.
#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[cfg_attr(not(app_crate), derive(ts_rs::TS))]
#[serde(transparent)]
pub struct ObjectId(pub String);

/// A device's network address: an IP, and a port when it isn't the
/// protocol's usual one. JSON: a string, `"10.0.0.41"`, `"127.0.0.1:5000"`,
/// `"fe80::1"` or `"[fe80::1]:80"`.
#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[cfg_attr(not(app_crate), derive(ts_rs::TS))]
#[serde(try_from = "String", into = "String")]
#[cfg_attr(not(app_crate), ts(type = "string"))]
pub struct Host {
    pub ip: IpAddr,
    pub port: Option<u16>,
}

impl ObjectId {
    pub fn root() -> Self {
        Self("0".into())
    }
}

impl Host {
    pub fn new(ip: IpAddr, port: Option<u16>) -> Self {
        Self { ip, port }
    }

    /// The host part of a URL: `10.0.0.41`, `[fe80::1]`, `10.0.0.41:8080`.
    pub fn authority(&self) -> String {
        match (self.ip, self.port) {
            (ip, Some(port)) => SocketAddr::new(ip, port).to_string(),
            (IpAddr::V4(v4), None) => v4.to_string(),
            (IpAddr::V6(v6), None) => format!("[{v6}]"),
        }
    }

    /// The same address on `port`, for a device's other services.
    pub fn with_port(&self, port: u16) -> Self {
        Self::new(self.ip, Some(port))
    }

    /// Whether two addresses reach the same device: the same IP, and the
    /// same port where both say (an unsaid port is the protocol's default).
    pub fn same_device(&self, other: &Host) -> bool {
        self.ip == other.ip
            && match (self.port, other.port) {
                (Some(a), Some(b)) => a == b,
                (Some(_) | None, None) | (None, Some(_)) => true,
            }
    }
}

impl fmt::Display for Host {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self.port {
            Some(port) => write!(f, "{}", SocketAddr::new(self.ip, port)),
            None => write!(f, "{}", self.ip),
        }
    }
}

impl FromStr for Host {
    type Err = String;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        let s = s.trim();
        if let Ok(ip) = s.parse::<IpAddr>() {
            return Ok(Self::new(ip, None));
        }
        if let Ok(addr) = s.parse::<SocketAddr>() {
            return Ok(addr.into());
        }
        // `[fe80::1]`: bracketed, as in a URL, without a port.
        s.strip_prefix('[')
            .and_then(|r| r.strip_suffix(']'))
            .and_then(|v6| v6.parse::<std::net::Ipv6Addr>().ok())
            .map(|v6| Self::new(IpAddr::V6(v6), None))
            .ok_or_else(|| format!("not an IP address or ip:port: {s:?}"))
    }
}

impl TryFrom<String> for Host {
    type Error = String;

    fn try_from(s: String) -> Result<Self, Self::Error> {
        s.parse()
    }
}

impl From<Host> for String {
    fn from(h: Host) -> String {
        h.to_string()
    }
}

macro_rules! string_id {
    ($t:ty) => {
        impl fmt::Display for $t {
            fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str(&self.0)
            }
        }
        impl From<&str> for $t {
            fn from(s: &str) -> Self {
                Self(s.to_string())
            }
        }
        impl From<String> for $t {
            fn from(s: String) -> Self {
                Self(s)
            }
        }
    };
}
string_id!(ServerId);
string_id!(ObjectId);

impl From<IpAddr> for Host {
    fn from(ip: IpAddr) -> Self {
        Self::new(ip, None)
    }
}

impl From<SocketAddr> for Host {
    fn from(a: SocketAddr) -> Self {
        Self::new(a.ip(), Some(a.port()))
    }
}

/// Which WiiM to control, as given to `--host` or `select_device`: an IP
/// address, or a device name ("bedroom", case-insensitive) resolved through
/// discovery. `ip:port` is accepted too, for devices behind a port forward
/// (and the tests' fake WiiM).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DeviceSelector {
    Ip(IpAddr),
    Addr(SocketAddr),
    Name(String),
}

impl FromStr for DeviceSelector {
    type Err = String;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        let s = s.trim();
        if s.is_empty() {
            return Err("empty device".into());
        }
        Ok(if let Ok(ip) = s.parse() {
            Self::Ip(ip)
        } else if let Ok(addr) = s.parse() {
            Self::Addr(addr)
        } else {
            Self::Name(s.to_string())
        })
    }
}

impl From<&Host> for DeviceSelector {
    fn from(h: &Host) -> Self {
        match h.port {
            Some(port) => Self::Addr(SocketAddr::new(h.ip, port)),
            None => Self::Ip(h.ip),
        }
    }
}

impl fmt::Display for DeviceSelector {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Ip(ip) => write!(f, "{ip}"),
            Self::Addr(a) => write!(f, "{a}"),
            Self::Name(n) => write!(f, "{n:?}"),
        }
    }
}

// ── Values ───────────────────────────────────────────────────────────────────

/// Volume, 0..=100. Every way of making one clamps. JSON: a number.
#[derive(
    Debug, Clone, Copy, Default, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize,
)]
#[cfg_attr(not(app_crate), derive(ts_rs::TS))]
#[serde(from = "i64", into = "u8")]
#[cfg_attr(not(app_crate), ts(type = "number"))]
pub struct Volume(u8);

impl Volume {
    pub const MAX: Volume = Volume(100);

    pub fn new(v: i64) -> Self {
        Self(v.clamp(0, 100) as u8)
    }

    pub fn get(self) -> u8 {
        self.0
    }

    pub fn saturating_add(self, delta: i8) -> Self {
        Self::new(i64::from(self.0) + i64::from(delta))
    }
}

impl From<i64> for Volume {
    fn from(v: i64) -> Self {
        Self::new(v)
    }
}

impl From<Volume> for u8 {
    fn from(v: Volume) -> u8 {
        v.0
    }
}

impl fmt::Display for Volume {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}", self.0)
    }
}

// ── Snapshot ─────────────────────────────────────────────────────────────────

/// Everything a front end needs to draw the player, published by the
/// controller on every change (`/api/state`, `/api/events`).
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[cfg_attr(not(app_crate), derive(ts_rs::TS))]
#[serde(rename_all = "snake_case")]
pub struct Snapshot {
    pub connection: Connection,
    /// Last known values; still shown (dimmed) while the connection is lost.
    pub player: PlayerState,
    /// The local play queue, while one is active.
    pub queue: Option<QueueInfo>,
    /// Where the web UI is reachable, e.g. `http://10.0.0.150:7373`.
    pub web_url: Option<String>,
    /// Goes up whenever discovery changes what `/api/servers` or
    /// `/api/devices` answer (a server or WiiM found, gone, renamed, its
    /// music root resolved). The lists themselves aren't in the snapshot;
    /// a front end that sees this move asks for them again, instead of
    /// polling for discovery to finish.
    #[serde(default)]
    pub discovery: u64,
}

impl Snapshot {
    /// The device being controlled (connected or lost).
    pub fn device(&self) -> Option<&DeviceInfo> {
        match &self.connection {
            Connection::Searching => None,
            Connection::Connected { device } | Connection::Lost { device, .. } => Some(device),
        }
    }

    pub fn is_connected(&self) -> bool {
        match self.connection {
            Connection::Connected { .. } => true,
            Connection::Searching | Connection::Lost { .. } => false,
        }
    }
}

/// `{"state":"searching"}` | `{"state":"connected","device":…}` |
/// `{"state":"lost","device":…,"error":"…"}`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(not(app_crate), derive(ts_rs::TS))]
#[serde(tag = "state", rename_all = "snake_case")]
pub enum Connection {
    /// No device yet: discovering, or (re)trying the configured one.
    #[default]
    Searching,
    Connected {
        device: DeviceInfo,
    },
    /// The device stopped answering; we keep trying.
    Lost {
        device: DeviceInfo,
        error: String,
    },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(not(app_crate), derive(ts_rs::TS))]
#[serde(rename_all = "snake_case")]
pub struct DeviceInfo {
    pub name: String,
    pub host: Host,
    /// e.g. "WiiM Amp Pro".
    pub model: Option<String>,
    pub firmware: Option<String>,
    pub uuid: Option<String>,
}

/// `"playing"|"paused"|"stopped"|"loading"|"idle"|"unknown"`.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(not(app_crate), derive(ts_rs::TS))]
#[serde(rename_all = "snake_case")]
pub enum Transport {
    Playing,
    Paused,
    Stopped,
    Loading,
    /// Nothing loaded (LinkPlay `none`).
    Idle,
    #[default]
    Unknown,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[cfg_attr(not(app_crate), derive(ts_rs::TS))]
#[serde(rename_all = "snake_case")]
pub struct PlayerState {
    pub transport: Transport,
    pub title: Option<String>,
    pub artist: Option<String>,
    pub album: Option<String>,
    /// As the device or server reported it. May be the WiiM's own
    /// self-signed https: load it through `/api/art?url=…`.
    pub art_url: Option<String>,
    pub position_ms: u64,
    pub duration_ms: u64,
    pub volume: Volume,
    pub muted: bool,
    pub source: Source,
    pub quality: Option<Quality>,
    /// The playing track's ContentDirectory object id when known (the
    /// device's own USB library reports it; so does our queue), for
    /// highlighting it while browsing.
    pub track_id: Option<ObjectId>,
}

/// Where the device is playing from. JSON: one of the snake_case names, or
/// any other string (`"chromecast"`, `"mode 77"`).
#[derive(Debug, Clone, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[cfg_attr(not(app_crate), derive(ts_rs::TS))]
#[serde(rename_all = "snake_case")]
pub enum Source {
    /// The device's own USB storage.
    Usb,
    Spotify,
    Airplay,
    Dlna,
    /// A network stream (radio, a pushed URL).
    Network,
    Tidal,
    Qobuz,
    LineIn,
    Bluetooth,
    Optical,
    Coaxial,
    Hdmi,
    /// USB audio input from a computer.
    UsbDac,
    #[default]
    Idle,
    #[serde(untagged)]
    #[cfg_attr(not(app_crate), ts(type = "(string & {})"))]
    Other(String),
}

impl fmt::Display for Source {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Usb => "USB",
            Self::Spotify => "Spotify",
            Self::Airplay => "AirPlay",
            Self::Dlna => "DLNA",
            Self::Network => "Network",
            Self::Tidal => "TIDAL",
            Self::Qobuz => "Qobuz",
            Self::LineIn => "Line in",
            Self::Bluetooth => "Bluetooth",
            Self::Optical => "Optical",
            Self::Coaxial => "Coaxial",
            Self::Hdmi => "HDMI",
            Self::UsbDac => "USB DAC",
            Self::Idle => "Idle",
            Self::Other(s) => s,
        })
    }
}

/// `{"sample_rate_hz":44100,"bit_depth":16,"bitrate_kbps":320}`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(not(app_crate), derive(ts_rs::TS))]
#[serde(rename_all = "snake_case")]
pub struct Quality {
    pub sample_rate_hz: u32,
    pub bit_depth: Option<u8>,
    pub bitrate_kbps: Option<u32>,
}

impl fmt::Display for Quality {
    /// "44.1 kHz · 16 bit · 320 kbps"
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let rate = self.sample_rate_hz;
        if rate.is_multiple_of(1000) {
            write!(f, "{} kHz", rate / 1000)?;
        } else {
            let khz = format!("{:.1}", f64::from(rate) / 1000.0);
            write!(f, "{} kHz", khz.trim_end_matches('0').trim_end_matches('.'))?;
        }
        if let Some(bits) = self.bit_depth {
            write!(f, " · {bits} bit")?;
        }
        if let Some(kbps) = self.bitrate_kbps {
            write!(f, " · {kbps} kbps")?;
        }
        Ok(())
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(not(app_crate), derive(ts_rs::TS))]
#[serde(rename_all = "snake_case")]
pub struct QueueInfo {
    pub index: usize,
    pub len: usize,
    /// The container (album/folder) the queue was loaded from.
    pub title: Option<String>,
}

// ── Library ──────────────────────────────────────────────────────────────────

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(not(app_crate), derive(ts_rs::TS))]
#[serde(rename_all = "snake_case")]
pub struct MediaServer {
    pub id: ServerId,
    pub name: String,
    /// A WiiM's own USB library is the server on the WiiM's host;
    /// `servers()` lists the connected WiiM's first, then this nems's own.
    pub host: Host,
    /// The root's "Music" child, for UIs that skip Pictures/Video. `null`
    /// when there is none (or it isn't known yet). `"0"` for the local
    /// library, whose root is all music.
    pub music_root: Option<ObjectId>,
    pub origin: ServerOrigin,
}

/// `"local"`: this nems's own library (uploadable, browsed in-process).
/// `"lan"`: any other media server, the WiiM's USB library included.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[cfg_attr(not(app_crate), derive(ts_rs::TS))]
#[serde(rename_all = "snake_case")]
pub enum ServerOrigin {
    Local,
    Lan,
}

/// `GET /api/library`, `POST /api/library/rescan`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(not(app_crate), derive(ts_rs::TS))]
#[serde(rename_all = "snake_case")]
pub struct LibraryInfo {
    pub server: ServerId,
    pub root: ObjectId,
    /// Where the library lives on the host's disk.
    pub dir: String,
    pub albums: u64,
    pub tracks: u64,
    pub bytes: u64,
    pub upload_limit_bytes: u64,
    /// Whether uploads can work: the library (and its `.incoming`) can be
    /// written by this process. `false` → browse and stream only.
    pub writable: bool,
    /// Bytes free for us on the library's filesystem (0 when it can't be
    /// told).
    pub free_bytes: u64,
}

/// `GET /api/info`: facts about this nems process.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[cfg_attr(not(app_crate), derive(ts_rs::TS))]
#[serde(rename_all = "snake_case")]
pub struct ServerInfo {
    /// As `/api/version`.
    pub version: String,
    pub uptime_s: u64,
    /// Unix seconds.
    pub started_at: u64,
    /// Resident memory; `None` where the OS doesn't say.
    pub memory_rss_bytes: Option<u64>,
    /// User plus system CPU seconds; `None` where the OS doesn't say.
    pub cpu_s: Option<f64>,
    /// Open `/api/events` streams: browsers watching.
    pub listeners: u64,
    /// WiiMs currently known to discovery.
    pub devices: u64,
    /// Seconds until the next LAN discovery round (`0` while scanning, `None`
    /// when background discovery isn't running).
    pub discovery_in_s: Option<u64>,
    /// `None` when this nems has no library.
    pub library: Option<LibraryStats>,
}

/// The library's totals, as part of [`ServerInfo`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(not(app_crate), derive(ts_rs::TS))]
#[serde(rename_all = "snake_case")]
pub struct LibraryStats {
    pub artists: u64,
    pub albums: u64,
    pub tracks: u64,
    /// Sum of the known track durations.
    pub duration_ms: u64,
    pub playlists: u64,
}

/// `POST /api/library/upload` → 201.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(not(app_crate), derive(ts_rs::TS))]
#[serde(rename_all = "snake_case")]
pub struct UploadResult {
    pub albums: Vec<AddedAlbum>,
    pub skipped: Vec<Skipped>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(not(app_crate), derive(ts_rs::TS))]
#[serde(rename_all = "snake_case")]
pub struct AddedAlbum {
    pub artist: String,
    pub title: String,
    /// Tracks this upload wrote.
    pub tracks: u64,
    pub server: ServerId,
    /// The album's container under Albums: browsable and playable as is.
    pub id: ObjectId,
    pub replaced: bool,
}

/// Something in an upload that didn't go into the library.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(not(app_crate), derive(ts_rs::TS))]
#[serde(rename_all = "snake_case")]
pub struct Skipped {
    /// As named in the upload (a zip entry's path).
    pub name: String,
    pub reason: SkipReason,
}

/// `"unsupported_type"|"unsafe_path"|"unreadable"|"too_large"`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[cfg_attr(not(app_crate), derive(ts_rs::TS))]
#[serde(rename_all = "snake_case")]
pub enum SkipReason {
    /// Not audio we index, nor the album's cover (a PDF, a booklet scan).
    UnsupportedType,
    /// `..`, an absolute path or drive letter, or a symlink: never written.
    UnsafePath,
    /// Corrupt, or not the audio its name says.
    Unreadable,
    /// Bigger than any one file may be, or compressed like a zip bomb.
    TooLarge,
}

/// The album an upload collided with (the 409's `conflict`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(not(app_crate), derive(ts_rs::TS))]
#[serde(rename_all = "snake_case")]
pub struct Conflict {
    pub artist: String,
    /// The album's title.
    pub title: String,
    /// The track already in that album, when the upload is one loose track;
    /// `null` when a whole album collided.
    pub track: Option<String>,
}

/// `GET /api/library/imports/{fingerprint}`: whether the zip with that
/// fingerprint went into the library already. A page asks before it
/// uploads one.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(not(app_crate), derive(ts_rs::TS))]
#[serde(rename_all = "snake_case")]
pub struct ImportStatus {
    /// `null`: not imported, or what it made is no longer all there.
    pub imported: Option<ImportedZip>,
}

/// A zip that went into the library, and what it became.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(not(app_crate), derive(ts_rs::TS))]
#[serde(rename_all = "snake_case")]
pub struct ImportedZip {
    /// What the upload was called then.
    pub filename: String,
    /// Unix seconds.
    pub imported_at: u64,
    /// Never empty.
    pub albums: Vec<ImportedAlbum>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(not(app_crate), derive(ts_rs::TS))]
#[serde(rename_all = "snake_case")]
pub struct ImportedAlbum {
    pub artist: String,
    pub title: String,
}

// ── Playlists ────────────────────────────────────────────────────────────────

macro_rules! row_id {
    ($(#[$doc:meta])* $name:ident) => {
        $(#[$doc])*
        #[derive(
            Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize,
        )]
        #[cfg_attr(not(app_crate), derive(ts_rs::TS))]
        #[serde(try_from = "i64", into = "i64")]
        #[cfg_attr(not(app_crate), ts(type = "number"))]
        pub struct $name(i64);

        impl $name {
            pub fn get(self) -> i64 {
                self.0
            }
        }

        impl TryFrom<i64> for $name {
            type Error = String;

            /// SQLite's rowids, which are never 0 or negative.
            fn try_from(n: i64) -> Result<Self, String> {
                if n > 0 {
                    Ok(Self(n))
                } else {
                    Err(format!("not an id: {n}"))
                }
            }
        }

        impl From<$name> for i64 {
            fn from(id: $name) -> i64 {
                id.0
            }
        }

        impl fmt::Display for $name {
            fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                write!(f, "{}", self.0)
            }
        }

        impl FromStr for $name {
            type Err = String;

            /// Exactly what `Display` writes (no sign, no leading zeros), so
            /// an object id has one spelling.
            fn from_str(s: &str) -> Result<Self, String> {
                let canonical = !s.is_empty()
                    && !s.starts_with('0')
                    && s.bytes().all(|b| b.is_ascii_digit());
                if !canonical {
                    return Err(format!("not an id: {s:?}"));
                }
                s.parse::<i64>()
                    .map_err(|_| format!("not an id: {s:?}"))?
                    .try_into()
            }
        }
    };
}

row_id!(
    /// A playlist of the local library. JSON: a number.
    PlaylistId
);
row_id!(
    /// One row of a playlist: the same track may be in one twice, so rows,
    /// not tracks, are what get reordered and removed. JSON: a number.
    EntryId
);

/// A playlist's name: control characters stripped, trimmed, 1 to
/// [`Self::MAX_CHARS`] characters. JSON: a string. Duplicates are allowed.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[cfg_attr(not(app_crate), derive(ts_rs::TS))]
#[serde(try_from = "String", into = "String")]
#[cfg_attr(not(app_crate), ts(type = "string"))]
pub struct PlaylistName(String);

/// Why a name isn't one.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum NameError {
    #[error("a playlist needs a name")]
    Empty,
    #[error("a playlist name is at most {} characters", PlaylistName::MAX_CHARS)]
    TooLong,
}

impl PlaylistName {
    pub const MAX_CHARS: usize = 200;

    pub fn new(raw: &str) -> Result<Self, NameError> {
        // U+FFFE and U+FFFF aren't control characters, but XML forbids
        // them, and names end up in DIDL.
        let stripped: String = raw
            .chars()
            .filter(|c| !c.is_control() && !matches!(c, '\u{FFFE}' | '\u{FFFF}'))
            .collect();
        let name = stripped.trim();
        match name.chars().count() {
            0 => Err(NameError::Empty),
            n if n > Self::MAX_CHARS => Err(NameError::TooLong),
            _ => Ok(Self(name.to_string())),
        }
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl TryFrom<String> for PlaylistName {
    type Error = NameError;

    fn try_from(s: String) -> Result<Self, NameError> {
        Self::new(&s)
    }
}

impl From<PlaylistName> for String {
    fn from(n: PlaylistName) -> String {
        n.0
    }
}

impl fmt::Display for PlaylistName {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

/// `GET /api/playlists`: in name order. A library nems can't write has
/// none, and `writable` false.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(not(app_crate), derive(ts_rs::TS))]
#[serde(rename_all = "snake_case")]
pub struct PlaylistList {
    /// Whether changes can be made: the library is writable and its
    /// database usable.
    pub writable: bool,
    pub playlists: Vec<PlaylistSummary>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(not(app_crate), derive(ts_rs::TS))]
#[serde(rename_all = "snake_case")]
pub struct PlaylistSummary {
    pub id: PlaylistId,
    pub name: PlaylistName,
    /// Entries, the unavailable ones included (what `entries` lists).
    pub tracks: u64,
    /// Of the entries whose length is known.
    pub duration_ms: u64,
    /// Unix seconds: the last change to its name or entries.
    pub updated_at: u64,
    /// The local library's server: `object_id` browses and plays through
    /// `/api/browse` and `/api/play` as is.
    pub server: ServerId,
    /// `playlists$<id>`.
    pub object_id: ObjectId,
}

/// `GET /api/playlists/{id}`, and what every change answers with.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(not(app_crate), derive(ts_rs::TS))]
#[serde(rename_all = "snake_case")]
pub struct Playlist {
    #[serde(flatten)]
    pub summary: PlaylistSummary,
    /// In play order.
    pub entries: Vec<PlaylistEntry>,
}

/// One row of a playlist. While its file is in the library, what the
/// library says now; once gone (`available` false), what it was when
/// added, and no art. An unavailable entry isn't browsable or playable
/// (the ContentDirectory leaves it out) until its file is back.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(not(app_crate), derive(ts_rs::TS))]
#[serde(rename_all = "snake_case")]
pub struct PlaylistEntry {
    pub entry: EntryId,
    /// `playlists$<id>$<entry>`.
    pub object_id: ObjectId,
    pub title: String,
    pub artist: Option<String>,
    pub album: Option<String>,
    pub duration_ms: Option<u64>,
    pub art_url: Option<String>,
    pub available: bool,
}

/// `POST /api/playlists`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(not(app_crate), derive(ts_rs::TS))]
#[serde(rename_all = "snake_case")]
pub struct NewPlaylist {
    pub name: PlaylistName,
    /// What to put in it, as for [`AddEntries`]; none when absent.
    #[serde(default)]
    #[cfg_attr(not(app_crate), ts(optional = nullable))]
    pub ids: Option<Vec<ObjectId>>,
}

/// `PATCH /api/playlists/{id}`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(not(app_crate), derive(ts_rs::TS))]
#[serde(rename_all = "snake_case")]
pub struct RenamePlaylist {
    pub name: PlaylistName,
}

/// `POST /api/playlists/{id}/entries`: object ids of the local library, as
/// `/api/browse` gives them. A track appends itself; a container (an
/// album, an artist, another playlist) every track beneath it, in browse
/// order. One unknown id and nothing is added.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(not(app_crate), derive(ts_rs::TS))]
#[serde(rename_all = "snake_case")]
pub struct AddEntries {
    pub ids: Vec<ObjectId>,
}

/// `PUT /api/playlists/{id}/entries`: the new order. Entries left out are
/// removed; one that isn't in the playlist, or one listed twice, and
/// nothing changes.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(not(app_crate), derive(ts_rs::TS))]
#[serde(rename_all = "snake_case")]
pub struct EntryOrder {
    pub entries: Vec<EntryId>,
}

/// One child of a container. `{"kind":"container",…}` | `{"kind":"item",…}`;
/// absent optional fields are `null`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(not(app_crate), derive(ts_rs::TS))]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum BrowseEntry {
    Container {
        id: ObjectId,
        parent_id: ObjectId,
        title: String,
        artist: Option<String>,
        art_url: Option<String>,
        child_count: Option<u32>,
        class: UpnpClass,
    },
    Item {
        id: ObjectId,
        parent_id: ObjectId,
        title: String,
        artist: Option<String>,
        album: Option<String>,
        art_url: Option<String>,
        duration_ms: Option<u64>,
        class: UpnpClass,
        /// Audio with a resource the WiiM can fetch. Pictures and video are
        /// listed but not playable.
        playable: bool,
    },
}

impl BrowseEntry {
    pub fn id(&self) -> &ObjectId {
        match self {
            Self::Container { id, .. } | Self::Item { id, .. } => id,
        }
    }

    pub fn title(&self) -> &str {
        match self {
            Self::Container { title, .. } | Self::Item { title, .. } => title,
        }
    }
}

/// `upnp:class`, by family. JSON: `"album"|"artist"|"genre"|"playlist"|
/// "folder"|"track"|"audio"|"video"|"image"`, or the raw class string.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[cfg_attr(not(app_crate), derive(ts_rs::TS))]
#[serde(rename_all = "snake_case")]
pub enum UpnpClass {
    Album,
    Artist,
    Genre,
    Playlist,
    Folder,
    /// `object.item.audioItem.musicTrack`
    Track,
    /// Any other `object.item.audioItem.*` (radio, books).
    Audio,
    Video,
    Image,
    #[serde(untagged)]
    #[cfg_attr(not(app_crate), ts(type = "(string & {})"))]
    Other(String),
}

impl UpnpClass {
    /// Classify a raw `upnp:class` by its prefix.
    pub fn parse(raw: &str) -> Self {
        let raw = raw.trim();
        let c = raw.to_ascii_lowercase();
        let under = |prefix: &str| c == prefix || c.starts_with(&format!("{prefix}."));
        if under("object.item.audioitem.musictrack") {
            Self::Track
        } else if under("object.item.audioitem") {
            Self::Audio
        } else if under("object.item.videoitem") {
            Self::Video
        } else if under("object.item.imageitem") {
            Self::Image
        } else if under("object.container.album.musicalbum") || c == "object.container.album" {
            Self::Album
        } else if under("object.container.person") {
            Self::Artist
        } else if under("object.container.genre") {
            Self::Genre
        } else if under("object.container.playlistcontainer") {
            Self::Playlist
        } else if c == "object.container" || under("object.container.storagefolder") {
            Self::Folder
        } else {
            Self::Other(raw.to_string())
        }
    }

    /// The canonical `upnp:class` for this family, for DIDL we send.
    pub fn as_upnp(&self) -> &str {
        match self {
            Self::Album => "object.container.album.musicAlbum",
            Self::Artist => "object.container.person.musicArtist",
            Self::Genre => "object.container.genre.musicGenre",
            Self::Playlist => "object.container.playlistContainer",
            Self::Folder => "object.container.storageFolder",
            Self::Track => "object.item.audioItem.musicTrack",
            Self::Audio => "object.item.audioItem",
            Self::Video => "object.item.videoItem",
            Self::Image => "object.item.imageItem",
            Self::Other(raw) => raw,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(not(app_crate), derive(ts_rs::TS))]
#[serde(rename_all = "snake_case")]
pub struct Preset {
    pub number: u32,
    pub name: String,
    pub source: Option<String>,
    pub art_url: Option<String>,
}

/// A player command. JSON: `{"cmd":"toggle"}`, `{"cmd":"volume","value":40}`,
/// `{"cmd":"seek_delta","value":-10}`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(not(app_crate), derive(ts_rs::TS))]
#[serde(tag = "cmd", content = "value", rename_all = "snake_case")]
pub enum Command {
    Toggle,
    Play,
    Pause,
    Stop,
    Next,
    Prev,
    Volume(Volume),
    VolumeDelta(i8),
    Mute(bool),
    ToggleMute,
    /// Absolute position, seconds.
    Seek(u64),
    /// Relative to the current position, seconds.
    SeekDelta(i64),
    Preset(u32),
}

// ── Sleevenote sync ──────────────────────────────────────────────────────────

/// Everything a front end needs to show Sleevenote discovery, pairing and
/// two-way sync (`GET /api/sleevenote`).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(not(app_crate), derive(ts_rs::TS))]
#[serde(rename_all = "snake_case")]
pub struct SleevenoteStatus {
    /// Whether this nems has a writable local library to sync with.
    pub available: bool,
    /// The paired Sleevenote stored in the library database, if any.
    pub paired: Option<SleevenotePaired>,
    /// The Sleevenote last found in Transfer mode on the LAN (or configured
    /// via `--sleevenote`), if any.
    pub discovered: Option<SleevenoteDiscovered>,
    /// What the sync worker is doing right now.
    pub state: SleevenoteSyncState,
    /// Progress of the running sync, while `state == "syncing"`.
    pub progress: Option<SleevenoteProgress>,
    /// Outcome of the most recent finished sync, if any.
    pub last_sync: Option<SleevenoteSummary>,
    /// Most recent error message from discovery, pairing, or sync.
    pub error: Option<String>,
}

/// A Sleevenote player paired with this library.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(not(app_crate), derive(ts_rs::TS))]
#[serde(rename_all = "snake_case")]
pub struct SleevenotePaired {
    pub device_id: String,
    pub name: String,
    pub last_ip: String,
    pub http_port: u16,
    pub ftp_port: u16,
    pub use_https: bool,
    pub paired_at: u64,
    pub last_synced_at: Option<u64>,
    pub synced_tracks: u64,
}

/// A Sleevenote player seen on the LAN in Transfer mode.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(not(app_crate), derive(ts_rs::TS))]
#[serde(rename_all = "snake_case")]
pub struct SleevenoteDiscovered {
    pub ip: String,
    pub http_port: u16,
    pub ftp_port: u16,
    pub use_https: bool,
    pub name: String,
    pub device_id: Option<String>,
    pub version: Option<String>,
    pub build_number: Option<u64>,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(not(app_crate), derive(ts_rs::TS))]
#[serde(rename_all = "snake_case")]
pub enum SleevenoteSyncState {
    #[default]
    Idle,
    Discovering,
    Syncing,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(not(app_crate), derive(ts_rs::TS))]
#[serde(rename_all = "snake_case")]
pub struct SleevenoteProgress {
    /// `"connecting" | "scanning" | "pulling" | "pushing" | "verifying"`.
    pub phase: String,
    pub current_item: Option<String>,
    pub pulled: u64,
    pub pushed: u64,
    pub verified: u64,
    pub skipped: u64,
    pub total_to_pull: u64,
    pub total_to_push: u64,
    /// How many of the current phase's `phase_total` items the sync is done
    /// with, whatever became of them: a pull that failed or turned out to be
    /// a duplicate counts, and so does an upload not yet verified. This, not
    /// `pulled` or `pushed`, is what a progress bar shows: those count only
    /// what succeeded, and `pushed` does not move until the verifying phase.
    pub phase_done: u64,
    /// 0 in a phase with nothing to count (connecting, scanning).
    pub phase_total: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(not(app_crate), derive(ts_rs::TS))]
#[serde(rename_all = "snake_case")]
pub struct SleevenoteSummary {
    pub finished_at: u64,
    pub pulled: u64,
    pub pushed: u64,
    pub verified: u64,
    pub deduplicated: u64,
    pub skipped: u64,
    pub failed: u64,
    pub errors: Vec<String>,
}

/// Request body for `POST /api/cmd`: a [`Command`], and optionally the
/// device it is for (the host the page was showing). With a `device`, the
/// command runs only on that device: once another is connected it is refused
/// with 409 and nothing is sent.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(not(app_crate), derive(ts_rs::TS))]
pub struct CmdRequest {
    #[serde(flatten)]
    pub cmd: Command,
    #[serde(default)]
    #[cfg_attr(not(app_crate), ts(optional = nullable))]
    pub device: Option<Host>,
}

/// Request body for `POST /api/play`; `device` as for [`CmdRequest`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(not(app_crate), derive(ts_rs::TS))]
pub struct PlayRequest {
    pub server: ServerId,
    pub id: ObjectId,
    #[serde(default)]
    #[cfg_attr(not(app_crate), ts(optional = nullable))]
    pub device: Option<Host>,
}

/// Request body for `POST /api/device`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(not(app_crate), derive(ts_rs::TS))]
pub struct DeviceRequest {
    /// An IP, `ip:port`, or a device name.
    pub host: String,
}

/// Query parameters for `GET /api/browse`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(not(app_crate), derive(ts_rs::TS))]
pub struct BrowseQuery {
    pub server: ServerId,
    #[serde(default = "ObjectId::root")]
    pub id: ObjectId,
}

/// Query parameters for `GET /api/art`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(not(app_crate), derive(ts_rs::TS))]
pub struct ArtQuery {
    pub url: String,
}

/// Query parameters for `POST /api/library/upload`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(not(app_crate), derive(ts_rs::TS))]
pub struct UploadQuery {
    /// The file's own name: what it is (`.zip`, `.flac`) and, without tags,
    /// who and what (`Artist - Album.zip`). Never used as a path.
    pub filename: String,
    #[serde(default)]
    pub replace: bool,
}

/// Response body for `GET /api/version`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(not(app_crate), derive(ts_rs::TS))]
pub struct VersionInfo {
    pub version: String,
}

/// JSON body of any API error response. `conflict` is present on upload 409
/// collisions; `skipped` is present on upload 422 "no playable audio" when
/// files were skipped. Both are omitted (never `null`) otherwise.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(not(app_crate), derive(ts_rs::TS))]
pub struct ErrorBody {
    pub error: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(not(app_crate), ts(optional))]
    pub conflict: Option<Conflict>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(not(app_crate), ts(optional))]
    pub skipped: Option<Vec<Skipped>>,
}

/// Request body for `POST /api/sleevenote/pair`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(not(app_crate), derive(ts_rs::TS))]
#[serde(rename_all = "snake_case")]
pub struct SleevenotePairRequest {
    /// Optional IP (or `ip:port`) when discovery didn't find the player.
    #[serde(default)]
    #[cfg_attr(not(app_crate), ts(optional = nullable))]
    pub host: Option<String>,
    /// Optional FTP port override (defaults to discovered port or 2121).
    #[serde(default)]
    #[cfg_attr(not(app_crate), ts(optional = nullable))]
    pub ftp_port: Option<u16>,
    /// Transfer code shown on the Sleevenote screen.
    pub code: String,
}

/// Request body for `POST /api/sleevenote/sync` or `/discover`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(not(app_crate), derive(ts_rs::TS))]
#[serde(rename_all = "snake_case")]
pub struct SleevenoteSyncRequest {
    /// Optional IP (or `ip:port`) override.
    #[serde(default)]
    #[cfg_attr(not(app_crate), ts(optional = nullable))]
    pub host: Option<String>,
    /// Optional FTP port override.
    #[serde(default)]
    #[cfg_attr(not(app_crate), ts(optional = nullable))]
    pub ftp_port: Option<u16>,
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn command_json_shapes() {
        let cases = [
            (r#"{"cmd":"toggle"}"#, Command::Toggle),
            (
                r#"{"cmd":"volume","value":40}"#,
                Command::Volume(Volume::new(40)),
            ),
            (
                r#"{"cmd":"volume_delta","value":-5}"#,
                Command::VolumeDelta(-5),
            ),
            (
                r#"{"cmd":"seek_delta","value":-10}"#,
                Command::SeekDelta(-10),
            ),
            (r#"{"cmd":"mute","value":true}"#, Command::Mute(true)),
            (r#"{"cmd":"toggle_mute"}"#, Command::ToggleMute),
            (r#"{"cmd":"preset","value":2}"#, Command::Preset(2)),
        ];
        for (json, want) in cases {
            let got: Command = serde_json::from_str(json).unwrap();
            assert_eq!(got, want, "{json}");
            assert_eq!(serde_json::to_string(&want).unwrap(), json);
        }
        let loud: Command = serde_json::from_str(r#"{"cmd":"volume","value":250}"#).unwrap();
        assert_eq!(loud, Command::Volume(Volume::MAX), "clamped, not rejected");
    }

    #[test]
    fn volume_clamps() {
        assert_eq!(Volume::new(-3).get(), 0);
        assert_eq!(Volume::new(30).saturating_add(-50).get(), 0);
        assert_eq!(Volume::new(95).saturating_add(10).get(), 100);
    }

    #[test]
    fn connection_and_source_shapes() {
        assert_eq!(
            serde_json::to_value(Connection::Searching).unwrap(),
            json!({"state": "searching"})
        );
        let device = DeviceInfo {
            name: "study".into(),
            host: "10.0.0.41".parse().unwrap(),
            model: None,
            firmware: None,
            uuid: None,
        };
        assert_eq!(
            serde_json::to_value(Connection::Lost {
                device,
                error: "timed out".into()
            })
            .unwrap(),
            json!({"state": "lost", "device": {"name": "study", "host": "10.0.0.41",
                "model": null, "firmware": null, "uuid": null}, "error": "timed out"})
        );
        assert_eq!(
            serde_json::to_value(Source::LineIn).unwrap(),
            json!("line_in")
        );
        assert_eq!(
            serde_json::to_value(Source::Other("mode 77".into())).unwrap(),
            json!("mode 77")
        );
        assert_eq!(
            serde_json::from_value::<Source>(json!("usb_dac")).unwrap(),
            Source::UsbDac
        );
        assert_eq!(
            serde_json::from_value::<Source>(json!("phono")).unwrap(),
            Source::Other("phono".into())
        );
        assert_eq!(
            serde_json::to_value(Transport::Idle).unwrap(),
            json!("idle")
        );
    }

    #[test]
    fn upnp_classes() {
        assert_eq!(
            UpnpClass::parse("object.item.audioItem.musicTrack"),
            UpnpClass::Track
        );
        assert_eq!(
            UpnpClass::parse("object.item.audioItem.audioBroadcast"),
            UpnpClass::Audio
        );
        assert_eq!(
            UpnpClass::parse("object.container.album.musicAlbum"),
            UpnpClass::Album
        );
        assert_eq!(
            UpnpClass::parse("object.container.person.musicArtist"),
            UpnpClass::Artist
        );
        assert_eq!(UpnpClass::parse("object.container"), UpnpClass::Folder);
        assert_eq!(
            UpnpClass::parse("object.container.storageFolder"),
            UpnpClass::Folder
        );
        assert_eq!(
            UpnpClass::parse("object.item.imageItem.photo"),
            UpnpClass::Image
        );
        let odd = UpnpClass::parse("object.container.album.photoAlbum");
        assert_eq!(
            serde_json::to_value(&odd).unwrap(),
            json!("object.container.album.photoAlbum")
        );
        assert_eq!(
            serde_json::to_value(UpnpClass::Track).unwrap(),
            json!("track")
        );
    }

    #[test]
    fn library_contract_shapes() {
        assert_eq!(
            serde_json::to_value(ServerOrigin::Local).unwrap(),
            json!("local")
        );
        let up = UploadResult {
            albums: vec![AddedAlbum {
                artist: "A".into(),
                title: "T".into(),
                tracks: 3,
                server: "uuid:x".into(),
                id: "albums$0123456789abcdef".into(),
                replaced: false,
            }],
            skipped: vec![Skipped {
                name: "../evil".into(),
                reason: SkipReason::UnsafePath,
            }],
        };
        assert_eq!(
            serde_json::to_value(&up).unwrap(),
            json!({"albums": [{"artist": "A", "title": "T", "tracks": 3, "server": "uuid:x",
                "id": "albums$0123456789abcdef", "replaced": false}],
                "skipped": [{"name": "../evil", "reason": "unsafe_path"}]})
        );
        for (r, s) in [
            (SkipReason::UnsupportedType, "unsupported_type"),
            (SkipReason::UnsafePath, "unsafe_path"),
            (SkipReason::Unreadable, "unreadable"),
            (SkipReason::TooLarge, "too_large"),
        ] {
            assert_eq!(serde_json::to_value(r).unwrap(), json!(s));
        }
    }

    #[test]
    fn playlist_names_are_cleaned_and_bounded() {
        let name = |s: &str| PlaylistName::new(s).map(String::from);
        assert_eq!(name("  Road trip  "), Ok("Road trip".into()));
        assert_eq!(name("a\u{0}b\tc\u{1b}[31m\u{FFFF}"), Ok("abc[31m".into()));
        assert_eq!(name("\n Late \r\n"), Ok("Late".into()));
        assert_eq!(name(""), Err(NameError::Empty));
        assert_eq!(name(" \t\u{7}\u{7f} "), Err(NameError::Empty));
        assert_eq!(name(&"é".repeat(200)).map(|n| n.chars().count()), Ok(200));
        assert_eq!(name(&"é".repeat(201)), Err(NameError::TooLong));
        assert_eq!(
            name(&format!(" {} ", "x".repeat(200))).map(|n| n.len()),
            Ok(200),
            "counted after trimming"
        );
        // In a request body, a bad name is a bad body.
        assert!(serde_json::from_value::<RenamePlaylist>(json!({"name": " "})).is_err());
        let ok: NewPlaylist = serde_json::from_value(json!({"name": " Mix "})).unwrap();
        assert_eq!((ok.name.as_str(), ok.ids), ("Mix", None));
    }

    #[test]
    fn row_ids_have_one_spelling_and_are_positive() {
        assert_eq!("17".parse::<PlaylistId>().map(PlaylistId::get), Ok(17));
        for bad in [
            "",
            "0",
            "017",
            "+1",
            "-1",
            "1x",
            " 1",
            "99999999999999999999",
        ] {
            assert!(bad.parse::<PlaylistId>().is_err(), "{bad:?}");
        }
        assert!(serde_json::from_value::<EntryId>(json!(0)).is_err());
        assert!(serde_json::from_value::<EntryId>(json!(-3)).is_err());
        let e: EntryId = serde_json::from_value(json!(42)).unwrap();
        assert_eq!(serde_json::to_value(e).unwrap(), json!(42));
        assert_eq!(e.to_string().parse::<EntryId>(), Ok(e));
    }

    #[test]
    fn playlist_shapes() {
        let summary = PlaylistSummary {
            id: PlaylistId(3),
            name: PlaylistName::new("Mix").unwrap(),
            tracks: 2,
            duration_ms: 40_000,
            updated_at: 1_763_000_000,
            server: "uuid:x".into(),
            object_id: "playlists$3".into(),
        };
        let p = Playlist {
            summary: summary.clone(),
            entries: vec![PlaylistEntry {
                entry: EntryId(9),
                object_id: "playlists$3$9".into(),
                title: "Gone".into(),
                artist: None,
                album: None,
                duration_ms: None,
                art_url: None,
                available: false,
            }],
        };
        assert_eq!(
            serde_json::to_value(&p).unwrap(),
            json!({"id": 3, "name": "Mix", "tracks": 2, "duration_ms": 40000,
                "updated_at": 1763000000u64, "server": "uuid:x", "object_id": "playlists$3",
                "entries": [{"entry": 9, "object_id": "playlists$3$9", "title": "Gone",
                    "artist": null, "album": null, "duration_ms": null, "art_url": null,
                    "available": false}]})
        );
        let back: Playlist = serde_json::from_value(serde_json::to_value(&p).unwrap()).unwrap();
        assert_eq!(back, p);
        assert_eq!(
            serde_json::to_value(PlaylistList {
                writable: true,
                playlists: vec![summary]
            })
            .unwrap()["playlists"][0]["object_id"],
            json!("playlists$3")
        );
    }

    #[test]
    fn quality_display() {
        let q = Quality {
            sample_rate_hz: 44_100,
            bit_depth: Some(16),
            bitrate_kbps: Some(320),
        };
        assert_eq!(q.to_string(), "44.1 kHz · 16 bit · 320 kbps");
        let q = Quality {
            sample_rate_hz: 192_000,
            bit_depth: Some(24),
            bitrate_kbps: None,
        };
        assert_eq!(q.to_string(), "192 kHz · 24 bit");
    }

    #[test]
    fn selectors() {
        assert_eq!(
            "10.0.0.41".parse(),
            Ok(DeviceSelector::Ip("10.0.0.41".parse().unwrap()))
        );
        assert_eq!(
            "127.0.0.1:9".parse(),
            Ok(DeviceSelector::Addr("127.0.0.1:9".parse().unwrap()))
        );
        assert_eq!(
            "someone's room".parse(),
            Ok(DeviceSelector::Name("someone's room".into()))
        );
        assert!("  ".parse::<DeviceSelector>().is_err());
    }

    #[test]
    fn hosts_are_typed_but_strings_in_json() {
        let v4: Host = "127.0.0.1:9".parse().unwrap();
        assert_eq!((v4.ip, v4.port), ("127.0.0.1".parse().unwrap(), Some(9)));
        let v6: Host = "[fe80::1]:80".parse().unwrap();
        assert_eq!(v6.authority(), "[fe80::1]:80");
        let bare: Host = "fe80::1".parse().unwrap();
        assert_eq!(bare.authority(), "[fe80::1]", "bracketed for a URL");
        assert_eq!(bare.with_port(8200).authority(), "[fe80::1]:8200");
        assert_eq!("[fe80::1]".parse::<Host>().unwrap(), bare);
        assert!("bedroom".parse::<Host>().is_err());
        for s in ["10.0.0.41", "127.0.0.1:5000", "fe80::1", "[fe80::1]:80"] {
            let h: Host = s.parse().unwrap();
            assert_eq!(serde_json::to_value(&h).unwrap(), json!(s));
            assert_eq!(serde_json::from_value::<Host>(json!(s)).unwrap(), h);
        }
        assert!(serde_json::from_value::<Host>(json!("nas.local")).is_err());
        let plain: Host = "10.0.0.41".parse().unwrap();
        assert!(plain.same_device(&"10.0.0.41:443".parse().unwrap()));
        assert!(!v4.same_device(&"127.0.0.1:10".parse().unwrap()));
        assert_eq!(
            DeviceSelector::from(&v4),
            DeviceSelector::Addr("127.0.0.1:9".parse().unwrap())
        );
        assert_eq!(DeviceSelector::from(&plain), DeviceSelector::Ip(plain.ip));
    }

    #[test]
    fn error_body_omits_absent_fields() {
        let plain = ErrorBody {
            error: "nope".into(),
            conflict: None,
            skipped: None,
        };
        assert_eq!(
            serde_json::to_value(&plain).unwrap(),
            json!({"error": "nope"})
        );

        let with_conflict = ErrorBody {
            error: "exists".into(),
            conflict: Some(Conflict {
                artist: "A".into(),
                title: "B".into(),
                track: None,
            }),
            skipped: None,
        };
        assert_eq!(
            serde_json::to_value(&with_conflict).unwrap(),
            json!({"error": "exists", "conflict": {"artist": "A", "title": "B", "track": null}})
        );

        let with_skipped = ErrorBody {
            error: "empty".into(),
            conflict: None,
            skipped: Some(vec![Skipped {
                name: "a.pdf".into(),
                reason: SkipReason::UnsupportedType,
            }]),
        };
        assert_eq!(
            serde_json::to_value(&with_skipped).unwrap(),
            json!({"error": "empty", "skipped": [{"name": "a.pdf", "reason": "unsupported_type"}]})
        );
    }
}
