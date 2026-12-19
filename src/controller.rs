//! The one owner of the device connection. Front ends (TUI, web) hold a
//! cloneable [`Controller`] and never touch `wiim`/`upnp` themselves.
//!
//! Two background tasks run per controller, each restarted if it panics: a
//! poll loop (~1 s) that turns device state into a [`Snapshot`] on a `watch`
//! channel and drives the local play queue, and an SSDP loop that keeps the
//! lists of WiiMs and media servers fresh.
//!
//! Each connected device is a session ([`Device`]) holding everything that
//! belongs to that connection: its play queue, its optimistic values, and a
//! write lock that every write to it (a whole SOAP pair included) holds, so
//! rapid presses reach the device in the order they were made. Nothing a
//! stale session does can leak into the next one.
//!
//! Safety rules: the only device that ever receives a write (a
//! `setPlayerCmd`, a SOAP `Play`, …) is the one currently installed, and only
//! in response to a front-end call or the queue that call started on that
//! same device. Once a device has been connected (or selected, pinned, or
//! remembered), only that same device is ever reconnected to, wherever it
//! has moved, until the user selects another. Polls don't say who answered
//! them, so while connected, any sign that something else may answer at the
//! device's address (a failed poll, another UDN heard there) makes every
//! poll and write ask first, until the device answers a question asked
//! after that sign; something else answering there ends the session before
//! it is polled or written to. Discovery is passive: M-SEARCH plus
//! read-only GETs.

use std::any::Any;
use std::collections::{HashMap, HashSet};
use std::hash::{DefaultHasher, Hash, Hasher};
use std::net::{IpAddr, SocketAddr};
use std::path::PathBuf;
use std::sync::atomic::{AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, RwLock};
use std::time::{Duration, Instant};

use futures_util::stream::{self, StreamExt};
use reqwest::Url;
use serde::{Deserialize, Serialize};
use tokio::sync::{Notify, watch};
use tracing::{debug, error, info, warn};

use crate::library::AlbumKey;
use crate::mediaserver::{LocalError, LocalServer};
use crate::model::{
    BrowseEntry, Command, Connection, DeviceInfo, DeviceSelector, Host, MediaServer, ObjectId,
    PlayerState, Preset, QueueInfo, ServerId, ServerOrigin, Snapshot, Source, Transport, Volume,
};
use crate::sleevenote::SleevenoteSync;
use crate::upnp::{self, Description, DidlObject, PositionInfo, Service, Track, UpnpError};
use crate::wiim::{DeviceCmd, MetaInfo, PlayerStatus, WiimClient, WiimError, percent_decode};

/// A stop within this much of the track's end is the track finishing, not
/// someone pressing stop.
const END_SLACK_MS: u64 = 5_000;
/// How long an optimistic value overrides what polls report.
const HOLD: Duration = Duration::from_secs(2);
/// Consecutive failed polls before the device is dropped and reconnected.
const DROP_AFTER: u32 = 10;
const SSDP_WAIT: Duration = Duration::from_secs(3);
/// Maximum concurrent UPnP description GETs / root browses per discovery round.
const DISCOVERY_CONCURRENCY: usize = 16;
/// Discovery cadence while no WiiM is connected, and once one is.
const SEARCH_EVERY: Duration = Duration::from_secs(10);
const REFRESH_EVERY: Duration = Duration::from_secs(60);
/// A server whose root couldn't be browsed is asked again after this.
const MUSIC_ROOT_RETRY: Duration = REFRESH_EVERY;
/// Album art bigger than this is not album art.
const ART_MAX_BYTES: usize = 5 * 1024 * 1024;
/// Art URLs remembered per generation (two are kept): more than one full
/// browse of a container ([`upnp::MAX_CHILDREN`]) shows.
const ART_GENERATION: usize = 4096;
/// A panicked background task waits this long before it restarts, so a
/// panic on every round can't spin.
const RESTART_AFTER: Duration = Duration::from_secs(1);
/// LinkPlay firmware serves the renderer's `description.xml` on one of these
/// (it moved between releases), and its USB library (MiniDLNA) on this.
const RENDERER_PORTS: [u16; 2] = [49152, 59152];
const LIBRARY_PORT: u16 = 8200;

#[derive(Debug, thiserror::Error)]
pub enum ControlError {
    #[error("no WiiM connected")]
    NoDevice,
    #[error("no WiiM {0} found")]
    UnknownDevice(String),
    /// Something else answers where the device was expected (a DHCP lease
    /// moved it): never control a speaker that wasn't asked for.
    #[error("{host} is {found:?} now, not {expected:?}")]
    WrongDevice {
        host: Host,
        expected: String,
        found: String,
    },
    /// Another `select_device` started after this one and wins.
    #[error("superseded by a newer device selection")]
    Superseded,
    /// A write meant for the device at `expected` found `current` connected
    /// by the time it would have gone out (the user switched, here or in
    /// another front end): nothing was sent. An absolute volume worked out
    /// for one speaker must never land on another.
    #[error("the device changed (now {current}) before this reached {expected}; nothing was sent")]
    DeviceChanged { expected: Host, current: Host },
    #[error("unknown media server `{0}`")]
    UnknownServer(ServerId),
    #[error("no such object `{0}`")]
    NoSuchObject(ObjectId),
    #[error("{0}")]
    NotPlayable(String),
    #[error("art: {0}")]
    Art(#[from] ArtError),
    #[error(transparent)]
    Device(#[from] WiimError),
    #[error(transparent)]
    Upnp(#[from] UpnpError),
}

/// Why `/api/art` won't hand over an image.
#[derive(Debug, thiserror::Error)]
pub enum ArtError {
    /// Only art URLs the controller itself has shown a front end are
    /// served: `/api/art` is never a general-purpose fetcher.
    #[error("not an art URL nems has shown")]
    NotShown,
    /// The device's own API, which a GET can drive.
    #[error("not an art URL")]
    NotArt,
    #[error("{0}")]
    BadUrl(&'static str),
    #[error("larger than {ART_MAX_BYTES} bytes")]
    TooLarge,
    /// Not JPEG/PNG/GIF/WebP/BMP: nothing scriptable (SVG) is ever served
    /// from our origin.
    #[error("not a raster image")]
    NotRaster,
    #[error("timed out")]
    Timeout,
    #[error("HTTP {0}")]
    Status(u16),
    #[error("{0}")]
    Fetch(String),
}

pub type Result<T> = std::result::Result<T, ControlError>;

impl From<LocalError> for ControlError {
    fn from(e: LocalError) -> Self {
        match e {
            LocalError::NoSuchObject(id) => Self::NoSuchObject(id),
            LocalError::NotPlayable(msg) => Self::NotPlayable(msg),
        }
    }
}

#[derive(Debug, Clone)]
pub struct Config {
    /// Pin the WiiM (`--host`). `None`: the last one selected, else the
    /// first discovered.
    pub host: Option<DeviceSelector>,
    /// Description URLs of media servers (or WiiMs) to use in addition to
    /// SSDP finds, for networks where multicast doesn't get through.
    pub media_servers: Vec<String>,
    pub web_url: Option<String>,
    pub poll_interval: Duration,
    pub discovery: Discovery,
    /// Where a WiiM serves its UPnP side, for when discovery hasn't said.
    pub ports: DevicePorts,
    /// Where the last-selected device is remembered. `None`: not at all.
    pub state_file: Option<PathBuf>,
    /// After sending a queued track, ignore what the renderer reports for
    /// this long: it passes through stopped/loading, and may still report
    /// the previous track, while it fetches.
    pub track_grace: Duration,
    /// Forget a server or WiiM that has stopped answering SSDP for this
    /// long (the connected WiiM's own library excepted).
    pub seen_ttl: Duration,
    /// A description nothing vouches for (a `media_servers` URL, or an SSDP
    /// answer without a USN) is read again once it is this old, so a device
    /// renamed or replaced there shows up without a restart. One that
    /// doesn't answer keeps what it said last, until the next try this long
    /// after. SSDP answers with a USN are read again when the USN changes.
    pub reread_after: Duration,
    /// This nems's own library, served on the web port. `None`: no web
    /// server, or tests that don't want one.
    pub local: Option<Arc<LocalServer>>,
    /// Opt-in Sleevenote two-way sync (`--sleevenote` / `NEMS_SLEEVENOTE`).
    pub sleevenote: SleevenoteConfig,
    /// Per-request timeout for WiiM HTTP API calls (default [`crate::wiim::TIMEOUT`]).
    pub wiim_timeout: Duration,
    /// How long `/api/art` waits for an image it proxies, body and all
    /// (default 8 s): past that the browser gets a 504, not a cover that
    /// never loads.
    pub art_timeout: Duration,
}

/// Whether Sleevenote two-way sync is enabled.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub enum SleevenoteConfig {
    /// Disabled (default): no `/api/sleevenote*` routes are mounted.
    #[default]
    Off,
    /// Enabled, with an optional fixed IP / `ip:port` and its own UDP `:9999`
    /// discovery switch (independent of UPnP/SSDP [`Discovery`]).
    On {
        host: Option<String>,
        discover: bool,
    },
}

impl std::str::FromStr for SleevenoteConfig {
    type Err = String;

    fn from_str(s: &str) -> std::result::Result<Self, Self::Err> {
        let trimmed = s.trim();
        match trimmed.to_ascii_lowercase().as_str() {
            "" | "0" | "false" | "f" | "no" | "n" | "off" => Ok(Self::Off),
            "1" | "true" | "t" | "yes" | "y" | "on" => Ok(Self::On {
                host: None,
                discover: true,
            }),
            _ => {
                crate::sleevenote::parse_host_override(trimmed).map_err(|e| e.message())?;
                Ok(Self::On {
                    host: Some(trimmed.to_string()),
                    discover: true,
                })
            }
        }
    }
}

/// Whether to M-SEARCH the network.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Discovery {
    Ssdp,
    /// Only `Config::media_servers` and an explicit `host` (tests).
    Off,
    /// M-SEARCH `addr` alone, listening `wait` for answers: the tests' seam
    /// into SSDP discovery, aimed at a responder on loopback (which is then
    /// asked from loopback, so a test never searches the LAN).
    At {
        addr: SocketAddr,
        wait: Duration,
    },
}

/// Where a WiiM serves what.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DevicePorts {
    /// Real LinkPlay firmware: the HTTP API on 443 (or 80), the renderer's
    /// `description.xml` on 49152 or 59152, the USB library on 8200.
    LinkPlay,
    /// Everything on the API's own `ip:port`, as the tests' fake WiiM serves
    /// it, so a test never probes a real device's ports.
    Single,
}

impl DevicePorts {
    /// The HTTP API of the WiiM whose renderer description is at `desc`.
    fn api_host(self, desc: SocketAddr) -> Host {
        match self {
            Self::LinkPlay => Host::from(desc.ip()),
            Self::Single => Host::from(desc),
        }
    }

    fn renderer_urls(self, host: &Host) -> Vec<String> {
        match self {
            Self::LinkPlay => ["http", "https"]
                .iter()
                .flat_map(|scheme| {
                    RENDERER_PORTS.iter().map(move |port| {
                        format!(
                            "{scheme}://{}/description.xml",
                            host.with_port(*port).authority()
                        )
                    })
                })
                .collect(),
            Self::Single => vec![format!("http://{}/description.xml", host.authority())],
        }
    }

    fn library_url(self, host: &Host) -> String {
        match self {
            Self::LinkPlay => format!(
                "http://{}/rootDesc.xml",
                host.with_port(LIBRARY_PORT).authority()
            ),
            Self::Single => format!("http://{}/rootDesc.xml", host.authority()),
        }
    }
}

impl Default for Config {
    fn default() -> Self {
        Self {
            host: None,
            media_servers: Vec::new(),
            web_url: None,
            poll_interval: Duration::from_secs(1),
            discovery: Discovery::Ssdp,
            ports: DevicePorts::LinkPlay,
            state_file: None,
            track_grace: Duration::from_secs(6),
            seen_ttl: Duration::from_secs(300),
            reread_after: Duration::from_secs(300),
            local: None,
            sleevenote: SleevenoteConfig::Off,
            wiim_timeout: crate::wiim::TIMEOUT,
            art_timeout: Duration::from_secs(8),
        }
    }
}

/// The last device chosen with `select_device`, kept across runs.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
struct SavedState {
    device: Option<SavedDevice>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct SavedDevice {
    host: Host,
    name: String,
    uuid: Option<String>,
}

/// An album-art answer: bytes we fetched, somewhere to send the browser, or
/// a cover in our own library (served from disk, whatever its size).
#[derive(Debug)]
pub enum Art {
    Image {
        content_type: &'static str,
        bytes: Vec<u8>,
    },
    Redirect(String),
    Local(AlbumKey),
}

/// Where a server's objects come from.
enum Backend {
    /// A ContentDirectory on the LAN, over SOAP.
    Lan(Service),
    /// Our own library, in-process.
    Local(Arc<LocalServer>),
}

/// Cloneable handle; all clones drive the same device.
#[derive(Clone)]
pub struct Controller {
    inner: Arc<Inner>,
}

struct Inner {
    cfg: Config,
    /// For media servers: ordinary TLS policy, unlike the device's client.
    http: reqwest::Client,
    /// Fetches art from known LAN hosts only (WiiMs serve their own over
    /// self-signed https), never following redirects off them.
    art_http: reqwest::Client,
    tx: watch::Sender<Snapshot>,
    slot: RwLock<Slot>,
    servers: RwLock<HashMap<ServerId, ServerEntry>>,
    /// LinkPlay renderers seen by discovery, in the order first seen.
    found: RwLock<Vec<Found>>,
    /// Descriptions by LOCATION, with the UDN SSDP said was there, so a
    /// discovery round doesn't refetch them (unless someone else answers).
    described: Mutex<HashMap<String, Described>>,
    /// A hash of the server and device lists as last announced through
    /// `Snapshot::discovery`.
    announced: Mutex<Option<u64>>,
    art: Mutex<ArtLedger>,
    connect_failures: AtomicU32,
    /// Where the background discovery loop is in its cooldown.
    discovery_schedule: Mutex<DiscoverySchedule>,
    wake_poll: Notify,
    wake_discovery: Notify,
    sleevenote: Option<SleevenoteSync>,
}

/// The connected device, and what to connect to when there is none.
#[derive(Debug, Clone, Copy, Default)]
enum DiscoverySchedule {
    /// Background discovery loop is not running (`Controller::new`).
    #[default]
    Idle,
    /// A discovery round is currently in flight.
    Running,
    /// Waiting until the next discovery round.
    Waiting(Instant),
}

struct Slot {
    device: Option<Arc<Device>>,
    target: Target,
    /// Bumped by every `select_device`: a connect begun under an older one
    /// never installs its device over the user's newer choice.
    generation: u64,
    /// `select_device` calls still connecting. Meanwhile the poll loop
    /// doesn't reconnect: the user is switching away from what it would
    /// reconnect to.
    selecting: u32,
}

/// Counts a `select_device` as in progress for as long as it lives.
struct Selecting<'a> {
    ctrl: &'a Controller,
}

impl Drop for Selecting<'_> {
    fn drop(&mut self) {
        self.ctrl.inner.slot.write().unwrap().selecting -= 1;
        // Whatever happened, the poll loop has something to do now.
        self.ctrl.inner.wake_poll.notify_one();
    }
}

/// What the controller (re)connects to while no device is installed.
#[derive(Debug, Clone)]
enum Target {
    /// Nothing chosen or remembered: the first WiiM discovery finds.
    FirstFound,
    /// `--host <ip>`: whatever WiiM answers there.
    Address(Host),
    /// `--host <name>`: the WiiM by that name, once discovery finds it.
    Named(String),
    /// This device and no other, wherever it is now: the one connected,
    /// selected or remembered.
    Known(Identity),
}

/// Which device we mean, independent of where it is.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Identity {
    name: String,
    /// [`norm_uuid`]-normalized; empty when unknown. A `getStatusEx` uuid is
    /// a prefix of the device's UDN on every LinkPlay firmware seen (WiiM
    /// 5.2 and LinkPlay 4.6 alike), so either kind compares to the other.
    uuid: String,
    /// Where it was last.
    host: Host,
}

impl Identity {
    fn of(info: &DeviceInfo) -> Self {
        Self {
            name: info.name.clone(),
            uuid: info.uuid.as_deref().map(norm_uuid).unwrap_or_default(),
            host: info.host.clone(),
        }
    }

    fn from_saved(saved: SavedDevice) -> Self {
        Self {
            name: saved.name,
            uuid: saved.uuid.as_deref().map(norm_uuid).unwrap_or_default(),
            host: saved.host,
        }
    }

    fn from_found(f: &Found) -> Self {
        Self {
            name: f.desc.friendly_name.clone(),
            uuid: f.uuid(),
            host: f.host.clone(),
        }
    }

    /// Whether a device describing itself as `uuid`/`name` is this one: the
    /// uuids decide when both are known, else the names.
    fn is(&self, uuid: &str, name: &str) -> bool {
        if !self.uuid.is_empty() && !uuid.is_empty() {
            self.uuid.starts_with(uuid) || uuid.starts_with(&self.uuid)
        } else {
            self.name.trim().eq_ignore_ascii_case(name.trim())
        }
    }

    fn is_info(&self, info: &DeviceInfo) -> bool {
        let uuid = info.uuid.as_deref().map(norm_uuid).unwrap_or_default();
        self.is(&uuid, &info.name)
    }

    fn is_found(&self, f: &Found) -> bool {
        self.is(&f.uuid(), &f.desc.friendly_name)
    }
}

/// What a device at a candidate address must say it is.
#[derive(Debug, Clone)]
enum Expect {
    Anything,
    Named(String),
    Device(Identity),
}

impl Expect {
    fn check(&self, host: &Host, info: &DeviceInfo) -> Result<()> {
        let (ok, expected) = match self {
            Self::Anything => return Ok(()),
            Self::Named(name) => (
                info.name.trim().eq_ignore_ascii_case(name.trim()),
                name.clone(),
            ),
            Self::Device(id) => (id.is_info(info), id.name.clone()),
        };
        if ok {
            Ok(())
        } else {
            Err(ControlError::WrongDevice {
                host: host.clone(),
                expected,
                found: info.name.clone(),
            })
        }
    }
}

/// Somewhere to try connecting.
struct Candidate {
    host: Host,
    desc: Option<Description>,
    expect: Expect,
}

/// Why a connect may install its device.
#[derive(Debug, Clone, Copy)]
enum Claim {
    /// The poll loop (re)connecting: only into an empty slot, only if no
    /// selection started since it did, and none is still connecting.
    Reconnect { generation: u64 },
    /// `select_device`: unless a newer selection started since.
    Select { generation: u64 },
}

#[must_use]
enum Install {
    Done,
    Superseded,
}

/// One connected device: a session. Everything that belongs to this
/// connection lives here, so a poll or command still running against an
/// old session can't touch the new one.
struct Device {
    client: WiimClient,
    info: DeviceInfo,
    avt: Option<Service>,
    /// The device's own USB library, if it serves one.
    library: Option<Library>,
    /// Held across every write, a SOAP pair included; the count goes up on
    /// each one. A poll that saw it change (or locked) read the device
    /// around a write, so what it read can't move the queue.
    writes: tokio::sync::Mutex<u64>,
    state: Mutex<Session>,
    poll_failures: AtomicU32,
    /// Times discovery heard another device answer at this one's address
    /// (polls carry nothing that says who answered them), and how many of
    /// those this device's own answer has settled since. Counted, not
    /// flagged: an answer settles only what was heard before it was asked
    /// for, so a sighting from while it was on its way, or a question that
    /// went unanswered, leaves the next poll or write to ask again.
    heard_other: AtomicU64,
    settled: AtomicU64,
}

struct Session {
    playback: Playback,
    pending: Pending,
}

/// Proof that a device's write lock is held (taking it counted a write).
struct Writing<'a> {
    _count: tokio::sync::MutexGuard<'a, u64>,
}

struct Library {
    id: ServerId,
    name: String,
    host: Host,
    cd: Service,
}

impl Device {
    fn new(
        client: WiimClient,
        info: DeviceInfo,
        avt: Option<Service>,
        library: Option<Library>,
    ) -> Self {
        Self {
            client,
            info,
            avt,
            library,
            writes: tokio::sync::Mutex::new(0),
            state: Mutex::new(Session {
                playback: Playback::Idle,
                pending: Pending::default(),
            }),
            poll_failures: AtomicU32::new(0),
            heard_other: AtomicU64::new(0),
            settled: AtomicU64::new(0),
        }
    }

    /// Whether something else may answer at this device's address now: a
    /// poll failed since the last good one (whatever stopped answering may
    /// have been replaced there), or discovery heard another device there
    /// that no answer from this one has settled.
    fn in_doubt(&self) -> bool {
        self.poll_failures.load(Ordering::Relaxed) > 0
            || self.heard_other.load(Ordering::Relaxed) > self.settled.load(Ordering::Relaxed)
    }

    async fn write(&self) -> Writing<'_> {
        let mut count = self.writes.lock().await;
        *count += 1;
        Writing { _count: count }
    }

    /// The write lock, unless something was written since `count`.
    async fn write_after(&self, count: u64) -> Option<Writing<'_>> {
        let mut now = self.writes.lock().await;
        if *now != count {
            return None;
        }
        *now += 1;
        Some(Writing { _count: now })
    }

    /// The write count, or `None` while a write is in flight.
    fn quiet_count(&self) -> Option<u64> {
        self.writes.try_lock().ok().map(|count| *count)
    }
}

struct ServerEntry {
    name: String,
    host: Host,
    cd: Service,
    last_seen: Instant,
    origin: Origin,
    music_root: MusicRoot,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Origin {
    /// By SSDP, or as a connected WiiM's own library: forgotten once it
    /// hasn't been seen for `seen_ttl`, except while that WiiM is connected.
    Seen,
    /// From `Config::media_servers`: kept even when SSDP doesn't see it.
    Configured,
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum MusicRoot {
    Unresolved,
    /// The root couldn't be browsed; try again after this.
    Failed {
        retry_at: Instant,
    },
    Known(Option<ObjectId>),
}

#[derive(Clone)]
struct Found {
    /// Where its HTTP API is.
    host: Host,
    desc: Description,
    last_seen: Instant,
}

impl Found {
    fn uuid(&self) -> String {
        norm_uuid(&self.desc.udn)
    }

    fn info(&self) -> DeviceInfo {
        DeviceInfo {
            name: self.desc.friendly_name.clone(),
            host: self.host.clone(),
            model: Some(self.desc.model_name.clone()).filter(|m| !m.is_empty()),
            firmware: None,
            uuid: Some(self.desc.udn.trim_start_matches("uuid:").to_string())
                .filter(|u| !u.is_empty()),
        }
    }
}

struct Described {
    /// The UDN SSDP gave with this LOCATION, when it did.
    heard: Option<String>,
    desc: Description,
    /// When it was last read, or last tried and kept because the read
    /// failed.
    read_at: Instant,
}

/// One LOCATION to look at in a discovery round.
struct Sighting {
    location: String,
    origin: Origin,
    udn: Option<String>,
}

/// Art URLs shown to a front end (in snapshots, browse results, presets):
/// the only ones `/api/art` serves. Two generations keep it bounded while
/// what was shown recently stays.
#[derive(Default)]
struct ArtLedger {
    current: HashSet<String>,
    previous: HashSet<String>,
}

impl ArtLedger {
    fn note(&mut self, url: &str) {
        if self.current.contains(url) {
            return;
        }
        if self.current.len() >= ART_GENERATION {
            self.previous = std::mem::take(&mut self.current);
        }
        self.current.insert(url.to_string());
    }

    fn shown(&mut self, url: &str) -> bool {
        if self.current.contains(url) {
            return true;
        }
        if self.previous.remove(url) {
            self.note(url); // still in use: keep it
            return true;
        }
        false
    }
}

/// What the controller is doing with the device's playback.
enum Playback {
    /// Nothing we started.
    Idle,
    /// Our local queue is playing (or holding) on the device.
    Queue(QueueState),
    /// Something else took over (a preset, another app).
    External,
}

struct QueueState {
    title: Option<String>,
    items: Vec<Track>,
    index: usize,
    started: Instant,
    track: TrackState,
}

enum TrackState {
    /// Sent to the device; not seen playing yet.
    Sent,
    /// Seen playing. What the device reported for it then is how we notice
    /// something else replacing it.
    Playing {
        observed_title: Option<String>,
        observed_source: Source,
        last_pos_ms: u64,
        /// As far as anyone said while it played. A stopped renderer
        /// reports 0, so it has to be remembered from before.
        duration_ms: Option<u64>,
    },
    /// Stopped by the user, or mid-track by someone else, or ended without
    /// a known length: don't advance.
    Halted,
}

/// What one quiet poll makes of the queue.
enum Verdict {
    Stay,
    Advance(usize),
    Finished,
    /// Something else is playing now.
    Replaced,
}

/// What one poll tells about the device's playback.
struct Observation {
    transport: Transport,
    title: Option<String>,
    source: Source,
    position_ms: u64,
    duration_ms: u64,
    witness: Witness,
}

/// What one poll can tell about which track the device is playing.
enum Witness {
    /// The device has AVTransport; `None` when this read of it failed.
    AvTransport(Option<PositionInfo>),
    /// No AVTransport: only the HTTP API's title and source.
    HttpOnly,
}

impl QueueState {
    fn current(&self) -> &Track {
        &self.items[self.index]
    }

    fn info(&self) -> QueueInfo {
        QueueInfo {
            index: self.index,
            len: self.items.len(),
            title: self.title.clone(),
        }
    }

    /// Fold one poll (that no write overlapped) into the queue's
    /// bookkeeping, and decide whether it moves on (the track ended), stays,
    /// or is dropped (something else is playing).
    fn observe(&mut self, obs: &Observation, grace: Duration) -> Verdict {
        // Just sent: the renderer passes through stopped/loading and may
        // still report the previous track. Nothing it says is about ours yet.
        if self.started.elapsed() < grace {
            return Verdict::Stay;
        }

        // AVTransport's TrackURI says directly whether it's ours (and when
        // that read fails, there's no verdict this time); without
        // AVTransport, a change of source or of the title the device itself
        // reported for our track does. Only a renderer holding a track says
        // which: a stopped WiiM reports the placeholder `THIRD-DLNA` (seen
        // live, after a Stop and at idle), which is no one's track.
        let holding = match obs.transport {
            Transport::Playing | Transport::Paused => true,
            Transport::Stopped | Transport::Loading | Transport::Idle | Transport::Unknown => false,
        };
        let reported = match &obs.witness {
            Witness::AvTransport(Some(PositionInfo {
                track_uri: Some(uri),
                ..
            })) if holding => Some(uri),
            Witness::AvTransport(Some(PositionInfo { .. }) | None) | Witness::HttpOnly => None,
        };
        let uri_is_ours = reported.map(|uri| same_uri(uri, &self.current().res.url));
        let replaced = match &obs.witness {
            Witness::AvTransport(_) => uri_is_ours == Some(false),
            Witness::HttpOnly => match &self.track {
                TrackState::Playing {
                    observed_title,
                    observed_source,
                    ..
                } => {
                    obs.transport == Transport::Playing
                        && (obs.source != *observed_source
                            || (observed_title.is_some()
                                && obs.title.is_some()
                                && obs.title != *observed_title))
                }
                TrackState::Sent | TrackState::Halted => false,
            },
        };
        if replaced {
            return Verdict::Replaced;
        }

        match obs.transport {
            Transport::Playing => {
                // A held queue resumes only through us (start_track), or when
                // the renderer is provably playing our track again.
                let live = match self.track {
                    TrackState::Sent | TrackState::Playing { .. } => true,
                    TrackState::Halted => uri_is_ours == Some(true),
                };
                if live {
                    let polled = (obs.duration_ms > 0).then_some(obs.duration_ms);
                    let known = self.current().res.duration_ms.or(polled);
                    match &mut self.track {
                        TrackState::Playing {
                            last_pos_ms,
                            duration_ms,
                            ..
                        } => {
                            *last_pos_ms = obs.position_ms;
                            *duration_ms = known.or(*duration_ms);
                        }
                        TrackState::Sent | TrackState::Halted => {
                            self.track = TrackState::Playing {
                                observed_title: obs.title.clone(),
                                observed_source: obs.source.clone(),
                                last_pos_ms: obs.position_ms,
                                duration_ms: known,
                            };
                        }
                    }
                }
                Verdict::Stay
            }
            Transport::Stopped | Transport::Idle => match self.track {
                TrackState::Playing {
                    last_pos_ms,
                    duration_ms,
                    ..
                } => {
                    if !finished(last_pos_ms, duration_ms) {
                        // Stopped mid-track by someone else, or we can't
                        // tell: hold, don't skip.
                        self.track = TrackState::Halted;
                        Verdict::Stay
                    } else if self.index + 1 < self.items.len() {
                        Verdict::Advance(self.index + 1)
                    } else {
                        Verdict::Finished
                    }
                }
                TrackState::Sent | TrackState::Halted => Verdict::Stay,
            },
            Transport::Paused | Transport::Loading | Transport::Unknown => Verdict::Stay,
        }
    }
}

/// Whether a track that stopped at `last_pos_ms` played to its end. An
/// unknown length is never finished: better to hold than to start music.
fn finished(last_pos_ms: u64, duration_ms: Option<u64>) -> bool {
    duration_ms.is_some_and(|d| d > 0 && last_pos_ms.saturating_add(END_SLACK_MS) >= d)
}

impl Playback {
    fn queue(&self) -> Option<&QueueState> {
        match self {
            Self::Queue(q) => Some(q),
            Self::Idle | Self::External => None,
        }
    }

    fn queue_mut(&mut self) -> Option<&mut QueueState> {
        match self {
            Self::Queue(q) => Some(q),
            Self::Idle | Self::External => None,
        }
    }
}

/// What a poll leaves to do once it has published.
enum Decision {
    Nothing,
    /// Start `index`, unless anything was written after write `count`.
    Advance {
        count: u64,
        index: usize,
    },
}

/// Values we've told the device to take, shown until a poll confirms them or
/// they expire — so a volume slider doesn't snap back between a command and
/// the device applying it.
#[derive(Default)]
struct Pending {
    volume: Option<(Volume, Instant)>,
    muted: Option<(bool, Instant)>,
    transport: Option<(Transport, Instant)>,
    position_ms: Option<(u64, Instant)>,
}

impl Pending {
    fn apply(&mut self, p: &mut PlayerState) {
        fn hold<T: Copy>(
            slot: &mut Option<(T, Instant)>,
            polled: &mut T,
            confirmed: impl Fn(T, T) -> bool,
        ) {
            if let Some((want, at)) = *slot {
                if at.elapsed() > HOLD || confirmed(want, *polled) {
                    *slot = None;
                } else {
                    *polled = want;
                }
            }
        }
        hold(&mut self.volume, &mut p.volume, |a, b| a == b);
        hold(&mut self.muted, &mut p.muted, |a, b| a == b);
        // We show "loading" while a track is fetched; the device may skip
        // straight to playing without ever saying so.
        hold(&mut self.transport, &mut p.transport, |want, got| {
            want == got || (want == Transport::Loading && got == Transport::Playing)
        });
        hold(&mut self.position_ms, &mut p.position_ms, |a, b| {
            a.abs_diff(b) < 3_000
        });
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Step {
    Forward,
    Back,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Resume {
    Play,
    Toggle,
}

impl Controller {
    /// Build a controller and start its background tasks on the current
    /// tokio runtime.
    pub fn start(cfg: Config) -> Self {
        let ctrl = Self::new(cfg);
        let poll = ctrl.clone();
        supervise("poll", RESTART_AFTER, move || poll.clone().run_poll());
        let disc = ctrl.clone();
        supervise("discovery", RESTART_AFTER, move || {
            disc.clone().run_discovery()
        });
        ctrl
    }

    /// A controller with no background tasks; drive it with [`Self::tick`]
    /// and [`Self::discover_once`]. For tests.
    pub fn new(cfg: Config) -> Self {
        let saved: SavedState = cfg
            .state_file
            .as_deref()
            .and_then(|p| std::fs::read(p).ok())
            .and_then(|b| serde_json::from_slice(&b).ok())
            .unwrap_or_default();
        let target = match (&cfg.host, saved.device) {
            (Some(DeviceSelector::Ip(ip)), _) => Target::Address(Host::from(*ip)),
            (Some(DeviceSelector::Addr(addr)), _) => Target::Address(Host::from(*addr)),
            (Some(DeviceSelector::Name(name)), _) => Target::Named(name.clone()),
            (None, Some(saved)) => Target::Known(Identity::from_saved(saved)),
            (None, None) => Target::FirstFound,
        };
        let (tx, _) = watch::channel(Snapshot {
            web_url: cfg.web_url.clone(),
            ..Default::default()
        });
        let http = crate::http_client_builder()
            .timeout(Duration::from_secs(8))
            .connect_timeout(crate::DEFAULT_TIMEOUT)
            .build()
            .expect("reqwest client");
        let art_http = crate::http_client_builder()
            .danger_accept_invalid_certs(true)
            .redirect(reqwest::redirect::Policy::none())
            .timeout(cfg.art_timeout)
            .connect_timeout(crate::DEFAULT_TIMEOUT.min(cfg.art_timeout))
            .build()
            .expect("reqwest client");
        let sleevenote = match &cfg.sleevenote {
            SleevenoteConfig::Off => None,
            SleevenoteConfig::On { host, discover } => Some(SleevenoteSync::new(
                cfg.local.clone(),
                host.clone(),
                *discover,
            )),
        };
        Self {
            inner: Arc::new(Inner {
                cfg,
                http,
                art_http,
                tx,
                slot: RwLock::new(Slot {
                    device: None,
                    target,
                    generation: 0,
                    selecting: 0,
                }),
                servers: RwLock::new(HashMap::new()),
                found: RwLock::new(Vec::new()),
                described: Mutex::new(HashMap::new()),
                announced: Mutex::new(None),
                art: Mutex::new(ArtLedger::default()),
                connect_failures: AtomicU32::new(0),
                discovery_schedule: Mutex::new(DiscoverySchedule::Idle),
                wake_poll: Notify::new(),
                wake_discovery: Notify::new(),
                sleevenote,
            }),
        }
    }

    pub fn sleevenote(&self) -> Option<&SleevenoteSync> {
        self.inner.sleevenote.as_ref()
    }

    pub fn subscribe(&self) -> watch::Receiver<Snapshot> {
        self.inner.tx.subscribe()
    }

    pub fn snapshot(&self) -> Snapshot {
        self.inner.tx.borrow().clone()
    }

    /// Run a player command on the connected device. The snapshot reflects
    /// volume/mute/transport/position changes immediately; polls confirm.
    /// Commands reach the device one at a time, in the order they came.
    pub async fn command(&self, cmd: Command) -> Result<()> {
        let dev = self.device().ok_or(ControlError::NoDevice)?;
        self.command_to(&dev, cmd).await
    }

    /// [`Self::command`], but only on the device at `device`: the one the
    /// front end was showing when the user acted. If another device is
    /// connected, now or by the time the write gets the device's write
    /// lock, nothing is sent and this is [`ControlError::DeviceChanged`].
    pub async fn command_on(&self, device: &Host, cmd: Command) -> Result<()> {
        let dev = self.pinned(device)?;
        self.command_to(&dev, cmd).await
    }

    async fn command_to(&self, dev: &Device, cmd: Command) -> Result<()> {
        let snap = self.snapshot().player;
        match cmd {
            Command::Volume(v) => self.set_volume(dev, v).await,
            Command::VolumeDelta(d) => self.set_volume(dev, snap.volume.saturating_add(d)).await,
            Command::Mute(m) => self.set_mute(dev, m).await,
            Command::ToggleMute => self.set_mute(dev, !snap.muted).await,
            Command::Seek(secs) => self.seek(dev, secs.saturating_mul(1000), &snap).await,
            Command::SeekDelta(delta) => {
                let at = i64::try_from(snap.position_ms).unwrap_or(i64::MAX);
                let to = at.saturating_add(delta.saturating_mul(1000)).max(0);
                self.seek(dev, to.unsigned_abs(), &snap).await
            }
            Command::Pause => {
                self.set_transport(dev, Transport::Paused);
                self.send_optimistic(dev, DeviceCmd::Pause, |p| p.transport = None)
                    .await
            }
            Command::Play => self.resume(dev, Resume::Play).await,
            Command::Toggle => self.resume(dev, Resume::Toggle).await,
            Command::Stop => {
                let w = self.writing(dev).await?;
                if let Some(q) = dev.state.lock().unwrap().playback.queue_mut() {
                    q.track = TrackState::Halted;
                }
                self.set_transport(dev, Transport::Stopped);
                self.send(dev, &w, DeviceCmd::Stop, |p| p.transport = None)
                    .await
            }
            Command::Next => self.step(dev, Step::Forward).await,
            Command::Prev => self.step(dev, Step::Back).await,
            Command::Preset(n) => {
                let w = self.writing(dev).await?;
                self.leave_queue(dev, Playback::External);
                self.send(dev, &w, DeviceCmd::Preset(n), |_| {}).await
            }
        }
    }

    /// Media servers seen on the network (plus configured ones, plus our
    /// own library). The one on the connected WiiM's own host (its USB
    /// library) comes first, then this nems's, then the rest by name. A
    /// pure read: discovery keeps the list (and each `music_root`) current.
    pub async fn servers(&self) -> Vec<MediaServer> {
        let device_ip = self.device().map(|d| d.info.host.ip);
        let mut out: Vec<MediaServer> = self
            .inner
            .servers
            .read()
            .unwrap()
            .iter()
            .map(|(id, s)| MediaServer {
                id: id.clone(),
                name: s.name.clone(),
                host: s.host.clone(),
                music_root: match &s.music_root {
                    MusicRoot::Known(root) => root.clone(),
                    MusicRoot::Unresolved | MusicRoot::Failed { .. } => None,
                },
                origin: ServerOrigin::Lan,
            })
            .collect();
        if let Some(local) = &self.inner.cfg.local {
            out.retain(|s| s.id != local.udn);
            out.push(local.media_server());
        }
        out.sort_by_key(|s| {
            let rank = match s.origin {
                ServerOrigin::Lan if device_ip == Some(s.host.ip) => 0,
                ServerOrigin::Local => 1,
                ServerOrigin::Lan => 2,
            };
            (rank, s.name.to_lowercase(), s.id.clone())
        });
        out
    }

    /// This nems's own library, when it serves one.
    pub fn local(&self) -> Option<&Arc<LocalServer>> {
        self.inner.cfg.local.as_ref()
    }

    /// Direct children of `id` on `server`; [`ObjectId::root`] is the root.
    pub async fn browse(&self, server: &ServerId, id: &ObjectId) -> Result<Vec<BrowseEntry>> {
        let cd = match self.backend(server)? {
            Backend::Lan(cd) => cd,
            Backend::Local(local) => return Ok(local.browse(id)?),
        };
        let kids = upnp::browse_children(&self.inner.http, &cd, id).await?;
        let mut art = self.inner.art.lock().unwrap();
        for url in kids.iter().filter_map(|k| k.meta.art_url.as_deref()) {
            art.note(url);
        }
        Ok(kids.iter().map(DidlObject::entry).collect())
    }

    /// Play on the connected device, through the local queue: a container
    /// queues its playable children from the first; an item queues its
    /// playable siblings from itself.
    pub async fn play(&self, server: &ServerId, id: &ObjectId) -> Result<()> {
        let dev = self.device().ok_or(ControlError::NoDevice)?;
        self.play_to(&dev, server, id).await
    }

    /// [`Self::play`], but only on the device at `device` (see
    /// [`Self::command_on`]).
    pub async fn play_on(&self, device: &Host, server: &ServerId, id: &ObjectId) -> Result<()> {
        let dev = self.pinned(device)?;
        self.play_to(&dev, server, id).await
    }

    async fn play_to(&self, dev: &Device, server: &ServerId, id: &ObjectId) -> Result<()> {
        let (title, items, index) = match self.backend(server)? {
            Backend::Lan(cd) => self.lan_queue(&cd, id).await?,
            // URLs the WiiM can reach: from the interface that routes to it.
            Backend::Local(local) => {
                let base = local.base_url_toward(dev.info.host.ip);
                let q = local.queue(id, &base)?;
                (q.title, q.tracks, q.index)
            }
        };

        // Browsing took a while: the lock and the check say whether we still
        // mean the same device, and order this after any write in flight.
        let w = self.writing(dev).await?;
        dev.state.lock().unwrap().playback = Playback::Queue(QueueState {
            title,
            items,
            index,
            started: Instant::now(),
            track: TrackState::Sent,
        });
        let result = self.start_track(dev, &w, index).await;
        drop(w);
        self.inner.wake_poll.notify_one();
        result
    }

    /// What playing `id` on a LAN server queues.
    async fn lan_queue(
        &self,
        cd: &Service,
        id: &ObjectId,
    ) -> Result<(Option<String>, Vec<Track>, usize)> {
        let http = &self.inner.http;
        let obj = upnp::browse_metadata(http, cd, id).await?;
        Ok(if obj.is_container() {
            let items: Vec<Track> = upnp::browse_children(http, cd, id)
                .await?
                .into_iter()
                .filter_map(DidlObject::into_track)
                .collect();
            if items.is_empty() {
                let msg = format!("nothing playable in {:?}", obj.meta.title);
                return Err(ControlError::NotPlayable(msg));
            }
            (Some(obj.meta.title), items, 0)
        } else {
            let title = obj.meta.title.clone();
            let Some(track) = obj.into_track() else {
                return Err(ControlError::NotPlayable(format!(
                    "{title:?} is not playable"
                )));
            };
            self.album_of(cd, track).await
        })
    }

    /// The connected device's presets.
    pub async fn presets(&self) -> Result<Vec<Preset>> {
        let dev = self.device().ok_or(ControlError::NoDevice)?;
        let presets = dev.client.presets().await?;
        let mut art = self.inner.art.lock().unwrap();
        for url in presets.iter().filter_map(|p| p.art_url.as_deref()) {
            art.note(url);
        }
        Ok(presets)
    }

    /// WiiMs seen by discovery, plus the connected one.
    pub async fn devices(&self) -> Vec<DeviceInfo> {
        let mut out: Vec<DeviceInfo> = self
            .inner
            .found
            .read()
            .unwrap()
            .iter()
            .map(Found::info)
            .collect();
        if let Some(dev) = self.device() {
            let id = Identity::of(&dev.info);
            match out
                .iter_mut()
                .find(|d| id.is_info(d) || d.host.same_device(&dev.info.host))
            {
                Some(slot) => *slot = dev.info.clone(),
                None => out.insert(0, dev.info.clone()),
            }
        }
        out
    }

    /// Switch to another WiiM, which must answer as one (read-only
    /// `getStatusEx`). From then on it is the only device reconnected to.
    /// Remembered for the next run. Choosing the device already connected,
    /// at the address in use and with nothing in doubt, keeps its session
    /// (queue and all) and asks it nothing; choosing it while it is lost
    /// connects again.
    pub async fn select_device(&self, target: &DeviceSelector) -> Result<()> {
        let candidate = self
            .resolve(target)
            .ok_or_else(|| ControlError::UnknownDevice(target.to_string()))?;
        let (generation, _selecting) = {
            let mut slot = self.inner.slot.write().unwrap();
            // Bumped either way: a choice still connecting from before this
            // one is overtaken, even by the device already connected.
            slot.generation += 1;
            if let Some(dev) = slot.device.as_ref().filter(|d| {
                d.info.host == candidate.host
                    && !d.in_doubt()
                    && candidate.expect.check(&d.info.host, &d.info).is_ok()
            }) {
                let info = dev.info.clone();
                drop(slot);
                self.remember(&info);
                return Ok(());
            }
            slot.selecting += 1;
            (slot.generation, Selecting { ctrl: self })
        };
        let dev = self.connect_to(candidate).await?;
        let info = dev.info.clone();
        match self.install(dev, Claim::Select { generation }) {
            Install::Done => {
                self.remember(&info);
                Ok(())
            }
            Install::Superseded => Err(ControlError::Superseded),
        }
    }

    /// Album art for a browser, for URLs the controller has shown (in a
    /// snapshot, a browse result or a preset) and no others. Art on a WiiM
    /// or media server we know is fetched here (a WiiM serves its own over
    /// self-signed https, which a browser refuses); anything else is a
    /// redirect. Only raster images come back.
    pub async fn art(&self, url: &str) -> Result<Art> {
        // Our own library's covers come off our own disk.
        if let Some(key) = self.local().and_then(|l| l.art_key(url)) {
            return Ok(Art::Local(key));
        }
        if !self.inner.art.lock().unwrap().shown(url) {
            return Err(ArtError::NotShown.into());
        }
        let parsed = Url::parse(url).map_err(|_| ArtError::BadUrl("not a URL"))?;
        match parsed.scheme() {
            "http" | "https" => {}
            _ => return Err(ArtError::BadUrl("only http(s) art").into()),
        }
        let host = parsed
            .host_str()
            .ok_or(ArtError::BadUrl("URL has no host"))?;
        let known = host
            .trim_matches(['[', ']'])
            .parse::<IpAddr>()
            .is_ok_and(|ip| self.is_known_ip(ip));
        if !known {
            return Ok(Art::Redirect(parsed.to_string()));
        }
        // The one thing on a WiiM a GET can change, however it's spelled.
        if is_device_api(&parsed) {
            return Err(ArtError::NotArt.into());
        }

        let fail = |e: reqwest::Error| {
            if e.is_timeout() {
                ArtError::Timeout
            } else {
                ArtError::Fetch(crate::wiim::describe(&e))
            }
        };
        let mut resp = self.inner.art_http.get(parsed).send().await.map_err(fail)?;
        if !resp.status().is_success() {
            return Err(ArtError::Status(resp.status().as_u16()).into());
        }
        if resp
            .content_length()
            .is_some_and(|n| n > ART_MAX_BYTES as u64)
        {
            return Err(ArtError::TooLarge.into());
        }
        let mut bytes = Vec::new();
        while let Some(chunk) = resp.chunk().await.map_err(fail)? {
            if bytes.len() + chunk.len() > ART_MAX_BYTES {
                return Err(ArtError::TooLarge.into());
            }
            bytes.extend_from_slice(&chunk);
        }
        // The bytes decide, not the server's label: a raster image is served
        // as what it is, and anything else not at all.
        let content_type = sniff_raster(&bytes).ok_or(ArtError::NotRaster)?;
        Ok(Art::Image {
            content_type,
            bytes,
        })
    }

    /// One poll step: connect if needed, read the device, publish, drive the
    /// queue. The background loop calls this every `poll_interval`.
    pub async fn tick(&self) {
        self.tick_inner().await;
    }

    /// Seconds until the next background discovery round: `Some(0)` while a
    /// round is running, `Some(n)` while waiting on the cooldown, or `None`
    /// when background discovery isn't running.
    pub fn discovery_in_s(&self) -> Option<u64> {
        match *self.inner.discovery_schedule.lock().unwrap() {
            DiscoverySchedule::Idle => None,
            DiscoverySchedule::Running => Some(0),
            DiscoverySchedule::Waiting(at) => {
                let rem = at.saturating_duration_since(Instant::now());
                Some(rem.as_millis().div_ceil(1000) as u64)
            }
        }
    }

    /// One discovery round (M-SEARCH, then read-only description GETs):
    /// refresh the media servers and WiiMs seen, and look up the music
    /// roots of servers that need it.
    pub async fn discover_once(&self) {
        let mut sightings: Vec<Sighting> = self
            .inner
            .cfg
            .media_servers
            .iter()
            .map(|location| Sighting {
                location: location.clone(),
                origin: Origin::Configured,
                udn: None,
            })
            .collect();
        let targets = [upnp::MEDIA_SERVER, upnp::MEDIA_RENDERER];
        let searched = match self.inner.cfg.discovery {
            Discovery::Off => None,
            Discovery::Ssdp => Some(upnp::ssdp_search(&targets, SSDP_WAIT).await),
            Discovery::At { addr, wait } => Some(upnp::ssdp_search_at(addr, &targets, wait).await),
        };
        match searched {
            None => {}
            Some(Ok(hits)) => {
                for hit in hits {
                    let udn = hit.udn().map(str::to_string);
                    match sightings.iter_mut().find(|s| s.location == hit.location) {
                        // A configured URL SSDP hears too: its USN says who
                        // answers there now, as anyone else's does.
                        Some(s) => {
                            if s.udn.is_none() {
                                s.udn = udn;
                            }
                        }
                        None => sightings.push(Sighting {
                            udn,
                            location: hit.location,
                            origin: Origin::Seen,
                        }),
                    }
                }
            }
            Some(Err(e)) => debug!("{e}"),
        }

        let own = self.local().map(|l| l.udn.0.clone());
        let pending: Vec<Sighting> = sightings
            .into_iter()
            .filter(|s| {
                // Our own advertisement, heard back: no need to read it.
                !(own.is_some()
                    && s.udn
                        .as_ref()
                        .is_some_and(|u| own.as_ref().is_some_and(|o| u.eq_ignore_ascii_case(o))))
            })
            .collect();

        // Read descriptions concurrently so one unreachable or slow device
        // never holds back the rest of the round.
        let mut wake = false;
        let mut reads = stream::iter(pending)
            .map(|s| async move {
                let before = self
                    .inner
                    .described
                    .lock()
                    .unwrap()
                    .get(&s.location)
                    .map(|d| server_id(&d.desc));
                let desc = self
                    .describe(&s.location, s.udn.as_deref(), s.origin)
                    .await?;
                let addr = upnp::resolve_url(&s.location).await?;
                Some((s, desc, addr, before))
            })
            .buffer_unordered(DISCOVERY_CONCURRENCY);

        while let Some(found) = reads.next().await {
            let Some((s, desc, addr, before)) = found else {
                continue;
            };
            // Our own advertisement, heard back: we list ourselves already.
            if self.local().is_some_and(|l| l.udn == server_id(&desc)) {
                continue;
            }
            if let Some(cd) = desc.service(upnp::CONTENT_DIRECTORY) {
                self.saw_server(
                    server_id(&desc),
                    &desc.friendly_name,
                    Host::from(addr.ip()),
                    cd.clone(),
                    s.origin,
                );
            }
            // A configured URL that describes another device now no longer
            // vouches for the one it described before: that one is kept only
            // as long as SSDP sees it.
            if let Some(old) = before.filter(|old| *old != server_id(&desc))
                && s.origin == Origin::Configured
                && let Some(entry) = self.inner.servers.write().unwrap().get_mut(&old)
            {
                info!(
                    "{} describes {:?} now, not {old}",
                    s.location, desc.friendly_name
                );
                entry.origin = Origin::Seen;
            }
            if desc.device_type.contains("MediaRenderer") && desc.is_linkplay() {
                let host = self.inner.cfg.ports.api_host(addr);
                self.heard_wiim_at(&desc, &host);
                if self.saw_wiim(desc, host) {
                    wake = true;
                    if self.device().is_none() {
                        self.inner.wake_poll.notify_one();
                    }
                }
            }
            // As each one is read, not at the end of the round: one slow
            // description shouldn't hold back the ones already in.
            self.announce_discovery().await;
        }

        let ttl = self.inner.cfg.seen_ttl;
        let library = self
            .device()
            .and_then(|d| d.library.as_ref().map(|l| l.id.clone()));
        self.inner
            .servers
            .write()
            .unwrap()
            .retain(|id, s| match s.origin {
                Origin::Configured => true,
                Origin::Seen => s.last_seen.elapsed() < ttl || library.as_ref() == Some(id),
            });
        self.inner
            .found
            .write()
            .unwrap()
            .retain(|f| f.last_seen.elapsed() < ttl);
        self.announce_discovery().await;
        self.resolve_music_roots().await;
        self.announce_discovery().await;
        if wake && self.device().is_none() {
            self.inner.wake_poll.notify_one();
        }
    }

    // ── internals ───────────────────────────────────────────────────────────

    /// Bump `Snapshot::discovery` if `servers()` or `devices()` would now
    /// answer differently than when it was last bumped. Comparing the answers
    /// themselves, rather than flagging each place discovery writes, means a
    /// round that changes nothing visible (every round, once the network is
    /// known) says nothing.
    async fn announce_discovery(&self) {
        let lists = (self.servers().await, self.devices().await);
        let mut hasher = DefaultHasher::new();
        serde_json::to_vec(&lists)
            .expect("lists serialize")
            .hash(&mut hasher);
        let now = hasher.finish();
        {
            let mut announced = self.inner.announced.lock().unwrap();
            if *announced == Some(now) {
                return;
            }
            *announced = Some(now);
        }
        self.send_snapshot(|s| s.discovery += 1);
    }

    fn device(&self) -> Option<Arc<Device>> {
        self.inner.slot.read().unwrap().device.clone()
    }

    /// Change the snapshot, noting any art URL it now shows.
    fn send_snapshot(&self, f: impl FnOnce(&mut Snapshot)) {
        self.inner.tx.send_if_modified(|s| {
            let before = s.clone();
            f(s);
            if let Some(url) = &s.player.art_url {
                self.inner.art.lock().unwrap().note(url);
            }
            *s != before
        });
    }

    /// Publish on behalf of `dev`, if it is still the device installed.
    /// The check and the change happen under one lock, so a session that
    /// was just replaced can never paint over its successor.
    fn publish_for(&self, dev: &Device, f: impl FnOnce(&mut Snapshot)) {
        let slot = self.inner.slot.read().unwrap();
        if slot.device.as_deref().is_some_and(|d| std::ptr::eq(d, dev)) {
            self.send_snapshot(f);
        }
    }

    /// Publish only while no device is installed.
    fn publish_if_vacant(&self, f: impl FnOnce(&mut Snapshot)) {
        let slot = self.inner.slot.read().unwrap();
        if slot.device.is_none() {
            self.send_snapshot(f);
        }
    }

    fn optimistic(&self, dev: &Device, f: impl FnOnce(&mut Pending, &mut PlayerState)) {
        let mut state = dev.state.lock().unwrap();
        self.publish_for(dev, |s| f(&mut state.pending, &mut s.player));
    }

    fn set_transport(&self, dev: &Device, t: Transport) {
        let now = Instant::now();
        self.optimistic(dev, |p, s| {
            p.transport = Some((t, now));
            s.transport = t;
        });
    }

    /// Take `dev`'s write lock, after any write ahead of us, and make sure
    /// the write may go out ([`Self::cleared`]).
    async fn writing<'d>(&self, dev: &'d Device) -> Result<Writing<'d>> {
        let w = dev.write().await;
        self.cleared(dev, &w).await?;
        Ok(w)
    }

    /// Whether a write holding `dev`'s write lock may go out: `dev` must
    /// still be the device installed, and whatever answers at its address
    /// gets the write, so while that is in doubt it must say it is `dev`
    /// first. Something else answering ends the session. Every write passes
    /// here, the queue's own included.
    async fn cleared(&self, dev: &Device, _w: &Writing<'_>) -> Result<()> {
        self.installed(dev)?;
        if let Err(e) = self.vouch(dev).await {
            if let ControlError::WrongDevice { .. } = e {
                warn!("{e}");
                self.drop_device(dev);
            }
            return Err(e);
        }
        // Asking took a round trip, in which the user may have switched.
        self.installed(dev)
    }

    /// `Ok` while `dev` is the device installed.
    fn installed(&self, dev: &Device) -> Result<()> {
        match self.device() {
            Some(now) if std::ptr::eq(&*now, dev) => Ok(()),
            // Switched (or reconnected: a new session) meanwhile.
            Some(now) => Err(ControlError::DeviceChanged {
                expected: dev.info.host.clone(),
                current: now.info.host.clone(),
            }),
            None => Err(ControlError::NoDevice),
        }
    }

    /// While anything says something else may answer at `dev`'s address
    /// ([`Device::in_doubt`]), ask who is there: `WrongDevice` unless it is
    /// `dev`. An answer from `dev` settles the sightings heard before the
    /// question went out, and no others.
    async fn vouch(&self, dev: &Device) -> Result<()> {
        // Counted before asking: a sighting from while the answer is on its
        // way may be of whoever took the address after it was given.
        let heard = dev.heard_other.load(Ordering::Relaxed);
        if dev.in_doubt() {
            self.confirm(dev).await?;
            dev.settled.fetch_max(heard, Ordering::Relaxed);
        }
        Ok(())
    }

    /// Ask what answers at `dev`'s address who it is (read-only
    /// `getStatusEx`): `WrongDevice` unless it is `dev`.
    async fn confirm(&self, dev: &Device) -> Result<()> {
        let host = &dev.info.host;
        let info = dev.client.status_ex().await?.device_info(host);
        Expect::Device(Identity::of(&dev.info)).check(host, &info)
    }

    /// The connected device, if it is the one at `host` (by
    /// [`Host::same_device`]: the same IP, and the same port where both
    /// name one).
    fn pinned(&self, host: &Host) -> Result<Arc<Device>> {
        let dev = self.device().ok_or(ControlError::NoDevice)?;
        if dev.info.host.same_device(host) {
            Ok(dev)
        } else {
            Err(ControlError::DeviceChanged {
                expected: host.clone(),
                current: dev.info.host.clone(),
            })
        }
    }

    /// Send a write to `dev`, dropping its optimistic value if the device
    /// refused it so the next poll shows the truth.
    async fn send(
        &self,
        dev: &Device,
        _w: &Writing<'_>,
        cmd: DeviceCmd,
        undo: impl FnOnce(&mut Pending),
    ) -> Result<()> {
        dev.client.send(&cmd).await.map_err(|e| {
            undo(&mut dev.state.lock().unwrap().pending);
            e.into()
        })
    }

    /// Take the write lock and send `cmd`, whose optimistic value already
    /// shows: `undo` drops it if the write never went out, as when the
    /// device refuses it.
    async fn send_optimistic(
        &self,
        dev: &Device,
        cmd: DeviceCmd,
        undo: impl FnOnce(&mut Pending),
    ) -> Result<()> {
        let w = match self.writing(dev).await {
            Ok(w) => w,
            Err(e) => {
                undo(&mut dev.state.lock().unwrap().pending);
                return Err(e);
            }
        };
        self.send(dev, &w, cmd, undo).await
    }

    async fn set_volume(&self, dev: &Device, v: Volume) -> Result<()> {
        let now = Instant::now();
        self.optimistic(dev, |p, s| {
            p.volume = Some((v, now));
            s.volume = v;
        });
        self.send_optimistic(dev, DeviceCmd::Volume(v), |p| p.volume = None)
            .await
    }

    async fn set_mute(&self, dev: &Device, m: bool) -> Result<()> {
        let now = Instant::now();
        self.optimistic(dev, |p, s| {
            p.muted = Some((m, now));
            s.muted = m;
        });
        self.send_optimistic(dev, DeviceCmd::Mute(m), |p| p.muted = None)
            .await
    }

    async fn seek(&self, dev: &Device, target_ms: u64, snap: &PlayerState) -> Result<()> {
        let target_ms = match snap.duration_ms {
            0 => target_ms,
            d => target_ms.min(d.saturating_sub(1000)),
        };
        let now = Instant::now();
        self.optimistic(dev, |p, s| {
            p.position_ms = Some((target_ms, now));
            s.position_ms = target_ms;
        });
        self.send_optimistic(dev, DeviceCmd::Seek(target_ms / 1000), |p| {
            p.position_ms = None
        })
        .await
    }

    async fn resume(&self, dev: &Device, how: Resume) -> Result<()> {
        let w = self.writing(dev).await?;
        let transport = self.snapshot().player.transport;
        // A held or finished-but-kept queue resumes by resending its current
        // track: the device may have nothing to resume.
        let restart = {
            let state = dev.state.lock().unwrap();
            match state.playback.queue() {
                None => None,
                Some(q) => match q.track {
                    TrackState::Halted => Some(q.index),
                    TrackState::Sent | TrackState::Playing { .. } => match transport {
                        Transport::Stopped | Transport::Idle => Some(q.index),
                        Transport::Playing
                        | Transport::Paused
                        | Transport::Loading
                        | Transport::Unknown => None,
                    },
                },
            }
        };
        if let Some(index) = restart {
            return self.start_track(dev, &w, index).await;
        }
        let (device_cmd, next) = match how {
            Resume::Play => (DeviceCmd::Resume, Transport::Playing),
            Resume::Toggle => match transport {
                Transport::Playing => (DeviceCmd::Toggle, Transport::Paused),
                Transport::Paused
                | Transport::Stopped
                | Transport::Loading
                | Transport::Idle
                | Transport::Unknown => (DeviceCmd::Toggle, Transport::Playing),
            },
        };
        self.set_transport(dev, next);
        self.send(dev, &w, device_cmd, |p| p.transport = None).await
    }

    /// `next`/`prev`: on the queue while one is active (read under the
    /// write lock, so rapid presses each step from where the last one
    /// landed), else the device's own.
    async fn step(&self, dev: &Device, step: Step) -> Result<()> {
        let w = self.writing(dev).await?;
        let snap = self.snapshot().player;
        let queue = dev
            .state
            .lock()
            .unwrap()
            .playback
            .queue()
            .map(|q| (q.index, q.items.len()));
        match (queue, step) {
            (None, Step::Forward) => self.send(dev, &w, DeviceCmd::Next, |_| {}).await,
            (None, Step::Back) => self.send(dev, &w, DeviceCmd::Prev, |_| {}).await,
            // The last track: nothing after it.
            (Some((index, len)), Step::Forward) if index + 1 >= len => Ok(()),
            (Some((index, _)), Step::Forward) => self.start_track(dev, &w, index + 1).await,
            (Some((index, _)), Step::Back) => {
                // Like every player: "previous" first rewinds the current track.
                let rewind = snap.position_ms > 3_000 || index == 0;
                let live = match snap.transport {
                    Transport::Playing | Transport::Paused => true,
                    Transport::Stopped
                    | Transport::Loading
                    | Transport::Idle
                    | Transport::Unknown => false,
                };
                if rewind && live {
                    return self.send(dev, &w, DeviceCmd::Seek(0), |_| {}).await;
                }
                let target = if rewind { index } else { index - 1 };
                self.start_track(dev, &w, target).await
            }
        }
    }

    fn leave_queue(&self, dev: &Device, next: Playback) {
        let had = {
            let mut state = dev.state.lock().unwrap();
            let had = state.playback.queue().is_some();
            state.playback = next;
            had
        };
        if had {
            self.publish_for(dev, |s| s.queue = None);
        }
    }

    /// Make `index` the queue's current track and send it.
    async fn start_track(&self, dev: &Device, w: &Writing<'_>, index: usize) -> Result<()> {
        let now = Instant::now();
        let (track, info) = {
            let mut state = dev.state.lock().unwrap();
            let Session { playback, pending } = &mut *state;
            let Some(q) = playback.queue_mut().filter(|q| index < q.items.len()) else {
                return Ok(()); // the queue went away meanwhile
            };
            q.index = index;
            q.started = now;
            q.track = TrackState::Sent;
            pending.transport = Some((Transport::Loading, now));
            pending.position_ms = Some((0, now));
            (q.current().clone(), q.info())
        };
        self.publish_for(dev, |s| {
            s.queue = Some(info);
            let p = &mut s.player;
            p.transport = Transport::Loading;
            p.position_ms = 0;
            p.duration_ms = 0;
            prefer_track(p, &track);
        });

        let result = self.send_track(dev, w, &track).await;
        if let Err(e) = &result {
            warn!("couldn't play {:?}: {e}", track.meta.title);
            let mut state = dev.state.lock().unwrap();
            state.pending.transport = None;
            if let Some(q) = state.playback.queue_mut() {
                q.track = TrackState::Halted;
            }
        }
        result
    }

    async fn send_track(&self, dev: &Device, _w: &Writing<'_>, track: &Track) -> Result<()> {
        if let Some(avt) = &dev.avt {
            match upnp::av_play_track(dev.client.http(), avt, track).await {
                Ok(()) => return Ok(()),
                Err(e) => warn!("AVTransport play failed, falling back to the HTTP API: {e}"),
            }
        }
        Ok(dev
            .client
            .send(&DeviceCmd::PlayUrl(track.res.url.clone()))
            .await?)
    }

    /// The poll found the track ended: start the next one, unless anything
    /// was written after the poll's reads (a Next, a Stop), which outranks
    /// what it saw.
    async fn advance(&self, dev: &Device, count: u64, index: usize) {
        let Some(w) = dev.write_after(count).await else {
            debug!("track ended, but a newer write came first; not advancing");
            return;
        };
        // The queue holds where it is; the next quiet poll decides again.
        if let Err(e) = self.cleared(dev, &w).await {
            debug!("track ended, but not advancing: {e}");
            return;
        }
        debug!("track ended; queue advancing to {index}");
        // A failure is logged by start_track; the queue holds.
        let _ = self.start_track(dev, &w, index).await;
    }

    async fn describe(
        &self,
        location: &str,
        udn: Option<&str>,
        origin: Origin,
    ) -> Option<Description> {
        // What a re-read that fails falls back on: the last description,
        // unless a new USN says someone else answers there now.
        let mut fallback = None;
        if let Some(d) = self.inner.described.lock().unwrap().get(location) {
            // Whoever answers at a LOCATION now may not be who did when we
            // read it (DHCP hands addresses around): SSDP's USN says.
            let then = d.heard.as_deref().unwrap_or(&d.desc.udn);
            let fresh = d.read_at.elapsed() < self.inner.cfg.reread_after;
            match (udn, origin) {
                (Some(now), _) if !now.eq_ignore_ascii_case(then) => {
                    debug!("{location} now answers as {now}, not {then}; re-reading it");
                }
                (Some(_), Origin::Seen) => return Some(d.desc.clone()),
                // No USN to say (an answer without one), or a configured
                // URL, which SSDP may not hear next time: read it again
                // once it is old, which is how a device renamed or replaced
                // there shows up. Rarely, to keep the LAN quiet.
                (Some(_), Origin::Configured) | (None, _) if fresh => {
                    return Some(d.desc.clone());
                }
                (Some(_), Origin::Configured) | (None, _) => {
                    debug!("{location} was read a while ago; re-reading it");
                    fallback = Some(d.desc.clone());
                }
            }
        }
        match upnp::fetch_description(&self.inner.http, location).await {
            Ok(desc) => {
                debug!(
                    "described {:?} ({}) at {location}",
                    desc.friendly_name, desc.device_type
                );
                self.inner.described.lock().unwrap().insert(
                    location.to_string(),
                    Described {
                        heard: udn.map(str::to_string),
                        desc: desc.clone(),
                        read_at: Instant::now(),
                    },
                );
                Some(desc)
            }
            Err(e) => {
                debug!("no description: {e}");
                // A device that doesn't answer a re-read keeps what it said
                // last, and is asked again after another `reread_after`,
                // not every round.
                let kept = fallback?;
                if let Some(d) = self.inner.described.lock().unwrap().get_mut(location) {
                    d.read_at = Instant::now();
                }
                Some(kept)
            }
        }
    }

    /// Record a media server sighting. Everything about where it is comes
    /// from the latest one: a NAS that moved is browsed where it is now.
    fn saw_server(&self, id: ServerId, name: &str, host: Host, cd: Service, origin: Origin) {
        let mut servers = self.inner.servers.write().unwrap();
        match servers.get_mut(&id) {
            Some(s) => {
                if s.host != host || s.cd != cd {
                    info!("media server {name:?} ({id}) is at {host} now");
                }
                s.name = name.to_string();
                s.host = host;
                s.cd = cd;
                s.last_seen = Instant::now();
                // Configured stays configured, whoever else reports it.
                s.origin = match (s.origin, origin) {
                    (Origin::Configured, _) | (_, Origin::Configured) => Origin::Configured,
                    (Origin::Seen, Origin::Seen) => Origin::Seen,
                };
            }
            None => {
                info!("media server {name:?} at {host} ({id})");
                servers.insert(
                    id,
                    ServerEntry {
                        name: name.to_string(),
                        host,
                        cd,
                        last_seen: Instant::now(),
                        origin,
                        music_root: MusicRoot::Unresolved,
                    },
                );
            }
        }
    }

    /// Record a WiiM sighting, by identity: one that moved is found where
    /// it is now, and an address another device took over is forgotten.
    /// Returns whether it is new or moved.
    fn saw_wiim(&self, desc: Description, host: Host) -> bool {
        let uuid = norm_uuid(&desc.udn);
        let mut found = self.inner.found.write().unwrap();
        found.retain(|f| uuid.is_empty() || !(f.host == host && f.uuid() != uuid));
        let same = |f: &Found| {
            if uuid.is_empty() {
                f.host == host
            } else {
                f.uuid() == uuid
            }
        };
        match found.iter_mut().find(|f| same(f)) {
            Some(f) => {
                let moved = f.host != host;
                if moved {
                    info!("WiiM {:?} moved to {host}", desc.friendly_name);
                }
                f.host = host;
                f.desc = desc;
                f.last_seen = Instant::now();
                moved
            }
            None => {
                info!("found WiiM/LinkPlay {:?} at {host}", desc.friendly_name);
                found.push(Found {
                    host,
                    desc,
                    last_seen: Instant::now(),
                });
                true
            }
        }
    }

    /// Discovery heard a WiiM describing itself as `desc` at `host`. If
    /// that is where the connected device is, and it isn't the connected
    /// device, the next poll or write asks who answers there first.
    fn heard_wiim_at(&self, desc: &Description, host: &Host) {
        if let Some(dev) = self.device()
            && dev.info.host.same_device(host)
            && !Identity::of(&dev.info).is(&norm_uuid(&desc.udn), &desc.friendly_name)
        {
            debug!(
                "{host} describes itself as {:?}, not {:?}; asking who is there",
                desc.friendly_name, dev.info.name
            );
            dev.heard_other.fetch_add(1, Ordering::Relaxed);
        }
    }

    /// Fill in `music_root` for servers that need it: the root's child
    /// titled "Music". A server that can't be browsed is asked again later.
    async fn resolve_music_roots(&self) {
        let now = Instant::now();
        let todo: Vec<(ServerId, Service)> = self
            .inner
            .servers
            .read()
            .unwrap()
            .iter()
            .filter(|(_, s)| match s.music_root {
                MusicRoot::Unresolved => true,
                MusicRoot::Failed { retry_at } => now >= retry_at,
                MusicRoot::Known(_) => false,
            })
            .map(|(id, s)| (id.clone(), s.cd.clone()))
            .collect();
        let mut browses = stream::iter(todo)
            .map(|(id, cd)| async move {
                let root =
                    match upnp::browse_children(&self.inner.http, &cd, &ObjectId::root()).await {
                        Ok(kids) => MusicRoot::Known(
                            kids.into_iter()
                                .find(|k| {
                                    k.is_container()
                                        && k.meta.title.trim().eq_ignore_ascii_case("music")
                                })
                                .map(|k| k.meta.id),
                        ),
                        Err(e) => {
                            debug!("music root of {id}: {e}");
                            MusicRoot::Failed {
                                retry_at: Instant::now() + MUSIC_ROOT_RETRY,
                            }
                        }
                    };
                (id, root)
            })
            .buffer_unordered(DISCOVERY_CONCURRENCY);

        while let Some((id, root)) = browses.next().await {
            if let Some(s) = self.inner.servers.write().unwrap().get_mut(&id) {
                s.music_root = root;
            }
        }
    }

    fn found_at(&self, host: &Host) -> Option<Found> {
        self.inner
            .found
            .read()
            .unwrap()
            .iter()
            .find(|f| f.host.same_device(host))
            .cloned()
    }

    fn found_named(&self, name: &str) -> Option<Found> {
        self.inner
            .found
            .read()
            .unwrap()
            .iter()
            .find(|f| {
                f.desc
                    .friendly_name
                    .trim()
                    .eq_ignore_ascii_case(name.trim())
            })
            .cloned()
    }

    /// Where `target` lives, if we can tell yet, and what must answer there.
    fn resolve(&self, target: &DeviceSelector) -> Option<Candidate> {
        let at = |host: Host| Candidate {
            desc: self.found_at(&host).map(|f| f.desc),
            host,
            expect: Expect::Anything,
        };
        match target {
            DeviceSelector::Ip(ip) => Some(at(Host::from(*ip))),
            DeviceSelector::Addr(addr) => Some(at(Host::from(*addr))),
            DeviceSelector::Name(name) => match self.found_named(name) {
                Some(f) => Some(Candidate {
                    expect: Expect::Device(Identity::from_found(&f)),
                    host: f.host,
                    desc: Some(f.desc),
                }),
                // The connected device's own name counts too.
                None => self
                    .device()
                    .filter(|d| d.info.name.trim().eq_ignore_ascii_case(name.trim()))
                    .map(|d| Candidate {
                        host: d.info.host.clone(),
                        desc: None,
                        expect: Expect::Named(name.clone()),
                    }),
            },
        }
    }

    fn is_known_ip(&self, ip: IpAddr) -> bool {
        self.device().is_some_and(|d| d.info.host.ip == ip)
            || self
                .inner
                .found
                .read()
                .unwrap()
                .iter()
                .any(|f| f.host.ip == ip)
            || self
                .inner
                .servers
                .read()
                .unwrap()
                .values()
                .any(|s| s.host.ip == ip)
    }

    fn backend(&self, server: &ServerId) -> Result<Backend> {
        if let Some(local) = self.local().filter(|l| l.udn == *server) {
            return Ok(Backend::Local(local.clone()));
        }
        self.content_directory(server).map(Backend::Lan)
    }

    fn content_directory(&self, server: &ServerId) -> Result<Service> {
        self.inner
            .servers
            .read()
            .unwrap()
            .get(server)
            .map(|s| s.cd.clone())
            .ok_or_else(|| {
                // Maybe SSDP just hasn't heard it yet.
                self.inner.wake_discovery.notify_one();
                ControlError::UnknownServer(server.clone())
            })
    }

    fn remember(&self, info: &DeviceInfo) {
        let Some(path) = &self.inner.cfg.state_file else {
            return;
        };
        let state = SavedState {
            device: Some(SavedDevice {
                host: info.host.clone(),
                name: info.name.clone(),
                uuid: info.uuid.clone(),
            }),
        };
        let write = || -> std::io::Result<()> {
            if let Some(dir) = path.parent() {
                std::fs::create_dir_all(dir)?;
            }
            let tmp = path.with_extension("json.tmp");
            std::fs::write(&tmp, serde_json::to_vec_pretty(&state)?)?;
            std::fs::rename(&tmp, path)
        };
        if let Err(e) = write() {
            warn!("couldn't save {}: {e}", path.display());
        }
    }

    /// The playable siblings of `track` and its place among them; just the
    /// track when the parent can't be browsed.
    async fn album_of(&self, cd: &Service, track: Track) -> (Option<String>, Vec<Track>, usize) {
        let http = &self.inner.http;
        let parent = track.meta.parent_id.clone();
        if parent.0.is_empty() || parent.0 == "-1" {
            return (None, vec![track], 0);
        }
        let siblings: Vec<Track> = match upnp::browse_children(http, cd, &parent).await {
            Ok(kids) => kids
                .into_iter()
                .filter_map(DidlObject::into_track)
                .collect(),
            Err(e) => {
                debug!("can't browse parent {parent} of {}: {e}", track.meta.id);
                return (None, vec![track], 0);
            }
        };
        let Some(index) = siblings.iter().position(|s| s.meta.id == track.meta.id) else {
            return (None, vec![track], 0);
        };
        let title = upnp::browse_metadata(http, cd, &parent)
            .await
            .ok()
            .map(|p| p.meta.title);
        (title, siblings, index)
    }

    async fn run_poll(self) {
        loop {
            let delay = self.tick_inner().await;
            tokio::select! {
                _ = tokio::time::sleep(delay) => {}
                _ = self.inner.wake_poll.notified() => {}
            }
        }
    }

    async fn run_discovery(self) {
        // SSDP is lossy and devices skip answers: search often at first,
        // whatever happens, then settle down once connected.
        for round in 0u32.. {
            *self.inner.discovery_schedule.lock().unwrap() = DiscoverySchedule::Running;
            self.discover_once().await;
            let every = match self.device() {
                Some(_) if round >= 3 => REFRESH_EVERY,
                Some(_) | None => SEARCH_EVERY,
            };
            let next = Instant::now() + every;
            *self.inner.discovery_schedule.lock().unwrap() = DiscoverySchedule::Waiting(next);
            tokio::select! {
                _ = tokio::time::sleep_until(tokio::time::Instant::from_std(next)) => {}
                _ = self.inner.wake_discovery.notified() => {}
            }
        }
    }

    /// Returns how long to wait before the next tick.
    async fn tick_inner(&self) -> Duration {
        let interval = self.inner.cfg.poll_interval;
        let Some(dev) = self.device() else {
            return self.try_connect().await;
        };
        match self.poll(&dev).await {
            Ok(()) => {
                if dev.poll_failures.swap(0, Ordering::Relaxed) >= 2 {
                    info!("{:?} is answering again", dev.info.name);
                }
                interval
            }
            // Something else answers at its address now. Nothing more goes
            // there: the device is looked for again, by identity, wherever
            // discovery finds it.
            Err(e @ ControlError::WrongDevice { .. }) => {
                warn!("{e}");
                self.drop_device(&dev);
                interval
            }
            Err(e) => {
                let n = dev.poll_failures.fetch_add(1, Ordering::Relaxed) + 1;
                // One failed poll is noise (a dropped packet); say something
                // on the second, and not again until it recovers.
                if n == 2 {
                    warn!("lost contact with {:?}: {e}", dev.info.name);
                } else {
                    debug!("poll {n} failed: {e}");
                }
                let error = e.to_string();
                let device = dev.info.clone();
                self.publish_for(&dev, |s| s.connection = Connection::Lost { device, error });
                if n >= DROP_AFTER {
                    self.drop_device(&dev);
                }
                (interval * n.min(5)).min(Duration::from_secs(5))
            }
        }
    }

    /// Forget a device that stopped answering, so the next tick reconnects
    /// (to the same device: the target stays). Its queue goes with its
    /// session; it is never replayed onto whatever answers next.
    fn drop_device(&self, dev: &Device) {
        let mut slot = self.inner.slot.write().unwrap();
        if !slot.device.as_deref().is_some_and(|d| std::ptr::eq(d, dev)) {
            return; // someone else replaced it meanwhile
        }
        info!("dropping {:?}; reconnecting", dev.info.name);
        slot.device = None;
        self.send_snapshot(|s| {
            s.connection = Connection::Searching;
            s.queue = None;
        });
        self.inner.wake_discovery.notify_one();
    }

    /// Hosts to try for `target`, best first. `Err` says what we're
    /// waiting for.
    fn candidates(&self, target: &Target) -> std::result::Result<Vec<Candidate>, String> {
        match target {
            Target::Address(host) => Ok(vec![Candidate {
                desc: self.found_at(host).map(|f| f.desc),
                host: host.clone(),
                expect: Expect::Anything,
            }]),
            Target::Named(name) => match self.found_named(name) {
                Some(f) => Ok(vec![Candidate {
                    expect: Expect::Device(Identity::from_found(&f)),
                    host: f.host,
                    desc: Some(f.desc),
                }]),
                None => Err(format!("looking for WiiM {name:?}")),
            },
            // Where discovery last saw it (a DHCP lease may have moved it),
            // then where we did.
            Target::Known(id) => {
                let mut out: Vec<Candidate> = self
                    .inner
                    .found
                    .read()
                    .unwrap()
                    .iter()
                    .filter(|f| id.is_found(f))
                    .map(|f| Candidate {
                        host: f.host.clone(),
                        desc: Some(f.desc.clone()),
                        expect: Expect::Device(id.clone()),
                    })
                    .collect();
                if !out.iter().any(|c| c.host.same_device(&id.host)) {
                    out.push(Candidate {
                        host: id.host.clone(),
                        desc: None,
                        expect: Expect::Device(id.clone()),
                    });
                }
                Ok(out)
            }
            Target::FirstFound => {
                let out: Vec<Candidate> = self
                    .inner
                    .found
                    .read()
                    .unwrap()
                    .iter()
                    .map(|f| Candidate {
                        host: f.host.clone(),
                        desc: Some(f.desc.clone()),
                        expect: Expect::Device(Identity::from_found(f)),
                    })
                    .collect();
                if out.is_empty() {
                    Err("no WiiM found yet".into())
                } else {
                    Ok(out)
                }
            }
        }
    }

    async fn try_connect(&self) -> Duration {
        let (generation, target, selecting) = {
            let slot = self.inner.slot.read().unwrap();
            (slot.generation, slot.target.clone(), slot.selecting)
        };
        if selecting > 0 {
            // The user's choice is connecting; it wakes us when it's done.
            return self.inner.cfg.poll_interval;
        }
        let candidates = match self.candidates(&target) {
            Ok(c) => c,
            Err(waiting) => {
                debug!("{waiting}; searching");
                self.publish_if_vacant(|s| s.connection = Connection::Searching);
                // Discovery wakes us when something turns up.
                return SEARCH_EVERY;
            }
        };

        let mut last_err = None;
        for candidate in candidates {
            let host = candidate.host.clone();
            match self.connect_to(candidate).await {
                Ok(dev) => match self.install(dev, Claim::Reconnect { generation }) {
                    // Either way there's a device to poll now.
                    Install::Done | Install::Superseded => return Duration::ZERO,
                },
                Err(e) => last_err = Some(format!("{host}: {e}")),
            }
        }
        let n = self.inner.connect_failures.fetch_add(1, Ordering::Relaxed) + 1;
        let msg = last_err.unwrap_or_default();
        if n == 1 {
            warn!("can't reach the WiiM ({msg}); will keep trying");
        } else {
            debug!("connect attempt {n} failed: {msg}");
        }
        self.publish_if_vacant(|s| s.connection = Connection::Searching);
        Duration::from_secs(2u64.saturating_pow(n.min(5)).min(30))
    }

    /// Identify the device at `candidate` (read-only `getStatusEx`), check
    /// it is the one meant, and find its AVTransport and USB library. Sends
    /// nothing that changes the device.
    async fn connect_to(&self, candidate: Candidate) -> Result<Device> {
        let Candidate { host, desc, expect } = candidate;
        let (client, status) =
            WiimClient::connect_with_timeout(&host, self.inner.cfg.wiim_timeout).await?;
        let info = status.device_info(&host);
        expect.check(&host, &info)?;

        let desc = match desc {
            Some(d) => Some(d),
            None => {
                let mut found = None;
                for url in self.inner.cfg.ports.renderer_urls(&host) {
                    if let Ok(d) = upnp::fetch_description(client.http(), &url).await {
                        found = Some(d);
                        break;
                    }
                }
                found
            }
        };
        let avt = desc
            .as_ref()
            .and_then(|d| d.service(upnp::AV_TRANSPORT))
            .cloned();
        info!(
            "connected to {:?} ({}) at {} via {}{}",
            info.name,
            info.model.as_deref().unwrap_or("unknown model"),
            host,
            client.base(),
            if avt.is_some() {
                ", with AVTransport"
            } else {
                ""
            }
        );
        // LinkPlay firmware serves the USB library with MiniDLNA on a fixed
        // port. Ask directly rather than trust SSDP to have heard it: it's
        // the library a user of this device most likely wants.
        let library_url = self.inner.cfg.ports.library_url(&host);
        let library = match upnp::fetch_description(&self.inner.http, &library_url).await {
            Ok(lib) => match (
                lib.service(upnp::CONTENT_DIRECTORY).cloned(),
                upnp::resolve_url(&lib.location).await,
            ) {
                (Some(cd), Some(addr)) => Some(Library {
                    id: server_id(&lib),
                    name: lib.friendly_name.clone(),
                    host: Host::from(addr.ip()),
                    cd,
                }),
                (None, _) | (Some(_), None) => None,
            },
            Err(e) => {
                debug!("no USB library on {host}: {e}");
                None
            }
        };
        Ok(Device::new(client, info, avt, library))
    }

    /// Make `dev` the installed device, if `claim` still allows it. From
    /// then on it is the device to reconnect to.
    fn install(&self, dev: Device, claim: Claim) -> Install {
        let library = dev
            .library
            .as_ref()
            .map(|l| (l.id.clone(), l.name.clone(), l.host.clone(), l.cd.clone()));
        {
            let mut slot = self.inner.slot.write().unwrap();
            let allowed = match claim {
                Claim::Reconnect { generation } => {
                    slot.generation == generation && slot.selecting == 0 && slot.device.is_none()
                }
                Claim::Select { generation } => slot.generation == generation,
            };
            if !allowed {
                debug!("not installing {:?}: a newer selection won", dev.info.name);
                return Install::Superseded;
            }
            let device = dev.info.clone();
            slot.target = Target::Known(Identity::of(&device));
            slot.device = Some(Arc::new(dev));
            self.inner.connect_failures.store(0, Ordering::Relaxed);
            // Under the lock: no poll of the session just replaced can
            // publish after this.
            self.send_snapshot(|s| {
                s.connection = Connection::Connected { device };
                s.player = PlayerState::default();
                s.queue = None;
            });
        }
        if let Some((id, name, host, cd)) = library {
            self.saw_server(id, &name, host, cd, Origin::Seen);
            // Its music root is looked up by discovery.
            self.inner.wake_discovery.notify_one();
        }
        Install::Done
    }

    /// Read-only: status, metadata, and (when it matters) AVTransport
    /// position. Then act on what the queue decided.
    async fn poll(&self, dev: &Arc<Device>) -> Result<()> {
        // A poll that overlaps a write may read the device from before it
        // (a "play" from before a Stop, the TrackURI from before a Next).
        // It still shows what it read (optimistic values cover the write),
        // but only a quiet poll may move the queue.
        let count = dev.quiet_count();
        // Nothing a poll reads says who answered it. Whoever stopped
        // answering may have been replaced at its address, and discovery may
        // have heard someone else there: then ask first, before reading
        // anything, so nothing another device says is ever shown as this
        // one's. Otherwise a poll costs nothing extra.
        self.vouch(dev).await?;
        let st = dev.client.player_status().await?;
        let meta = dev.client.meta_info().await.unwrap_or_else(|e| {
            debug!("getMetaInfo: {e}");
            None
        });
        let queued = dev.state.lock().unwrap().playback.queue().is_some();
        let want_position = queued || (st.duration_ms == 0 && st.transport == Transport::Playing);
        let witness = match &dev.avt {
            Some(avt) if want_position => Witness::AvTransport(
                upnp::position_info(dev.client.http(), avt)
                    .await
                    .map_err(|e| debug!("GetPositionInfo: {e}"))
                    .ok(),
            ),
            Some(_) => Witness::AvTransport(None),
            None => Witness::HttpOnly,
        };
        let pos = match &witness {
            Witness::AvTransport(p) => p.as_ref(),
            Witness::HttpOnly => None,
        };
        let mut player = player_state(&st, meta.as_ref(), pos);
        let obs = Observation {
            transport: player.transport,
            title: player.title.clone(),
            source: st.source.clone(),
            position_ms: player.position_ms,
            duration_ms: player.duration_ms,
            witness,
        };

        let (decision, queue) = {
            let mut state = dev.state.lock().unwrap();
            let quiet = count.filter(|c| dev.quiet_count() == Some(*c));
            let verdict = match (quiet, state.playback.queue_mut()) {
                (Some(c), Some(q)) => Some((c, q.observe(&obs, self.inner.cfg.track_grace))),
                (Some(_), None) | (None, Some(_) | None) => None,
            };
            let decision = match verdict {
                Some((count, Verdict::Advance(index))) => Decision::Advance { count, index },
                Some((_, Verdict::Finished)) => {
                    info!("queue finished");
                    state.playback = Playback::Idle;
                    Decision::Nothing
                }
                Some((_, Verdict::Replaced)) => {
                    info!("something else is playing; dropping the queue");
                    state.playback = Playback::External;
                    Decision::Nothing
                }
                Some((_, Verdict::Stay)) | None => Decision::Nothing,
            };
            let queue = state.playback.queue().map(|q| {
                // Our queue owns playback: the server's metadata for the
                // track beats whatever the device makes of a pushed URL.
                prefer_track(&mut player, q.current());
                q.info()
            });
            state.pending.apply(&mut player);
            (decision, queue)
        };

        let device = dev.info.clone();
        self.publish_for(dev, |s| {
            s.connection = Connection::Connected { device };
            s.player = player;
            s.queue = queue;
        });
        match decision {
            Decision::Advance { count, index } => self.advance(dev, count, index).await,
            Decision::Nothing => {}
        }
        Ok(())
    }
}

/// Run `task`, and run it again whenever it panics: a poll loop that died
/// would leave every front end showing a frozen "connected" forever.
fn supervise<F, Fut>(name: &'static str, restart_after: Duration, task: F)
where
    F: Fn() -> Fut + Send + 'static,
    Fut: Future<Output = ()> + Send + 'static,
{
    tokio::spawn(async move {
        loop {
            match tokio::spawn(task()).await {
                Ok(()) => return,
                Err(e) => match e.try_into_panic() {
                    Ok(panic) => {
                        error!(
                            "the {name} task panicked ({}); restarting it",
                            panic_message(panic.as_ref())
                        );
                        tokio::time::sleep(restart_after).await;
                    }
                    // Cancelled: the runtime is shutting down.
                    Err(_cancelled) => return,
                },
            }
        }
    });
}

fn panic_message(panic: &(dyn Any + Send)) -> &str {
    panic
        .downcast_ref::<&str>()
        .copied()
        .or_else(|| panic.downcast_ref::<String>().map(String::as_str))
        .unwrap_or("no message")
}

fn server_id(desc: &Description) -> ServerId {
    ServerId(if desc.udn.is_empty() {
        desc.location.clone()
    } else {
        desc.udn.clone()
    })
}

fn player_state(
    st: &PlayerStatus,
    meta: Option<&MetaInfo>,
    pos: Option<&PositionInfo>,
) -> PlayerState {
    let pick =
        |m: Option<&String>, fallback: &Option<String>| m.cloned().or_else(|| fallback.clone());
    PlayerState {
        transport: st.transport,
        title: pick(meta.and_then(|m| m.title.as_ref()), &st.title),
        artist: pick(meta.and_then(|m| m.artist.as_ref()), &st.artist),
        album: pick(meta.and_then(|m| m.album.as_ref()), &st.album),
        art_url: meta.and_then(|m| m.art_url.clone()),
        position_ms: match st.position_ms {
            0 => pos.and_then(|p| p.position_ms).unwrap_or(0),
            ms => ms,
        },
        // DLNA playback reports `totlen` 0 over HTTP; AVTransport knows.
        duration_ms: match st.duration_ms {
            0 => pos.and_then(|p| p.duration_ms).unwrap_or(0),
            ms => ms,
        },
        volume: st.volume,
        muted: st.muted,
        source: st.source.clone(),
        quality: meta.and_then(|m| m.quality),
        track_id: meta.and_then(|m| m.track_id.clone()),
    }
}

/// The queue's current track, over the device's idea of it (which, for a
/// pushed URL, is the URL as title and trackId "0"). The server's art is
/// also the browser-loadable one.
fn prefer_track(p: &mut PlayerState, track: &Track) {
    let m = &track.meta;
    if !m.title.is_empty() {
        p.title = Some(m.title.clone());
    }
    p.artist = m.artist.clone().or(p.artist.take());
    p.album = m.album.clone().or(p.album.take());
    p.art_url = m.art_url.clone().or(p.art_url.take());
    if let Some(d) = track.res.duration_ms {
        p.duration_ms = d;
    }
    p.track_id = Some(m.id.clone());
}

/// Renderers echo URIs back with their own escaping.
fn same_uri(a: &str, b: &str) -> bool {
    let norm = |s: &str| percent_decode(&upnp::unescape_amp(s));
    norm(a) == norm(b)
}

/// Whether `url` reaches a LinkPlay HTTP API, under any escaping of its
/// path a server would undo.
fn is_device_api(url: &Url) -> bool {
    let mut path = url.path().to_string();
    // Undo nested escapes too (`%2568` → `%68` → `h`), until nothing changes.
    for _ in 0..4 {
        let next = percent_decode(&path);
        if next == path {
            break;
        }
        path = next;
    }
    path.to_ascii_lowercase().contains("httpapi")
}

/// UDNs (`uuid:FF10A1B2-C3D4-…`) and `getStatusEx` uuids (`FF10A1B2C3D4…`,
/// truncated) in one comparable form.
fn norm_uuid(s: &str) -> String {
    s.trim()
        .trim_start_matches("uuid:")
        .chars()
        .filter(char::is_ascii_hexdigit)
        .collect::<String>()
        .to_ascii_lowercase()
}

/// The raster image type `b` is, by its magic bytes.
fn sniff_raster(b: &[u8]) -> Option<&'static str> {
    if b.starts_with(&[0xFF, 0xD8, 0xFF]) {
        Some("image/jpeg")
    } else if b.starts_with(b"\x89PNG\r\n\x1a\n") {
        Some("image/png")
    } else if b.starts_with(b"GIF87a") || b.starts_with(b"GIF89a") {
        Some("image/gif")
    } else if b.len() >= 12 && &b[..4] == b"RIFF" && &b[8..12] == b"WEBP" {
        Some("image/webp")
    } else if b.len() >= 14 && b.starts_with(b"BM") {
        Some("image/bmp")
    } else {
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn uri_comparison_tolerates_escaping() {
        assert!(same_uri(
            "http://nas/a%20b.flac?x=1&amp;y=2",
            "http://nas/a b.flac?x=1&y=2"
        ));
        assert!(!same_uri("http://nas/a.flac", "http://nas/b.flac"));
    }

    #[test]
    fn identities_compare_across_uuid_spellings() {
        // getStatusEx and description.xml from the real devices on the LAN:
        // the status uuid is a prefix of the UDN on WiiM and LinkPlay 4.6.
        let study = Identity {
            name: "study".into(),
            uuid: norm_uuid("FF10A1B2C3D4E5F60718293A"),
            host: "10.0.0.41".parse().unwrap(),
        };
        assert!(study.is(&norm_uuid("uuid:FF10A1B2-C3D4-E5F6-0718-293AFF10A1B2"), "x"));
        // The "tv" shares the first 8 hex digits, and is someone else.
        assert!(!study.is(
            &norm_uuid("uuid:FF10A1B2-4B5C-6D7E-8F90-A1B2FF10A1B2"),
            "study"
        ));
        assert!(!study.is(&norm_uuid("FF20B1C2D3E4F5061728394A"), "study"));
        // Without a uuid on one side, the name decides.
        assert!(study.is("", "Study"));
        assert!(!study.is("", "bedroom"));
    }

    #[test]
    fn raster_sniffing_refuses_markup() {
        assert_eq!(sniff_raster(&[0xFF, 0xD8, 0xFF, 0xE0]), Some("image/jpeg"));
        assert_eq!(sniff_raster(b"GIF89a.."), Some("image/gif"));
        assert_eq!(sniff_raster(b"<html>"), None);
        assert_eq!(
            sniff_raster(b"<svg xmlns='http://www.w3.org/2000/svg'/>"),
            None
        );
        assert_eq!(sniff_raster(b"<?xml version='1.0'?><svg/>"), None);
    }

    #[test]
    fn device_api_spotted_under_any_escaping() {
        for url in [
            "http://10.0.0.41/httpapi.asp?command=reboot",
            "http://10.0.0.41/httpapi%2Easp?command=reboot",
            "http://10.0.0.41/%68ttpapi.asp?command=reboot",
            "http://10.0.0.41/%2568ttpapi.asp",
            "http://10.0.0.41/HTTPAPI.ASP",
        ] {
            assert!(is_device_api(&Url::parse(url).unwrap()), "{url}");
        }
        assert!(!is_device_api(
            &Url::parse("https://10.0.0.41/data/AlbumArt.jpg").unwrap()
        ));
    }

    #[test]
    fn art_ledger_is_bounded_and_keeps_recent() {
        let mut ledger = ArtLedger::default();
        ledger.note("http://a/0");
        for i in 1..ART_GENERATION * 2 {
            ledger.note(&format!("http://a/{i}"));
            if i == ART_GENERATION {
                // Still in use: shown again just before it would go.
                assert!(ledger.shown("http://a/0"));
            }
        }
        assert!(ledger.current.len() + ledger.previous.len() <= ART_GENERATION * 2);
        assert!(ledger.shown(&format!("http://a/{}", ART_GENERATION * 2 - 1)));
        assert!(!ledger.shown("http://a/1"), "old and unused: forgotten");
        assert!(!ledger.shown("http://never/shown"));
    }

    #[test]
    fn finished_needs_a_known_length_and_never_overflows() {
        assert!(!finished(178_000, None), "unknown length: hold");
        assert!(!finished(178_000, Some(0)));
        assert!(finished(178_000, Some(180_000)));
        assert!(!finished(30_000, Some(180_000)));
        assert!(finished(u64::MAX, Some(180_000)), "saturates, no overflow");
    }

    #[tokio::test]
    async fn a_panicking_task_is_restarted() {
        let runs = Arc::new(AtomicU32::new(0));
        let done = Arc::new(Notify::new());
        let (r, d) = (runs.clone(), done.clone());
        supervise("test", Duration::from_millis(1), move || {
            let (r, d) = (r.clone(), d.clone());
            async move {
                if r.fetch_add(1, Ordering::SeqCst) == 0 {
                    panic!("first run fails");
                }
                d.notify_one();
            }
        });
        tokio::time::timeout(Duration::from_secs(5), done.notified())
            .await
            .expect("restarted after the panic");
        assert_eq!(runs.load(Ordering::SeqCst), 2);
    }

    #[test]
    fn pending_holds_until_confirmed_or_expired() {
        let mut p = Pending {
            volume: Some((Volume::new(40), Instant::now())),
            ..Default::default()
        };
        let mut s = PlayerState {
            volume: Volume::new(17),
            ..Default::default()
        };
        p.apply(&mut s);
        assert_eq!(s.volume.get(), 40, "stale poll must not undo the slider");
        p.apply(&mut s);
        assert!(p.volume.is_none(), "confirmed value is released");
        p.volume = Some((
            Volume::new(60),
            Instant::now() - HOLD - Duration::from_millis(1),
        ));
        p.apply(&mut s);
        assert_eq!(s.volume.get(), 40, "expired value gives way to the device");
    }
}
