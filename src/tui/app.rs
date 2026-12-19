//! The TUI's state and its one pure transition, [`update`]: a message and
//! the time in, the new state and a list of [`Effect`]s out. Nothing here
//! touches the terminal or the controller, so all of it runs in plain tests.

use std::iter;
use std::time::{Duration, Instant};

use crossterm::event::KeyEvent;

use crate::controller::ControlError;
use crate::model::{
    BrowseEntry, Command, Connection, DeviceInfo, Host, MediaServer, ObjectId, Preset, ServerId,
    Snapshot, Transport, UpnpClass, Volume,
};

use super::keys::{self, Action, Motion};
use super::text;
use super::theme::Theme;

/// A failed action shows in the footer this long, as on the web.
pub const NOTICE_FOR: Duration = Duration::from_secs(4);
/// Volume keys are sent once they stop for this long, so holding `+` is one
/// request rather than thirty.
pub const VOLUME_QUIET: Duration = Duration::from_millis(250);
/// Until discovery has found a media server, ask again this often.
pub const SERVERS_RETRY: Duration = Duration::from_secs(3);
/// SSDP answers trickle in: while the WiiM's own library hasn't turned up
/// (it may have none), keep asking this many more times.
const OWN_SERVER_TRIES: u8 = 10;
/// Nothing pending: still wake now and then (a notice may have expired).
const IDLE_WAKE: Duration = Duration::from_secs(1);
/// The web names the music root "music" until the root listing says better.
const MUSIC: &str = "music";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Tab {
    Library,
    Presets,
    Devices,
}

impl Tab {
    pub const ALL: [Tab; 3] = [Tab::Library, Tab::Presets, Tab::Devices];

    pub fn label(self) -> &'static str {
        match self {
            Tab::Library => "library",
            Tab::Presets => "presets",
            Tab::Devices => "devices",
        }
    }

    fn next(self) -> Tab {
        match self {
            Tab::Library => Tab::Presets,
            Tab::Presets => Tab::Devices,
            Tab::Devices => Tab::Library,
        }
    }

    fn prev(self) -> Tab {
        match self {
            Tab::Library => Tab::Devices,
            Tab::Presets => Tab::Library,
            Tab::Devices => Tab::Presets,
        }
    }
}

/// What keys mean right now. The filter text itself lives on the library
/// [`Level`] it narrows, so it survives leaving `Filter` and coming back.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Mode {
    Normal,
    /// Printable keys type into the current listing's filter.
    Filter,
    Help,
}

#[derive(Debug, Clone, PartialEq)]
pub enum Load<T> {
    Unasked,
    Loading,
    Ready(T),
    Failed(String),
}

impl<T> Load<T> {
    pub fn ready(&self) -> Option<&T> {
        match self {
            Load::Ready(t) => Some(t),
            Load::Unasked | Load::Loading | Load::Failed(_) => None,
        }
    }
}

/// A selection in a list, and which row is at the top of the view.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Cursor {
    pub selected: usize,
    pub offset: usize,
}

impl Cursor {
    fn at(selected: usize) -> Self {
        Self {
            selected,
            offset: 0,
        }
    }

    fn go(&mut self, m: Motion, len: usize, rows: usize) {
        let Some(last) = len.checked_sub(1) else {
            *self = Self::default();
            return;
        };
        // A page keeps one row of the last one on screen.
        let page = rows.max(2) - 1;
        let half = (rows / 2).max(1);
        let s = self.selected;
        self.selected = match m {
            Motion::Up(n) => s.saturating_sub(n),
            Motion::Down(n) => s.saturating_add(n),
            Motion::PageUp => s.saturating_sub(page),
            Motion::PageDown => s.saturating_add(page),
            Motion::HalfUp => s.saturating_sub(half),
            Motion::HalfDown => s.saturating_add(half),
            Motion::Top => 0,
            Motion::Bottom => last,
        }
        .min(last);
        self.keep_visible(len, rows);
    }

    /// Scroll as little as possible to keep the selection in view.
    pub fn keep_visible(&mut self, len: usize, rows: usize) {
        if len == 0 {
            *self = Self::default();
            return;
        }
        let rows = rows.max(1);
        self.selected = self.selected.min(len - 1);
        if self.selected < self.offset {
            self.offset = self.selected;
        } else if self.selected >= self.offset + rows {
            self.offset = self.selected + 1 - rows;
        }
        self.offset = self.offset.min(len.saturating_sub(rows));
    }

    /// The rows to draw for a viewport `update` may not have seen yet (a
    /// resize lands on screen before its `ListRows` message does).
    pub fn window(&self, len: usize, rows: usize) -> std::ops::Range<usize> {
        let mut c = *self;
        c.keep_visible(len, rows);
        c.offset..(c.offset + rows).min(len)
    }
}

/// One container's children, ready to show and filter.
#[derive(Debug, Clone, PartialEq)]
pub struct Listing {
    pub entries: Vec<BrowseEntry>,
    /// Lowercased title / artist / album per entry, made once per listing
    /// rather than per keystroke.
    keys: Vec<String>,
    /// Indices into `entries` that pass the filter, in order.
    pub shown: Vec<usize>,
    /// "92 albums", "1 folder · 7 tracks".
    pub summary: String,
    /// Items the WiiM can play.
    pub playable: usize,
    /// Some row names an artist: worth a column.
    pub has_artist: bool,
}

impl Listing {
    pub fn new(entries: Vec<BrowseEntry>, filter: &str) -> Self {
        let keys = entries.iter().map(search_key).collect();
        let (summary, playable) = summarize(&entries);
        let has_artist = entries.iter().any(|e| artist_of(e).is_some());
        let mut l = Self {
            entries,
            keys,
            shown: Vec::new(),
            summary,
            playable,
            has_artist,
        };
        l.refilter(filter);
        l
    }

    fn refilter(&mut self, filter: &str) {
        let filter = filter.to_lowercase();
        let words: Vec<&str> = filter.split_whitespace().collect();
        self.shown = (0..self.entries.len())
            .filter(|&i| words.iter().all(|w| self.keys[i].contains(w)))
            .collect();
    }

    /// The entry on row `row` of the filtered list.
    pub fn row(&self, row: usize) -> Option<&BrowseEntry> {
        self.shown.get(row).map(|&i| &self.entries[i])
    }
}

pub fn artist_of(e: &BrowseEntry) -> Option<&str> {
    match e {
        BrowseEntry::Container { artist, .. } | BrowseEntry::Item { artist, .. } => {
            artist.as_deref().filter(|a| !a.is_empty())
        }
    }
}

fn class_of(e: &BrowseEntry) -> &UpnpClass {
    match e {
        BrowseEntry::Container { class, .. } | BrowseEntry::Item { class, .. } => class,
    }
}

fn search_key(e: &BrowseEntry) -> String {
    match e {
        BrowseEntry::Container { title, artist, .. } => {
            format!("{title}\n{}", artist.as_deref().unwrap_or_default())
        }
        BrowseEntry::Item {
            title,
            artist,
            album,
            ..
        } => format!(
            "{title}\n{}\n{}",
            artist.as_deref().unwrap_or_default(),
            album.as_deref().unwrap_or_default()
        ),
    }
    .to_lowercase()
}

/// The web's listing head: "92 albums" reads better than "92 folders" when
/// they all are.
fn summarize(entries: &[BrowseEntry]) -> (String, usize) {
    let mut containers = Vec::new();
    let mut items = Vec::new();
    let mut playable = 0;
    for e in entries {
        match e {
            BrowseEntry::Container { .. } => containers.push(e),
            BrowseEntry::Item { playable: p, .. } => {
                items.push(e);
                playable += usize::from(*p);
            }
        }
    }
    let word = |list: &[&BrowseEntry], fallback: &'static str| {
        let first = list.first().map(|e| class_of(e));
        match first {
            Some(c) if list.iter().all(|e| class_of(e) == c) => {
                text::class_plural(c).unwrap_or(fallback)
            }
            Some(_) | None => fallback,
        }
    };
    let parts: Vec<String> = [
        (containers.len(), word(&containers, "folders")),
        (items.len(), word(&items, "items")),
    ]
    .into_iter()
    .filter(|&(n, _)| n > 0)
    .map(|(n, w)| text::count_of(n, w))
    .collect();
    (parts.join(" · "), playable)
}

/// One step of the path into a media server.
#[derive(Debug, Clone, PartialEq)]
pub struct Level {
    pub id: ObjectId,
    pub title: String,
    pub load: Load<Listing>,
    pub cursor: Cursor,
    pub filter: String,
}

impl Level {
    fn new(id: ObjectId, title: String) -> Self {
        Self {
            id,
            title,
            load: Load::Loading,
            cursor: Cursor::default(),
            filter: String::new(),
        }
    }

    pub fn selected(&self) -> Option<&BrowseEntry> {
        self.load.ready()?.row(self.cursor.selected)
    }

    /// Narrow to `filter`, keeping the selected entry if it still shows.
    fn set_filter(&mut self, filter: String, rows: usize) {
        self.filter = filter;
        match &mut self.load {
            Load::Ready(l) => {
                let kept = l.shown.get(self.cursor.selected).copied();
                l.refilter(&self.filter);
                self.cursor.selected = kept
                    .and_then(|i| l.shown.iter().position(|&j| j == i))
                    .unwrap_or(0);
                self.cursor.keep_visible(l.shown.len(), rows);
            }
            // Applied when the listing arrives.
            Load::Unasked | Load::Loading | Load::Failed(_) => {}
        }
    }
}

/// Whether the library follows the device's own media server (the default:
/// switch WiiM, switch library) or one the user picked.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Pick {
    Followed,
    Chosen,
}

/// Inside a media server. The path is never empty: `here` is its end.
#[derive(Debug, Clone, PartialEq)]
pub struct Browse {
    pub server: MediaServer,
    pub pick: Pick,
    /// The WiiM connected when this server was opened.
    device: Option<Host>,
    pub parents: Vec<Level>,
    pub here: Level,
}

impl Browse {
    /// Still where `start_at` put us, untouched: following a better server
    /// now would not yank anyone out of a folder, off a row they moved to,
    /// or away from a filter they typed.
    fn at_start(&self) -> bool {
        let untouched = self.here.cursor == Cursor::default() && self.here.filter.is_empty();
        untouched
            && match &self.server.music_root {
                Some(music) if *music != ObjectId::root() => {
                    self.parents.len() == 1 && self.here.id == *music
                }
                Some(_) | None => self.parents.is_empty(),
            }
    }

    pub fn trail(&self) -> impl Iterator<Item = &Level> {
        self.parents.iter().chain(iter::once(&self.here))
    }

    fn levels_mut(&mut self) -> impl Iterator<Item = &mut Level> {
        self.parents.iter_mut().chain(iter::once(&mut self.here))
    }
}

#[derive(Debug, Clone, PartialEq)]
pub enum Place {
    /// No media server found yet.
    Waiting,
    /// Backed out of a server's root: the list of servers.
    Servers(Cursor),
    Browse(Box<Browse>),
}

#[derive(Debug, Clone, PartialEq)]
pub struct Library {
    pub servers: Load<Vec<MediaServer>>,
    retry_servers: Option<Instant>,
    /// Asks left while the connected WiiM's own server hasn't appeared.
    own_tries: u8,
    pub place: Place,
    /// A `play` in flight for this row ("starting…").
    pub starting: Option<ObjectId>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Presets {
    pub load: Load<Vec<Preset>>,
    /// The device they were asked of: presets live on the WiiM.
    pub host: Option<Host>,
    pub cursor: Cursor,
    pub starting: Option<u32>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Devices {
    /// By name: discovery order shifts from run to run, a list you use
    /// every evening shouldn't.
    pub load: Load<Vec<DeviceInfo>>,
    pub cursor: Cursor,
    pub switching: Option<Host>,
}

/// The volume the user is asking for, while they are asking, and of which
/// device: the one on screen when the keys were pressed. An absolute volume
/// worked out for one speaker must never be sent to another, so the send
/// is pinned to `device` (the controller refuses it if that's no longer
/// the one connected), and a change of device drops the intent. Snapshots
/// don't move the number meanwhile: they'd be a step behind the keys.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum VolumeIntent {
    /// Showing the device's own value.
    Settled,
    /// Keys pressed; sent at `send_at` unless another comes first.
    Gathering {
        device: Host,
        target: Volume,
        send_at: Instant,
    },
    /// `target` is on its way; `then` is what keys asked for since.
    Sending {
        device: Host,
        target: Volume,
        then: Option<(Volume, Instant)>,
    },
}

impl VolumeIntent {
    /// The device this volume is for, while there is one.
    fn device(&self) -> Option<&Host> {
        match self {
            Self::Settled => None,
            Self::Gathering { device, .. } | Self::Sending { device, .. } => Some(device),
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct Notice {
    pub text: String,
    until: Instant,
}

/// Everything that can happen to the TUI.
#[derive(Debug)]
pub enum Msg {
    Key(KeyEvent),
    Snapshot(Box<Snapshot>),
    /// `device` is the one connected when they were asked for: the order
    /// is that device's (its own library first).
    Servers {
        device: Option<Host>,
        list: Vec<MediaServer>,
    },
    Browsed {
        server: ServerId,
        id: ObjectId,
        result: Result<Vec<BrowseEntry>, String>,
    },
    Presets {
        host: Host,
        result: Result<Vec<Preset>, String>,
    },
    Devices(Vec<DeviceInfo>),
    /// A command sent to `device` came back.
    Commanded {
        device: Host,
        cmd: Command,
        result: Result<(), String>,
    },
    Played {
        id: ObjectId,
        result: Result<(), String>,
    },
    Selected {
        host: Host,
        result: Result<(), String>,
    },
    /// The browser opener finished (`ok` is whether it exited cleanly).
    WebOpened {
        url: String,
        ok: bool,
    },
    /// How many list rows the screen has (after a resize).
    ListRows(u16),
    Tick,
}

/// Work for the run loop. Each finishes with a [`Msg`]. Writes to the
/// player name the device the screen showed when the user acted; the
/// controller refuses them if another is connected by the time they run.
#[derive(Debug, Clone, PartialEq)]
pub enum Effect {
    Command {
        device: Host,
        cmd: Command,
    },
    Browse {
        server: ServerId,
        id: ObjectId,
    },
    Play {
        device: Host,
        server: ServerId,
        id: ObjectId,
    },
    SelectDevice(Host),
    LoadServers {
        device: Option<Host>,
    },
    LoadPresets(Host),
    LoadDevices,
    /// Hand the web remote's URL to the platform's opener.
    OpenWeb(String),
    Quit,
}

/// What Enter / l would act on in the library.
enum Target {
    Nothing,
    Server(MediaServer, Pick),
    Container {
        id: ObjectId,
        title: String,
    },
    Item {
        id: ObjectId,
        title: String,
        playable: bool,
    },
}

#[derive(Debug, Clone, PartialEq)]
pub struct App {
    pub theme: Theme,
    pub now: Instant,
    pub snap: Snapshot,
    snap_at: Instant,
    pub tab: Tab,
    pub mode: Mode,
    pub library: Library,
    pub presets: Presets,
    pub devices: Devices,
    volume: VolumeIntent,
    notice: Option<Notice>,
    list_rows: usize,
}

impl App {
    pub fn new(snap: Snapshot, theme: Theme, now: Instant) -> (Self, Vec<Effect>) {
        let app = Self {
            theme,
            now,
            snap,
            snap_at: now,
            tab: Tab::Library,
            mode: Mode::Normal,
            library: Library {
                servers: Load::Loading,
                retry_servers: None,
                own_tries: OWN_SERVER_TRIES,
                place: Place::Waiting,
                starting: None,
            },
            presets: Presets {
                load: Load::Unasked,
                host: None,
                cursor: Cursor::default(),
                starting: None,
            },
            devices: Devices {
                load: Load::Unasked,
                cursor: Cursor::default(),
                switching: None,
            },
            volume: VolumeIntent::Settled,
            notice: None,
            list_rows: 0,
        };
        let fx = vec![app.load_servers()];
        (app, fx)
    }

    fn load_servers(&self) -> Effect {
        Effect::LoadServers {
            device: self.device_host().cloned(),
        }
    }

    pub fn list_rows(&self) -> usize {
        self.list_rows
    }

    /// Where playback is now, between snapshots. Lost, the last-known
    /// position is all there is: don't invent progress.
    pub fn position_ms(&self) -> u64 {
        let p = &self.snap.player;
        match p.transport {
            Transport::Playing if self.snap.is_connected() => {
                let since = self.now.saturating_duration_since(self.snap_at);
                let pos = p
                    .position_ms
                    .saturating_add(u64::try_from(since.as_millis()).unwrap_or(u64::MAX));
                match p.duration_ms {
                    0 => pos,
                    d => pos.min(d),
                }
            }
            Transport::Playing
            | Transport::Paused
            | Transport::Stopped
            | Transport::Loading
            | Transport::Idle
            | Transport::Unknown => p.position_ms,
        }
    }

    /// The volume to show: the keys' while they're at it, else the device's.
    pub fn volume(&self) -> Volume {
        match &self.volume {
            VolumeIntent::Settled => self.snap.player.volume,
            VolumeIntent::Gathering { target, .. }
            | VolumeIntent::Sending {
                then: Some((target, _)),
                ..
            }
            | VolumeIntent::Sending {
                target, then: None, ..
            } => *target,
        }
    }

    #[cfg(test)]
    pub fn volume_intent(&self) -> &VolumeIntent {
        &self.volume
    }

    pub fn notice(&self) -> Option<&str> {
        self.notice
            .as_ref()
            .filter(|n| self.now < n.until)
            .map(|n| n.text.as_str())
    }

    pub fn device_host(&self) -> Option<&Host> {
        self.snap.device().map(|d| &d.host)
    }

    /// The device player commands go to: the one on screen, while it's
    /// answering. Lost or searching, there is none to send them to.
    fn connected_host(&self) -> Option<Host> {
        match &self.snap.connection {
            Connection::Connected { device } => Some(device.host.clone()),
            Connection::Searching | Connection::Lost { .. } => None,
        }
    }

    /// The row for the playing track: by object id when the device says,
    /// else by title (and artist, when both know one), as the web does.
    pub fn is_now(&self, e: &BrowseEntry) -> bool {
        match e {
            BrowseEntry::Container { .. } => false,
            BrowseEntry::Item {
                id, title, artist, ..
            } => {
                let p = &self.snap.player;
                match (&p.track_id, &p.title) {
                    (Some(now), _) => id == now,
                    (None, Some(now)) => {
                        title == now
                            && match (artist, &p.artist) {
                                (Some(a), Some(b)) => a == b,
                                (Some(_), None) | (None, Some(_)) | (None, None) => true,
                            }
                    }
                    (None, None) => false,
                }
            }
        }
    }

    /// A container on the way to the playing track. Object ids are opaque by
    /// the spec, but the servers here (LinkPlay, MiniDLNA, Synology) all nest
    /// them as `parent$child`; a wrong guess only lights a marker.
    pub fn holds_now(&self, e: &BrowseEntry) -> bool {
        match (e, &self.snap.player.track_id) {
            (BrowseEntry::Container { id, .. }, Some(now)) => now
                .0
                .strip_prefix(id.0.as_str())
                .is_some_and(|rest| rest.starts_with('$')),
            (BrowseEntry::Container { .. }, None) | (BrowseEntry::Item { .. }, _) => false,
        }
    }

    /// How long the loop may sleep before something here is due: a volume
    /// to send, a notice to clear, or the clock's next second.
    pub fn next_wake(&self) -> Duration {
        let mut wake = IDLE_WAKE;
        let mut by = |at: Instant| wake = wake.min(at.saturating_duration_since(self.now));
        if let Some(n) = &self.notice {
            by(n.until);
        }
        match &self.volume {
            VolumeIntent::Gathering { send_at, .. } => by(*send_at),
            // In flight: its answer wakes the loop.
            VolumeIntent::Settled | VolumeIntent::Sending { .. } => {}
        }
        if let Some(at) = self.library.retry_servers {
            by(at);
        }
        let p = &self.snap.player;
        // Held at the end, the clock has no next second to wait for.
        let at_end = p.duration_ms > 0 && self.position_ms() >= p.duration_ms;
        let moving = match p.transport {
            Transport::Playing => self.snap.is_connected() && !at_end,
            Transport::Paused
            | Transport::Stopped
            | Transport::Loading
            | Transport::Idle
            | Transport::Unknown => false,
        };
        if moving {
            let into = self.position_ms() % 1000;
            wake = wake.min(Duration::from_millis(1000 - into));
        }
        wake.max(Duration::from_millis(1))
    }

    pub fn browse(&self) -> Option<&Browse> {
        match &self.library.place {
            Place::Browse(b) => Some(b),
            Place::Waiting | Place::Servers(_) => None,
        }
    }

    fn browse_mut(&mut self) -> Option<&mut Browse> {
        match &mut self.library.place {
            Place::Browse(b) => Some(b),
            Place::Waiting | Place::Servers(_) => None,
        }
    }

    fn flash(&mut self, text: impl Into<String>) {
        self.notice = Some(Notice {
            text: text.into(),
            until: self.now + NOTICE_FOR,
        });
    }

    /// Player commands want a device that's answering, like the web's
    /// disabled buttons, and go to that device only.
    fn command(&mut self, cmd: Command, fx: &mut Vec<Effect>) {
        match self.connected_host() {
            Some(device) => fx.push(Effect::Command { device, cmd }),
            None => self.flash(ControlError::NoDevice.to_string()),
        }
    }

    /// The current tab's list cursor and its length.
    fn list_mut(&mut self) -> Option<(&mut Cursor, usize)> {
        match self.tab {
            Tab::Library => match &mut self.library.place {
                Place::Waiting => None,
                Place::Servers(c) => Some((c, self.library.servers.ready().map_or(0, Vec::len))),
                Place::Browse(b) => {
                    let len = b.here.load.ready()?.shown.len();
                    Some((&mut b.here.cursor, len))
                }
            },
            Tab::Presets => {
                let len = self.presets.load.ready()?.len();
                Some((&mut self.presets.cursor, len))
            }
            Tab::Devices => {
                let len = self.devices.load.ready()?.len();
                Some((&mut self.devices.cursor, len))
            }
        }
    }

    fn act(&mut self, action: Action, fx: &mut Vec<Effect>) {
        match action {
            Action::Quit => {
                // A volume not sent yet would be lost with the process;
                // the loop lets queued writes finish before it exits.
                match &self.volume {
                    VolumeIntent::Gathering { device, target, .. }
                    | VolumeIntent::Sending {
                        device,
                        then: Some((target, _)),
                        ..
                    } => fx.push(Effect::Command {
                        device: device.clone(),
                        cmd: Command::Volume(*target),
                    }),
                    VolumeIntent::Settled | VolumeIntent::Sending { then: None, .. } => {}
                }
                fx.push(Effect::Quit);
            }
            Action::Help => self.mode = Mode::Help,
            Action::CloseHelp => self.mode = Mode::Normal,
            Action::GoTab(tab) => self.go_tab(tab, fx),
            Action::NextTab => self.go_tab(self.tab.next(), fx),
            Action::PrevTab => self.go_tab(self.tab.prev(), fx),
            // From what's on screen rather than a blind toggle: if the screen
            // is a beat stale, the key still does what the screen says.
            Action::PlayPause => {
                let cmd = if text::is_active(self.snap.player.transport) {
                    Command::Pause
                } else {
                    Command::Play
                };
                self.command(cmd, fx);
            }
            Action::Stop => self.command(Command::Stop, fx),
            Action::Next => self.command(Command::Next, fx),
            Action::Prev => self.command(Command::Prev, fx),
            Action::Volume(delta) => self.nudge_volume(delta),
            Action::Mute => self.command(Command::Mute(!self.snap.player.muted), fx),
            Action::Seek(s) => self.command(Command::SeekDelta(s), fx),
            Action::Move(m) => {
                let rows = self.list_rows;
                if let Some((c, len)) = self.list_mut() {
                    c.go(m, len, rows);
                }
            }
            Action::Activate => match self.tab {
                Tab::Library => match self.library_target() {
                    Target::Nothing => {}
                    Target::Server(s, pick) => self.start_at(s, pick, fx),
                    Target::Container { id, title } => self.open(id, title, fx),
                    Target::Item {
                        id, playable: true, ..
                    } => self.play(id, fx),
                    Target::Item {
                        title,
                        playable: false,
                        ..
                    } => self.flash(format!("{title:?} is not playable")),
                },
                Tab::Presets => self.play_preset(fx),
                Tab::Devices => self.switch_device(fx),
            },
            Action::Descend => match self.tab {
                Tab::Library => match self.library_target() {
                    Target::Server(s, pick) => self.start_at(s, pick, fx),
                    Target::Container { id, title } => self.open(id, title, fx),
                    Target::Nothing | Target::Item { .. } => {}
                },
                Tab::Presets | Tab::Devices => {}
            },
            Action::Back => match self.tab {
                Tab::Library => self.back(fx),
                Tab::Presets | Tab::Devices => {}
            },
            Action::PlayAll => match self.tab {
                Tab::Library => self.play_all(fx),
                Tab::Presets | Tab::Devices => {}
            },
            Action::Refresh => self.refresh(fx),
            Action::OpenWeb => match self.snap.web_url.clone() {
                Some(url) => fx.push(Effect::OpenWeb(url)),
                None => self.flash("web remote is off (started with --no-web)"),
            },
            Action::FilterStart => {
                let ready = self.browse().is_some_and(|b| b.here.load.ready().is_some());
                if self.tab == Tab::Library && ready {
                    self.mode = Mode::Filter;
                }
            }
            Action::FilterType(c) => self.edit_filter(|f| f.push(c)),
            Action::FilterErase => {
                let empty = self.browse().is_none_or(|b| b.here.filter.is_empty());
                if empty {
                    self.end_filter(fx);
                } else {
                    self.edit_filter(|f| {
                        f.pop();
                    });
                }
            }
            Action::FilterKill => self.edit_filter(String::clear),
            Action::FilterAccept => self.end_filter(fx),
            Action::FilterCancel => {
                self.edit_filter(String::clear);
                self.end_filter(fx);
            }
            Action::ClearFilter => self.edit_filter(String::clear),
        }
    }

    /// Keys back to moving. A switch of WiiM that came while the filter was
    /// being typed left the library on the old one's server (keys typed as
    /// text must not turn into commands mid-word): follow it now.
    fn end_filter(&mut self, fx: &mut Vec<Effect>) {
        self.mode = Mode::Normal;
        let stale = self
            .browse()
            .is_some_and(|b| b.pick == Pick::Followed && b.device.as_ref() != self.device_host());
        if stale {
            fx.push(self.load_servers());
        }
    }

    fn edit_filter(&mut self, edit: impl FnOnce(&mut String)) {
        let rows = self.list_rows;
        if let Some(b) = self.browse_mut() {
            let mut f = std::mem::take(&mut b.here.filter);
            edit(&mut f);
            b.here.set_filter(f, rows);
        }
    }

    fn go_tab(&mut self, tab: Tab, fx: &mut Vec<Effect>) {
        self.tab = tab;
        match tab {
            Tab::Library => {}
            Tab::Presets => match self.presets.load {
                Load::Unasked | Load::Failed(_) => self.load_presets(fx),
                Load::Loading | Load::Ready(_) => {}
            },
            // Discovery may have turned up another WiiM meanwhile.
            Tab::Devices => self.load_devices(fx),
        }
        let rows = self.list_rows;
        if let Some((c, len)) = self.list_mut() {
            c.keep_visible(len, rows);
        }
    }

    fn load_presets(&mut self, fx: &mut Vec<Effect>) {
        match self.device_host().cloned() {
            Some(host) => {
                self.presets.host = Some(host.clone());
                self.presets.load = Load::Loading;
                fx.push(Effect::LoadPresets(host));
            }
            None => {
                self.presets.host = None;
                self.presets.load = Load::Unasked;
            }
        }
    }

    fn load_devices(&mut self, fx: &mut Vec<Effect>) {
        match self.devices.load {
            Load::Unasked | Load::Failed(_) => self.devices.load = Load::Loading,
            // Keep showing the list while it refreshes.
            Load::Loading | Load::Ready(_) => {}
        }
        fx.push(Effect::LoadDevices);
    }

    fn nudge_volume(&mut self, delta: i8) {
        let Some(device) = self.connected_host() else {
            self.flash(ControlError::NoDevice.to_string());
            return;
        };
        let target = self.volume().saturating_add(delta);
        let send_at = self.now + VOLUME_QUIET;
        self.volume = match std::mem::replace(&mut self.volume, VolumeIntent::Settled) {
            VolumeIntent::Sending {
                device: to,
                target: sent,
                ..
            } if to == device => VolumeIntent::Sending {
                device: to,
                target: sent,
                then: Some((target, send_at)),
            },
            // (A send to another device can't be pending: a change of
            // device drops it. If one were, this starts afresh.)
            VolumeIntent::Settled
            | VolumeIntent::Gathering { .. }
            | VolumeIntent::Sending { .. } => VolumeIntent::Gathering {
                device,
                target,
                send_at,
            },
        };
    }

    fn library_target(&self) -> Target {
        match &self.library.place {
            Place::Waiting => Target::Nothing,
            Place::Servers(c) => {
                let list = self.library.servers.ready().map_or(&[][..], Vec::as_slice);
                match list.get(c.selected) {
                    // Choosing the default means "follow the device" again.
                    Some(s) => {
                        let pick = if c.selected == 0 {
                            Pick::Followed
                        } else {
                            Pick::Chosen
                        };
                        Target::Server(s.clone(), pick)
                    }
                    None => Target::Nothing,
                }
            }
            Place::Browse(b) => match b.here.selected() {
                None => Target::Nothing,
                Some(BrowseEntry::Container { id, title, .. }) => Target::Container {
                    id: id.clone(),
                    title: title.clone(),
                },
                Some(BrowseEntry::Item {
                    id,
                    title,
                    playable,
                    ..
                }) => Target::Item {
                    id: id.clone(),
                    title: title.clone(),
                    playable: *playable,
                },
            },
        }
    }

    /// Open a server where its music is. A WiiM's root is Pictures / Video /
    /// Music / Browse Folders; nobody wants to pick "Music" every time, but
    /// the root stays one step back.
    fn start_at(&mut self, server: MediaServer, pick: Pick, fx: &mut Vec<Effect>) {
        // A new view: a filter being typed belonged to the old one.
        self.mode = match self.mode {
            Mode::Filter => Mode::Normal,
            m @ (Mode::Normal | Mode::Help) => m,
        };
        let device = self.device_host().cloned();
        let root = Level::new(ObjectId::root(), server.name.clone());
        let browse = match &server.music_root {
            Some(music) if *music != root.id => {
                fx.push(Effect::Browse {
                    server: server.id.clone(),
                    id: music.clone(),
                });
                // The root's listing names the music root properly.
                fx.push(Effect::Browse {
                    server: server.id.clone(),
                    id: root.id.clone(),
                });
                Browse {
                    here: Level::new(music.clone(), MUSIC.into()),
                    parents: vec![root],
                    server,
                    pick,
                    device,
                }
            }
            Some(_) | None => {
                fx.push(Effect::Browse {
                    server: server.id.clone(),
                    id: root.id.clone(),
                });
                Browse {
                    here: root,
                    parents: Vec::new(),
                    server,
                    pick,
                    device,
                }
            }
        };
        self.library.place = Place::Browse(Box::new(browse));
    }

    fn open(&mut self, id: ObjectId, title: String, fx: &mut Vec<Effect>) {
        if let Some(b) = self.browse_mut() {
            let parent = std::mem::replace(&mut b.here, Level::new(id.clone(), title));
            b.parents.push(parent);
            fx.push(Effect::Browse {
                server: b.server.id.clone(),
                id,
            });
        }
    }

    fn back(&mut self, fx: &mut Vec<Effect>) {
        let rows = self.list_rows;
        let load_servers = self.load_servers();
        let place = &mut self.library.place;
        match place {
            Place::Waiting | Place::Servers(_) => {}
            Place::Browse(b) => match b.parents.pop() {
                Some(parent) => {
                    b.here = parent;
                    match &b.here.load {
                        Load::Unasked | Load::Failed(_) => {
                            b.here.load = Load::Loading;
                            fx.push(Effect::Browse {
                                server: b.server.id.clone(),
                                id: b.here.id.clone(),
                            });
                        }
                        Load::Loading => {}
                        Load::Ready(l) => b.here.cursor.keep_visible(l.shown.len(), rows),
                    }
                }
                // Out of the root: pick a server.
                None => {
                    let at = self
                        .library
                        .servers
                        .ready()
                        .and_then(|list| list.iter().position(|s| s.id == b.server.id))
                        .unwrap_or(0);
                    *place = Place::Servers(Cursor::at(at));
                    fx.push(load_servers);
                }
            },
        }
    }

    fn play(&mut self, id: ObjectId, fx: &mut Vec<Effect>) {
        let Some(device) = self.connected_host() else {
            self.flash(ControlError::NoDevice.to_string());
            return;
        };
        if let Some(b) = self.browse() {
            let server = b.server.id.clone();
            self.library.starting = Some(id.clone());
            fx.push(Effect::Play { device, server, id });
        }
    }

    /// `a`: the selected container, or everything playable here.
    fn play_all(&mut self, fx: &mut Vec<Effect>) {
        let Some(b) = self.browse() else { return };
        let Some(listing) = b.here.load.ready() else {
            return;
        };
        let id = match b.here.selected() {
            Some(BrowseEntry::Container { id, .. }) => id.clone(),
            Some(BrowseEntry::Item { .. }) | None if listing.playable > 0 => b.here.id.clone(),
            Some(BrowseEntry::Item { .. }) | None => {
                self.flash("nothing playable here");
                return;
            }
        };
        self.play(id, fx);
    }

    fn play_preset(&mut self, fx: &mut Vec<Effect>) {
        let Some(p) = self
            .presets
            .load
            .ready()
            .and_then(|l| l.get(self.presets.cursor.selected))
        else {
            return;
        };
        let n = p.number;
        if self.snap.is_connected() {
            self.presets.starting = Some(n);
        }
        self.command(Command::Preset(n), fx);
    }

    fn switch_device(&mut self, fx: &mut Vec<Effect>) {
        let Some(d) = self
            .devices
            .load
            .ready()
            .and_then(|l| l.get(self.devices.cursor.selected))
        else {
            return;
        };
        if self.devices.switching.is_some() || Some(&d.host) == self.device_host() {
            return;
        }
        let host = d.host.clone();
        self.devices.switching = Some(host.clone());
        fx.push(Effect::SelectDevice(host));
    }

    fn refresh(&mut self, fx: &mut Vec<Effect>) {
        let load_servers = self.load_servers();
        match self.tab {
            Tab::Library => match &mut self.library.place {
                Place::Waiting | Place::Servers(_) => fx.push(load_servers),
                Place::Browse(b) => {
                    b.here.load = Load::Loading;
                    fx.push(Effect::Browse {
                        server: b.server.id.clone(),
                        id: b.here.id.clone(),
                    });
                }
            },
            Tab::Presets => self.load_presets(fx),
            Tab::Devices => self.load_devices(fx),
        }
    }

    fn on_snapshot(&mut self, snap: Snapshot, fx: &mut Vec<Effect>) {
        let before = self.device_host().cloned();
        // Interpolation restarts only from news about the position. A
        // volume or mute change between polls carries the last poll's
        // position; restarting from it would set the clock back.
        let (old, new) = (&self.snap.player, &snap.player);
        let news = old.position_ms != new.position_ms
            || old.transport != new.transport
            || old.track_id != new.track_id
            || old.title != new.title
            || self.snap.is_connected() != snap.is_connected();
        self.snap = snap;
        if news {
            self.snap_at = self.now;
        }
        // A volume asked of the device that was on screen is for it alone:
        // with another one there now, forget it rather than send it.
        if self
            .volume
            .device()
            .is_some_and(|d| self.device_host() != Some(d))
        {
            self.volume = VolumeIntent::Settled;
        }
        let after = self.device_host().cloned();
        if after.is_none() || after == before {
            return;
        }
        // Another WiiM: its own library sorts first, its presets are its own.
        self.library.own_tries = OWN_SERVER_TRIES;
        fx.push(self.load_servers());
        let asked = match self.presets.load {
            Load::Unasked => false,
            Load::Loading | Load::Ready(_) | Load::Failed(_) => true,
        };
        if asked || self.tab == Tab::Presets {
            self.load_presets(fx);
        }
        match self.devices.load {
            Load::Unasked => {}
            Load::Loading | Load::Ready(_) | Load::Failed(_) => fx.push(Effect::LoadDevices),
        }
    }

    fn on_servers(&mut self, device: Option<Host>, list: Vec<MediaServer>, fx: &mut Vec<Effect>) {
        let current = self.device_host().cloned();
        if device != current {
            // Sorted for a WiiM we've since left; a newer ask is on its way.
            return;
        }
        let first = list.first().cloned();
        let own = match (&first, &current) {
            (Some(s), Some(d)) => s.host.ip == d.ip,
            (Some(_), None) | (None, _) => false,
        };
        let again = if list.is_empty() {
            true
        } else if !own && current.is_some() && self.library.own_tries > 0 {
            self.library.own_tries -= 1;
            true
        } else {
            false
        };
        self.library.retry_servers = again.then(|| self.now + SERVERS_RETRY);
        let len = list.len();
        self.library.servers = Load::Ready(list);
        let rows = self.list_rows;
        // Keys typed into a filter stay text: never swap the view under
        // them (`end_filter` catches up).
        let typing = match self.mode {
            Mode::Filter => true,
            Mode::Normal | Mode::Help => false,
        };
        match &mut self.library.place {
            Place::Waiting => {
                if let Some(s) = first {
                    self.start_at(s, Pick::Followed, fx);
                }
            }
            Place::Servers(c) => c.keep_visible(len, rows),
            // Follow the device's library: after a switch of WiiM, unless a
            // filter is being typed; otherwise (a better list arriving late)
            // only if nobody has moved, or filtered, yet.
            Place::Browse(b) => match (b.pick, first) {
                (Pick::Followed, Some(s))
                    if s.id != b.server.id && !typing && (b.device != current || b.at_start()) =>
                {
                    self.start_at(s, Pick::Followed, fx);
                }
                (Pick::Followed | Pick::Chosen, _) => {}
            },
        }
    }

    fn on_browsed(
        &mut self,
        server: &ServerId,
        id: &ObjectId,
        result: Result<Vec<BrowseEntry>, String>,
    ) {
        let rows = self.list_rows;
        let Some(b) = self.browse_mut() else { return };
        if b.server.id != *server {
            return;
        }
        match result {
            Ok(entries) => {
                // A level's title is what its parent calls it (the music
                // root starts out as a placeholder).
                for level in b.levels_mut() {
                    if let Some(e) = entries.iter().find(|e| *e.id() == level.id) {
                        level.title = e.title().to_string();
                    }
                }
                if let Some(level) = b.levels_mut().find(|l| l.id == *id) {
                    let listing = Listing::new(entries, &level.filter);
                    level.cursor.keep_visible(listing.shown.len(), rows);
                    level.load = Load::Ready(listing);
                }
            }
            Err(e) => {
                if let Some(level) = b.levels_mut().find(|l| l.id == *id) {
                    level.load = Load::Failed(e);
                }
            }
        }
    }

    fn on_presets(&mut self, host: Host, result: Result<Vec<Preset>, String>) {
        if self.presets.host.as_ref() != Some(&host) {
            return;
        }
        self.presets.load = match result {
            Ok(list) => {
                self.presets.cursor.keep_visible(list.len(), self.list_rows);
                Load::Ready(list)
            }
            Err(e) => Load::Failed(e),
        };
    }

    fn on_devices(&mut self, mut list: Vec<DeviceInfo>) {
        list.sort_by_cached_key(|d| (d.name.to_lowercase(), d.host.clone()));
        let first_time = self.devices.load.ready().is_none();
        if first_time && let Some(here) = self.device_host() {
            self.devices.cursor.selected = list.iter().position(|d| d.host == *here).unwrap_or(0);
        }
        self.devices.cursor.keep_visible(list.len(), self.list_rows);
        self.devices.load = Load::Ready(list);
    }

    fn on_commanded(&mut self, device: Host, cmd: Command, result: Result<(), String>) {
        match cmd {
            Command::Volume(_) => {
                self.volume = match std::mem::replace(&mut self.volume, VolumeIntent::Settled) {
                    VolumeIntent::Sending {
                        device: to,
                        then: Some((target, send_at)),
                        ..
                    } if to == device => VolumeIntent::Gathering {
                        device: to,
                        target,
                        send_at,
                    },
                    VolumeIntent::Sending {
                        device: to,
                        then: None,
                        ..
                    } if to == device => VolumeIntent::Settled,
                    // Not the send in flight (one for a device since left):
                    // nothing to do with what the keys are asking now.
                    other @ (VolumeIntent::Settled
                    | VolumeIntent::Gathering { .. }
                    | VolumeIntent::Sending { .. }) => other,
                }
            }
            Command::Preset(n) => {
                if self.presets.starting == Some(n) {
                    self.presets.starting = None;
                }
            }
            Command::Toggle
            | Command::Play
            | Command::Pause
            | Command::Stop
            | Command::Next
            | Command::Prev
            | Command::VolumeDelta(_)
            | Command::Mute(_)
            | Command::ToggleMute
            | Command::Seek(_)
            | Command::SeekDelta(_) => {}
        }
        if let Err(e) = result {
            self.flash(e);
        }
    }

    /// Whatever has come due by `now`.
    fn run_timers(&mut self, fx: &mut Vec<Effect>) {
        if self.notice.as_ref().is_some_and(|n| self.now >= n.until) {
            self.notice = None;
        }
        self.volume = match std::mem::replace(&mut self.volume, VolumeIntent::Settled) {
            VolumeIntent::Gathering {
                device,
                target,
                send_at,
            } if self.now >= send_at => {
                fx.push(Effect::Command {
                    device: device.clone(),
                    cmd: Command::Volume(target),
                });
                VolumeIntent::Sending {
                    device,
                    target,
                    then: None,
                }
            }
            other @ (VolumeIntent::Settled
            | VolumeIntent::Gathering { .. }
            | VolumeIntent::Sending { .. }) => other,
        };
        if self.library.retry_servers.is_some_and(|at| self.now >= at) {
            self.library.retry_servers = None;
            fx.push(self.load_servers());
        }
    }
}

/// The one way state changes.
pub fn update(app: &mut App, msg: Msg, now: Instant) -> Vec<Effect> {
    app.now = now;
    let mut fx = Vec::new();
    match msg {
        Msg::Key(key) => {
            if let Some(action) = keys::action(key, app.mode) {
                app.act(action, &mut fx);
            }
        }
        Msg::Snapshot(snap) => app.on_snapshot(*snap, &mut fx),
        Msg::Servers { device, list } => app.on_servers(device, list, &mut fx),
        Msg::Browsed { server, id, result } => app.on_browsed(&server, &id, result),
        Msg::Presets { host, result } => app.on_presets(host, result),
        Msg::Devices(list) => app.on_devices(list),
        Msg::Commanded {
            device,
            cmd,
            result,
        } => app.on_commanded(device, cmd, result),
        Msg::Played { id, result } => {
            if app.library.starting.as_ref() == Some(&id) {
                app.library.starting = None;
            }
            if let Err(e) = result {
                app.flash(e);
            }
        }
        Msg::Selected { host, result } => {
            if app.devices.switching.as_ref() == Some(&host) {
                app.devices.switching = None;
            }
            if let Err(e) = result {
                app.flash(e);
            }
        }
        Msg::WebOpened { url, ok } => {
            if ok {
                app.flash(format!("opened {url}"));
            } else {
                app.flash(format!("couldn't open a browser — web remote at {url}"));
            }
        }
        Msg::ListRows(rows) => {
            app.list_rows = usize::from(rows);
            if let Some((c, len)) = app.list_mut() {
                c.keep_visible(len, usize::from(rows));
            }
        }
        Msg::Tick => {}
    }
    app.run_timers(&mut fx);
    fx
}

#[cfg(test)]
mod tests {
    use super::super::fixtures::*;
    use super::*;
    use crossterm::event::{KeyCode, KeyModifiers};

    fn key(app: &mut App, c: char) -> Vec<Effect> {
        let now = app.now;
        update(
            app,
            Msg::Key(KeyEvent::new(KeyCode::Char(c), KeyModifiers::NONE)),
            now,
        )
    }

    fn code(app: &mut App, code: KeyCode) -> Vec<Effect> {
        let now = app.now;
        update(app, Msg::Key(KeyEvent::new(code, KeyModifiers::NONE)), now)
    }

    fn type_str(app: &mut App, s: &str) {
        for c in s.chars() {
            assert_eq!(key(app, c), vec![]);
        }
    }

    fn here(app: &App) -> &Level {
        &app.browse().expect("browsing").here
    }

    fn crumbs(app: &App) -> Vec<String> {
        app.browse()
            .unwrap()
            .trail()
            .map(|l| l.title.clone())
            .collect()
    }

    #[test]
    fn starts_at_the_music_root_and_names_it() {
        let t0 = Instant::now();
        let (mut app, fx) = App::new(playing_snapshot(), Theme::detect(false, None), t0);
        assert_eq!(fx, vec![load_servers("10.0.0.41")]);
        let fx = update(&mut app, servers_msg(servers()), t0);
        assert_eq!(
            fx,
            vec![
                Effect::Browse {
                    server: study_server().id,
                    id: "1".into()
                },
                Effect::Browse {
                    server: study_server().id,
                    id: "0".into()
                },
            ]
        );
        assert_eq!(crumbs(&app), ["study:USB Disk", "music"]);
        update(&mut app, browsed("0", root_entries()), t0);
        assert_eq!(crumbs(&app), ["study:USB Disk", "Music"]);
        assert_eq!(here(&app).load, Load::Loading);
        update(&mut app, browsed("1", music_entries()), t0);
        assert_eq!(here(&app).load.ready().unwrap().summary, "7 folders");
    }

    #[test]
    fn descends_and_comes_back_to_the_same_row() {
        let mut app = browsing_album_folder();
        send(&mut app, Msg::ListRows(5));
        for _ in 0..12 {
            key(&mut app, 'j');
        }
        let cursor = here(&app).cursor;
        assert_eq!(cursor.selected, 12);
        assert_eq!(cursor.offset, 8, "scrolled just enough");
        let picked = here(&app).selected().unwrap().clone();

        let fx = code(&mut app, KeyCode::Enter);
        assert_eq!(
            fx,
            vec![Effect::Browse {
                server: study_server().id,
                id: picked.id().clone()
            }]
        );
        assert_eq!(here(&app).title, picked.title());
        assert_eq!(here(&app).load, Load::Loading);

        // Back before the listing even arrives: no request, same row.
        let fx = key(&mut app, 'h');
        assert_eq!(fx, vec![]);
        assert_eq!(here(&app).cursor, cursor);
        assert_eq!(here(&app).title, "Album");
        // The late answer for the level we left goes nowhere.
        send(&mut app, browsed(&picked.id().0, album_tracks()));
        assert!(here(&app).load.ready().unwrap().entries.len() > 7);

        // Right arrow opens too; left comes back.
        code(&mut app, KeyCode::Right);
        assert_eq!(here(&app).title, picked.title());
        code(&mut app, KeyCode::Left);
        code(&mut app, KeyCode::Backspace);
        assert_eq!(crumbs(&app), ["study:USB Disk", "Music"]);
        // Out of the root: the server list, on the server we were in.
        key(&mut app, 'h');
        let fx = key(&mut app, 'h');
        assert_eq!(fx, vec![load_servers("10.0.0.41")]);
        assert_eq!(app.library.place, Place::Servers(Cursor::at(0)));
        let fx = code(&mut app, KeyCode::Enter);
        assert_eq!(fx.len(), 2, "back in at the music root: {fx:?}");
    }

    #[test]
    fn filters_incrementally_and_esc_clears() {
        let mut app = browsing_album_folder();
        let total = here(&app).load.ready().unwrap().entries.len();
        key(&mut app, '/');
        assert_eq!(app.mode, Mode::Filter);
        type_str(&mut app, "burn");
        let l = here(&app).load.ready().unwrap();
        assert_eq!(l.shown.len(), 1);
        assert_eq!(here(&app).selected().unwrap().title(), "Burning Song");
        // Words in any order, across title and artist, any case.
        key(&mut app, 'x');
        assert_eq!(here(&app).load.ready().unwrap().shown.len(), 0);
        code(&mut app, KeyCode::Backspace);
        type_str(&mut app, " KALI");
        assert_eq!(here(&app).load.ready().unwrap().shown.len(), 1);

        // Enter keeps the filter and gives the keys back.
        code(&mut app, KeyCode::Enter);
        assert_eq!(app.mode, Mode::Normal);
        assert_eq!(here(&app).filter, "burn KALI");
        let fx = code(&mut app, KeyCode::Enter);
        assert!(matches!(fx[..], [Effect::Browse { .. }]));
        key(&mut app, 'h');
        assert_eq!(here(&app).filter, "burn KALI", "the filter comes back too");

        // Esc drops it, and the selection stays on the same album.
        code(&mut app, KeyCode::Esc);
        let l = here(&app).load.ready().unwrap();
        assert_eq!(l.shown.len(), total);
        assert_eq!(here(&app).selected().unwrap().title(), "Burning Song");
    }

    #[test]
    fn filter_mode_swallows_player_keys() {
        let mut app = browsing_album_folder();
        key(&mut app, '/');
        assert_eq!(key(&mut app, ' '), vec![]);
        assert_eq!(key(&mut app, 'q'), vec![]);
        assert_eq!(key(&mut app, 'n'), vec![]);
        assert_eq!(here(&app).filter, " qn");
        code(&mut app, KeyCode::Esc);
        assert_eq!(app.mode, Mode::Normal);
        assert_eq!(here(&app).filter, "");
        assert_eq!(key(&mut app, 'q'), vec![Effect::Quit]);
    }

    #[test]
    fn a_big_listing_filters_quickly() {
        let mut app = browsing_album_folder();
        let many = many_tracks(1298);
        send(&mut app, browsed("1$7", many));
        key(&mut app, '/');
        let started = std::time::Instant::now();
        type_str(&mut app, "track 1297");
        assert!(started.elapsed() < Duration::from_millis(200));
        assert_eq!(here(&app).load.ready().unwrap().shown.len(), 1);
        code(&mut app, KeyCode::Backspace);
        // 129, 1129, 1290..=1297
        assert_eq!(here(&app).load.ready().unwrap().shown.len(), 10);
    }

    #[test]
    fn holding_volume_up_sends_one_command() {
        let mut app = browsing_album_folder();
        let t0 = app.now;
        for i in 0..30 {
            let at = t0 + Duration::from_millis(33 * i);
            let fx = update(&mut app, keymsg('+'), at);
            assert_eq!(fx, vec![], "nothing sent while the key repeats");
        }
        assert_eq!(app.volume().get(), 90, "30 + 30×2, shown at once");
        let last = t0 + Duration::from_millis(33 * 29);
        assert_eq!(update(&mut app, Msg::Tick, last + VOLUME_QUIET / 2), vec![]);
        let fx = update(&mut app, Msg::Tick, last + VOLUME_QUIET);
        assert_eq!(fx, vec![on_study(Command::Volume(Volume::new(90)))]);
        assert_eq!(update(&mut app, Msg::Tick, last + VOLUME_QUIET * 4), vec![]);

        // Keys while that's in flight wait for it, then go as one.
        let t1 = last + VOLUME_QUIET * 4;
        update(&mut app, keymsg('-'), t1);
        update(&mut app, keymsg('-'), t1);
        assert_eq!(app.volume().get(), 86);
        assert_eq!(update(&mut app, Msg::Tick, t1 + VOLUME_QUIET * 2), vec![]);
        let fx = update(
            &mut app,
            Msg::Commanded {
                device: study(),
                cmd: Command::Volume(Volume::new(90)),
                result: Ok(()),
            },
            t1 + VOLUME_QUIET * 2,
        );
        assert_eq!(fx, vec![on_study(Command::Volume(Volume::new(86)))]);
        update(
            &mut app,
            Msg::Commanded {
                device: study(),
                cmd: Command::Volume(Volume::new(86)),
                result: Ok(()),
            },
            t1 + VOLUME_QUIET * 3,
        );
        assert_eq!(*app.volume_intent(), VolumeIntent::Settled);
        // Settled, the number is the device's again.
        assert_eq!(app.volume().get(), 30);
    }

    #[test]
    fn quitting_flushes_a_gathering_volume() {
        let mut app = browsing_album_folder();
        key(&mut app, '=');
        let fx = key(&mut app, 'q');
        assert_eq!(
            fx,
            vec![on_study(Command::Volume(Volume::new(32))), Effect::Quit]
        );
    }

    #[test]
    fn play_effects() {
        let mut app = browsing_album_folder();
        key(&mut app, '/');
        type_str(&mut app, "burning");
        code(&mut app, KeyCode::Enter);
        // `a` on a container plays it, without opening it.
        let fx = key(&mut app, 'a');
        let album = ObjectId::from("1$7$1B");
        assert_eq!(
            fx,
            vec![Effect::Play {
                device: study(),
                server: study_server().id,
                id: album.clone()
            }]
        );
        assert_eq!(app.library.starting, Some(album.clone()));
        send(
            &mut app,
            Msg::Played {
                id: album.clone(),
                result: Err("nothing playable".into()),
            },
        );
        assert_eq!(app.library.starting, None);
        assert_eq!(app.notice(), Some("nothing playable"));

        code(&mut app, KeyCode::Enter);
        send(&mut app, browsed("1$7$1B", album_tracks()));
        key(&mut app, 'j');
        // Enter on a track plays it (the controller queues the album from it).
        let fx = code(&mut app, KeyCode::Enter);
        assert_eq!(
            fx,
            vec![Effect::Play {
                device: study(),
                server: study_server().id,
                id: "1$7$1B$1".into()
            }]
        );
        // l never plays.
        assert_eq!(key(&mut app, 'l'), vec![]);
        // `a` on a track plays the whole listing.
        let fx = key(&mut app, 'a');
        assert_eq!(
            fx,
            vec![Effect::Play {
                device: study(),
                server: study_server().id,
                id: album
            }]
        );
    }

    #[test]
    fn photos_are_not_played() {
        let mut app = browsing_album_folder();
        send(&mut app, browsed("1$7", vec![photo("3$1", "beach")]));
        assert_eq!(code(&mut app, KeyCode::Enter), vec![]);
        assert_eq!(app.notice(), Some("\"beach\" is not playable"));
        assert_eq!(key(&mut app, 'a'), vec![]);
        assert_eq!(app.notice(), Some("nothing playable here"));
    }

    #[test]
    fn player_keys() {
        let mut app = browsing_album_folder();
        let cmd = |c| vec![on_study(c)];
        // The screen says playing: space pauses.
        assert_eq!(key(&mut app, ' '), cmd(Command::Pause));
        assert_eq!(key(&mut app, 's'), cmd(Command::Stop));
        assert_eq!(key(&mut app, 'n'), cmd(Command::Next));
        assert_eq!(key(&mut app, 'p'), cmd(Command::Prev));
        assert_eq!(key(&mut app, 'm'), cmd(Command::Mute(true)));
        assert_eq!(key(&mut app, ','), cmd(Command::SeekDelta(-10)));
        assert_eq!(key(&mut app, ']'), cmd(Command::SeekDelta(10)));
        let mut snap = playing_snapshot();
        snap.player.transport = Transport::Stopped;
        send(&mut app, Msg::Snapshot(Box::new(snap)));
        assert_eq!(key(&mut app, ' '), cmd(Command::Play));

        // Nobody to send them to: say so instead.
        send(&mut app, Msg::Snapshot(Box::default()));
        assert_eq!(key(&mut app, ' '), vec![]);
        assert_eq!(app.notice(), Some("no WiiM connected"));
        let later = app.now + NOTICE_FOR;
        update(&mut app, Msg::Tick, later);
        assert_eq!(app.notice(), None);
    }

    #[test]
    fn marks_the_playing_track_and_its_containers() {
        let mut app = browsing_album_folder();
        let mut snap = playing_snapshot();
        snap.player.track_id = Some("1$7$1B$6".into());
        send(&mut app, Msg::Snapshot(Box::new(snap)));
        let album = container("1$7$1B", "Burning Song", Some("KALI MALONE"), 7);
        let other = container("1$7$1", "Before", None, 3);
        // `1$7$1` is a string prefix of `1$7$1B$6` but not a path prefix.
        assert!(app.holds_now(&album));
        assert!(!app.holds_now(&other));
        assert!(app.holds_now(&container("1$7", "Album", None, 92)));
        let tracks = album_tracks();
        let now: Vec<_> = tracks.iter().filter(|e| app.is_now(e)).collect();
        assert_eq!(now.len(), 1);
        assert_eq!(now[0].title(), "My Eve My Dawn");

        // No object id (another source): by title and artist.
        let mut snap = playing_snapshot();
        snap.player.track_id = None;
        send(&mut app, Msg::Snapshot(Box::new(snap)));
        assert!(!app.holds_now(&album));
        let now: Vec<_> = tracks.iter().filter(|e| app.is_now(e)).collect();
        assert_eq!(now.len(), 1);
    }

    #[test]
    fn interpolates_position_while_playing() {
        let mut app = browsing_album_folder();
        let t0 = app.now;
        update(&mut app, Msg::Snapshot(Box::new(playing_snapshot())), t0);
        update(&mut app, Msg::Tick, t0 + Duration::from_millis(1500));
        assert_eq!(app.position_ms(), 101_500);
        // An optimistic volume change carries the last poll's position:
        // the clock keeps going rather than stepping back.
        let mut louder = playing_snapshot();
        louder.player.volume = Volume::new(32);
        let t1 = t0 + Duration::from_millis(1500);
        update(&mut app, Msg::Snapshot(Box::new(louder)), t1);
        assert_eq!(app.position_ms(), 101_500);
        // Never past the end, and nothing to wake up for once there.
        update(&mut app, Msg::Tick, t0 + Duration::from_secs(9999));
        assert_eq!(app.position_ms(), 415_320);
        assert_eq!(app.next_wake(), IDLE_WAKE);
        // A poll with news re-syncs.
        let mut later = playing_snapshot();
        later.player.position_ms = 200_000;
        update(
            &mut app,
            Msg::Snapshot(Box::new(later)),
            t0 + Duration::from_secs(9999),
        );
        assert_eq!(app.position_ms(), 200_000);

        let mut paused = playing_snapshot();
        paused.player.transport = Transport::Paused;
        update(&mut app, Msg::Snapshot(Box::new(paused)), t0);
        update(&mut app, Msg::Tick, t0 + Duration::from_secs(5));
        assert_eq!(app.position_ms(), 100_000);

        update(&mut app, Msg::Snapshot(Box::new(lost_snapshot())), t0);
        update(&mut app, Msg::Tick, t0 + Duration::from_secs(5));
        assert_eq!(app.position_ms(), 100_000, "lost: hold still");
    }

    #[test]
    fn servers_listed_for_another_device_are_dropped() {
        let mut app = browsing_album_folder();
        let mut list = servers();
        list.reverse();
        let late = Msg::Servers {
            device: Some("10.0.0.57".parse().unwrap()),
            list,
        };
        assert_eq!(send(&mut app, late), vec![]);
        assert_eq!(app.browse().unwrap().server.name, "study:USB Disk");
    }

    #[test]
    fn follows_the_devices_own_library_when_it_turns_up_late() {
        let t0 = Instant::now();
        let theme = Theme::detect(false, None);
        let bedroom = servers()[1].clone();
        let bedroom_music = Msg::Browsed {
            server: bedroom.id.clone(),
            id: "1".into(),
            result: Ok(music_entries()),
        };

        // Untouched: switch over when study's own library shows up.
        let (mut app, _) = App::new(playing_snapshot(), theme, t0);
        let fx = update(&mut app, servers_msg(vec![bedroom.clone()]), t0);
        assert_eq!(fx.len(), 2);
        assert_eq!(app.browse().unwrap().server.name, "bedroom:USB Disk");
        let retry = t0 + SERVERS_RETRY;
        assert_eq!(
            update(&mut app, Msg::Tick, retry),
            vec![load_servers("10.0.0.41")]
        );
        assert_eq!(update(&mut app, servers_msg(servers()), retry).len(), 2);
        assert_eq!(app.browse().unwrap().server.name, "study:USB Disk");
        assert_eq!(
            update(&mut app, Msg::Tick, retry + SERVERS_RETRY * 2),
            vec![]
        );

        // Already inside a folder: stay put.
        let (mut app, _) = App::new(playing_snapshot(), theme, t0);
        update(&mut app, servers_msg(vec![bedroom]), t0);
        update(&mut app, bedroom_music, t0);
        update(&mut app, keymsg('l'), t0);
        assert_eq!(update(&mut app, servers_msg(servers()), retry), vec![]);
        assert_eq!(app.browse().unwrap().server.name, "bedroom:USB Disk");
    }

    #[test]
    fn presets_asked_for_before_a_device_load_when_it_comes() {
        let t0 = Instant::now();
        let (mut app, _) = App::new(Snapshot::default(), Theme::detect(false, None), t0);
        assert_eq!(key(&mut app, '2'), vec![]);
        let fx = send(&mut app, Msg::Snapshot(Box::new(playing_snapshot())));
        assert!(
            fx.contains(&Effect::LoadPresets("10.0.0.41".parse().unwrap())),
            "{fx:?}"
        );
    }

    #[test]
    fn a_preset_answer_clears_only_its_own_starting() {
        let mut app = browsing_album_folder();
        key(&mut app, '2');
        send(
            &mut app,
            Msg::Presets {
                host: "10.0.0.41".parse().unwrap(),
                result: Ok(presets()),
            },
        );
        key(&mut app, 'j');
        code(&mut app, KeyCode::Enter);
        key(&mut app, 'j');
        code(&mut app, KeyCode::Enter);
        assert_eq!(app.presets.starting, Some(3));
        send(
            &mut app,
            Msg::Commanded {
                device: study(),
                cmd: Command::Preset(2),
                result: Ok(()),
            },
        );
        assert_eq!(app.presets.starting, Some(3));
    }

    #[test]
    fn presets_load_on_first_visit_and_play() {
        let mut app = browsing_album_folder();
        let fx = key(&mut app, '2');
        assert_eq!(fx, vec![Effect::LoadPresets("10.0.0.41".parse().unwrap())]);
        assert_eq!(app.tab, Tab::Presets);
        send(
            &mut app,
            Msg::Presets {
                host: "10.0.0.41".parse().unwrap(),
                result: Ok(presets()),
            },
        );
        key(&mut app, 'j');
        assert_eq!(
            code(&mut app, KeyCode::Enter),
            vec![on_study(Command::Preset(2))]
        );
        assert_eq!(app.presets.starting, Some(2));
        // Coming back doesn't ask again.
        key(&mut app, '1');
        assert_eq!(key(&mut app, '2'), vec![]);
    }

    #[test]
    fn devices_refresh_on_entry_and_switch() {
        let mut app = browsing_album_folder();
        let fx = key(&mut app, '3');
        assert_eq!(fx, vec![Effect::LoadDevices]);
        send(&mut app, Msg::Devices(devices()));
        let names: Vec<_> = app
            .devices
            .load
            .ready()
            .unwrap()
            .iter()
            .map(|d| d.name.as_str())
            .collect();
        assert_eq!(names, ["bedroom", "someone's room", "study"]);
        assert_eq!(app.devices.cursor.selected, 2, "starts on the current one");
        // Enter on the current device: nothing to do.
        assert_eq!(code(&mut app, KeyCode::Enter), vec![]);
        key(&mut app, 'g');
        assert_eq!(
            code(&mut app, KeyCode::Enter),
            vec![Effect::SelectDevice("10.0.0.57".parse().unwrap())]
        );
        // One switch at a time.
        assert_eq!(code(&mut app, KeyCode::Enter), vec![]);
        // Tab cycles through and back.
        code(&mut app, KeyCode::Tab);
        assert_eq!(app.tab, Tab::Library);
        assert_eq!(code(&mut app, KeyCode::BackTab), vec![Effect::LoadDevices]);
        assert_eq!(app.tab, Tab::Devices);
    }

    #[test]
    fn another_device_reloads_its_library_and_presets() {
        let mut app = browsing_album_folder();
        key(&mut app, '2');
        let mut snap = playing_snapshot();
        snap.connection = crate::model::Connection::Connected {
            device: device("bedroom", "10.0.0.57"),
        };
        let fx = send(&mut app, Msg::Snapshot(Box::new(snap)));
        assert_eq!(
            fx,
            vec![
                load_servers("10.0.0.57"),
                Effect::LoadPresets("10.0.0.57".parse().unwrap())
            ]
        );
        // Its own server now sorts first: follow it.
        let mut list = servers();
        list.reverse();
        let fx = send(
            &mut app,
            Msg::Servers {
                device: Some("10.0.0.57".parse().unwrap()),
                list,
            },
        );
        assert_eq!(fx.len(), 2);
        assert_eq!(app.browse().unwrap().server.name, "bedroom:USB Disk");
    }

    #[test]
    fn no_servers_yet_retries() {
        let t0 = Instant::now();
        // Paused: no clock ticking, so only the retry can be what wakes us.
        let mut snap = playing_snapshot();
        snap.player.transport = Transport::Paused;
        let (mut app, _) = App::new(snap, Theme::detect(false, None), t0);
        assert_eq!(update(&mut app, servers_msg(vec![]), t0), vec![]);
        let almost = t0 + SERVERS_RETRY - Duration::from_millis(300);
        assert_eq!(update(&mut app, Msg::Tick, almost), vec![]);
        assert_eq!(
            app.next_wake(),
            Duration::from_millis(300),
            "woken for the retry"
        );
        assert_eq!(
            update(&mut app, Msg::Tick, t0 + SERVERS_RETRY),
            vec![load_servers("10.0.0.41")]
        );
        assert_eq!(app.next_wake(), IDLE_WAKE, "and nothing after it");
    }

    #[test]
    fn paging_and_ends() {
        let mut app = browsing_album_folder();
        send(&mut app, Msg::ListRows(10));
        code(&mut app, KeyCode::PageDown);
        assert_eq!(here(&app).cursor.selected, 9);
        key(&mut app, 'G');
        let len = here(&app).load.ready().unwrap().shown.len();
        assert_eq!(here(&app).cursor.selected, len - 1);
        assert_eq!(here(&app).cursor.offset, len - 10);
        key(&mut app, 'j');
        assert_eq!(here(&app).cursor.selected, len - 1);
        key(&mut app, 'g');
        assert_eq!(here(&app).cursor, Cursor::default());
        key(&mut app, 'k');
        assert_eq!(here(&app).cursor, Cursor::default());
        // A shorter screen keeps the selection in view.
        key(&mut app, 'G');
        send(&mut app, Msg::ListRows(3));
        assert_eq!(here(&app).cursor.offset, len - 3);
    }

    fn fresh() -> App {
        App::new(
            playing_snapshot(),
            Theme::detect(false, None),
            Instant::now(),
        )
        .0
    }

    #[test]
    fn w_opens_the_web_remote() {
        let mut app = fresh();
        let url = "http://10.0.0.150:7373".to_string();
        assert_eq!(app.snap.web_url.as_deref(), Some(url.as_str()));
        assert_eq!(key(&mut app, 'w'), vec![Effect::OpenWeb(url.clone())]);

        app.snap.web_url = None;
        assert_eq!(key(&mut app, 'w'), vec![]);
        assert_eq!(
            app.notice(),
            Some("web remote is off (started with --no-web)")
        );
    }

    #[test]
    fn w_in_a_filter_is_text() {
        let mut app = browsing_album_folder();
        key(&mut app, '/');
        assert_eq!(app.mode, Mode::Filter);
        assert_eq!(key(&mut app, 'w'), vec![]);
        assert_eq!(app.mode, Mode::Filter);
        assert_eq!(here(&app).filter, "w");
    }

    #[test]
    fn the_opener_reports_back() {
        let mut app = fresh();
        let url = "http://10.0.0.150:7373".to_string();
        send(
            &mut app,
            Msg::WebOpened {
                url: url.clone(),
                ok: true,
            },
        );
        assert_eq!(app.notice(), Some("opened http://10.0.0.150:7373"));
        send(&mut app, Msg::WebOpened { url, ok: false });
        assert_eq!(
            app.notice(),
            Some("couldn't open a browser — web remote at http://10.0.0.150:7373")
        );
    }

    /// The snapshot after a switch to bedroom (here, or from the web
    /// remote): its own volume, 10.
    fn on_bedroom() -> Msg {
        let mut snap = playing_snapshot();
        snap.connection = crate::model::Connection::Connected {
            device: device("bedroom", "10.0.0.57"),
        };
        snap.player.volume = Volume::new(10);
        Msg::Snapshot(Box::new(snap))
    }

    fn bedroom() -> Host {
        "10.0.0.57".parse().unwrap()
    }

    fn writes(fx: &[Effect]) -> Vec<&Effect> {
        fx.iter()
            .filter(|e| match e {
                Effect::Command { .. } | Effect::Play { .. } | Effect::SelectDevice(_) => true,
                Effect::Browse { .. }
                | Effect::LoadServers { .. }
                | Effect::LoadPresets(_)
                | Effect::LoadDevices
                | Effect::OpenWeb(_)
                | Effect::Quit => false,
            })
            .collect()
    }

    /// `+` on study (30 → 32), then a switch to bedroom before the keys go
    /// quiet: bedroom must not be set to 32, now or at quit.
    #[test]
    fn a_volume_for_one_device_never_reaches_another() {
        let mut app = browsing_album_folder();
        let t0 = app.now;
        assert_eq!(update(&mut app, keymsg('+'), t0), vec![]);
        assert_eq!(app.volume().get(), 32);

        let fx = update(&mut app, on_bedroom(), t0 + VOLUME_QUIET / 2);
        assert_eq!(writes(&fx), Vec::<&Effect>::new());
        assert_eq!(*app.volume_intent(), VolumeIntent::Settled);
        assert_eq!(app.volume().get(), 10, "bedroom's own volume");
        assert_eq!(update(&mut app, Msg::Tick, t0 + VOLUME_QUIET * 2), vec![]);
        assert_eq!(key(&mut app, 'q'), vec![Effect::Quit], "nothing flushed");
    }

    /// Mid-send on study, a switch, then keys on bedroom: study's late
    /// answer must not settle (or re-send) bedroom's volume.
    #[test]
    fn a_late_answer_for_the_old_device_leaves_the_new_one_alone() {
        let mut app = browsing_album_folder();
        let t0 = app.now;
        update(&mut app, keymsg('+'), t0);
        let fx = update(&mut app, Msg::Tick, t0 + VOLUME_QUIET);
        assert_eq!(fx, vec![on_study(Command::Volume(Volume::new(32)))]);

        update(&mut app, on_bedroom(), t0 + VOLUME_QUIET);
        let t1 = t0 + VOLUME_QUIET * 2;
        update(&mut app, keymsg('+'), t1);
        let fx = update(&mut app, Msg::Tick, t1 + VOLUME_QUIET);
        let to_bedroom = Effect::Command {
            device: bedroom(),
            cmd: Command::Volume(Volume::new(12)),
        };
        assert_eq!(fx, vec![to_bedroom], "from bedroom's 10, to bedroom");

        let late = Msg::Commanded {
            device: study(),
            cmd: Command::Volume(Volume::new(32)),
            result: Err("the device changed (now 10.0.0.57) before this reached 10.0.0.41".into()),
        };
        update(&mut app, late, t1 + VOLUME_QUIET);
        assert_eq!(
            *app.volume_intent(),
            VolumeIntent::Sending {
                device: bedroom(),
                target: Volume::new(12),
                then: None
            }
        );
        assert!(app.notice().unwrap().starts_with("the device changed"));
        let answer = Msg::Commanded {
            device: bedroom(),
            cmd: Command::Volume(Volume::new(12)),
            result: Ok(()),
        };
        update(&mut app, answer, t1 + VOLUME_QUIET);
        assert_eq!(*app.volume_intent(), VolumeIntent::Settled);
    }

    /// Every player write names the device on screen; with none answering
    /// there is no write at all.
    #[test]
    fn writes_name_the_device_on_screen() {
        let mut app = browsing_album_folder();
        assert_eq!(key(&mut app, 'n'), vec![on_study(Command::Next)]);
        let album = here(&app).selected().unwrap().id().clone();
        let fx = key(&mut app, 'a');
        assert_eq!(
            fx,
            vec![Effect::Play {
                device: study(),
                server: study_server().id,
                id: album
            }]
        );

        send(&mut app, on_bedroom());
        let to_bedroom = Effect::Command {
            device: bedroom(),
            cmd: Command::Next,
        };
        assert_eq!(key(&mut app, 'n'), vec![to_bedroom]);

        send(&mut app, Msg::Snapshot(Box::new(lost_snapshot())));
        for c in ['n', ' ', 'm', '+', ']', 'a'] {
            assert_eq!(writes(&key(&mut app, c)), Vec::<&Effect>::new(), "{c:?}");
        }
        assert_eq!(app.notice(), Some("no WiiM connected"));
    }

    /// A better library list arriving late follows the device only from an
    /// untouched start: not off a row the user moved to, and never from
    /// under a filter (typed or kept), whose keys would turn into commands.
    #[test]
    fn a_late_library_leaves_a_filter_or_a_moved_cursor_alone() {
        let t0 = Instant::now();
        let theme = Theme::detect(false, None);
        let bedroom = servers()[1].clone();
        let opened = |app: &mut App| {
            update(app, servers_msg(vec![bedroom.clone()]), t0);
            let music = Msg::Browsed {
                server: bedroom.id.clone(),
                id: "1".into(),
                result: Ok(music_entries()),
            };
            update(app, music, t0);
            assert_eq!(app.browse().unwrap().server.name, "bedroom:USB Disk");
        };

        // Typing a filter: it stays, and so do the keys' meaning.
        let (mut app, _) = App::new(playing_snapshot(), theme, t0);
        opened(&mut app);
        key(&mut app, '/');
        type_str(&mut app, "a");
        assert_eq!(update(&mut app, servers_msg(servers()), t0), vec![]);
        assert_eq!(app.browse().unwrap().server.name, "bedroom:USB Disk");
        assert_eq!(app.mode, Mode::Filter);
        assert_eq!(here(&app).filter, "a");
        // Kept after Enter, the filter is still the user's doing.
        code(&mut app, KeyCode::Enter);
        assert_eq!(update(&mut app, servers_msg(servers()), t0), vec![]);
        assert_eq!(app.browse().unwrap().server.name, "bedroom:USB Disk");

        // Moved down a row.
        let (mut app, _) = App::new(playing_snapshot(), theme, t0);
        opened(&mut app);
        key(&mut app, 'j');
        assert_eq!(update(&mut app, servers_msg(servers()), t0), vec![]);
        assert_eq!(app.browse().unwrap().server.name, "bedroom:USB Disk");
        assert_eq!(here(&app).cursor.selected, 1);

        // Untouched: follows.
        let (mut app, _) = App::new(playing_snapshot(), theme, t0);
        opened(&mut app);
        assert_eq!(update(&mut app, servers_msg(servers()), t0).len(), 2);
        assert_eq!(app.browse().unwrap().server.name, "study:USB Disk");
    }

    /// A switch of WiiM while a filter is being typed: the library waits
    /// for the filter to end, then follows, with the keys back to normal.
    #[test]
    fn a_switch_of_wiim_waits_for_the_filter() {
        let mut app = browsing_album_folder();
        key(&mut app, '/');
        type_str(&mut app, "bu");
        let fx = send(&mut app, on_bedroom());
        assert_eq!(fx, vec![load_servers("10.0.0.57")]);
        let mut list = servers();
        list.reverse();
        let for_bedroom = |list: Vec<MediaServer>| Msg::Servers {
            device: Some(bedroom()),
            list,
        };
        assert_eq!(send(&mut app, for_bedroom(list.clone())), vec![]);
        assert_eq!(app.browse().unwrap().server.name, "study:USB Disk");
        assert_eq!((app.mode, here(&app).filter.as_str()), (Mode::Filter, "bu"));

        assert_eq!(
            code(&mut app, KeyCode::Enter),
            vec![load_servers("10.0.0.57")]
        );
        assert_eq!(app.mode, Mode::Normal);
        assert_eq!(send(&mut app, for_bedroom(list)).len(), 2);
        assert_eq!(app.browse().unwrap().server.name, "bedroom:USB Disk");
        assert_eq!(here(&app).filter, "");
    }

    fn study() -> Host {
        "10.0.0.41".parse().unwrap()
    }

    /// A command for study, the device the fixtures show.
    fn on_study(cmd: Command) -> Effect {
        Effect::Command {
            device: study(),
            cmd,
        }
    }

    fn keymsg(c: char) -> Msg {
        Msg::Key(KeyEvent::new(KeyCode::Char(c), KeyModifiers::NONE))
    }
}
