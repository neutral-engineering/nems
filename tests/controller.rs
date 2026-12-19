//! The controller against a fake WiiM (see `common`): status parsing, the
//! command strings each `Command` sends, optimistic updates, the local
//! queue's advance/clear rules, and the races and identity rules that keep
//! writes on the right device in the right order.
//!
//! Hermetic: `DevicePorts::Single` keeps every probe on a fake's own port
//! (never a real 49152/59152/8200 on this machine), and discovery is off.

mod common;

use std::time::Duration;

use common::scratch::Scratch;
use common::{Fake, Held, MetaMode, STOPPED_URI};
use nems::model::{
    BrowseEntry, Command, Connection, DeviceSelector, ObjectId, Quality, QueueInfo, ServerId,
    Snapshot, Source, Transport, UpnpClass, Volume,
};
use nems::wiim::WiimError;
use nems::{Config, ControlError, Controller, DevicePorts, Discovery};

/// Nothing pinned, nothing probed off the fakes, nothing discovered.
fn base() -> Config {
    Config {
        discovery: Discovery::Off,
        ports: DevicePorts::Single,
        poll_interval: Duration::from_millis(50),
        // The fake answers instantly; no need to wait out a real renderer.
        track_grace: Duration::ZERO,
        ..Config::default()
    }
}

fn cfg(fake: &Fake) -> Config {
    Config {
        host: Some(DeviceSelector::Addr(fake.addr)),
        ..base()
    }
}

/// `cfg` plus the fake's library as a configured media server, so its
/// music root is known from the first discovery round.
fn cfg_upnp(fake: &Fake) -> Config {
    Config {
        media_servers: vec![fake.url("/media.xml")],
        ..cfg(fake)
    }
}

/// A second fake WiiM, someone else's speaker.
async fn other_fake(name: &str, uuid: &str) -> Fake {
    let fake = Fake::start().await;
    fake.identity(name, uuid);
    {
        let mut s = fake.state.lock().unwrap();
        s.library = false;
        s.status.insert("vol".into(), "55".into());
    }
    fake
}

fn set_uri_calls(fake: &Fake) -> Vec<String> {
    fake.soap_calls()
        .into_iter()
        .filter(|(a, _)| a == "SetAVTransportURI")
        .map(|(_, arg)| arg.split_once('\n').unwrap().0.to_string())
        .collect()
}

async fn connected(cfg: Config) -> Controller {
    let ctrl = Controller::new(cfg);
    ctrl.discover_once().await;
    ctrl.tick().await; // connect
    ctrl.tick().await; // first poll
    let s = ctrl.snapshot();
    assert!(s.is_connected(), "not connected: {:?}", s.connection);
    ctrl
}

fn id(s: &str) -> ObjectId {
    ObjectId(s.into())
}

fn vol(v: i64) -> Volume {
    Volume::new(v)
}

async fn first_server(ctrl: &Controller) -> ServerId {
    ctrl.servers().await[0].id.clone()
}

/// Wait, on the snapshot channel rather than the clock, until `pred` holds.
async fn until(ctrl: &Controller, what: &str, pred: impl FnMut(&Snapshot) -> bool) {
    let mut rx = ctrl.subscribe();
    // Generous: it only bounds a test that is failing anyway.
    tokio::time::timeout(Duration::from_secs(10), rx.wait_for(pred))
        .await
        .unwrap_or_else(|_| panic!("the snapshot never showed {what}"))
        .unwrap();
}

fn hex(s: &str) -> String {
    s.bytes().map(|b| format!("{b:02X}")).collect()
}

/// A library track the fake can "play", without metadata of its own so the
/// queue's metadata shows.
fn quiet_metadata(fake: &Fake) {
    fake.state.lock().unwrap().meta_mode = MetaMode::Unknown;
    for k in ["Title", "Artist", "Album"] {
        fake.set(k, "");
    }
}

#[tokio::test]
async fn status_parses_into_snapshot() {
    let fake = Fake::start().await;
    fake.state.lock().unwrap().no_status_ex = true;
    let ctrl = connected(cfg(&fake)).await;

    let s = ctrl.snapshot();
    let dev = s.device().unwrap().clone();
    assert_eq!(dev.name, "Fake Room");
    assert_eq!(dev.host.to_string(), fake.host());
    assert_eq!(dev.model.as_deref(), Some("WiiM Amp Pro"));
    assert_eq!(dev.firmware.as_deref(), Some("Linkplay.5.2.833845"));

    let p = s.player;
    assert_eq!(p.transport, Transport::Playing);
    assert_eq!(
        p.title.as_deref(),
        Some("Doralice"),
        "getMetaInfo title wins"
    );
    assert_eq!(
        p.artist.as_deref(),
        Some("Stan Getz"),
        "meta says unknow: hex-decoded status artist"
    );
    assert_eq!(p.album.as_deref(), Some("Getz/Gilberto"));
    assert_eq!(
        p.art_url.as_deref(),
        Some(fake.url("/art/cover.jpg").as_str()),
        "the \"albumArtURI \" key with a trailing space"
    );
    assert_eq!((p.position_ms, p.duration_ms), (97_103, 300_000));
    assert_eq!((p.volume, p.muted), (vol(17), false));
    assert_eq!(p.source, Source::Dlna);
    assert_eq!(
        p.quality,
        Some(Quality {
            sample_rate_hz: 44_100,
            bit_depth: Some(16),
            bitrate_kbps: None
        })
    );
    assert_eq!(p.track_id, None, "trackId unknow");

    // getPlayerStatusEx said `unknown command` once and is never asked again.
    ctrl.tick().await;
    assert_eq!(fake.count("getPlayerStatusEx"), 1);
    assert!(fake.count("getPlayerStatus") >= 2);
    assert!(
        fake.writes().is_empty(),
        "polling must never write: {:?}",
        fake.writes()
    );
}

#[tokio::test]
async fn failed_meta_is_retried_and_idle_unknown_is_empty() {
    let fake = Fake::start().await;
    fake.state.lock().unwrap().meta_mode = MetaMode::Failed;
    let unknown = hex("Unknown");
    for (k, v) in [
        ("status", "none"),
        ("mode", "-1"),
        ("Title", &unknown),
        ("Artist", &unknown),
        ("Album", &unknown),
    ] {
        fake.set(k, v);
    }
    let ctrl = connected(cfg(&fake)).await;
    ctrl.tick().await;
    ctrl.tick().await;
    assert_eq!(
        fake.count("getMetaInfo"),
        1,
        "`Failed` rests a few polls before asking again"
    );
    let p = ctrl.snapshot().player;
    assert_eq!(p.transport, Transport::Idle);
    assert_eq!((p.title, p.artist, p.album), (None, None, None));
    assert_eq!(p.source, Source::Idle);

    // An idle device's `Failed` is not a verdict: once it has something to
    // say, it is heard.
    fake.state.lock().unwrap().meta_mode = MetaMode::Ok;
    fake.set("status", "play");
    for _ in 0..3 {
        ctrl.tick().await;
    }
    assert_eq!(fake.count("getMetaInfo"), 1, "five polls of rest");
    ctrl.tick().await;
    assert_eq!(fake.count("getMetaInfo"), 2, "asked again after the rest");
    assert_eq!(
        ctrl.snapshot().player.quality.map(|q| q.sample_rate_hz),
        Some(44_100)
    );
}

#[tokio::test]
async fn unknown_command_meta_is_asked_once() {
    let fake = Fake::start().await;
    fake.state.lock().unwrap().meta_mode = MetaMode::Unknown;
    let ctrl = connected(cfg(&fake)).await;
    for _ in 0..8 {
        ctrl.tick().await;
    }
    assert_eq!(fake.count("getMetaInfo"), 1, "a verdict on the firmware");
}

#[tokio::test]
async fn usb_playback_reports_track_id_and_source() {
    let fake = Fake::start().await;
    for (k, v) in [("mode", "10"), ("vendor", "UDiskLocal")] {
        fake.set(k, v);
    }
    fake.state.lock().unwrap().meta["metaData"]["trackId"] = "1$7$1B$6".into();
    let ctrl = connected(cfg(&fake)).await;
    let p = ctrl.snapshot().player;
    assert_eq!(p.source, Source::Usb);
    assert_eq!(p.track_id, Some(id("1$7$1B$6")));
}

#[tokio::test]
async fn commands_send_the_right_strings() {
    let fake = Fake::start().await;
    let ctrl = connected(cfg(&fake)).await;
    fake.clear_log();

    let cases = [
        (Command::Toggle, "setPlayerCmd:onepause"),
        (Command::Pause, "setPlayerCmd:pause"),
        (Command::Play, "setPlayerCmd:resume"),
        (Command::Stop, "setPlayerCmd:stop"),
        (Command::Next, "setPlayerCmd:next"),
        (Command::Prev, "setPlayerCmd:prev"),
        (Command::Volume(vol(40)), "setPlayerCmd:vol:40"),
        (Command::VolumeDelta(5), "setPlayerCmd:vol:45"),
        (Command::VolumeDelta(-100), "setPlayerCmd:vol:0"),
        (Command::Volume(vol(200)), "setPlayerCmd:vol:100"),
        (Command::Mute(true), "setPlayerCmd:mute:1"),
        (Command::ToggleMute, "setPlayerCmd:mute:0"),
        (Command::Seek(90), "setPlayerCmd:seek:90"),
        (Command::SeekDelta(-10), "setPlayerCmd:seek:80"),
        (Command::Seek(9_999), "setPlayerCmd:seek:299"),
        (Command::Preset(2), "MCUKeyShortClick:2"),
    ];
    for (cmd, _) in cases {
        ctrl.command(cmd)
            .await
            .unwrap_or_else(|e| panic!("{cmd:?}: {e:#}"));
    }
    let want: Vec<&str> = cases.iter().map(|(_, s)| *s).collect();
    assert_eq!(fake.writes(), want);

    let presets = ctrl.presets().await.unwrap();
    assert_eq!(presets.len(), 2);
    assert_eq!(presets[1].name, "Radio National");
    assert_eq!(presets[1].art_url, None);
}

#[tokio::test]
async fn optimistic_volume_survives_a_stale_poll() {
    let fake = Fake::start().await;
    let ctrl = connected(cfg(&fake)).await;
    let mut rx = ctrl.subscribe();
    rx.mark_unchanged();
    fake.state.lock().unwrap().lazy = true; // the device hasn't caught up yet

    ctrl.command(Command::Volume(vol(40))).await.unwrap();
    assert!(
        rx.has_changed().unwrap(),
        "subscribers hear about it at once"
    );
    assert_eq!(ctrl.snapshot().player.volume, vol(40));
    assert_eq!(fake.get("vol"), "17");

    ctrl.tick().await; // device still says 17
    assert_eq!(
        ctrl.snapshot().player.volume,
        vol(40),
        "a stale poll doesn't snap it back"
    );

    fake.set("vol", "40"); // device applied it
    ctrl.tick().await;
    assert_eq!(ctrl.snapshot().player.volume, vol(40));

    fake.set("vol", "33"); // someone turned the knob
    ctrl.tick().await;
    assert_eq!(
        ctrl.snapshot().player.volume,
        vol(33),
        "once confirmed, the device is the truth"
    );

    ctrl.command(Command::Mute(true)).await.unwrap();
    assert!(ctrl.snapshot().player.muted);
    ctrl.command(Command::Pause).await.unwrap();
    assert_eq!(ctrl.snapshot().player.transport, Transport::Paused);
}

#[tokio::test]
async fn browse_and_play_a_container_then_advance_on_track_end() {
    let fake = Fake::start().await;
    quiet_metadata(&fake);
    let ctrl = connected(cfg_upnp(&fake)).await;

    let servers = ctrl.servers().await;
    assert_eq!(servers.len(), 1);
    assert_eq!(servers[0].name, "Fake Library");
    assert_eq!(servers[0].host.to_string(), "127.0.0.1");
    assert_eq!(servers[0].music_root, Some(id("music")));
    let server = servers[0].id.clone();

    let root = ctrl.browse(&server, &ObjectId::root()).await.unwrap();
    assert_eq!(root.len(), 3);
    match &root[0] {
        BrowseEntry::Container {
            id: i,
            child_count,
            class,
            ..
        } => {
            assert_eq!(
                (i, *child_count, class),
                (&id("album1"), Some(3), &UpnpClass::Album)
            );
        }
        other => panic!("{other:?}"),
    }
    let tracks = ctrl.browse(&server, &id("album1")).await.unwrap();
    assert_eq!(tracks.len(), 4);
    match &tracks[0] {
        BrowseEntry::Item {
            title,
            duration_ms,
            art_url,
            class,
            playable,
            ..
        } => {
            assert_eq!(title, "Track 1 & Co");
            assert_eq!(*duration_ms, Some(180_000));
            assert_eq!(
                art_url.as_deref(),
                Some(fake.url("/art/cover.jpg?id=1&size=500").as_str())
            );
            assert_eq!((class, *playable), (&UpnpClass::Track, true));
        }
        other => panic!("{other:?}"),
    }
    assert!(
        matches!(
            &tracks[3],
            BrowseEntry::Item {
                playable: false,
                class: UpnpClass::Image,
                ..
            }
        ),
        "the booklet scan is listed but not playable"
    );

    fake.clear_log();
    ctrl.play(&server, &id("album1")).await.unwrap();
    let soap = fake.soap_calls();
    let set: Vec<_> = soap
        .iter()
        .filter(|(a, _)| a == "SetAVTransportURI")
        .collect();
    assert_eq!(set.len(), 1, "{soap:?}");
    let (uri, meta) = set[0].1.split_once('\n').unwrap();
    assert_eq!(uri, fake.track_url(1));
    assert!(
        meta.contains("<dc:title>Track 1 &amp; Co</dc:title>"),
        "{meta}"
    );
    assert!(soap.iter().any(|(a, _)| a == "Play"));
    assert!(
        fake.writes().is_empty(),
        "AVTransport, not setPlayerCmd:play"
    );

    let s = ctrl.snapshot();
    assert_eq!(
        s.queue,
        Some(QueueInfo {
            index: 0,
            len: 3,
            title: Some("Album One".into())
        })
    );
    assert_eq!(s.player.title.as_deref(), Some("Track 1 & Co"));
    assert_eq!(s.player.track_id, Some(id("t1")));

    // Playing; DLNA reports totlen 0 over HTTP, so duration comes from UPnP.
    fake.playing_at(&fake.track_url(1), "play", 2_000);
    ctrl.tick().await;
    let p = ctrl.snapshot().player;
    assert_eq!(p.transport, Transport::Playing);
    assert_eq!((p.position_ms, p.duration_ms), (2_000, 180_000));
    assert_eq!(
        p.artist.as_deref(),
        Some("Artist"),
        "filled from the library"
    );

    // Near the end, then stopped: the track finished.
    fake.playing_at(&fake.track_url(1), "play", 178_000);
    ctrl.tick().await;
    fake.clear_log();
    fake.playing_at(&fake.track_url(1), "stop", 0);
    ctrl.tick().await;
    let set: Vec<_> = fake
        .soap_calls()
        .into_iter()
        .filter(|(a, _)| a == "SetAVTransportURI")
        .collect();
    assert_eq!(set.len(), 1);
    assert!(set[0].1.starts_with(&fake.track_url(2)));
    assert_eq!(ctrl.snapshot().queue.unwrap().index, 1);

    // `next` acts on the queue.
    fake.clear_log();
    ctrl.command(Command::Next).await.unwrap();
    assert!(fake.soap_calls()[0].1.starts_with(&fake.track_url(3)));
    assert_eq!(ctrl.snapshot().queue.unwrap().index, 2);
    assert!(
        fake.writes().is_empty(),
        "no setPlayerCmd:next while queued"
    );

    // `next` on the last track does nothing.
    fake.clear_log();
    ctrl.command(Command::Next).await.unwrap();
    assert!(fake.soap_calls().is_empty());

    // The last track ends: the queue is done.
    fake.playing_at(&fake.track_url(3), "play", 179_000);
    ctrl.tick().await;
    fake.playing_at(&fake.track_url(3), "stop", 0);
    ctrl.tick().await;
    assert_eq!(ctrl.snapshot().queue, None);
}

#[tokio::test]
async fn playing_an_item_queues_its_album_from_there() {
    let fake = Fake::start().await;
    quiet_metadata(&fake);
    let ctrl = connected(cfg_upnp(&fake)).await;
    let server = first_server(&ctrl).await;

    ctrl.play(&server, &id("t2")).await.unwrap();
    let q = ctrl.snapshot().queue.unwrap();
    assert_eq!(
        (q.index, q.len, q.title.as_deref()),
        (1, 3, Some("Album One"))
    );

    // `prev` early in a track goes to the previous one.
    fake.playing_at(&fake.track_url(2), "play", 1_000);
    ctrl.tick().await;
    fake.clear_log();
    ctrl.command(Command::Prev).await.unwrap();
    assert!(fake.soap_calls()[0].1.starts_with(&fake.track_url(1)));

    let err = ctrl.play(&server, &id("photos")).await.unwrap_err();
    assert!(matches!(err, ControlError::NotPlayable(_)), "{err}");
    let err = ctrl.play(&server, &id("scan")).await.unwrap_err();
    assert!(matches!(err, ControlError::NotPlayable(_)), "{err}");
    let err = ctrl
        .play(&ServerId("uuid:nope".into()), &ObjectId::root())
        .await
        .unwrap_err();
    assert!(matches!(err, ControlError::UnknownServer(_)), "{err}");
}

#[tokio::test]
async fn queue_is_dropped_when_something_else_takes_over() {
    let fake = Fake::start().await;
    quiet_metadata(&fake);
    let ctrl = connected(cfg_upnp(&fake)).await;
    let server = first_server(&ctrl).await;

    ctrl.play(&server, &id("album1")).await.unwrap();
    fake.playing_at(&fake.track_url(1), "play", 5_000);
    ctrl.tick().await;
    assert!(ctrl.snapshot().queue.is_some());

    // Another app pushes its own stream.
    fake.playing_at("http://elsewhere.example/stream.mp3", "play", 1_000);
    ctrl.tick().await;
    assert_eq!(ctrl.snapshot().queue, None);

    // A preset is non-queue playback too.
    ctrl.play(&server, &id("album1")).await.unwrap();
    assert!(ctrl.snapshot().queue.is_some());
    ctrl.command(Command::Preset(1)).await.unwrap();
    assert_eq!(ctrl.snapshot().queue, None);
    assert_eq!(
        fake.writes().last().map(String::as_str),
        Some("MCUKeyShortClick:1")
    );
}

#[tokio::test]
async fn a_stop_mid_track_holds_the_queue_and_play_resumes_it() {
    let fake = Fake::start().await;
    quiet_metadata(&fake);
    let ctrl = connected(cfg_upnp(&fake)).await;
    let server = first_server(&ctrl).await;

    ctrl.play(&server, &id("album1")).await.unwrap();
    fake.playing_at(&fake.track_url(1), "play", 30_000);
    ctrl.tick().await;
    fake.clear_log();
    fake.playing_at(&fake.track_url(1), "stop", 30_000);
    ctrl.tick().await;
    ctrl.tick().await;
    assert!(
        fake.soap_calls()
            .iter()
            .all(|(a, _)| a != "SetAVTransportURI"),
        "must not skip"
    );
    assert_eq!(ctrl.snapshot().queue.unwrap().index, 0);

    ctrl.command(Command::Play).await.unwrap();
    let set: Vec<_> = fake
        .soap_calls()
        .into_iter()
        .filter(|(a, _)| a == "SetAVTransportURI")
        .collect();
    assert!(
        set[0].1.starts_with(&fake.track_url(1)),
        "replays the current track"
    );
}

#[tokio::test]
async fn without_avtransport_it_falls_back_to_play_url() {
    let fake = Fake::start().await;
    fake.state.lock().unwrap().renderer = false;
    quiet_metadata(&fake);
    let ctrl = connected(Config {
        media_servers: vec![fake.url("/media.xml")],
        ..cfg(&fake)
    })
    .await;
    let server = first_server(&ctrl).await;

    fake.clear_log();
    ctrl.play(&server, &id("album1")).await.unwrap();
    let want = format!(
        "setPlayerCmd:play:{}",
        nems::wiim::urlencode(&fake.track_url(1))
    );
    assert_eq!(fake.writes(), vec![want]);

    // No TrackURI to compare: a different title for "our" track means
    // someone else is playing.
    fake.set("Title", &hex("Track 1"));
    ctrl.tick().await;
    assert!(ctrl.snapshot().queue.is_some());
    fake.set("Title", &hex("Somebody Else"));
    ctrl.tick().await;
    assert_eq!(ctrl.snapshot().queue, None);
}

#[tokio::test]
async fn queue_metadata_beats_what_the_device_makes_of_a_pushed_url() {
    let fake = Fake::start().await;
    fake.state.lock().unwrap().renderer = false;
    let ctrl = connected(Config {
        media_servers: vec![fake.url("/media.xml")],
        ..cfg(&fake)
    })
    .await;
    let server = first_server(&ctrl).await;
    ctrl.play(&server, &id("album1")).await.unwrap();
    assert_eq!(fake.get("vendor"), "CustomPushUrl");
    ctrl.tick().await;

    let p = ctrl.snapshot().player;
    assert_eq!(p.title.as_deref(), Some("Track 1 & Co"), "not the URL");
    assert_eq!(p.track_id, Some(id("t1")), "not trackId \"0\"");
    assert_eq!(p.album.as_deref(), Some("Album One"));
    assert_eq!(p.source, Source::Network);
    assert!(ctrl.snapshot().queue.is_some());
}

#[tokio::test]
async fn a_failed_position_read_is_no_verdict_on_the_queue() {
    let fake = Fake::start().await;
    quiet_metadata(&fake);
    let ctrl = connected(cfg_upnp(&fake)).await;
    let server = first_server(&ctrl).await;
    ctrl.play(&server, &id("album1")).await.unwrap();
    fake.playing_at(&fake.track_url(1), "play", 2_000);
    ctrl.tick().await;

    // GetPositionInfo fails while the HTTP side looks different: with
    // AVTransport available, only its TrackURI may drop the queue.
    fake.state.lock().unwrap().fail_position = true;
    fake.set("Title", &hex("Somebody Else"));
    fake.set("mode", "31");
    ctrl.tick().await;
    ctrl.tick().await;
    assert!(ctrl.snapshot().queue.is_some(), "kept");

    fake.state.lock().unwrap().fail_position = false;
    fake.playing_at("spotify:track:abc", "play", 1_000);
    ctrl.tick().await;
    assert_eq!(ctrl.snapshot().queue, None, "TrackURI moved: dropped");
}

#[tokio::test]
async fn select_device_remembers_the_choice() {
    let fake = Fake::start().await;
    let tmp = Scratch::new("ctrl", "select");
    // In a directory that isn't there yet: saving makes it.
    let state_file = tmp.path().join("state").join("state.json");
    let base = Config {
        host: None,
        state_file: Some(state_file.clone()),
        ..cfg(&fake)
    };

    let ctrl = Controller::new(base.clone());
    ctrl.tick().await;
    assert_eq!(
        ctrl.snapshot().connection,
        Connection::Searching,
        "nothing to connect to yet"
    );
    assert!(matches!(
        ctrl.command(Command::Pause).await,
        Err(ControlError::NoDevice)
    ));

    ctrl.select_device(&DeviceSelector::Addr(fake.addr))
        .await
        .unwrap();
    assert_eq!(ctrl.snapshot().device().unwrap().name, "Fake Room");
    assert_eq!(ctrl.devices().await[0].host.to_string(), fake.host());
    let saved = std::fs::read_to_string(&state_file).unwrap();
    assert!(saved.contains(&fake.host()), "{saved}");

    // The next run, with no --host, goes back to it.
    let again = Controller::new(base);
    again.tick().await;
    assert!(again.snapshot().is_connected());
    assert_eq!(
        again.snapshot().device().unwrap().host.to_string(),
        fake.host()
    );

    // A name nobody has is a clean error, not a hang.
    let err = again
        .select_device(&DeviceSelector::Name("nobody".into()))
        .await
        .unwrap_err();
    assert!(matches!(err, ControlError::UnknownDevice(_)), "{err}");
    assert!(fake.writes().is_empty());
}

#[tokio::test]
async fn select_device_refuses_something_that_isnt_a_wiim() {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let app = axum::Router::new().fallback(|| async { "hello, I am a printer" });
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });

    let ctrl = Controller::new(base());
    let err = ctrl
        .select_device(&DeviceSelector::Addr(addr))
        .await
        .unwrap_err();
    assert!(matches!(err, ControlError::Device(_)), "{err}");
    assert!(err.to_string().contains("getStatusEx"), "{err}");
    assert_eq!(ctrl.snapshot().connection, Connection::Searching);
}

// ── Regression tests: races, identity, and the queue's rules ────────────────

/// A reconnect that takes a while must never land on top of the device the
/// user picked meanwhile.
#[tokio::test]
async fn a_slow_connect_never_overrides_a_newer_selection() {
    let a = Fake::start().await;
    let b = other_fake("Room B", "AB12CD34EF56AB12CD34EF56").await;
    a.state.lock().unwrap().status_ex_delay = Duration::from_millis(500);
    let ctrl = Controller::new(cfg(&a));

    // The poll loop starts connecting to the pinned A, slowly...
    let slow = tokio::spawn({
        let ctrl = ctrl.clone();
        async move { ctrl.tick().await }
    });
    tokio::time::sleep(Duration::from_millis(100)).await;
    // ...and the user picks B before it's done.
    ctrl.select_device(&DeviceSelector::Addr(b.addr))
        .await
        .unwrap();
    slow.await.unwrap();
    assert!(a.count("getStatusEx") >= 1, "A's connect did run");

    assert_eq!(ctrl.snapshot().device().unwrap().name, "Room B");
    ctrl.tick().await;
    let s = ctrl.snapshot();
    assert_eq!(s.device().unwrap().name, "Room B", "and it stays on B");
    assert_eq!(s.player.volume, vol(55), "B's state, polled from B");
}

/// A reconnect that finishes while a selection is still connecting doesn't
/// install the old device in between, where a command would reach it, and
/// the poll loop starts no new one until the selection is done.
#[tokio::test]
async fn a_reconnect_during_a_selection_does_not_install() {
    let a = Fake::start().await;
    let b = other_fake("Room B", "AB12CD34EF56AB12CD34EF56").await;
    let b_addr = b.addr;
    let ctrl = Controller::new(cfg(&a));

    // The poll loop starts reconnecting to the pinned A...
    let mut a_connect = a.hold(Held::StatusEx);
    let reconnect = tokio::spawn({
        let ctrl = ctrl.clone();
        async move { ctrl.tick().await }
    });
    a_connect.arrived().await;
    // ...the user picks B, which is slow to answer...
    let mut b_connect = b.hold(Held::StatusEx);
    let selecting = tokio::spawn({
        let ctrl = ctrl.clone();
        async move { ctrl.select_device(&DeviceSelector::Addr(b_addr)).await }
    });
    b_connect.arrived().await;
    // ...and A answers while B is still connecting.
    a_connect.release();
    reconnect.await.unwrap();
    assert_eq!(
        ctrl.snapshot().connection,
        Connection::Searching,
        "A must not be installed while the user is switching to B"
    );
    assert!(matches!(
        ctrl.command(Command::Pause).await,
        Err(ControlError::NoDevice)
    ));

    // A tick while B is still connecting doesn't try A again.
    ctrl.tick().await;
    assert_eq!(ctrl.snapshot().connection, Connection::Searching);
    assert_eq!(
        a.count("getStatusEx"),
        1,
        "A was asked only by the reconnect already under way"
    );
    assert!(a.writes().is_empty());

    b_connect.release();
    selecting.await.unwrap().unwrap();
    assert_eq!(ctrl.snapshot().device().unwrap().name, "Room B");
}

/// Rapid presses reach the device in the order they were made, each SOAP
/// pair whole: the queue and the renderer agree afterwards.
#[tokio::test]
async fn rapid_nexts_reach_the_device_in_order() {
    let fake = Fake::start().await;
    fake.state.lock().unwrap().album_tracks = 6;
    quiet_metadata(&fake);
    let ctrl = connected(cfg_upnp(&fake)).await;
    let server = first_server(&ctrl).await;
    ctrl.play(&server, &id("album1")).await.unwrap();
    fake.playing_at(&fake.track_url(1), "play", 2_000);
    ctrl.tick().await;

    // A renderer slow to take URIs, slowest for the first: sent all at
    // once, the first Next's URI would land last.
    fake.clear_log();
    fake.state.lock().unwrap().set_uri_delays = [300, 150, 0].map(Duration::from_millis).into();
    let (a, b, c) = tokio::join!(
        ctrl.command(Command::Next),
        ctrl.command(Command::Next),
        ctrl.command(Command::Next)
    );
    a.unwrap();
    b.unwrap();
    c.unwrap();

    let soap: Vec<(String, String)> = fake.soap_calls();
    let want: Vec<(String, String)> = (2..=4)
        .flat_map(|n| {
            [
                ("SetAVTransportURI".to_string(), fake.track_url(n)),
                ("Play".to_string(), fake.track_url(n)),
            ]
        })
        .collect();
    let got: Vec<(String, String)> = soap
        .into_iter()
        .map(|(a, arg)| (a, arg.split('\n').next().unwrap().to_string()))
        .collect();
    assert_eq!(got, want, "one whole pair per press, in order");
    assert_eq!(fake.track_uri(), fake.track_url(4));
    assert_eq!(ctrl.snapshot().queue.unwrap().index, 3);

    // The device agrees, so the queue survives the next polls.
    fake.playing_at(&fake.track_url(4), "play", 1_000);
    ctrl.tick().await;
    ctrl.tick().await;
    assert_eq!(ctrl.snapshot().queue.map(|q| q.index), Some(3));
    assert_eq!(ctrl.snapshot().player.track_id, Some(id("t4")));
}

/// A remembered device is looked for by identity: whatever answers at its
/// old address now is not it.
#[tokio::test]
async fn a_remembered_device_is_not_mistaken_for_whoever_has_its_address() {
    let b = other_fake("bedroom", "FF20B1C2D3E4F5061728394A").await;
    let tmp = Scratch::new("ctrl", "moved");
    let state_file = tmp.path().join("state.json");
    // Last run, "study" was at what is now bedroom's address.
    std::fs::write(
        &state_file,
        format!(
            r#"{{"device":{{"host":"{}","name":"study","uuid":"FF10A1B2C3D4E5F60718293A"}}}}"#,
            b.addr
        ),
    )
    .unwrap();
    let ctrl = Controller::new(Config {
        state_file: Some(state_file),
        ..base()
    });
    for _ in 0..3 {
        ctrl.tick().await;
    }
    assert_eq!(ctrl.snapshot().connection, Connection::Searching);
    assert!(b.count("getStatusEx") >= 1, "it did ask who was there");
    assert!(
        b.count("getPlayerStatusEx") == 0 && b.writes().is_empty(),
        "and never polled or commanded bedroom"
    );
}

/// Unpinned, the first WiiM found is connected; after that, a reboot of it
/// never moves control to someone else's speaker.
#[tokio::test]
async fn once_connected_it_never_fails_over_to_another_wiim() {
    let a = Fake::start().await;
    let b = other_fake("bedroom", "FF20B1C2D3E4F5061728394A").await;
    let ctrl = Controller::new(Config {
        // Both renderers "discovered". Their descriptions are read
        // concurrently, so either may be found first.
        media_servers: vec![a.url("/description.xml"), b.url("/description.xml")],
        ..base()
    });
    ctrl.discover_once().await;
    let found: Vec<String> = ctrl.devices().await.into_iter().map(|d| d.name).collect();
    assert_eq!(found.len(), 2, "{found:?}");
    ctrl.tick().await;
    let first = ctrl.snapshot().device().unwrap().name.clone();
    assert_eq!(first, found[0], "the first found is connected");
    let (chosen, other) = if first == "Fake Room" {
        (&a, &b)
    } else {
        (&b, &a)
    };

    // It goes away for long enough to be dropped and reconnected, many times.
    chosen.state.lock().unwrap().offline = true;
    for _ in 0..30 {
        ctrl.tick().await;
    }
    assert_eq!(ctrl.snapshot().connection, Connection::Searching);
    assert_eq!(
        other.count("getStatusEx"),
        0,
        "the other was never even asked"
    );
    assert!(other.writes().is_empty());

    // It comes back: it is the same one that is reconnected.
    chosen.state.lock().unwrap().offline = false;
    ctrl.tick().await;
    assert_eq!(ctrl.snapshot().device().unwrap().name, first);
}

/// A track whose length nobody knows, stopped by someone else, holds the
/// queue rather than starting the next track.
#[tokio::test]
async fn a_stop_of_unknown_length_holds_the_queue() {
    let fake = Fake::start().await;
    fake.state.lock().unwrap().no_durations = true;
    quiet_metadata(&fake);
    let ctrl = connected(cfg_upnp(&fake)).await;
    let server = first_server(&ctrl).await;
    ctrl.play(&server, &id("album1")).await.unwrap();
    fake.playing_at(&fake.track_url(1), "play", 5_000);
    ctrl.tick().await;

    fake.clear_log();
    fake.playing_at(&fake.track_url(1), "stop", 0);
    ctrl.tick().await;
    ctrl.tick().await;
    assert!(set_uri_calls(&fake).is_empty(), "must not start music");
    assert_eq!(ctrl.snapshot().queue.map(|q| q.index), Some(0));
}

/// A length the renderer reported while playing still counts once it has
/// stopped and reports none.
#[tokio::test]
async fn the_length_seen_while_playing_decides_the_end() {
    let fake = Fake::start().await;
    fake.state.lock().unwrap().no_durations = true;
    quiet_metadata(&fake);
    let ctrl = connected(cfg_upnp(&fake)).await;
    let server = first_server(&ctrl).await;
    ctrl.play(&server, &id("album1")).await.unwrap();
    fake.playing_at(&fake.track_url(1), "play", 178_000);
    fake.state.lock().unwrap().track_duration = "00:03:00".into();
    ctrl.tick().await;

    fake.clear_log();
    fake.playing_at(&fake.track_url(1), "stop", 0); // TrackDuration: none
    ctrl.tick().await;
    assert_eq!(set_uri_calls(&fake), vec![fake.track_url(2)]);
}

/// A poll that read "playing" just before the user pressed Stop must not
/// undo the Stop, so a Stop near the end never auto-advances.
#[tokio::test]
async fn a_poll_in_flight_during_stop_cannot_advance_the_queue() {
    let fake = Fake::start().await;
    quiet_metadata(&fake);
    let ctrl = connected(cfg_upnp(&fake)).await;
    let server = first_server(&ctrl).await;
    ctrl.play(&server, &id("album1")).await.unwrap();
    fake.playing_at(&fake.track_url(1), "play", 178_000);
    ctrl.tick().await;

    // A poll reads "play" at 2:58, slowly; the user stops meanwhile.
    fake.state.lock().unwrap().status_delay = Duration::from_millis(300);
    let in_flight = tokio::spawn({
        let ctrl = ctrl.clone();
        async move { ctrl.tick().await }
    });
    tokio::time::sleep(Duration::from_millis(100)).await;
    ctrl.command(Command::Stop).await.unwrap();
    in_flight.await.unwrap();
    fake.state.lock().unwrap().status_delay = Duration::ZERO;
    assert_eq!(fake.get("status"), "stop");

    fake.clear_log();
    ctrl.tick().await;
    ctrl.tick().await;
    assert!(set_uri_calls(&fake).is_empty(), "the Stop stands");
    assert_eq!(ctrl.snapshot().queue.map(|q| q.index), Some(0));
    assert_eq!(ctrl.snapshot().player.transport, Transport::Stopped);
}

/// A poll of the old device still running after a switch touches nothing
/// of the new device's session: not its queue, not its snapshot.
#[tokio::test]
async fn a_stale_poll_after_a_switch_leaves_the_new_session_alone() {
    let a = Fake::start().await;
    let b = other_fake("Room B", "AB12CD34EF56AB12CD34EF56").await;
    b.state.lock().unwrap().renderer = false;
    quiet_metadata(&b);
    let ctrl = connected(cfg_upnp(&a)).await;
    let server = first_server(&ctrl).await;

    // A is busy with someone else's stream; one of its polls is in flight...
    a.playing_at("http://elsewhere.example/stream.mp3", "play", 1_000);
    let mut poll = a.hold(Held::Status);
    let stale = tokio::spawn({
        let ctrl = ctrl.clone();
        async move { ctrl.tick().await }
    });
    poll.arrived().await;
    // ...while the user switches to B and starts an album there...
    ctrl.select_device(&DeviceSelector::Addr(b.addr))
        .await
        .unwrap();
    ctrl.play(&server, &id("album1")).await.unwrap();
    // ...and only then does A answer it.
    poll.release();
    stale.await.unwrap();

    let s = ctrl.snapshot();
    assert_eq!(s.device().unwrap().name, "Room B");
    assert_eq!(s.queue.as_ref().map(|q| q.index), Some(0), "B's queue kept");
    ctrl.tick().await;
    let s = ctrl.snapshot();
    assert_eq!(s.queue.map(|q| q.index), Some(0), "and B's polls agree");
    assert_eq!(s.player.volume, vol(55));
    assert!(a.writes().is_empty(), "A was never written to");
}

/// The connected WiiM's own library stays listed while it is connected,
/// even if SSDP never hears it.
#[tokio::test]
async fn the_connected_wiims_library_stays_listed() {
    let fake = Fake::start().await;
    let other = other_fake("Room B", "AB12CD34EF56AB12CD34EF56").await;
    let ctrl = Controller::new(Config {
        seen_ttl: Duration::from_millis(1),
        ..cfg(&fake)
    });
    ctrl.tick().await; // connects; finds the library on the device itself
    tokio::time::sleep(Duration::from_millis(20)).await;
    ctrl.discover_once().await; // nothing heard by SSDP; past the TTL
    let servers = ctrl.servers().await;
    assert_eq!(servers.len(), 1, "{servers:?}");
    assert_eq!(servers[0].name, "Fake Library");
    assert_eq!(
        servers[0].music_root,
        Some(id("music")),
        "resolved by discovery"
    );

    // Once another device is connected, it ages out like anything else.
    ctrl.select_device(&DeviceSelector::Addr(other.addr))
        .await
        .unwrap();
    tokio::time::sleep(Duration::from_millis(20)).await;
    ctrl.discover_once().await;
    assert!(ctrl.servers().await.is_empty());
}

/// A media server seen somewhere new is browsed where it is now, under the
/// name it gives now.
#[tokio::test]
async fn a_media_server_that_moved_is_browsed_where_it_is() {
    let old = Fake::start().await;
    let new = Fake::start().await;
    for (f, name) in [(&old, "NAS"), (&new, "NAS (moved)")] {
        let mut s = f.state.lock().unwrap();
        s.library_udn = "uuid:nas".into();
        s.library_name = name.into();
    }
    new.state.lock().unwrap().library = false; // not there yet
    let ctrl = Controller::new(Config {
        media_servers: vec![old.url("/media.xml"), new.url("/media.xml")],
        ..base()
    });
    ctrl.discover_once().await;
    assert_eq!(ctrl.servers().await[0].name, "NAS");

    new.state.lock().unwrap().library = true; // the NAS came up at its new address
    ctrl.discover_once().await;
    let servers = ctrl.servers().await;
    assert_eq!(servers.len(), 1);
    assert_eq!(servers[0].name, "NAS (moved)");

    old.clear_log();
    new.clear_log();
    let server = ServerId("uuid:nas".into());
    ctrl.browse(&server, &id("album1")).await.unwrap();
    assert!(old.soap_calls().is_empty(), "not at the old address");
    assert_eq!(new.soap_calls().len(), 1);
}

#[tokio::test]
async fn browsing_a_missing_object_is_no_such_object() {
    let fake = Fake::start().await;
    let ctrl = connected(cfg_upnp(&fake)).await;
    let server = first_server(&ctrl).await;
    let err = ctrl.browse(&server, &id("gone")).await.unwrap_err();
    assert!(
        matches!(
            err,
            ControlError::Upnp(nems::upnp::UpnpError::NoSuchObject { .. })
        ),
        "{err:?}"
    );
}

/// `servers()` answers from what discovery found and never browses on the
/// caller's time; a server whose root fails is retried later, by discovery.
#[tokio::test]
async fn servers_is_a_pure_read() {
    let fake = Fake::start().await;
    let ctrl = Controller::new(Config {
        media_servers: vec![fake.url("/media.xml")],
        ..base()
    });
    ctrl.discover_once().await;
    fake.clear_log();
    for _ in 0..3 {
        assert_eq!(ctrl.servers().await[0].music_root, Some(id("music")));
    }
    assert!(fake.soap_calls().is_empty(), "{:?}", fake.soap_calls());
}

/// A stopped WiiM's TrackURI is a placeholder, not someone else's track:
/// a Stop holds the queue (and Play resumes it), and a track that played
/// to its end still advances.
#[tokio::test]
async fn the_wiims_stopped_placeholder_uri_is_no_verdict() {
    let fake = Fake::start().await;
    quiet_metadata(&fake);
    let ctrl = connected(cfg_upnp(&fake)).await;
    let server = first_server(&ctrl).await;
    ctrl.play(&server, &id("album1")).await.unwrap();
    fake.playing_at(&fake.track_url(1), "play", 30_000);
    ctrl.tick().await;

    // The user stops mid-track; the renderer forgets the URI.
    ctrl.command(Command::Stop).await.unwrap();
    assert_eq!(fake.track_uri(), STOPPED_URI);
    ctrl.tick().await;
    ctrl.tick().await;
    assert_eq!(ctrl.snapshot().queue.map(|q| q.index), Some(0), "held");
    fake.clear_log();
    ctrl.command(Command::Play).await.unwrap();
    assert_eq!(set_uri_calls(&fake), vec![fake.track_url(1)], "resumed");

    // Track 1 plays to its end, and the renderer forgets it the same way.
    fake.playing_at(&fake.track_url(1), "play", 178_000);
    ctrl.tick().await;
    fake.clear_log();
    fake.playing_at(STOPPED_URI, "stop", 0);
    ctrl.tick().await;
    assert_eq!(set_uri_calls(&fake), vec![fake.track_url(2)], "advanced");
    assert_eq!(ctrl.snapshot().queue.map(|q| q.index), Some(1));
}

// ── Writes pinned to the device the front end showed ────────────────────────

/// A volume the user set while looking at A, arriving after the switch to
/// B, must not land on B: `command_on`/`play_on` for A send nothing once B
/// is connected, not even an optimistic snapshot change.
#[tokio::test]
async fn a_write_pinned_to_one_device_never_reaches_another() {
    let a = Fake::start().await;
    let b = other_fake("Room B", "AB12CD34EF56AB12CD34EF56").await;
    let ctrl = connected(cfg_upnp(&a)).await;
    let a_host = ctrl.snapshot().device().unwrap().host.clone();
    let server = first_server(&ctrl).await;

    ctrl.select_device(&DeviceSelector::Addr(b.addr))
        .await
        .unwrap();
    ctrl.tick().await;
    assert_eq!(ctrl.snapshot().player.volume, vol(55), "B's volume");
    a.clear_log();
    b.clear_log();

    let err = ctrl
        .command_on(&a_host, Command::Volume(vol(32)))
        .await
        .unwrap_err();
    assert!(matches!(err, ControlError::DeviceChanged { .. }), "{err}");
    let err = ctrl
        .command_on(&a_host, Command::VolumeDelta(2))
        .await
        .unwrap_err();
    assert!(matches!(err, ControlError::DeviceChanged { .. }), "{err}");
    let err = ctrl
        .play_on(&a_host, &server, &id("album1"))
        .await
        .unwrap_err();
    assert!(matches!(err, ControlError::DeviceChanged { .. }), "{err}");
    assert_eq!(b.writes(), Vec::<String>::new(), "nothing reached B");
    assert!(set_uri_calls(&b).is_empty(), "nothing queued on B");
    assert_eq!(a.writes(), Vec::<String>::new(), "nor A, no longer chosen");
    assert_eq!(
        ctrl.snapshot().player.volume,
        vol(55),
        "not even optimistically"
    );

    // Pinned to the device that is connected, it goes through.
    let b_host = ctrl.snapshot().device().unwrap().host.clone();
    ctrl.command_on(&b_host, Command::Volume(vol(30)))
        .await
        .unwrap();
    assert_eq!(b.writes(), vec!["setPlayerCmd:vol:30"]);
}

/// The check holds under the write lock too: a write for A that was still
/// waiting behind another of A's writes when the user switched to B is
/// refused when its turn comes.
#[tokio::test]
async fn a_pinned_write_waiting_for_the_lock_is_refused_after_a_switch() {
    let a = Fake::start().await;
    quiet_metadata(&a);
    let b = other_fake("Room B", "AB12CD34EF56AB12CD34EF56").await;
    let ctrl = connected(cfg_upnp(&a)).await;
    let a_host = ctrl.snapshot().device().unwrap().host.clone();
    let server = first_server(&ctrl).await;
    let mut set_uri = a.hold(Held::SetUri);
    a.clear_log();

    // A play holds A's write lock while its SetAVTransportURI is out...
    let playing = tokio::spawn({
        let ctrl = ctrl.clone();
        let server = server.clone();
        async move { ctrl.play(&server, &id("album1")).await }
    });
    set_uri.arrived().await;
    // ...a volume press meant for A queues up behind it (its optimistic
    // volume shows just before it waits for the lock)...
    let pressed = tokio::spawn({
        let ctrl = ctrl.clone();
        let a_host = a_host.clone();
        async move { ctrl.command_on(&a_host, Command::Volume(vol(32))).await }
    });
    until(&ctrl, "the pressed volume", |s| s.player.volume == vol(32)).await;
    // ...and the user picks B before its turn comes.
    ctrl.select_device(&DeviceSelector::Addr(b.addr))
        .await
        .unwrap();
    set_uri.release();
    let _ = playing.await.unwrap();

    let err = pressed.await.unwrap().unwrap_err();
    assert!(matches!(err, ControlError::DeviceChanged { .. }), "{err}");
    assert!(
        !a.writes().iter().any(|w| w.contains("vol")),
        "{:?}",
        a.writes()
    );
    assert_eq!(b.writes(), Vec::<String>::new(), "nothing reached B");
}

/// Front ends learn that discovery has news from the snapshot, not by
/// polling: `discovery` moves when the server or device list would answer
/// differently, and stays put through rounds that change nothing.
#[tokio::test]
async fn discovery_announces_changes_in_the_snapshot() {
    let nas = Fake::start().await;
    {
        let mut s = nas.state.lock().unwrap();
        s.library_udn = "uuid:nas".into();
        s.library_name = "NAS".into();
    }
    let ctrl = Controller::new(Config {
        media_servers: vec![nas.url("/media.xml")],
        ..base()
    });
    let mut rx = ctrl.subscribe();
    let before = ctrl.snapshot().discovery;

    ctrl.discover_once().await;
    let found = ctrl.snapshot().discovery;
    assert!(found > before, "a server appeared: {before} -> {found}");
    assert!(rx.has_changed().unwrap(), "subscribers are woken");
    rx.borrow_and_update();

    ctrl.discover_once().await;
    assert_eq!(ctrl.snapshot().discovery, found, "nothing new");
    assert!(!rx.has_changed().unwrap(), "a quiet round wakes nobody");
}

/// Descriptions in a discovery round are fetched concurrently: a stalled
/// peer listed first never delays fast devices behind it from appearing.
#[tokio::test]
async fn a_stalled_device_description_does_not_block_fast_devices_in_discovery() {
    let stalled = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let stalled_addr = stalled.local_addr().unwrap();
    let (release_tx, release_rx) = tokio::sync::oneshot::channel::<()>();
    let hold = tokio::spawn(async move {
        let Ok((_stream, _)) = stalled.accept().await else {
            return;
        };
        let _ = release_rx.await;
    });

    let fast = Fake::start().await;
    let ctrl = Controller::new(Config {
        media_servers: vec![
            format!("http://{stalled_addr}/description.xml"),
            fast.url("/description.xml"),
            fast.url("/media.xml"),
        ],
        ..base()
    });
    let mut rx = ctrl.subscribe();

    let round = tokio::spawn({
        let ctrl = ctrl.clone();
        async move { ctrl.discover_once().await }
    });

    // Wait until discovery announces the fast device while the stalled peer
    // is still holding its socket open.
    tokio::time::timeout(Duration::from_secs(2), async {
        loop {
            if !ctrl.devices().await.is_empty() && !ctrl.servers().await.is_empty() {
                break;
            }
            rx.changed().await.unwrap();
        }
    })
    .await
    .expect("fast device should be discovered while stalled peer is still open");

    assert!(
        !round.is_finished(),
        "stalled peer is still open; fast device arrived before the round finished"
    );
    let _ = release_tx.send(());
    round.await.unwrap();
    hold.await.unwrap();
}

/// A device that goes away enters `Connection::Lost` with its error, recovers
/// with its queue intact if it comes back in time, and drops back to
/// `Connection::Searching` (clearing the queue) after 10 failed polls.
#[tokio::test]
async fn a_lost_device_recovers_with_its_queue_and_drops_after_ten_failed_polls() {
    let fake = Fake::start().await;
    quiet_metadata(&fake);
    let ctrl = connected(cfg_upnp(&fake)).await;
    let server = first_server(&ctrl).await;

    ctrl.play(&server, &id("album1")).await.unwrap();
    ctrl.command(Command::Next).await.unwrap();
    let want_queue = QueueInfo {
        index: 1,
        len: 3,
        title: Some("Album One".into()),
    };
    assert_eq!(ctrl.snapshot().queue, Some(want_queue.clone()));

    // One failed poll: Lost with an error, queue preserved.
    fake.state.lock().unwrap().offline = true;
    ctrl.tick().await;
    match &ctrl.snapshot().connection {
        Connection::Lost { device, error } => {
            assert_eq!(device.name, "Fake Room");
            assert!(!error.is_empty(), "Lost should report the error");
        }
        other => panic!("expected Connection::Lost, got {other:?}"),
    }
    assert_eq!(ctrl.snapshot().queue, Some(want_queue.clone()));

    // Back online before 10 failures: Connected again with the same queue index.
    fake.state.lock().unwrap().offline = false;
    ctrl.tick().await;
    assert!(
        matches!(ctrl.snapshot().connection, Connection::Connected { .. }),
        "{:?}",
        ctrl.snapshot().connection
    );
    assert_eq!(ctrl.snapshot().queue, Some(want_queue.clone()));

    // 9 consecutive failures: still Lost, queue still held.
    fake.state.lock().unwrap().offline = true;
    for i in 1..=9 {
        ctrl.tick().await;
        assert!(
            matches!(ctrl.snapshot().connection, Connection::Lost { .. }),
            "poll {i}: {:?}",
            ctrl.snapshot().connection
        );
        assert_eq!(ctrl.snapshot().queue, Some(want_queue.clone()), "poll {i}");
    }

    // 10th consecutive failure: dropped back to Searching, queue cleared.
    ctrl.tick().await;
    assert_eq!(ctrl.snapshot().connection, Connection::Searching);
    assert_eq!(ctrl.snapshot().queue, None);

    // Coming back online reconnects without replaying the old queue.
    fake.state.lock().unwrap().offline = false;
    ctrl.tick().await;
    assert!(matches!(
        ctrl.snapshot().connection,
        Connection::Connected { .. }
    ));
    assert_eq!(ctrl.snapshot().queue, None);
}

/// Selecting an unreachable host while another WiiM is connected returns an
/// error and leaves the current device connected and usable.
#[tokio::test]
async fn selecting_an_unreachable_device_leaves_the_current_one_connected() {
    let fake = Fake::start().await;
    quiet_metadata(&fake);
    let ctrl = connected(cfg(&fake)).await;
    fake.clear_log();

    let dead = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let dead_addr = dead.local_addr().unwrap();
    drop(dead);

    let err = ctrl
        .select_device(&DeviceSelector::Addr(dead_addr))
        .await
        .unwrap_err();
    assert!(matches!(err, ControlError::Device(_)), "{err}");

    match &ctrl.snapshot().connection {
        Connection::Connected { device } => assert_eq!(device.name, "Fake Room"),
        other => panic!("expected original device still connected, got {other:?}"),
    }
    ctrl.command(Command::Volume(vol(42))).await.unwrap();
    assert_eq!(fake.writes(), vec!["setPlayerCmd:vol:42"]);
}

/// A real request timeout honors `Config::wiim_timeout`, both while polling
/// (moving to `Connection::Lost`) and while connecting (`WiimError::Timeout`).
#[tokio::test]
async fn a_slow_device_hits_the_configured_wiim_timeout() {
    let fake = Fake::start().await;
    quiet_metadata(&fake);
    let ctrl = connected(Config {
        wiim_timeout: Duration::from_millis(150),
        ..cfg(&fake)
    })
    .await;

    // Poll timeout: fake delays status longer than wiim_timeout.
    fake.state.lock().unwrap().status_delay = Duration::from_millis(500);
    ctrl.tick().await;
    match &ctrl.snapshot().connection {
        Connection::Lost { error, .. } => {
            assert!(error.contains("timed out"), "unexpected error: {error}");
        }
        other => panic!("expected Connection::Lost on timeout, got {other:?}"),
    }
    fake.state.lock().unwrap().status_delay = Duration::ZERO;
    ctrl.tick().await;
    assert!(matches!(
        ctrl.snapshot().connection,
        Connection::Connected { .. }
    ));

    // Connect timeout: peer accepts TCP and never writes a response.
    let hung = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let hung_addr = hung.local_addr().unwrap();
    let sink = tokio::spawn(async move {
        let mut conns = Vec::new();
        while let Ok((stream, _)) = hung.accept().await {
            conns.push(stream);
        }
    });

    let err = ctrl
        .select_device(&DeviceSelector::Addr(hung_addr))
        .await
        .unwrap_err();
    sink.abort();
    assert!(
        matches!(err, ControlError::Device(WiimError::Timeout { .. })),
        "{err}"
    );
    assert!(matches!(
        ctrl.snapshot().connection,
        Connection::Connected { .. }
    ));
}

// ── Who answers while connected ─────────────────────────────────────────────

/// Bedroom, the speaker that takes over Fake Room's address below.
const BEDROOM_UUID: &str = "FF20B1C2D3E4F5061728394A";

/// Fake Room leaves its address, a poll fails, and another speaker answers
/// there before ten have (a DHCP lease handed on). Polls carry nothing that
/// says who answered, so the first one to get an answer again asks first:
/// bedroom is never polled or shown as connected, and the reconnect that
/// follows looks for Fake Room, which bedroom is not.
#[tokio::test]
async fn a_speaker_that_took_over_the_address_is_never_polled_as_the_connected_one() {
    let fake = Fake::start().await;
    let ctrl = connected(cfg(&fake)).await;

    fake.state.lock().unwrap().offline = true;
    ctrl.tick().await;
    assert!(
        matches!(ctrl.snapshot().connection, Connection::Lost { .. }),
        "{:?}",
        ctrl.snapshot().connection
    );

    // Bedroom has the address now.
    fake.identity("bedroom", BEDROOM_UUID);
    fake.set("vol", "55");
    fake.clear_log();
    fake.state.lock().unwrap().offline = false;
    ctrl.tick().await;
    let s = ctrl.snapshot();
    assert_eq!(
        s.connection,
        Connection::Searching,
        "not shown as connected"
    );
    assert_ne!(s.player.volume, vol(55), "bedroom's state is never shown");
    assert_eq!(fake.count("getStatusEx"), 1, "it asked who was there");

    for _ in 0..3 {
        ctrl.tick().await;
    }
    assert_eq!(ctrl.snapshot().connection, Connection::Searching);
    assert_eq!(
        fake.count("getPlayerStatusEx"),
        0,
        "bedroom was never polled"
    );
    assert!(fake.writes().is_empty(), "{:?}", fake.writes());
    assert!(matches!(
        ctrl.command(Command::Pause).await,
        Err(ControlError::NoDevice)
    ));
}

/// While nothing gives reason to doubt who answers, polls and writes ask
/// nothing extra. After a failed poll, a write asks first, so the same
/// takeover met by a command rather than a poll sends bedroom nothing.
#[tokio::test]
async fn a_command_after_a_failed_poll_never_reaches_a_speaker_that_took_over_the_address() {
    let fake = Fake::start().await;
    let ctrl = connected(cfg(&fake)).await;
    fake.clear_log();
    ctrl.tick().await;
    ctrl.command(Command::Volume(vol(20))).await.unwrap();
    ctrl.tick().await;
    assert_eq!(fake.count("getStatusEx"), 0, "nothing extra while healthy");

    fake.state.lock().unwrap().offline = true;
    ctrl.tick().await;
    fake.identity("bedroom", BEDROOM_UUID);
    fake.clear_log();
    fake.state.lock().unwrap().offline = false;
    let err = ctrl.command(Command::Volume(vol(30))).await.unwrap_err();
    assert!(matches!(err, ControlError::WrongDevice { .. }), "{err}");
    assert!(
        fake.writes().is_empty(),
        "nothing sent: {:?}",
        fake.writes()
    );
    assert_eq!(ctrl.snapshot().connection, Connection::Searching);
}

/// The queue's own writes ask first too. A poll in flight sees the track
/// end, while bedroom takes the address and discovery hears it there: the
/// next track is never sent to bedroom, and the session ends.
#[tokio::test]
async fn the_queue_never_advances_onto_a_speaker_heard_at_the_connected_address() {
    let fake = Fake::start().await;
    quiet_metadata(&fake);
    // The renderer's description is read every round, so discovery hears
    // whoever answers at the address.
    let ctrl = connected(Config {
        media_servers: vec![fake.url("/media.xml"), fake.url("/description.xml")],
        reread_after: Duration::ZERO,
        ..cfg(&fake)
    })
    .await;
    let server = first_server(&ctrl).await;
    ctrl.play(&server, &id("album1")).await.unwrap();
    fake.playing_at(&fake.track_url(1), "play", 178_000);
    ctrl.tick().await;

    fake.playing_at(&fake.track_url(1), "stop", 0);
    fake.clear_log();
    let mut reading = fake.hold(Held::Status);
    let poll = tokio::spawn({
        let ctrl = ctrl.clone();
        async move { ctrl.tick().await }
    });
    reading.arrived().await;
    fake.identity("bedroom", BEDROOM_UUID);
    ctrl.discover_once().await;
    reading.release();
    poll.await.unwrap();

    let soap = fake.soap_calls();
    assert!(
        soap.iter()
            .all(|(a, _)| a != "SetAVTransportURI" && a != "Play"),
        "nothing sent to bedroom: {soap:?}"
    );
    assert!(fake.writes().is_empty(), "{:?}", fake.writes());
    assert_eq!(fake.count("getStatusEx"), 1, "it asked who was there");
    assert_eq!(ctrl.snapshot().connection, Connection::Searching);
}

/// A write that has to ask who answers first takes a round trip for it,
/// and the user can switch to another speaker meanwhile: the write is then
/// refused, and neither speaker is sent it.
#[tokio::test]
async fn a_write_that_asked_first_is_refused_if_the_user_switched_meanwhile() {
    let a = Fake::start().await;
    let b = other_fake("Room B", "AB12CD34EF56AB12CD34EF56").await;
    let ctrl = connected(cfg(&a)).await;
    a.state.lock().unwrap().offline = true;
    ctrl.tick().await;
    a.state.lock().unwrap().offline = false;

    let mut asking = a.hold(Held::StatusEx);
    let write = tokio::spawn({
        let ctrl = ctrl.clone();
        async move { ctrl.command(Command::Volume(vol(30))).await }
    });
    asking.arrived().await;
    ctrl.select_device(&DeviceSelector::Addr(b.addr))
        .await
        .unwrap();
    asking.release();
    let err = write.await.unwrap().unwrap_err();
    assert!(matches!(err, ControlError::DeviceChanged { .. }), "{err}");

    assert!(a.writes().is_empty(), "{:?}", a.writes());
    assert!(b.writes().is_empty(), "{:?}", b.writes());
    assert_eq!(ctrl.snapshot().device().unwrap().name, "Room B");
}

/// A write that never went out (asking who answers failed) takes its
/// optimistic value with it, as a refused one does: the next poll shows
/// what the device says, not the value it was never sent.
#[tokio::test]
async fn an_optimistic_value_whose_write_never_went_out_gives_way_to_the_device() {
    let fake = Fake::start().await;
    let ctrl = connected(cfg(&fake)).await;
    assert_eq!(ctrl.snapshot().player.volume, vol(17));
    fake.state.lock().unwrap().offline = true;
    ctrl.tick().await;

    let err = ctrl.command(Command::Volume(vol(40))).await.unwrap_err();
    assert!(matches!(err, ControlError::Device(_)), "{err}");
    fake.state.lock().unwrap().offline = false;
    ctrl.tick().await;
    assert!(
        ctrl.snapshot().is_connected(),
        "{:?}",
        ctrl.snapshot().connection
    );
    assert_eq!(ctrl.snapshot().player.volume, vol(17));
    assert!(fake.writes().is_empty(), "{:?}", fake.writes());
}

/// Choosing the device already connected is a choice like any other, though
/// it keeps its session: a choice still connecting from before it is
/// overtaken and installs nothing, though its device answers in the end.
#[tokio::test]
async fn choosing_the_connected_device_overtakes_an_older_choice_still_connecting() {
    let a = Fake::start().await;
    let b = other_fake("Room B", "AB12CD34EF56AB12CD34EF56").await;
    let b_addr = b.addr;
    let ctrl = connected(cfg(&a)).await;

    let mut b_connect = b.hold(Held::StatusEx);
    let choosing_b = tokio::spawn({
        let ctrl = ctrl.clone();
        async move { ctrl.select_device(&DeviceSelector::Addr(b_addr)).await }
    });
    b_connect.arrived().await;
    ctrl.select_device(&DeviceSelector::Addr(a.addr))
        .await
        .unwrap();
    b_connect.release();
    let err = choosing_b.await.unwrap().unwrap_err();
    assert!(matches!(err, ControlError::Superseded), "{err}");
    assert_eq!(ctrl.snapshot().device().unwrap().name, "Fake Room");
    ctrl.tick().await;
    assert_eq!(ctrl.snapshot().device().unwrap().name, "Fake Room");
    assert!(b.writes().is_empty(), "{:?}", b.writes());
}

/// Choosing by name goes where discovery found that name. When that is the
/// connected device's address but not the connected device (a sighting gone
/// stale), the choice is checked as any other, not taken as made already,
/// and refused.
#[tokio::test]
async fn a_name_found_at_the_connected_address_is_checked_not_assumed() {
    let fake = Fake::start().await;
    fake.identity("Room B", "AB12CD34EF56AB12CD34EF56");
    let ctrl = Controller::new(Config {
        media_servers: vec![fake.url("/description.xml")],
        ..base()
    });
    ctrl.discover_once().await;
    fake.identity("Fake Room", "FF10A1B2C3D4E5F60718293A");
    ctrl.select_device(&DeviceSelector::Addr(fake.addr))
        .await
        .unwrap();
    assert_eq!(ctrl.snapshot().device().unwrap().name, "Fake Room");

    let err = ctrl
        .select_device(&DeviceSelector::Name("Room B".into()))
        .await
        .unwrap_err();
    assert!(matches!(err, ControlError::WrongDevice { .. }), "{err}");
    assert_eq!(ctrl.snapshot().device().unwrap().name, "Fake Room");
}
