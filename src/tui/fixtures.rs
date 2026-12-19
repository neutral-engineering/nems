//! Test data shaped like what a real WiiM (named "study" here) and its USB
//! library answer.

use std::time::Instant;

use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};

use crate::model::{
    BrowseEntry, Connection, DeviceInfo, MediaServer, PlayerState, Preset, Quality, QueueInfo,
    ServerOrigin, Snapshot, Source, Transport, UpnpClass, Volume,
};

use super::app::{App, Effect, Msg, update};
use super::theme::Theme;

pub fn device(name: &str, host: &str) -> DeviceInfo {
    DeviceInfo {
        name: name.into(),
        host: host.parse().unwrap(),
        model: Some("WiiM Amp Pro".into()),
        firmware: None,
        uuid: None,
    }
}

pub fn study_server() -> MediaServer {
    MediaServer {
        id: "uuid:FF10A1B2-C3D4-E5F6-0718-293A6C696E6B".into(),
        name: "study:USB Disk".into(),
        host: "10.0.0.41".parse().unwrap(),
        music_root: Some("1".into()),
        origin: ServerOrigin::Lan,
    }
}

pub fn servers() -> Vec<MediaServer> {
    vec![
        study_server(),
        MediaServer {
            id: "uuid:FF20B1C2-D3E4-F506-1728-394A6C696E6B".into(),
            name: "bedroom:USB Disk".into(),
            host: "10.0.0.57".parse().unwrap(),
            music_root: Some("1".into()),
            origin: ServerOrigin::Lan,
        },
    ]
}

pub fn playing_snapshot() -> Snapshot {
    Snapshot {
        connection: Connection::Connected {
            device: device("study", "10.0.0.41"),
        },
        player: PlayerState {
            transport: Transport::Playing,
            title: Some("My Eve My Dawn".into()),
            artist: Some("KALI MALONE".into()),
            album: Some("Burning Song".into()),
            art_url: None,
            position_ms: 100_000,
            duration_ms: 415_320,
            volume: Volume::new(30),
            muted: false,
            source: Source::Usb,
            quality: Some(Quality {
                sample_rate_hz: 44_100,
                bit_depth: Some(16),
                bitrate_kbps: None,
            }),
            track_id: Some("1$7$1B$6".into()),
        },
        queue: Some(QueueInfo {
            index: 6,
            len: 7,
            title: Some("Burning Song".into()),
        }),
        web_url: Some("http://10.0.0.150:7373".into()),
        discovery: 0,
    }
}

pub fn lost_snapshot() -> Snapshot {
    Snapshot {
        connection: Connection::Lost {
            device: device("study", "10.0.0.41"),
            error: "timed out".into(),
        },
        ..playing_snapshot()
    }
}

pub fn container(id: &str, title: &str, artist: Option<&str>, count: u32) -> BrowseEntry {
    BrowseEntry::Container {
        id: id.into(),
        parent_id: id.rsplit_once('$').map_or("0", |(p, _)| p).into(),
        title: title.into(),
        artist: artist.map(Into::into),
        art_url: None,
        child_count: Some(count),
        class: if artist.is_some() {
            UpnpClass::Album
        } else {
            UpnpClass::Folder
        },
    }
}

pub fn track(id: &str, title: &str, artist: &str, album: &str, ms: u64) -> BrowseEntry {
    BrowseEntry::Item {
        id: id.into(),
        parent_id: id.rsplit_once('$').map_or("0", |(p, _)| p).into(),
        title: title.into(),
        artist: Some(artist.into()),
        album: Some(album.into()),
        art_url: None,
        duration_ms: Some(ms),
        class: UpnpClass::Track,
        playable: true,
    }
}

pub fn photo(id: &str, title: &str) -> BrowseEntry {
    BrowseEntry::Item {
        id: id.into(),
        parent_id: "3".into(),
        title: title.into(),
        artist: None,
        album: None,
        art_url: None,
        duration_ms: None,
        class: UpnpClass::Image,
        playable: false,
    }
}

pub fn root_entries() -> Vec<BrowseEntry> {
    vec![
        container("64", "Browse Folders", None, 44),
        container("1", "Music", None, 7),
        container("3", "Pictures", None, 5),
        container("2", "Video", None, 3),
    ]
}

pub fn music_entries() -> Vec<BrowseEntry> {
    vec![
        container("1$7", "Album", None, 92),
        container("1$4", "All Music", None, 1298),
        container("1$6", "Artist", None, 92),
        container("1$14", "Folders", None, 43),
        container("1$5", "Genre", None, 1),
        container("1$F", "Playlists", None, 0),
        container("1$FF0", "Recently Added", None, 30),
    ]
}

/// Twenty albums; "Burning Song" is row 5.
pub fn album_folder_entries() -> Vec<BrowseEntry> {
    let names = [
        (
            "1$7$31",
            "\"Harlem to Havana\": Afro-Cuban Modernism VOL.1",
            "New Jazz Underground, Axel Tosca, Gina D'Soto",
        ),
        ("1$7$2", "A Love Supreme", "John Coltrane"),
        ("1$7$3", "Ascension", "Alice Coltrane"),
        ("1$7$4", "Blue Train", "John Coltrane"),
        ("1$7$5", "Bitches Brew", "Miles Davis"),
        ("1$7$1B", "Burning Song", "KALI MALONE"),
        ("1$7$1", "Before", "Lone"),
        ("1$7$8", "Clouds", "Lone"),
        ("1$7$9", "Desire Lines", "Kara-Lis Coverdale"),
        ("1$7$A", "Elegy", "Hiroshi Yoshimura"),
        ("1$7$B", "Faith", "The Cure"),
        ("1$7$C", "Green", "Hiroshi Yoshimura"),
        ("1$7$D", "Hymns", "Godflesh"),
        ("1$7$E", "In a Silent Way", "Miles Davis"),
        ("1$7$F", "Journey in Satchidananda", "Alice Coltrane"),
        ("1$7$10", "Kind of Blue", "Miles Davis"),
        ("1$7$11", "Living Torch", "Kali Malone"),
        ("1$7$12", "Music for Airports", "Brian Eno"),
        ("1$7$13", "Nothing Is Still", "Leon Vynehall"),
        ("1$7$14", "Opal", "Tim Hecker"),
    ];
    names
        .iter()
        .map(|(id, title, artist)| container(id, title, Some(artist), 7))
        .collect()
}

/// "Burning Song"; "My Eve My Dawn" is `1$7$1B$6`.
pub fn album_tracks() -> Vec<BrowseEntry> {
    [
        ("Grieving Figure", 394_736),
        ("Map The Path", 266_109),
        ("Bells On A Branch", 326_635),
        ("Crawling Ashore", 402_651),
        ("Sounding A Void", 288_130),
        ("Heavy With Fruit", 306_337),
        ("My Eve My Dawn", 415_346),
    ]
    .iter()
    .enumerate()
    .map(|(i, (title, ms))| {
        track(
            &format!("1$7$1B${i}"),
            title,
            "KALI MALONE",
            "Burning Song",
            *ms,
        )
    })
    .collect()
}

pub fn many_tracks(n: usize) -> Vec<BrowseEntry> {
    (0..n)
        .map(|i| {
            track(
                &format!("1$4${i:X}"),
                &format!("track {i}"),
                "someone",
                "somewhere",
                200_000,
            )
        })
        .collect()
}

pub fn presets() -> Vec<Preset> {
    vec![
        Preset {
            number: 1,
            name: "Part I".into(),
            source: Some("UPnPServer".into()),
            art_url: None,
        },
        Preset {
            number: 2,
            name: "KEXP".into(),
            source: Some("TuneIn".into()),
            art_url: None,
        },
        Preset {
            number: 3,
            name: String::new(),
            source: None,
            art_url: None,
        },
    ]
}

/// Discovery order, not sorted.
pub fn devices() -> Vec<DeviceInfo> {
    vec![
        device("study", "10.0.0.41"),
        device("someone's room", "10.0.0.203"),
        device("bedroom", "10.0.0.57"),
    ]
}

pub fn browsed(id: &str, entries: Vec<BrowseEntry>) -> Msg {
    Msg::Browsed {
        server: study_server().id,
        id: id.into(),
        result: Ok(entries),
    }
}

/// Started, found study's library, and opened Music › Album.
pub fn browsing_album_folder() -> App {
    let t0 = Instant::now();
    let (mut app, _) = App::new(
        playing_snapshot(),
        Theme::detect(false, Some("truecolor")),
        t0,
    );
    update(&mut app, servers_msg(servers()), t0);
    update(&mut app, browsed("0", root_entries()), t0);
    update(&mut app, browsed("1", music_entries()), t0);
    update(
        &mut app,
        Msg::Key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE)),
        t0,
    );
    update(&mut app, browsed("1$7", album_folder_entries()), t0);
    app
}

/// `update` at the app's own clock.
pub fn send(app: &mut App, msg: Msg) -> Vec<Effect> {
    let now = app.now;
    update(app, msg, now)
}

/// Servers as listed for study.
pub fn servers_msg(list: Vec<MediaServer>) -> Msg {
    Msg::Servers {
        device: Some("10.0.0.41".parse().unwrap()),
        list,
    }
}

pub fn load_servers(host: &str) -> Effect {
    Effect::LoadServers {
        device: Some(host.parse().unwrap()),
    }
}
