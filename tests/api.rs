//! The HTTP API over a real socket: JSON errors (never the SPA) for API
//! paths, the embedded site everywhere else, SSE frame by frame, choosing a
//! device by name, the art endpoint's proxy/redirect/refuse rules and its
//! caps, the Host check against DNS rebinding, and `Controller::start`'s
//! background loops reaching a device by themselves.

mod common;

use std::convert::Infallible;
use std::net::SocketAddr;
use std::time::Duration;

use axum::body::{Body, Bytes};
use common::{Fake, Held, MetaMode};
use futures_util::stream::{self, StreamExt};
use nems::model::{DeviceSelector, ObjectId, Snapshot, Volume};
use nems::server::AllowedHosts;
use nems::wiim::urlencode;
use nems::{Config, Controller, DevicePorts, Discovery, server};
use reqwest::StatusCode;
use reqwest::header::{
    CACHE_CONTROL, CONTENT_LENGTH, CONTENT_SECURITY_POLICY, CONTENT_TYPE, HOST, LOCATION,
    X_CONTENT_TYPE_OPTIONS,
};
use serde_json::{Value, json};
use tokio::time::timeout;

async fn serve(ctrl: Controller) -> String {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    let hosts = AllowedHosts::only(["nems.lan".to_string()]);
    tokio::spawn(server::serve(listener, ctrl, hosts, std::future::pending()));
    base
}

fn hermetic() -> Config {
    Config {
        discovery: Discovery::Off,
        ports: DevicePorts::Single,
        ..Config::default()
    }
}

/// [`serve`], with `/api/events` repeating itself after `idle` of quiet.
async fn serve_resending(ctrl: Controller, idle: Duration) -> String {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    let app = server::router_with(ctrl, AllowedHosts::default(), idle)
        .into_make_service_with_connect_info::<SocketAddr>();
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    base
}

/// A controller connected to `fake`, with its library known.
async fn connected(fake: &Fake) -> Controller {
    connected_with(fake, hermetic()).await
}

/// [`connected`], built from `cfg` otherwise.
async fn connected_with(fake: &Fake, cfg: Config) -> Controller {
    let ctrl = Controller::new(Config {
        host: Some(DeviceSelector::Addr(fake.addr)),
        media_servers: vec![fake.url("/media.xml")],
        ..cfg
    });
    ctrl.discover_once().await;
    ctrl.tick().await;
    ctrl.tick().await;
    ctrl
}

/// A second fake WiiM, "Room B". It serves no library: two fakes serving
/// one would both be `uuid:fake-library`.
async fn room_b() -> Fake {
    let b = Fake::start().await;
    b.identity("Room B", "AB12CD34EF56AB12CD34EF56");
    b.state.lock().unwrap().library = false;
    b
}

/// Make the device "show" `url` as the playing track's art: `/api/art`
/// only ever fetches what the controller has shown a front end.
async fn show(fake: &Fake, ctrl: &Controller, url: &str) {
    fake.state.lock().unwrap().meta["metaData"]["albumArtURI "] = url.into();
    ctrl.tick().await;
}

fn art_url(base: &str, url: &str) -> String {
    format!("{base}/api/art?url={}", urlencode(url))
}

/// `/api/events`, read a frame at a time however the chunks fall: a frame
/// may span chunks and a chunk may hold several. Comment frames (the
/// keep-alives) are skipped.
struct Frames {
    resp: reqwest::Response,
    buf: Vec<u8>,
}

impl Frames {
    async fn open(c: &reqwest::Client, base: &str) -> Self {
        let resp = c.get(format!("{base}/api/events")).send().await.unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        assert_eq!(resp.headers()[CONTENT_TYPE], "text/event-stream");
        Self {
            resp,
            buf: Vec::new(),
        }
    }

    /// The next snapshot sent, or `None` once the stream has ended.
    async fn next(&mut self) -> Option<Value> {
        loop {
            while let Some(end) = self.buf.windows(2).position(|w| w == b"\n\n") {
                let frame: Vec<u8> = self.buf.drain(..end + 2).collect();
                let frame = String::from_utf8(frame).expect("a UTF-8 frame");
                let data: Vec<&str> = frame
                    .lines()
                    .filter_map(|l| l.strip_prefix("data:"))
                    .map(|d| d.strip_prefix(' ').unwrap_or(d))
                    .collect();
                if !data.is_empty() {
                    let snap = serde_json::from_str(&data.join("\n")).expect("a JSON snapshot");
                    return Some(snap);
                }
            }
            let chunk = self.resp.chunk().await.expect("the stream reads")?;
            self.buf.extend_from_slice(&chunk);
        }
    }

    /// The next snapshot, which must come within `wait`.
    async fn within(&mut self, wait: Duration) -> Value {
        timeout(wait, self.next())
            .await
            .unwrap_or_else(|_| panic!("no frame within {wait:?}"))
            .expect("the stream ended")
    }
}

fn client() -> reqwest::Client {
    nems::http_client_builder()
        .redirect(reqwest::redirect::Policy::none())
        .timeout(Duration::from_secs(10))
        .build()
        .unwrap()
}

async fn json_error(resp: reqwest::Response, want: StatusCode) -> String {
    assert_eq!(resp.status(), want);
    let ct = resp.headers()[reqwest::header::CONTENT_TYPE]
        .to_str()
        .unwrap()
        .to_string();
    assert!(ct.starts_with("application/json"), "{ct}");
    let v: Value = resp.json().await.unwrap();
    v["error"].as_str().expect("an error message").to_string()
}

#[tokio::test]
async fn without_a_device_errors_are_clean_json() {
    let ctrl = Controller::new(hermetic());
    let base = serve(ctrl).await;
    let c = client();

    let state: Value = c
        .get(format!("{base}/api/state"))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(state["connection"], json!({"state": "searching"}));
    assert_eq!(state["player"]["transport"], "unknown");
    assert_eq!(state["player"]["title"], Value::Null);

    let play = c
        .post(format!("{base}/api/play"))
        .json(&json!({"server": "uuid:x", "id": "0"}))
        .send()
        .await
        .unwrap();
    assert_eq!(
        json_error(play, StatusCode::SERVICE_UNAVAILABLE).await,
        "no WiiM connected"
    );

    let cmd = c
        .post(format!("{base}/api/cmd"))
        .json(&json!({"cmd": "toggle"}))
        .send()
        .await
        .unwrap();
    json_error(cmd, StatusCode::SERVICE_UNAVAILABLE).await;
    let bad = c
        .post(format!("{base}/api/cmd"))
        .json(&json!({"cmd": "dance"}))
        .send()
        .await
        .unwrap();
    assert!(bad.status().is_client_error());
    json_error(bad, StatusCode::UNPROCESSABLE_ENTITY).await;

    let browse = c.get(format!("{base}/api/browse")).send().await.unwrap();
    json_error(browse, StatusCode::BAD_REQUEST).await;
    let browse = c
        .get(format!("{base}/api/browse?server=uuid:nope"))
        .send()
        .await
        .unwrap();
    json_error(browse, StatusCode::NOT_FOUND).await;

    for path in ["/api/unknown", "/api", "/api/state/extra"] {
        let r = c.get(format!("{base}{path}")).send().await.unwrap();
        assert_eq!(
            json_error(r, StatusCode::NOT_FOUND).await,
            "no such endpoint",
            "{path}"
        );
    }

    let v: Value = c
        .get(format!("{base}/api/version"))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert!(v["version"].is_string());
    let servers: Value = c
        .get(format!("{base}/api/servers"))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(servers, json!([]));

    let dev = c
        .post(format!("{base}/api/device"))
        .json(&json!({"host": "nobody here"}))
        .send()
        .await
        .unwrap();
    json_error(dev, StatusCode::NOT_FOUND).await;

    // Everything else is the embedded site (or its placeholder), SPA-style.
    for path in ["/", "/some/client/route"] {
        let r = c.get(format!("{base}{path}")).send().await.unwrap();
        assert_eq!(r.status(), StatusCode::OK, "{path}");
        let ct = r.headers()[reqwest::header::CONTENT_TYPE].to_str().unwrap();
        assert!(ct.starts_with("text/html"), "{path}: {ct}");
        assert_eq!(r.headers()[reqwest::header::CONTENT_ENCODING], "gzip");
    }
}

#[tokio::test]
async fn commands_events_and_art_against_the_fake() {
    let fake = Fake::start().await;
    let ctrl = connected(&fake).await;
    let base = serve(ctrl).await;
    let c = client();

    let state: Value = c
        .get(format!("{base}/api/state"))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(state["connection"]["state"], "connected");
    assert_eq!(state["connection"]["device"]["name"], "Fake Room");
    assert_eq!(state["player"]["volume"], 17);
    assert_eq!(state["player"]["source"], "dlna");
    assert_eq!(
        state["player"]["quality"],
        json!({"sample_rate_hz": 44100, "bit_depth": 16, "bitrate_kbps": null})
    );

    let r = c
        .post(format!("{base}/api/cmd"))
        .json(&json!({"cmd": "volume", "value": 40}))
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), StatusCode::NO_CONTENT);
    assert_eq!(fake.writes(), vec!["setPlayerCmd:vol:40"]);

    // The browse contract, shape for shape.
    let servers: Value = c
        .get(format!("{base}/api/servers"))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(
        servers,
        json!([{"id": "uuid:fake-library", "name": "Fake Library", "host": "127.0.0.1", "music_root": "music", "origin": "lan"}])
    );
    let page: Value = c
        .get(format!(
            "{base}/api/browse?server={}&id=album1",
            urlencode("uuid:fake-library")
        ))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(
        page[0],
        json!({"kind": "item", "id": "t1", "parent_id": "album1", "title": "Track 1 & Co",
            "artist": "Artist", "album": "Album One",
            "art_url": fake.url("/art/cover.jpg?id=1&size=500"), "duration_ms": 180000,
            "class": "track", "playable": true})
    );
    assert_eq!(page[3]["playable"], false);
    assert_eq!(page[3]["class"], "image");
    let play = c
        .post(format!("{base}/api/play"))
        .json(&json!({"server": "uuid:fake-library", "id": "photos"}))
        .send()
        .await
        .unwrap();
    json_error(play, StatusCode::UNPROCESSABLE_ENTITY).await;

    // SSE: the current snapshot arrives first.
    let mut events = Frames::open(&c, &base).await;
    let snap = events.within(Duration::from_secs(5)).await;
    assert_eq!(snap["connection"]["state"], "connected");

    // Browsing a missing object is a 404, not a gateway failure.
    let gone = c
        .get(format!(
            "{base}/api/browse?server={}&id=gone",
            urlencode("uuid:fake-library")
        ))
        .send()
        .await
        .unwrap();
    json_error(gone, StatusCode::NOT_FOUND).await;
}

#[tokio::test]
async fn art_serves_only_what_was_shown_and_only_raster_images() {
    let fake = Fake::start().await;
    let ctrl = connected(&fake).await;
    let base = serve(ctrl.clone()).await;
    let c = client();
    let art = |url: String| c.get(art_url(&base, &url)).send();
    let commands = || fake.state.lock().unwrap().commands.len();

    // Art from a browse result, on a known host: fetched for the browser,
    // typed by its bytes (the fake sends no content type), and inert.
    let listed = fake.url("/art/cover.jpg?id=1&size=500");
    let r = art(listed.clone()).await.unwrap();
    json_error(r, StatusCode::NOT_FOUND).await; // not shown yet
    c.get(format!(
        "{base}/api/browse?server={}&id=album1",
        urlencode("uuid:fake-library")
    ))
    .send()
    .await
    .unwrap();
    let r = art(listed).await.unwrap();
    assert_eq!(r.status(), StatusCode::OK);
    assert_eq!(r.headers()[CONTENT_TYPE], "image/jpeg");
    assert_eq!(r.headers()[CACHE_CONTROL], "max-age=86400");
    assert_eq!(r.headers()[X_CONTENT_TYPE_OPTIONS], "nosniff");
    assert_eq!(r.headers()[CONTENT_SECURITY_POLICY], "sandbox");
    assert!(r.bytes().await.unwrap().starts_with(&[0xFF, 0xD8, 0xFF]));

    // The snapshot's art (getMetaInfo's, from connecting) works too.
    let r = art(fake.url("/art/cover.jpg")).await.unwrap();
    assert_eq!(r.status(), StatusCode::OK);

    // Anything never shown is a 404 and never fetched: whatever its
    // spelling, the device API above all.
    let before = commands();
    for url in [
        fake.url("/art/cover.jpg?not=shown"),
        fake.url("/httpapi.asp?command=setPlayerCmd:stop"),
        fake.url("/httpapi%2Easp?command=setPlayerCmd:stop"),
        fake.url("/%68ttpapi.asp?command=setPlayerCmd:stop"),
        "http://10.0.0.57/httpapi.asp?command=setPlayerCmd:stop".into(),
        "https://i.scdn.co/image/never-shown".into(),
        "file:///etc/passwd".into(),
    ] {
        json_error(art(url.clone()).await.unwrap(), StatusCode::NOT_FOUND).await;
    }
    assert_eq!(commands(), before, "nothing reached the device");

    // Even shown, the device API is never fetched.
    for url in [
        fake.url("/httpapi.asp?command=setPlayerCmd:stop"),
        fake.url("/%68ttpapi.asp?command=setPlayerCmd:stop"),
        fake.url("/httpapi%2Easp?command=setPlayerCmd:stop"),
    ] {
        show(&fake, &ctrl, &url).await;
        let before = fake.writes().len();
        json_error(art(url).await.unwrap(), StatusCode::NOT_FOUND).await;
        assert_eq!(fake.writes().len(), before, "never forwarded");
    }
    assert!(fake.writes().is_empty(), "{:?}", fake.writes());

    // Shown, but not a raster image: refused, SVG above all.
    for url in [fake.url("/art/logo.svg"), fake.url("/art/page.html")] {
        show(&fake, &ctrl, &url).await;
        json_error(art(url).await.unwrap(), StatusCode::UNSUPPORTED_MEDIA_TYPE).await;
    }

    // Shown and elsewhere on the web: the browser fetches it itself.
    let spotify = "https://i.scdn.co/image/abc".to_string();
    show(&fake, &ctrl, &spotify).await;
    let r = art(spotify.clone()).await.unwrap();
    assert_eq!(r.status(), StatusCode::FOUND);
    assert_eq!(r.headers()[LOCATION], spotify.as_str());
    // A preset's art counts as shown once the presets are listed.
    let r = art("http://cdn/p1.png".into()).await.unwrap();
    json_error(r, StatusCode::NOT_FOUND).await;
    c.get(format!("{base}/api/presets")).send().await.unwrap();
    let r = art("http://cdn/p1.png".into()).await.unwrap();
    assert_eq!(r.status(), StatusCode::FOUND);

    // Shown, but not http(s): a bad request.
    show(&fake, &ctrl, "ftp://10.0.0.41/x.jpg").await;
    json_error(
        art("ftp://10.0.0.41/x.jpg".into()).await.unwrap(),
        StatusCode::BAD_REQUEST,
    )
    .await;
}

#[tokio::test]
async fn info_reports_the_process_and_counts_listeners() {
    let fake = Fake::start().await;
    fake.state.lock().unwrap().meta_mode = MetaMode::Unknown;
    let ctrl = connected(&fake).await;
    let base = serve(ctrl).await;
    let c = client();
    let info = || async {
        let r = c.get(format!("{base}/api/info")).send().await.unwrap();
        assert_eq!(r.status(), StatusCode::OK);
        r.json::<Value>().await.unwrap()
    };

    let v = info().await;
    let mut keys: Vec<&str> = v.as_object().unwrap().keys().map(String::as_str).collect();
    keys.sort_unstable();
    assert_eq!(
        keys,
        [
            "cpu_s",
            "devices",
            "discovery_in_s",
            "library",
            "listeners",
            "memory_rss_bytes",
            "started_at",
            "uptime_s",
            "version"
        ]
    );
    assert_eq!(v["version"], nems::VERSION);
    assert!(v["uptime_s"].is_u64());
    assert!(v["started_at"].as_u64().unwrap() > 1_600_000_000);
    assert_eq!(v["devices"], 1);
    assert_eq!(
        v["discovery_in_s"],
        Value::Null,
        "Controller::new runs no background discovery loop"
    );
    assert_eq!(v["library"], Value::Null, "this nems has no library");
    if cfg!(target_os = "linux") {
        assert!(v["memory_rss_bytes"].as_u64().unwrap() > 0);
        assert!(v["cpu_s"].as_f64().unwrap() >= 0.0);
    }
    assert_eq!(v["listeners"], 0);

    // A watching browser counts while its stream is open, and not after.
    let mut events = c.get(format!("{base}/api/events")).send().await.unwrap();
    tokio::time::timeout(Duration::from_secs(5), events.chunk())
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    assert_eq!(info().await["listeners"], 1);
    drop(events);
    let mut gone = false;
    for _ in 0..50 {
        if info().await["listeners"] == 0 {
            gone = true;
            break;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    assert!(gone, "the count falls when the stream goes");
}

#[tokio::test]
async fn the_api_answers_only_to_hosts_it_knows() {
    let fake = Fake::start().await;
    fake.state.lock().unwrap().meta_mode = MetaMode::Unknown;
    let ctrl = connected(&fake).await;
    let base = serve(ctrl).await;
    let c = client();
    let get = |path: &str, host: &str| {
        c.get(format!("{base}{path}"))
            .header(HOST, host.to_string())
            .send()
    };

    // A page that rebinds its own name to this machine gets nothing.
    for path in [
        "/api/state",
        "/api/devices",
        "/api/info",
        "/api/unknown",
        "/api/events",
    ] {
        let r = get(path, "evil.example").await.unwrap();
        let msg = json_error(r, StatusCode::FORBIDDEN).await;
        assert!(msg.contains("evil.example"), "{msg}");
    }
    let r = c
        .post(format!("{base}/api/cmd"))
        .header(HOST, "evil.example:7373")
        .json(&json!({"cmd": "stop"}))
        .send()
        .await
        .unwrap();
    json_error(r, StatusCode::FORBIDDEN).await;
    assert!(fake.writes().is_empty(), "the command never ran");

    // Addresses, localhost, and names allowed with --allow-host are fine.
    for host in [
        "10.0.0.150:7373",
        "[::1]:7373",
        "localhost:7373",
        "nems.lan:7373",
    ] {
        let r = get("/api/state", host).await.unwrap();
        assert_eq!(r.status(), StatusCode::OK, "{host}");
    }
    let r = c
        .post(format!("{base}/api/cmd"))
        .header(HOST, "10.0.0.150:7373")
        .json(&json!({"cmd": "stop"}))
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), StatusCode::NO_CONTENT);
    assert_eq!(fake.writes(), vec!["setPlayerCmd:stop"]);

    // The static site isn't the API: it is served to anyone.
    let r = get("/", "evil.example").await.unwrap();
    assert_eq!(r.status(), StatusCode::OK);
}

/// `device` on `/api/cmd` and `/api/play` pins the write to the device the
/// page was showing: any other is a 409, and nothing is sent anywhere.
#[tokio::test]
async fn cmd_and_play_with_a_device_run_only_on_that_device() {
    let a = Fake::start().await;
    let b = Fake::start().await;
    b.identity("Room B", "AB12CD34EF56AB12CD34EF56");
    let ctrl = connected(&a).await;
    let base = serve(ctrl).await;
    let c = client();
    a.clear_log();
    let post = |path: &str, body: Value| c.post(format!("{base}{path}")).json(&body).send();

    // Meant for B (say, the page still showed B when the TUI switched to
    // A): refused, nothing sent anywhere.
    let r = post(
        "/api/cmd",
        json!({"cmd": "volume", "value": 40, "device": b.host()}),
    )
    .await
    .unwrap();
    let msg = json_error(r, StatusCode::CONFLICT).await;
    assert!(msg.contains(&b.host()), "{msg}");
    let r = post("/api/cmd", json!({"cmd": "toggle", "device": b.host()}))
        .await
        .unwrap();
    json_error(r, StatusCode::CONFLICT).await;
    let r = post(
        "/api/play",
        json!({"server": "uuid:fake-library", "id": "album1", "device": b.host()}),
    )
    .await
    .unwrap();
    json_error(r, StatusCode::CONFLICT).await;
    // The same IP on another port is another device (the fakes share one).
    let r = post(
        "/api/cmd",
        json!({"cmd": "volume", "value": 40, "device": "127.0.0.1:1"}),
    )
    .await
    .unwrap();
    json_error(r, StatusCode::CONFLICT).await;
    // Not an address at all: a client error, nothing sent.
    let r = post(
        "/api/cmd",
        json!({"cmd": "volume", "value": 40, "device": "bedroom"}),
    )
    .await
    .unwrap();
    assert!(r.status().is_client_error(), "{}", r.status());
    assert_eq!(a.writes(), Vec::<String>::new());
    assert!(a.soap_calls().is_empty(), "{:?}", a.soap_calls());
    assert_eq!(b.writes(), Vec::<String>::new());

    // For the device that is connected: done.
    let r = post(
        "/api/cmd",
        json!({"cmd": "volume", "value": 40, "device": a.host()}),
    )
    .await
    .unwrap();
    assert_eq!(r.status(), StatusCode::NO_CONTENT);
    let r = post("/api/cmd", json!({"cmd": "toggle", "device": a.host()}))
        .await
        .unwrap();
    assert_eq!(r.status(), StatusCode::NO_CONTENT);
    // Without `device`, whatever is connected, as before.
    let r = post("/api/cmd", json!({"cmd": "mute", "value": true}))
        .await
        .unwrap();
    assert_eq!(r.status(), StatusCode::NO_CONTENT);
    assert_eq!(
        a.writes(),
        vec![
            "setPlayerCmd:vol:40",
            "setPlayerCmd:onepause",
            "setPlayerCmd:mute:1"
        ]
    );
    let r = post(
        "/api/play",
        json!({"server": "uuid:fake-library", "id": "album1", "device": a.host()}),
    )
    .await
    .unwrap();
    assert_eq!(r.status(), StatusCode::NO_CONTENT);
    assert!(
        a.soap_calls()
            .iter()
            .any(|(act, _)| act == "SetAVTransportURI"),
        "{:?}",
        a.soap_calls()
    );
    assert_eq!(b.writes(), Vec::<String>::new());

    // With nothing connected, a pinned command is "no device" (503), never
    // the 409 a page reads as "the device changed".
    let idle = serve(Controller::new(hermetic())).await;
    let r = c
        .post(format!("{idle}/api/cmd"))
        .json(&json!({"cmd": "toggle", "device": a.host()}))
        .send()
        .await
        .unwrap();
    json_error(r, StatusCode::SERVICE_UNAVAILABLE).await;
}

// ── Startup: the background loops ───────────────────────────────────────────

/// `Controller::start` reaches the pinned device through its own poll loop
/// and keeps polling it, and schedules discovery: everything else here
/// drives a `Controller::new` by hand, and would pass if neither loop ran.
#[tokio::test]
async fn start_connects_and_keeps_polling_by_itself() {
    let fake = Fake::start().await;
    let ctrl = Controller::start(Config {
        host: Some(DeviceSelector::Addr(fake.addr)),
        poll_interval: Duration::from_millis(50),
        ..hermetic()
    });
    let mut rx = ctrl.subscribe();
    let polled = |s: &Snapshot| s.is_connected() && s.player.volume == Volume::new(17);
    timeout(Duration::from_secs(5), rx.wait_for(polled))
        .await
        .expect("connected and polled in time")
        .unwrap();
    // A loop, not one poll: a change on the device shows up by itself.
    fake.set("vol", "30");
    timeout(
        Duration::from_secs(5),
        rx.wait_for(|s| s.player.volume == Volume::new(30)),
    )
    .await
    .expect("polled again in time")
    .unwrap();

    let base = serve(ctrl).await;
    let info: Value = client()
        .get(format!("{base}/api/info"))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert!(
        info["discovery_in_s"].is_u64(),
        "the discovery loop is running: {info}"
    );
    assert!(fake.writes().is_empty(), "{:?}", fake.writes());
}

/// Unpinned, the first WiiM discovery finds is connected as soon as it is
/// found. The poll loop's first look finds nothing and would sleep out
/// `SEARCH_EVERY` (10 s); it is discovery waking it that makes this quick.
#[tokio::test]
async fn start_connects_as_soon_as_discovery_finds_a_wiim() {
    let fake = Fake::start().await;
    let ctrl = Controller::start(Config {
        media_servers: vec![fake.url("/description.xml")],
        poll_interval: Duration::from_millis(50),
        ..hermetic()
    });
    let mut rx = ctrl.subscribe();
    timeout(Duration::from_secs(3), rx.wait_for(Snapshot::is_connected))
        .await
        .expect("connected long before the poll loop would have looked again")
        .unwrap();
    assert_eq!(
        ctrl.snapshot().device().unwrap().host.to_string(),
        fake.host()
    );
}

// ── SSE after the first frame ───────────────────────────────────────────────

/// After the first frame, a change is a frame of its own as it happens (far
/// inside the 15 s idle resend, which would otherwise hide a stream that
/// only ever resends), and then the stream is quiet again.
#[tokio::test]
async fn each_change_reaches_the_event_stream_once() {
    let fake = Fake::start().await;
    let ctrl = connected(&fake).await;
    let base = serve(ctrl).await;
    let c = client();
    let mut events = Frames::open(&c, &base).await;
    let first = events.within(Duration::from_secs(5)).await;
    assert_eq!(first["player"]["volume"], 17);
    // Nothing has changed, so nothing is sent.
    let quiet = timeout(Duration::from_millis(300), events.next()).await;
    assert!(quiet.is_err(), "sent again unchanged: {quiet:?}");

    let r = c
        .post(format!("{base}/api/cmd"))
        .json(&json!({"cmd": "volume", "value": 40}))
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), StatusCode::NO_CONTENT);
    let changed = events.within(Duration::from_secs(3)).await;
    assert_eq!(changed["player"]["volume"], 40);

    // Sent once: nothing more until something else changes.
    let quiet = timeout(Duration::from_millis(300), events.next()).await;
    assert!(quiet.is_err(), "sent again unchanged: {quiet:?}");
}

/// What discovery finds reaches an open page through `discovery` going
/// up, so the page knows to ask for the lists again.
#[tokio::test]
async fn discovery_reaches_the_event_stream() {
    let fake = Fake::start().await;
    let ctrl = Controller::new(Config {
        media_servers: vec![fake.url("/media.xml")],
        ..hermetic()
    });
    let base = serve(ctrl.clone()).await;
    let c = client();
    let mut events = Frames::open(&c, &base).await;
    assert_eq!(events.within(Duration::from_secs(5)).await["discovery"], 0);

    ctrl.discover_once().await;
    // A round may bump it more than once (a server found, then its music
    // root): any frame showing it moved will do.
    timeout(Duration::from_secs(3), async {
        loop {
            let frame = events.next().await.expect("the stream ended");
            if frame["discovery"].as_u64().unwrap() > 0 {
                break;
            }
        }
    })
    .await
    .expect("discovery reached the page in time");
    let servers: Value = c
        .get(format!("{base}/api/servers"))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(servers[0]["name"], "Fake Library");
}

/// With nothing new to say, the stream repeats the snapshot after the idle
/// interval: a browser can't see keep-alive comments, and the page takes
/// silence for a dead stream.
#[tokio::test]
async fn a_quiet_event_stream_repeats_the_snapshot() {
    let ctrl = Controller::new(hermetic());
    let base = serve_resending(ctrl, Duration::from_millis(200)).await;
    let c = client();
    let mut events = Frames::open(&c, &base).await;
    let first = events.within(Duration::from_secs(5)).await;
    for _ in 0..2 {
        assert_eq!(events.within(Duration::from_secs(3)).await, first);
    }
}

// ── Choosing a device ───────────────────────────────────────────────────────

/// A name picks the WiiM discovery found by that name, whatever its case and
/// spacing, and `/api/devices` then lists it as connected beside the one
/// it didn't pick.
#[tokio::test]
async fn a_device_is_selected_by_its_name_whatever_the_case_and_spacing() {
    let a = Fake::start().await;
    let b = room_b().await;
    let ctrl = Controller::new(Config {
        media_servers: vec![a.url("/description.xml"), b.url("/description.xml")],
        ..hermetic()
    });
    ctrl.discover_once().await;
    let base = serve(ctrl.clone()).await;
    let c = client();

    let r = c
        .post(format!("{base}/api/device"))
        .json(&json!({"host": "  room b  "}))
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), StatusCode::NO_CONTENT);
    let snap = ctrl.snapshot();
    assert!(snap.is_connected(), "{:?}", snap.connection);
    let dev = snap.device().unwrap();
    assert_eq!(
        (dev.name.as_str(), dev.host.to_string()),
        ("Room B", b.host())
    );

    // Descriptions are read concurrently, so the list comes in whichever
    // order they answered: compare it as a set.
    let mut devices: Vec<Value> = c
        .get(format!("{base}/api/devices"))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    devices.sort_by_key(|d| d["name"].as_str().unwrap().to_string());
    assert_eq!(
        devices,
        [
            // Found, not connected: as its renderer description has it.
            json!({"name": "Fake Room", "host": a.host(), "model": "WiiM Amp Pro",
                "firmware": null, "uuid": "FF10A1B2-C3D4-E5F6-0718-293AFF10A1B2"}),
            // Connected: as it says itself.
            json!({"name": "Room B", "host": b.host(), "model": "WiiM Amp Pro",
                "firmware": "Linkplay.5.2.833845", "uuid": "AB12CD34EF56AB12CD34EF56"}),
        ]
    );
    assert_eq!(a.count("getStatusEx"), 0, "Fake Room was never asked");
    assert!(a.writes().is_empty(), "{:?}", a.writes());
    assert!(b.writes().is_empty(), "{:?}", b.writes());
}

/// A name goes where discovery last saw that device. If something else
/// answers there now (a DHCP lease moved, and the address went to someone
/// else's speaker), the choice is refused with a 502 and nothing changes:
/// that speaker gets no session and no write, and the device already
/// connected stays the one commands go to.
#[tokio::test]
async fn a_name_never_connects_to_another_device_at_its_old_address() {
    let a = Fake::start().await;
    let b = room_b().await;
    let ctrl = Controller::new(Config {
        host: Some(DeviceSelector::Addr(a.addr)),
        media_servers: vec![a.url("/description.xml"), b.url("/description.xml")],
        ..hermetic()
    });
    ctrl.discover_once().await;
    ctrl.tick().await;
    assert_eq!(ctrl.snapshot().device().unwrap().name, "Fake Room");
    assert_eq!(ctrl.devices().await.len(), 2, "Room B was found");
    let base = serve(ctrl.clone()).await;
    let c = client();

    // Room B's address now answers as the neighbours' kitchen.
    b.identity("Kitchen", "0123456789ABCDEF01234567");
    let r = c
        .post(format!("{base}/api/device"))
        .json(&json!({"host": "Room B"}))
        .send()
        .await
        .unwrap();
    let msg = json_error(r, StatusCode::BAD_GATEWAY).await;
    for part in [b.host().as_str(), "Kitchen", "Room B"] {
        assert!(msg.contains(part), "{part:?} not in {msg:?}");
    }
    assert!(b.count("getStatusEx") >= 1, "it was asked who it is");

    let snap = ctrl.snapshot();
    assert!(snap.is_connected(), "{:?}", snap.connection);
    assert_eq!(snap.device().unwrap().host.to_string(), a.host());
    let r = c
        .post(format!("{base}/api/cmd"))
        .json(&json!({"cmd": "volume", "value": 40}))
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), StatusCode::NO_CONTENT);
    assert_eq!(a.writes(), vec!["setPlayerCmd:vol:40"]);
    assert!(b.writes().is_empty(), "{:?}", b.writes());
    assert!(b.soap_calls().is_empty(), "{:?}", b.soap_calls());
}

/// Of two choices made close together the later wins. The earlier, still
/// connecting when the later began, answers 409 and installs nothing,
/// though its device did answer in the end.
#[tokio::test]
async fn an_overtaken_device_choice_answers_409_and_the_later_one_wins() {
    let a = Fake::start().await;
    let b = room_b().await;
    // A says who it is only once B has been chosen.
    let mut a_connect = a.hold(Held::StatusEx);
    let ctrl = Controller::new(hermetic());
    let base = serve(ctrl.clone()).await;
    let c = client();
    let choose = |host: String| {
        c.post(format!("{base}/api/device"))
            .json(&json!({ "host": host }))
            .send()
    };

    let first = tokio::spawn(choose(a.host()));
    a_connect.arrived().await;
    let second = choose(b.host()).await.unwrap();
    assert_eq!(second.status(), StatusCode::NO_CONTENT);
    a_connect.release();
    let first = first.await.unwrap().unwrap();
    let msg = json_error(first, StatusCode::CONFLICT).await;
    assert!(msg.contains("superseded"), "{msg}");

    assert_eq!(ctrl.snapshot().device().unwrap().name, "Room B");
    ctrl.tick().await;
    let snap = ctrl.snapshot();
    assert_eq!(snap.device().unwrap().name, "Room B", "and it stays on B");
    assert!(a.writes().is_empty(), "{:?}", a.writes());
    assert!(b.writes().is_empty(), "{:?}", b.writes());
}

/// Choosing the device already connected, answering, at the address in use,
/// is answered as any choice is (204, no body), by address or by name, and
/// keeps its session: no new connection is made, and its queue carries on.
#[tokio::test]
async fn choosing_the_device_already_connected_keeps_its_session_and_queue() {
    let fake = Fake::start().await;
    let ctrl = connected(&fake).await;
    let server = ctrl.servers().await[0].id.clone();
    ctrl.play(&server, &ObjectId("album1".into()))
        .await
        .unwrap();
    let queue = ctrl.snapshot().queue;
    assert!(queue.is_some(), "a queue is playing");
    let base = serve(ctrl.clone()).await;
    let c = client();
    let connects = || {
        (
            fake.count("getStatusEx"),
            fake.description_gets("/description.xml"),
            fake.description_gets("/rootDesc.xml"),
        )
    };
    let before = connects();

    for host in [fake.host(), "  FAKE room ".to_string()] {
        let r = c
            .post(format!("{base}/api/device"))
            .json(&json!({ "host": host }))
            .send()
            .await
            .unwrap();
        assert_eq!(r.status(), StatusCode::NO_CONTENT, "{host:?}");
        assert!(r.bytes().await.unwrap().is_empty(), "{host:?}");
    }
    assert_eq!(connects(), before, "no new connection was made");
    let snap = ctrl.snapshot();
    assert!(snap.is_connected(), "{:?}", snap.connection);
    assert_eq!(snap.queue, queue, "the queue carries on");
}

/// Choosing the connected device while it isn't answering is a retry: a
/// new connection is made, as for any choice.
#[tokio::test]
async fn choosing_the_connected_device_while_it_is_lost_reconnects() {
    let fake = Fake::start().await;
    let ctrl = connected(&fake).await;
    let base = serve(ctrl.clone()).await;
    fake.state.lock().unwrap().offline = true;
    ctrl.tick().await;
    assert!(!ctrl.snapshot().is_connected(), "lost");
    fake.state.lock().unwrap().offline = false;
    let before = fake.description_gets("/rootDesc.xml");

    let r = client()
        .post(format!("{base}/api/device"))
        .json(&json!({ "host": fake.host() }))
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), StatusCode::NO_CONTENT);
    assert_eq!(
        fake.description_gets("/rootDesc.xml"),
        before + 1,
        "a new connection was made"
    );
    assert!(ctrl.snapshot().is_connected());
}

/// A device request has to name a device: a blank one is a bad request,
/// and a body without one is the JSON extractor's 422.
#[tokio::test]
async fn a_device_request_must_name_a_device() {
    let base = serve(Controller::new(hermetic())).await;
    let c = client();
    let post = |body: Value| c.post(format!("{base}/api/device")).json(&body).send();
    for host in ["", "   "] {
        let r = post(json!({ "host": host })).await.unwrap();
        let msg = json_error(r, StatusCode::BAD_REQUEST).await;
        assert!(msg.contains("empty device"), "{host:?}: {msg}");
    }
    let r = post(json!({})).await.unwrap();
    json_error(r, StatusCode::UNPROCESSABLE_ENTITY).await;
}

// ── Art: caps, failures and timeouts ────────────────────────────────────────

/// The most proxied art may be, as `ART_MAX_BYTES` in the controller has it.
const ART_MAX: usize = 5 * 1024 * 1024;

/// `len` bytes of "JPEG": its magic, then padding.
fn jpeg(len: usize) -> Vec<u8> {
    let mut b = vec![0u8; len];
    b[..3].copy_from_slice(&[0xFF, 0xD8, 0xFF]);
    b
}

/// `bytes` as a chunked body, which declares no length.
fn streamed(bytes: Vec<u8>) -> Body {
    let chunks: Vec<Result<Bytes, Infallible>> = bytes
        .chunks(64 * 1024)
        .map(|c| Ok(Bytes::copy_from_slice(c)))
        .collect();
    Body::from_stream(stream::iter(chunks))
}

/// A body that sends a JPEG's magic and then nothing, ever.
fn stalling() -> Body {
    let head = stream::iter([Ok::<_, Infallible>(Bytes::from_static(&[0xFF, 0xD8, 0xFF]))]);
    Body::from_stream(head.chain(stream::pending()))
}

/// An upstream for art, misbehaving in every way it can, on the fake's IP:
/// the art proxy goes by IP alone, so with the fake connected this counts
/// as a known host whose art is fetched rather than redirected to.
async fn art_server(fake: &Fake) -> String {
    use axum::routing::get;
    let device_api = fake.url("/httpapi.asp?command=setPlayerCmd:stop");
    let app = axum::Router::new()
        .route("/exact.jpg", get(|| async { jpeg(ART_MAX) }))
        .route(
            "/exact-streamed.jpg",
            get(|| async { streamed(jpeg(ART_MAX)) }),
        )
        .route(
            "/over-streamed.jpg",
            get(|| async { streamed(jpeg(ART_MAX + 1)) }),
        )
        // Says it is too big, then never sends the rest: only a refusal
        // made on the header alone answers quickly.
        .route(
            "/over-declared.jpg",
            get(|| async { ([(CONTENT_LENGTH, (ART_MAX + 1).to_string())], stalling()) }),
        )
        .route(
            "/missing.jpg",
            get(|| async { (StatusCode::NOT_FOUND, "no such cover") }),
        )
        // A redirect to the one thing on a WiiM a GET can change.
        .route(
            "/moved.jpg",
            get(move || {
                let to = device_api.clone();
                async move { (StatusCode::FOUND, [(LOCATION, to)]) }
            }),
        )
        // Breaks off after its first bytes. The pause lets those (and the
        // headers) go out first, so it is the body that fails, not the
        // request.
        .route(
            "/cut.jpg",
            get(|| async {
                let head = stream::iter([Ok(Bytes::from_static(&[0xFF, 0xD8, 0xFF]))]);
                let cut = stream::once(async {
                    tokio::time::sleep(Duration::from_millis(50)).await;
                    Err(std::io::Error::other("cut off"))
                });
                (
                    [(CONTENT_LENGTH, "1000")],
                    Body::from_stream(head.chain(cut)),
                )
            }),
        )
        .route("/silent.jpg", get(std::future::pending::<()>))
        .route("/stalled.jpg", get(|| async { stalling() }));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    base
}

/// Proxied art is capped at 5 MiB: refused (413) when the server declares
/// more, before reading any of it, and when it streams more without saying.
/// Exactly 5 MiB is still art, either way.
#[tokio::test]
async fn proxied_art_is_capped_at_five_mebibytes() {
    let fake = Fake::start().await;
    let ctrl = connected(&fake).await;
    let base = serve(ctrl.clone()).await;
    let upstream = art_server(&fake).await;
    let c = client();

    // The upstream's bodies are what they say: a declared length, or none.
    for (path, len) in [
        ("/exact.jpg", Some(ART_MAX)),
        ("/exact-streamed.jpg", None),
        ("/over-streamed.jpg", None),
        ("/over-declared.jpg", Some(ART_MAX + 1)),
    ] {
        let r = c.get(format!("{upstream}{path}")).send().await.unwrap();
        assert_eq!(r.content_length(), len.map(|n| n as u64), "{path}");
    }

    for path in ["/exact.jpg", "/exact-streamed.jpg"] {
        let url = format!("{upstream}{path}");
        show(&fake, &ctrl, &url).await;
        let r = c.get(art_url(&base, &url)).send().await.unwrap();
        assert_eq!(r.status(), StatusCode::OK, "{path}");
        assert_eq!(r.headers()[CONTENT_TYPE], "image/jpeg", "{path}");
        assert_eq!(r.bytes().await.unwrap().len(), ART_MAX, "{path}");
    }
    for path in ["/over-declared.jpg", "/over-streamed.jpg"] {
        let url = format!("{upstream}{path}");
        show(&fake, &ctrl, &url).await;
        let r = c.get(art_url(&base, &url)).send().await.unwrap();
        let msg = json_error(r, StatusCode::PAYLOAD_TOO_LARGE).await;
        assert!(msg.contains("larger than"), "{path}: {msg}");
    }
}

/// An upstream that fails is a bad gateway (502): an error status, a
/// redirect, which is never followed (it could point anywhere, the device's
/// own API above all), or a body cut off partway.
#[tokio::test]
async fn proxied_art_from_a_failing_upstream_is_a_bad_gateway() {
    let fake = Fake::start().await;
    let ctrl = connected(&fake).await;
    let base = serve(ctrl.clone()).await;
    let upstream = art_server(&fake).await;
    let c = client();

    for (path, says) in [
        ("/missing.jpg", "HTTP 404"),
        ("/moved.jpg", "HTTP 302"),
        ("/cut.jpg", "art: "),
    ] {
        let url = format!("{upstream}{path}");
        show(&fake, &ctrl, &url).await;
        let r = c.get(art_url(&base, &url)).send().await.unwrap();
        let msg = json_error(r, StatusCode::BAD_GATEWAY).await;
        assert!(msg.contains(says), "{path}: {msg}");
    }
    assert!(
        fake.writes().is_empty(),
        "the redirect was followed to the device: {:?}",
        fake.writes()
    );
}

/// An upstream that doesn't answer within `art_timeout`, or stops partway,
/// is a gateway timeout (504), not a request left hanging.
#[tokio::test]
async fn proxied_art_that_takes_too_long_is_a_gateway_timeout() {
    let fake = Fake::start().await;
    let cfg = Config {
        art_timeout: Duration::from_millis(200),
        ..hermetic()
    };
    let ctrl = connected_with(&fake, cfg).await;
    let base = serve(ctrl.clone()).await;
    let upstream = art_server(&fake).await;
    let c = client();

    for path in ["/silent.jpg", "/stalled.jpg"] {
        let url = format!("{upstream}{path}");
        show(&fake, &ctrl, &url).await;
        // Well before the default 8 s could have run out.
        let r = timeout(Duration::from_secs(4), c.get(art_url(&base, &url)).send())
            .await
            .unwrap_or_else(|_| panic!("{path}: still waiting"))
            .unwrap();
        let msg = json_error(r, StatusCode::GATEWAY_TIMEOUT).await;
        assert!(msg.contains("timed out"), "{path}: {msg}");
    }
}
