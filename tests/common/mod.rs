//! A fake WiiM for tests: the LinkPlay `httpapi.asp`, a UPnP renderer with
//! AVTransport (`/description.xml`), and a tiny ContentDirectory media
//! server (`/rootDesc.xml`, its USB library), all on one 127.0.0.1 port, the
//! layout `DevicePorts::Single` expects. Every command it receives is
//! recorded.
//!
//! Its quirks are the real ones: hex-encoded titles, numbers as strings,
//! `unknown command` / `Failed` bodies, and the `"albumArtURI "` key with a
//! trailing space. Its failures and delays are injectable: a slow connect,
//! a slow status read, a renderer that takes URIs slowly (and out of order),
//! an unreachable device. Each of those slow requests can instead be held
//! until the test lets it go ([`Fake::hold`]), so a race test can order
//! events by what the fake has seen rather than by the clock. Its
//! ContentDirectory pages the way real servers do (`StartingIndex`,
//! `RequestedCount`), and can miscount, cap its pages, or fail partway.

#![allow(dead_code)] // each test binary uses a different subset

pub mod audio;
pub mod scratch;
pub mod served;

use std::collections::VecDeque;
use std::net::SocketAddr;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::{
    Router,
    extract::{RawQuery, State},
    http::{HeaderMap, StatusCode, header},
    response::IntoResponse,
    routing::{get, post},
};
use serde_json::{Value, json};
// The fake decodes a pushed URL with the controller's own decoder.
use nems::wiim::percent_decode;

/// The TrackURI a stopped WiiM reports (seen live on an Amp Pro, 5.2):
/// after a Stop, at the end of a track, and before anything was played.
pub const STOPPED_URI: &str = "THIRD-DLNA";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MetaMode {
    /// A WiiM: `getMetaInfo` works.
    Ok,
    /// Older firmware: answers `unknown command`.
    Unknown,
    /// LinkPlay 4.6 / WiiM Sound: answers `Failed`.
    Failed,
}

/// A request the fake can hold until the test lets it go (see
/// [`Fake::hold`]): the same ones it can delay.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Held {
    /// `getStatusEx`: the first thing a connect asks.
    StatusEx,
    /// `getPlayerStatus[Ex]`: the first thing a poll asks.
    Status,
    /// `SetAVTransportURI`: the first half of starting a track.
    SetUri,
}

/// The fake's end of a hold.
pub struct Gate {
    arrived: tokio::sync::oneshot::Sender<()>,
    release: tokio::sync::oneshot::Receiver<()>,
}

impl Gate {
    /// Say the request is in, then wait to be let go. A test that drops its
    /// [`Hold`] lets it go too, so a failing test never leaves a request
    /// hanging.
    async fn wait(self) {
        let _ = self.arrived.send(());
        let _ = self.release.await;
    }
}

/// The test's end of a hold (see [`Fake::hold`]).
pub struct Hold {
    arrived: Option<tokio::sync::oneshot::Receiver<()>>,
    release: tokio::sync::oneshot::Sender<()>,
}

impl Hold {
    /// Wait until the held request has reached the fake: an httpapi command
    /// has been recorded by then, a `SetAVTransportURI` not yet applied.
    pub async fn arrived(&mut self) {
        let Some(arrived) = self.arrived.take() else {
            return;
        };
        // Generous, because it only bounds a test that is failing anyway (the
        // request never came): a slow machine can't make a passing test fail.
        tokio::time::timeout(Duration::from_secs(10), arrived)
            .await
            .expect("the held request never arrived")
            .expect("the fake dropped the held request");
    }

    /// Let the request be answered.
    pub fn release(self) {
        let _ = self.release.send(());
    }
}

pub struct FakeState {
    /// `DeviceName` and `uuid` in getStatusEx; the renderer's friendlyName
    /// and UDN follow them.
    pub name: String,
    pub uuid: String,
    /// Serve `/description.xml` (the renderer, with AVTransport).
    pub renderer: bool,
    /// Serve `/rootDesc.xml` (the USB library), and `/media.xml`.
    pub library: bool,
    pub library_name: String,
    pub library_udn: String,
    /// Every httpapi request answers 503, like a device that went away.
    pub offline: bool,
    /// getStatusEx answers this late (a slow connect).
    pub status_ex_delay: Duration,
    /// getPlayerStatus[Ex] answers this late, with the state as it was when
    /// the request arrived.
    pub status_delay: Duration,
    /// Each SetAVTransportURI takes the next of these to land; the URI is
    /// applied (and logged) only once it has.
    pub set_uri_delays: VecDeque<Duration>,
    /// Holds waiting for their request, each taken by the next request of
    /// its kind (see [`Fake::hold`]). A held request still waits out its
    /// delay once released.
    pub holds: Vec<(Held, Gate)>,
    /// Tracks in "Album One".
    pub album_tracks: u32,
    /// BrowseDirectChildren reports this `TotalMatches` instead of the true
    /// count: 0 is a server that doesn't count, more is one that miscounts.
    pub total_matches: Option<u32>,
    /// BrowseDirectChildren returns at most this many objects, whatever was
    /// asked for, like a server with a page size of its own. Never zero: a
    /// page size of nothing would read as "no limit" below.
    pub browse_max: Option<std::num::NonZeroU32>,
    /// A BrowseDirectChildren starting at or past this index answers a
    /// fault, like a server giving up partway through a big folder.
    pub browse_fault_from: Option<u32>,
    /// `(StartingIndex, RequestedCount)` of every BrowseDirectChildren, in
    /// order. Kept apart from `soap`, whose length tests count.
    pub browse_windows: Vec<(u32, u32)>,
    /// BrowseDirectChildren answers from index 0 whatever StartingIndex says,
    /// like a server that never implemented paging.
    pub browse_ignores_start: bool,
    /// Tracks carry no `duration` (and AVTransport reports none).
    pub no_durations: bool,
    pub status: serde_json::Map<String, Value>,
    pub meta: Value,
    pub meta_mode: MetaMode,
    /// `getPlayerStatusEx` answers `unknown command` (older firmware).
    pub no_status_ex: bool,
    /// Record set commands without applying them, like a device that hasn't
    /// caught up yet.
    pub lazy: bool,
    /// Every httpapi command, as sent (still percent-encoded).
    pub commands: Vec<String>,
    /// Every SOAP action, with its interesting argument.
    pub soap: Vec<(String, String)>,
    pub track_uri: String,
    pub track_duration: String,
    pub rel_time: String,
    /// GetPositionInfo answers a SOAP fault, like a dropped connection would.
    pub fail_position: bool,
    /// The path of every description GET (`/description.xml`,
    /// `/rootDesc.xml`, `/media.xml`), answered or not.
    pub descriptions: Vec<String>,
}

#[derive(Clone)]
pub struct Fake {
    pub addr: SocketAddr,
    pub state: Arc<Mutex<FakeState>>,
}

impl Fake {
    pub async fn start() -> Self {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let status = json!({
            "type": "0", "ch": "0", "mode": "2", "loop": "4", "eq": "0", "vendor": "",
            "status": "play", "curpos": "97103", "offset_pts": "97103", "totlen": "300000",
            // "Doralice" / "Stan Getz" / "Getz/Gilberto", hex-encoded UTF-8.
            "Title": "446F72616C696365", "Artist": "5374616E204765747A",
            "Album": "4765747A2F47696C626572746F",
            "alarmflag": "0", "plicount": "0", "plicurr": "0", "vol": "17", "mute": "0"
        });
        let meta = json!({"metaData": {
            "album": "Getz/Gilberto", "title": "Doralice", "artist": "unknow",
            "albumArtURI ": format!("http://{addr}/art/cover.jpg"),
            "sampleRate": "44100", "bitDepth": "16", "bitRate": "unknow", "trackId": "unknow"
        }});
        let state = Arc::new(Mutex::new(FakeState {
            name: "Fake Room".into(),
            uuid: "FF10A1B2C3D4E5F60718293A".into(),
            renderer: true,
            library: true,
            library_name: "Fake Library".into(),
            library_udn: "uuid:fake-library".into(),
            offline: false,
            status_ex_delay: Duration::ZERO,
            status_delay: Duration::ZERO,
            set_uri_delays: VecDeque::new(),
            holds: Vec::new(),
            album_tracks: 3,
            total_matches: None,
            browse_max: None,
            browse_fault_from: None,
            browse_windows: Vec::new(),
            browse_ignores_start: false,
            no_durations: false,
            status: status.as_object().unwrap().clone(),
            meta,
            meta_mode: MetaMode::Ok,
            no_status_ex: false,
            lazy: false,
            commands: Vec::new(),
            soap: Vec::new(),
            track_uri: String::new(),
            track_duration: "00:00:00".into(),
            rel_time: "00:00:00".into(),
            fail_position: false,
            descriptions: Vec::new(),
        }));
        let fake = Self { addr, state };
        let app = Router::new()
            .route("/httpapi.asp", get(httpapi))
            .route("/description.xml", get(render_desc))
            .route("/rootDesc.xml", get(media_desc))
            .route("/media.xml", get(media_desc))
            .route("/avt/control", post(avt_control))
            .route("/cd/control", post(cd_control))
            .route("/art/cover.jpg", get(cover))
            .route(
                "/art/page.html",
                get(|| async { ([(header::CONTENT_TYPE, "text/html")], "<html>") }),
            )
            .route(
                "/art/logo.svg",
                get(|| async {
                    (
                        [(header::CONTENT_TYPE, "image/svg+xml")],
                        r#"<svg xmlns="http://www.w3.org/2000/svg"><script>alert(1)</script></svg>"#,
                    )
                }),
            )
            .layer(axum::middleware::from_fn_with_state(
                fake.clone(),
                note_description,
            ))
            .with_state(fake.clone());
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        fake
    }

    pub fn host(&self) -> String {
        self.addr.to_string()
    }

    /// Who this fake says it is (getStatusEx, and its renderer's UDN).
    pub fn identity(&self, name: &str, uuid: &str) {
        let mut s = self.state.lock().unwrap();
        s.name = name.into();
        s.uuid = uuid.into();
    }

    pub fn track_uri(&self) -> String {
        self.state.lock().unwrap().track_uri.clone()
    }

    pub fn url(&self, path: &str) -> String {
        format!("http://{}{path}", self.addr)
    }

    pub fn track_url(&self, n: u32) -> String {
        self.url(&format!("/media/t{n}.flac"))
    }

    pub fn set(&self, key: &str, value: &str) {
        self.state
            .lock()
            .unwrap()
            .status
            .insert(key.into(), Value::String(value.into()));
    }

    pub fn get(&self, key: &str) -> String {
        self.state.lock().unwrap().status[key]
            .as_str()
            .unwrap()
            .to_string()
    }

    /// httpapi commands received, excluding the read-only polling ones.
    pub fn writes(&self) -> Vec<String> {
        self.state
            .lock()
            .unwrap()
            .commands
            .iter()
            .filter(|c| !c.starts_with("get"))
            .cloned()
            .collect()
    }

    pub fn count(&self, command: &str) -> usize {
        self.state
            .lock()
            .unwrap()
            .commands
            .iter()
            .filter(|c| *c == command)
            .count()
    }

    pub fn soap_calls(&self) -> Vec<(String, String)> {
        self.state.lock().unwrap().soap.clone()
    }

    pub fn browse_windows(&self) -> Vec<(u32, u32)> {
        self.state.lock().unwrap().browse_windows.clone()
    }

    pub fn clear_log(&self) {
        let mut s = self.state.lock().unwrap();
        s.commands.clear();
        s.soap.clear();
        s.browse_windows.clear();
    }

    /// Hold the next `what` request: it arrives (an httpapi command is
    /// recorded) as usual, then goes unanswered until the returned [`Hold`]
    /// is released or dropped. A race test can then wait for a request to be
    /// in flight instead of sleeping and hoping it is. Several holds of one
    /// kind catch successive requests.
    pub fn hold(&self, what: Held) -> Hold {
        let (arrived_tx, arrived_rx) = tokio::sync::oneshot::channel();
        let (release_tx, release_rx) = tokio::sync::oneshot::channel();
        let gate = Gate {
            arrived: arrived_tx,
            release: release_rx,
        };
        self.state.lock().unwrap().holds.push((what, gate));
        Hold {
            arrived: Some(arrived_rx),
            release: release_tx,
        }
    }

    /// Pretend the renderer is at `rel` into the current track.
    pub fn playing_at(&self, uri: &str, status: &str, curpos_ms: u64) {
        let mut s = self.state.lock().unwrap();
        s.status.insert("status".into(), status.into());
        s.status
            .insert("curpos".into(), curpos_ms.to_string().into());
        s.status.insert("totlen".into(), "0".into());
        s.track_uri = uri.to_string();
        s.track_duration = if s.no_durations {
            "NOT_IMPLEMENTED".into()
        } else {
            "00:03:00".into()
        };
        let secs = curpos_ms / 1000;
        s.rel_time = format!(
            "{:02}:{:02}:{:02}",
            secs / 3600,
            (secs / 60) % 60,
            secs % 60
        );
    }
}

/// The hold waiting for the next `what` request, if the test set one.
fn take_hold(s: &mut FakeState, what: Held) -> Option<Gate> {
    let i = s.holds.iter().position(|(h, _)| *h == what)?;
    Some(s.holds.remove(i).1)
}

async fn httpapi(State(fake): State<Fake>, RawQuery(q): RawQuery) -> axum::response::Response {
    let q = q.unwrap_or_default();
    let cmd = q.strip_prefix("command=").unwrap_or(&q).to_string();
    let (body, delay, gate) = {
        let mut s = fake.state.lock().unwrap();
        if s.offline {
            return (StatusCode::SERVICE_UNAVAILABLE, "away").into_response();
        }
        s.commands.push(cmd.clone());
        let (delay, held) = match cmd.as_str() {
            "getStatusEx" => (s.status_ex_delay, Some(Held::StatusEx)),
            "getPlayerStatusEx" | "getPlayerStatus" => (s.status_delay, Some(Held::Status)),
            _ => (Duration::ZERO, None),
        };
        let gate = held.and_then(|h| take_hold(&mut s, h));
        (httpapi_body(&mut s, &cmd), delay, gate)
    };
    // Answered late, with the state as it was when asked.
    if let Some(gate) = gate {
        gate.wait().await;
    }
    tokio::time::sleep(delay).await;
    ([(header::CONTENT_TYPE, "text/html")], body).into_response()
}

fn httpapi_body(s: &mut FakeState, cmd: &str) -> String {
    match cmd {
        "getStatusEx" => json!({
            "DeviceName": s.name, "uuid": s.uuid,
            "firmware": "Linkplay.5.2.833845", "project": "WiiM_Amp_Pro", "hardware": "A98"
        })
        .to_string(),
        "getPlayerStatusEx" if s.no_status_ex => "unknown command".into(),
        "getPlayerStatusEx" | "getPlayerStatus" => Value::Object(s.status.clone()).to_string(),
        "getMetaInfo" => match s.meta_mode {
            MetaMode::Ok => s.meta.to_string(),
            MetaMode::Unknown => "unknown command".into(),
            MetaMode::Failed => "Failed".into(),
        },
        "getPresetInfo" => json!({"preset_num": 2, "preset_list": [
            {"number": 1, "name": "ABC Jazz", "url": "unknow", "source": "newTuneIn", "picurl": "http://cdn/p1.png"},
            {"number": "2", "name": "Radio National", "url": "unknow", "source": "newTuneIn", "picurl": ""}
        ]})
        .to_string(),
        other => {
            let lazy = s.lazy;
            let mut parts = other.splitn(3, ':');
            match (parts.next(), parts.next(), parts.next()) {
                (Some("setPlayerCmd"), Some(action), arg) => {
                    if !lazy {
                        apply(s, action, arg);
                    }
                    "OK".into()
                }
                (Some("MCUKeyShortClick"), Some(_), _) => {
                    if !lazy {
                        s.status.insert("mode".into(), "10".into());
                        s.status.insert("status".into(), "play".into());
                        s.track_uri = "http://radio.example/stream".into();
                    }
                    "OK".into()
                }
                _ => "unknown command".into(),
            }
        }
    }
}

fn apply(s: &mut FakeState, action: &str, arg: Option<&str>) {
    let set = |s: &mut FakeState, k: &str, v: String| {
        s.status.insert(k.into(), Value::String(v));
    };
    match (action, arg) {
        ("pause", _) => set(s, "status", "pause".into()),
        ("resume", _) => set(s, "status", "play".into()),
        ("stop", _) => {
            set(s, "status", "stop".into());
            // A real WiiM's AVTransport forgets the track on stop.
            s.track_uri = STOPPED_URI.into();
        }
        ("onepause", _) => {
            let next = if s.status["status"] == "play" {
                "pause"
            } else {
                "play"
            };
            set(s, "status", next.into());
        }
        ("vol", Some(v)) => set(s, "vol", v.into()),
        ("mute", Some(v)) => set(s, "mute", v.into()),
        ("seek", Some(v)) => set(s, "curpos", format!("{}", v.parse::<u64>().unwrap() * 1000)),
        ("play", Some(url)) => {
            // What a real WiiM makes of a pushed URL: vendor CustomPushUrl,
            // the URL as its title, trackId "0".
            let url = percent_decode(url);
            set(s, "status", "play".into());
            set(s, "mode", "10".into());
            set(s, "vendor", "CustomPushUrl".into());
            let hex: String = url.bytes().map(|b| format!("{b:02X}")).collect();
            set(s, "Title", hex);
            s.meta["metaData"]["title"] = url.clone().into();
            s.meta["metaData"]["trackId"] = "0".into();
            s.track_uri = url;
        }
        _ => {}
    }
}

fn arg<'a>(body: &'a str, name: &str) -> &'a str {
    let open = format!("<{name}>");
    let close = format!("</{name}>");
    body.split_once(&open)
        .and_then(|(_, rest)| rest.split_once(&close))
        .map_or("", |(v, _)| v)
}

fn unescape(s: &str) -> String {
    s.replace("&lt;", "<")
        .replace("&gt;", ">")
        .replace("&quot;", "\"")
        .replace("&apos;", "'")
        .replace("&amp;", "&")
}

fn soap_ok(action: &str, service: &str, inner: &str) -> impl IntoResponse + use<> {
    let body = format!(
        "<?xml version=\"1.0\"?><s:Envelope xmlns:s=\"http://schemas.xmlsoap.org/soap/envelope/\"><s:Body>\
         <u:{action}Response xmlns:u=\"{service}\">{inner}</u:{action}Response></s:Body></s:Envelope>"
    );
    ([(header::CONTENT_TYPE, "text/xml")], body)
}

fn soap_action(headers: &HeaderMap) -> String {
    headers
        .get("soapaction")
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.trim_matches('"').rsplit_once('#'))
        .map(|(_, a)| a.to_string())
        .unwrap_or_default()
}

async fn avt_control(
    State(fake): State<Fake>,
    headers: HeaderMap,
    body: String,
) -> impl IntoResponse {
    const AVT: &str = "urn:schemas-upnp-org:service:AVTransport:1";
    let action = soap_action(&headers);
    if action == "SetAVTransportURI" {
        // A slow renderer: the URI lands (and is logged) only after its
        // delay, so overlapping calls land in whatever order they finish.
        let (delay, gate) = {
            let mut s = fake.state.lock().unwrap();
            (
                s.set_uri_delays.pop_front(),
                take_hold(&mut s, Held::SetUri),
            )
        };
        if let Some(gate) = gate {
            gate.wait().await;
        }
        tokio::time::sleep(delay.unwrap_or_default()).await;
    }
    let mut s = fake.state.lock().unwrap();
    match action.as_str() {
        "SetAVTransportURI" => {
            let uri = unescape(arg(&body, "CurrentURI"));
            let meta = unescape(arg(&body, "CurrentURIMetaData"));
            s.soap.push((action.clone(), format!("{uri}\n{meta}")));
            s.track_uri = uri;
            s.status.insert("status".into(), "load".into());
            soap_ok(&action, AVT, "").into_response()
        }
        "Play" => {
            let uri = s.track_uri.clone();
            s.soap.push((action.clone(), uri));
            s.status.insert("status".into(), "play".into());
            s.status.insert("mode".into(), "2".into());
            s.status.insert("curpos".into(), "0".into());
            soap_ok(&action, AVT, "").into_response()
        }
        "GetPositionInfo" if s.fail_position => (StatusCode::INTERNAL_SERVER_ERROR, "").into_response(),
        "GetPositionInfo" => {
            let inner = format!(
                "<Track>0</Track><TrackDuration>{}</TrackDuration><TrackMetaData></TrackMetaData>\
                 <TrackURI>{}</TrackURI><RelTime>{}</RelTime><AbsTime>NOT_IMPLEMENTED</AbsTime>",
                s.track_duration,
                html_escape(&s.track_uri),
                s.rel_time
            );
            soap_ok(&action, AVT, &inner).into_response()
        }
        _ => (StatusCode::INTERNAL_SERVER_ERROR, "<s:Envelope><s:Body><s:Fault><detail><UPnPError><errorCode>401</errorCode><errorDescription>Invalid Action</errorDescription></UPnPError></detail></s:Fault></s:Body></s:Envelope>").into_response(),
    }
}

fn html_escape(s: &str) -> String {
    s.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
}

/// The library: root → "Album One" (`album_tracks` tracks and a booklet
/// scan), an empty "Photos", and "Music". Album One's `childCount` is its
/// tracks only, as nems's own ContentDirectory counts an album; a count
/// that leaves out an object the folder lists is a hint some servers give.
/// Answers the `count` objects of
/// `id` from `start` (0: all of them) and how many there are in all. Only
/// that page is built, so a page of a huge album costs what a small one does.
fn didl(
    fake: &Fake,
    id: &str,
    flag: &str,
    start: usize,
    count: usize,
) -> Option<(String, usize, usize)> {
    let (tracks, no_durations) = {
        let s = fake.state.lock().unwrap();
        (s.album_tracks, s.no_durations)
    };
    let album = format!(
        r#"<container id="album1" parentID="0" restricted="1" childCount="{tracks}"><dc:title>Album One</dc:title><upnp:class>object.container.album.musicAlbum</upnp:class></container>"#
    );
    let photos = r#"<container id="photos" parentID="0" restricted="1" childCount="0"><dc:title>Photos</dc:title><upnp:class>object.container.storageFolder</upnp:class></container>"#.to_string();
    let music = r#"<container id="music" parentID="0" restricted="1"><dc:title>Music</dc:title><upnp:class>object.container</upnp:class></container>"#.to_string();
    let scan = format!(
        r#"<item id="scan" parentID="album1" restricted="1"><dc:title>Booklet</dc:title><upnp:class>object.item.imageItem.photo</upnp:class><res protocolInfo="http-get:*:image/jpeg:*">{}</res></item>"#,
        fake.url("/art/cover.jpg")
    );
    let duration = if no_durations {
        ""
    } else {
        r#" duration="0:03:00.000""#
    };
    let track = |n: u32| {
        format!(
            r#"<item id="t{n}" parentID="album1" restricted="1"><dc:title>Track {n} &amp; Co</dc:title><upnp:artist>Artist</upnp:artist><upnp:album>Album One</upnp:album><upnp:albumArtURI>{art}</upnp:albumArtURI><upnp:class>object.item.audioItem.musicTrack</upnp:class><res protocolInfo="http-get:*:audio/flac:*"{duration}>{url}</res></item>"#,
            art = html_escape(&fake.url("/art/cover.jpg?id=1&size=500")),
            url = fake.track_url(n),
        )
    };
    let page = |total: usize| {
        let end = match count {
            0 => total,
            n => start.saturating_add(n).min(total),
        };
        start.min(end)..end
    };
    let (objs, total): (Vec<String>, usize) = match (id, flag) {
        ("album1", "BrowseDirectChildren") => {
            let total = tracks as usize + 1;
            let objs = page(total)
                .map(|i| match u32::try_from(i + 1) {
                    Ok(n) if n <= tracks => track(n),
                    _ => scan.clone(),
                })
                .collect();
            (objs, total)
        }
        _ => {
            let all = match (id, flag) {
                ("0", "BrowseDirectChildren") => vec![album, photos, music],
                ("scan", "BrowseMetadata") => vec![scan],
                ("photos", "BrowseDirectChildren") => vec![],
                ("album1", "BrowseMetadata") => vec![album],
                (t, "BrowseMetadata") if t.starts_with('t') => {
                    vec![track(t[1..].parse().unwrap())]
                }
                ("photos", "BrowseMetadata") => vec![photos],
                ("music", "BrowseDirectChildren") => vec![],
                // Anything else: no such object.
                _ => return None,
            };
            let total = all.len();
            (all[page(total)].to_vec(), total)
        }
    };
    let n = objs.len();
    let doc = format!(
        r#"<DIDL-Lite xmlns="urn:schemas-upnp-org:metadata-1-0/DIDL-Lite/" xmlns:dc="http://purl.org/dc/elements/1.1/" xmlns:upnp="urn:schemas-upnp-org:metadata-1-0/upnp/">{}</DIDL-Lite>"#,
        objs.concat()
    );
    Some((doc, n, total))
}

/// A ContentDirectory fault, the way real servers send one.
fn cd_fault(code: u32, description: &str) -> axum::response::Response {
    let body = format!(
        "<s:Envelope xmlns:s=\"http://schemas.xmlsoap.org/soap/envelope/\"><s:Body><s:Fault><detail><UPnPError>\
         <errorCode>{code}</errorCode><errorDescription>{description}</errorDescription></UPnPError></detail></s:Fault></s:Body></s:Envelope>"
    );
    (StatusCode::INTERNAL_SERVER_ERROR, body).into_response()
}

async fn cd_control(
    State(fake): State<Fake>,
    headers: HeaderMap,
    body: String,
) -> axum::response::Response {
    const CD: &str = "urn:schemas-upnp-org:service:ContentDirectory:1";
    let action = soap_action(&headers);
    let id = unescape(arg(&body, "ObjectID"));
    let flag = arg(&body, "BrowseFlag").to_string();
    let start: u32 = arg(&body, "StartingIndex").parse().unwrap_or(0);
    let count: u32 = arg(&body, "RequestedCount").parse().unwrap_or(0);
    let (total_matches, max, fault_from, ignores_start) = {
        let mut s = fake.state.lock().unwrap();
        s.soap.push((format!("{action}/{flag}"), id.clone()));
        if flag == "BrowseDirectChildren" {
            s.browse_windows.push((start, count));
            (
                s.total_matches,
                s.browse_max.map(std::num::NonZeroU32::get),
                s.browse_fault_from,
                s.browse_ignores_start,
            )
        } else {
            (None, None, None, false)
        }
    };
    if fault_from.is_some_and(|from| start >= from) {
        return cd_fault(501, "Action Failed");
    }
    // A RequestedCount of 0 asks for everything (BrowseMetadata sends it),
    // which a server with a page size of its own caps like any other.
    let start = if ignores_start { 0 } else { start };
    let count = match max {
        Some(max) if count == 0 || count > max => max,
        _ => count,
    };
    let Some((doc, n, total)) = didl(&fake, &id, &flag, start as usize, count as usize) else {
        return cd_fault(701, "No such object");
    };
    let total = total_matches.map_or(total, |t| t as usize);
    let inner = format!(
        "<Result>{}</Result><NumberReturned>{n}</NumberReturned><TotalMatches>{total}</TotalMatches><UpdateID>1</UpdateID>",
        html_escape(&doc)
    );
    soap_ok(&action, CD, &inner).into_response()
}

/// The renderer's UDN, spelled the way real LinkPlay firmware spells it
/// relative to its getStatusEx uuid (which is its prefix).
fn udn(uuid: &str) -> String {
    let u = uuid;
    format!(
        "uuid:{}-{}-{}-{}-{}{}",
        &u[0..8],
        &u[8..12],
        &u[12..16],
        &u[16..20],
        &u[20..24],
        &u[0..8]
    )
}

async fn render_desc(State(fake): State<Fake>) -> axum::response::Response {
    let s = fake.state.lock().unwrap();
    if !s.renderer {
        return StatusCode::NOT_FOUND.into_response();
    }
    format!(
        r#"<?xml version="1.0"?><root xmlns="urn:schemas-upnp-org:device-1-0"><device>
<deviceType>urn:schemas-upnp-org:device:MediaRenderer:1</deviceType><friendlyName>{name}</friendlyName>
<manufacturer>Linkplay Technology Inc.</manufacturer><modelName>WiiM Amp Pro</modelName>
<UDN>{udn}</UDN><serviceList><service>
<serviceType>urn:schemas-upnp-org:service:AVTransport:1</serviceType><serviceId>urn:upnp-org:serviceId:AVTransport</serviceId>
<controlURL>/avt/control</controlURL></service></serviceList></device></root>"#,
        name = html_escape(&s.name),
        udn = udn(&s.uuid),
    )
    .into_response()
}

async fn media_desc(State(fake): State<Fake>) -> axum::response::Response {
    let s = fake.state.lock().unwrap();
    if !s.library {
        return StatusCode::NOT_FOUND.into_response();
    }
    format!(
        r#"<?xml version="1.0"?><root xmlns="urn:schemas-upnp-org:device-1-0"><device>
<deviceType>urn:schemas-upnp-org:device:MediaServer:1</deviceType><friendlyName>{name}</friendlyName>
<manufacturer>Fake</manufacturer><UDN>{udn}</UDN><serviceList><service>
<serviceType>urn:schemas-upnp-org:service:ContentDirectory:1</serviceType>
<controlURL>/cd/control</controlURL></service></serviceList></device></root>"#,
        name = html_escape(&s.library_name),
        udn = s.library_udn,
    )
    .into_response()
}

async fn cover() -> impl IntoResponse {
    // A JPEG's magic, served without a content type so sniffing is exercised.
    vec![0xFFu8, 0xD8, 0xFF, 0xE0, 0, 0x10, b'J', b'F', b'I', b'F']
}

/// Logs every description GET, so a test can tell a description nems
/// served from its cache from one it read again.
async fn note_description(
    State(fake): State<Fake>,
    req: axum::extract::Request,
    next: axum::middleware::Next,
) -> axum::response::Response {
    let path = req.uri().path();
    if req.method() == axum::http::Method::GET && path.ends_with(".xml") {
        fake.state
            .lock()
            .unwrap()
            .descriptions
            .push(path.to_string());
    }
    next.run(req).await
}

impl Fake {
    /// How many times the description at `path` has been asked for.
    pub fn description_gets(&self, path: &str) -> usize {
        self.state
            .lock()
            .unwrap()
            .descriptions
            .iter()
            .filter(|p| *p == path)
            .count()
    }

    /// The UDN its renderer's description (and so its SSDP USN) gives.
    pub fn renderer_udn(&self) -> String {
        udn(&self.state.lock().unwrap().uuid)
    }
}

// ── SSDP ─────────────────────────────────────────────────────────────────────
//
// The LAN, as far as an M-SEARCH can tell: a responder on 127.0.0.1 that
// answers for the fakes, so discovery runs end to end without a packet
// leaving the machine.

/// One answer an [`SsdpResponder`] gives to M-SEARCHes for its `st`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SsdpAnswer {
    pub location: String,
    pub st: String,
    /// Left out of the answer when empty, as some devices do.
    pub usn: String,
}

impl SsdpAnswer {
    /// A fake's renderer, answering as a WiiM does, under its UDN as it is
    /// now.
    pub fn renderer(fake: &Fake) -> Self {
        let st = nems::upnp::MEDIA_RENDERER;
        Self {
            location: fake.url("/description.xml"),
            st: st.into(),
            usn: format!("{}::{st}", fake.renderer_udn()),
        }
    }

    /// A fake's library at `/media.xml`, under its `library_udn` as it is
    /// now.
    pub fn library(fake: &Fake) -> Self {
        let st = nems::upnp::MEDIA_SERVER;
        let udn = fake.state.lock().unwrap().library_udn.clone();
        Self {
            location: fake.url("/media.xml"),
            st: st.into(),
            usn: format!("{udn}::{st}"),
        }
    }
}

/// Answers each well-formed M-SEARCH sent to it with its answers for that
/// search's ST, unicast back to the asker, as devices on a LAN do. What it
/// answers can change between discovery rounds, and it can miss searches
/// the way a device that dropped a burst does.
pub struct SsdpResponder {
    pub addr: SocketAddr,
    state: Arc<Mutex<SsdpResponderState>>,
    task: tokio::task::JoinHandle<()>,
}

#[derive(Default)]
struct SsdpResponderState {
    answers: Vec<SsdpAnswer>,
    /// M-SEARCHes still to leave unanswered.
    deaf: usize,
    /// The ST of every M-SEARCH received, answered or not.
    searches: Vec<String>,
}

impl SsdpResponder {
    pub async fn start() -> Self {
        let sock = tokio::net::UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let addr = sock.local_addr().unwrap();
        let state = Arc::new(Mutex::new(SsdpResponderState::default()));
        let shared = state.clone();
        let task = tokio::spawn(async move {
            let mut buf = vec![0u8; 4096];
            while let Ok((len, peer)) = sock.recv_from(&mut buf).await {
                let Some(st) = m_search_target(&String::from_utf8_lossy(&buf[..len])) else {
                    continue;
                };
                let replies: Vec<String> = {
                    let mut s = shared.lock().unwrap();
                    s.searches.push(st.clone());
                    if s.deaf > 0 {
                        s.deaf -= 1;
                        continue;
                    }
                    s.answers
                        .iter()
                        .filter(|a| st == "ssdp:all" || a.st == st)
                        .map(ssdp_reply)
                        .collect()
                };
                for reply in replies {
                    let _ = sock.send_to(reply.as_bytes(), peer).await;
                }
            }
        });
        Self { addr, state, task }
    }

    /// Answer with these from now on.
    pub fn answer(&self, answers: Vec<SsdpAnswer>) {
        self.state.lock().unwrap().answers = answers;
    }

    /// Leave the next `n` M-SEARCHes unanswered.
    pub fn miss(&self, n: usize) {
        self.state.lock().unwrap().deaf = n;
    }

    /// The ST of every M-SEARCH received so far, in order.
    pub fn searches(&self) -> Vec<String> {
        self.state.lock().unwrap().searches.clone()
    }
}

impl Drop for SsdpResponder {
    fn drop(&mut self) {
        self.task.abort();
    }
}

/// The ST of an M-SEARCH a device would answer: the request line, an ST,
/// and the `MAN: "ssdp:discover"` UPnP requires.
fn m_search_target(pkt: &str) -> Option<String> {
    let mut lines = pkt.lines();
    if lines.next()?.trim() != "M-SEARCH * HTTP/1.1" {
        return None;
    }
    let (mut man, mut st) = (false, None);
    for line in lines {
        if let Some((k, v)) = line.split_once(':') {
            match k.trim().to_ascii_uppercase().as_str() {
                "MAN" => man = v.trim() == "\"ssdp:discover\"",
                "ST" => st = Some(v.trim().to_string()),
                _ => {}
            }
        }
    }
    st.filter(|_| man)
}

fn ssdp_reply(a: &SsdpAnswer) -> String {
    let usn = if a.usn.is_empty() {
        String::new()
    } else {
        format!("USN: {}\r\n", a.usn)
    };
    format!(
        "HTTP/1.1 200 OK\r\nCACHE-CONTROL: max-age=1800\r\nEXT:\r\nLOCATION: {}\r\n\
         SERVER: Linux UPnP/1.0 fake/1\r\nST: {}\r\n{usn}\r\n",
        a.location, a.st
    )
}
