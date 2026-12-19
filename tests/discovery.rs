//! SSDP discovery end to end, against a loopback responder that answers
//! M-SEARCH for fake WiiMs and media servers (see `common`): what is found
//! and announced, when a description is read again rather than served from
//! cache, how a WiiM that moved or an address that changed hands is
//! tracked, and that no sighting gets around the identity check that keeps
//! control on the right speaker.
//!
//! Hermetic: `Discovery::At` aims every M-SEARCH at the responder on
//! 127.0.0.1, from a socket bound to 127.0.0.1, and `DevicePorts::Single`
//! keeps every probe on a fake's own port.

mod common;

use std::net::Ipv4Addr;
use std::sync::Arc;
use std::time::Duration;

use common::scratch::Scratch;
use common::{Fake, Held, SsdpAnswer, SsdpResponder};
use nems::mediaserver::{LocalConfig, LocalServer};
use nems::model::{Command, Connection, DeviceSelector, Host, ObjectId, ServerId, Volume};
use nems::upnp::{self, MEDIA_RENDERER, MEDIA_SERVER, SsdpHit};
use nems::{Config, ControlError, Controller, DevicePorts, Discovery};

/// How long each search listens. Loopback answers take well under a
/// millisecond; this only sets how long a round lasts, since a search
/// always listens to its end.
const WAIT: Duration = Duration::from_millis(200);

/// This nems's own library, in the test that hears it advertised.
const UDN: &str = "uuid:00000000-0000-4000-8000-00000000d15c";

/// Fake Room's getStatusEx uuid (`Fake::start`'s default identity).
const FAKE_ROOM_UUID: &str = "FF10A1B2C3D4E5F60718293A";

/// Bedroom, the speaker that takes over an address below.
const BEDROOM_UUID: &str = "FF20B1C2D3E4F5061728394A";

/// Found by SSDP through `ssdp` alone: nothing configured, nothing pinned.
fn cfg(ssdp: &SsdpResponder) -> Config {
    Config {
        discovery: Discovery::At {
            addr: ssdp.addr,
            wait: WAIT,
        },
        ports: DevicePorts::Single,
        poll_interval: Duration::from_millis(50),
        track_grace: Duration::ZERO,
        ..Config::default()
    }
}

/// The WiiMs listed, by name and where their HTTP API is.
async fn listed(ctrl: &Controller) -> Vec<(String, Host)> {
    ctrl.devices()
        .await
        .into_iter()
        .map(|d| (d.name, d.host))
        .collect()
}

fn connected_to(ctrl: &Controller) -> Option<Host> {
    match ctrl.snapshot().connection {
        Connection::Connected { device } => Some(device.host),
        Connection::Searching | Connection::Lost { .. } => None,
    }
}

/// Without `--host` or configured URLs, SSDP is the only way a WiiM is
/// found: it is listed where its description is, front ends hear of it
/// through `Snapshot::discovery`, and it is the one connected.
#[tokio::test]
async fn a_wiim_seen_only_by_ssdp_is_found_announced_and_connected() {
    let fake = Fake::start().await;
    let ssdp = SsdpResponder::start().await;
    ssdp.answer(vec![SsdpAnswer::renderer(&fake)]);
    let ctrl = Controller::new(cfg(&ssdp));
    let rx = ctrl.subscribe();
    let before = ctrl.snapshot().discovery;

    ctrl.discover_once().await;
    let searched = ssdp.searches();
    for st in [MEDIA_SERVER, MEDIA_RENDERER] {
        assert!(
            searched.iter().any(|s| s == st),
            "no search for {st}: {searched:?}"
        );
    }
    assert_eq!(
        listed(&ctrl).await,
        [("Fake Room".into(), Host::from(fake.addr))]
    );
    let found = ctrl.snapshot().discovery;
    assert!(found > before, "a WiiM appeared: {before} -> {found}");
    assert!(rx.has_changed().unwrap(), "subscribers are woken");

    ctrl.tick().await;
    assert_eq!(connected_to(&ctrl), Some(Host::from(fake.addr)));
}

/// A media server SSDP alone reports is listed with its music root, and
/// `discovery` moves for it. The next round hears it again under the same
/// USN: its description comes from cache, and nothing is announced.
#[tokio::test]
async fn a_media_server_seen_only_by_ssdp_is_listed_then_served_from_cache() {
    let nas = Fake::start().await;
    {
        let mut s = nas.state.lock().unwrap();
        s.renderer = false;
        s.library_udn = "uuid:nas".into();
        s.library_name = "NAS".into();
    }
    let ssdp = SsdpResponder::start().await;
    ssdp.answer(vec![SsdpAnswer::library(&nas)]);
    let ctrl = Controller::new(cfg(&ssdp));
    let mut rx = ctrl.subscribe();
    let before = ctrl.snapshot().discovery;

    ctrl.discover_once().await;
    let servers = ctrl.servers().await;
    assert_eq!(servers.len(), 1, "{servers:?}");
    assert_eq!(servers[0].id, ServerId("uuid:nas".into()));
    assert_eq!(servers[0].name, "NAS");
    assert_eq!(servers[0].host, Host::from(nas.addr.ip()));
    assert_eq!(servers[0].music_root, Some(ObjectId("music".into())));
    assert_eq!(nas.description_gets("/media.xml"), 1);
    let found = ctrl.snapshot().discovery;
    assert!(found > before, "a server appeared: {before} -> {found}");
    assert!(rx.has_changed().unwrap(), "subscribers are woken");
    rx.borrow_and_update();

    let searches = ssdp.searches().len();
    ctrl.discover_once().await;
    assert!(
        ssdp.searches().len() > searches,
        "the second round searched"
    );
    assert_eq!(
        nas.description_gets("/media.xml"),
        1,
        "the same USN at the same LOCATION is served from cache"
    );
    assert_eq!(ctrl.snapshot().discovery, found, "nothing new");
    assert!(!rx.has_changed().unwrap(), "a quiet round wakes nobody");
}

/// DHCP hands an address to another speaker: the same LOCATION answers
/// under a different USN, so its description is read again rather than
/// served from cache, and the WiiM listed there is replaced by the one
/// there now. Heard again under the newcomer's USN, it is not reread.
#[tokio::test]
async fn an_address_another_wiim_took_over_is_reread_and_the_old_one_forgotten() {
    let fake = Fake::start().await;
    fake.state.lock().unwrap().library = false;
    let ssdp = SsdpResponder::start().await;
    ssdp.answer(vec![SsdpAnswer::renderer(&fake)]);
    let ctrl = Controller::new(cfg(&ssdp));

    ctrl.discover_once().await;
    assert_eq!(
        listed(&ctrl).await,
        [("Fake Room".into(), Host::from(fake.addr))]
    );
    assert_eq!(fake.description_gets("/description.xml"), 1);
    let before = ctrl.snapshot().discovery;

    // Bedroom has the address now, and answers SSDP under its own UDN.
    fake.identity("bedroom", BEDROOM_UUID);
    ssdp.answer(vec![SsdpAnswer::renderer(&fake)]);
    ctrl.discover_once().await;
    assert_eq!(
        fake.description_gets("/description.xml"),
        2,
        "a different USN at a known LOCATION is read again"
    );
    assert_eq!(
        listed(&ctrl).await,
        [("bedroom".into(), Host::from(fake.addr))],
        "Fake Room is no longer listed there"
    );
    assert!(
        ctrl.snapshot().discovery > before,
        "the change is announced"
    );

    ctrl.discover_once().await;
    assert_eq!(
        fake.description_gets("/description.xml"),
        2,
        "bedroom's USN again: served from cache"
    );
}

/// A WiiM that answers under the same USN at a new address (a new DHCP
/// lease) is followed there, listed once, at the new address. The
/// connection to the old address, once dropped, is remade where it is now.
#[tokio::test]
async fn a_wiim_that_moved_is_followed_and_reconnected_where_it_is_now() {
    // The same speaker (same name, same uuid) before and after its move.
    let old = Fake::start().await;
    let new = Fake::start().await;
    let ssdp = SsdpResponder::start().await;
    ssdp.answer(vec![SsdpAnswer::renderer(&old)]);
    let ctrl = Controller::new(cfg(&ssdp));
    ctrl.discover_once().await;
    ctrl.tick().await;
    assert_eq!(connected_to(&ctrl), Some(Host::from(old.addr)));

    // It leaves the old address: polls fail until the device is dropped.
    {
        let mut s = old.state.lock().unwrap();
        s.offline = true;
        s.renderer = false;
    }
    for _ in 0..30 {
        if ctrl.snapshot().connection == Connection::Searching {
            break;
        }
        ctrl.tick().await;
    }
    assert_eq!(ctrl.snapshot().connection, Connection::Searching);

    ssdp.answer(vec![SsdpAnswer::renderer(&new)]);
    let before = ctrl.snapshot().discovery;
    ctrl.discover_once().await;
    assert_eq!(
        listed(&ctrl).await,
        [("Fake Room".into(), Host::from(new.addr))],
        "listed once, where it is now"
    );
    assert!(ctrl.snapshot().discovery > before, "the move is announced");

    ctrl.tick().await;
    assert_eq!(connected_to(&ctrl), Some(Host::from(new.addr)));
}

/// nems hears its own library advertised on the LAN like anyone else's.
/// Recognised by the UDN in its USN (UUIDs compare without regard to case),
/// it is not even read. Heard under a USN that doesn't say, it is read, and
/// recognised by the UDN in its description: not listed or browsed as a LAN
/// server. Either way the list shows this nems once, as its own.
#[tokio::test]
async fn nems_own_advertisement_heard_back_is_ignored() {
    let scratch = Scratch::new("ssdp", "own");
    let local = Arc::new(LocalServer::new(LocalConfig {
        dir: scratch.lib(),
        udn: ServerId(UDN.into()),
        name: "nems on test".into(),
        http_port: 9,
        bind_ip: Some(Ipv4Addr::LOCALHOST.into()),
        max_upload: 1 << 20,
    }));
    // Our own description, wherever it was heard from.
    let us = Fake::start().await;
    {
        let mut s = us.state.lock().unwrap();
        s.renderer = false;
        s.library_udn = UDN.into();
        s.library_name = "nems on test".into();
    }
    let ssdp = SsdpResponder::start().await;
    let shouted = format!(
        "uuid:{}",
        UDN.trim_start_matches("uuid:").to_ascii_uppercase()
    );
    ssdp.answer(vec![SsdpAnswer {
        usn: format!("{shouted}::{MEDIA_SERVER}"),
        ..SsdpAnswer::library(&us)
    }]);
    let ctrl = Controller::new(Config {
        local: Some(local.clone()),
        ..cfg(&ssdp)
    });
    let only_ourselves = vec![local.media_server()];

    ctrl.discover_once().await;
    assert_eq!(us.description_gets("/media.xml"), 0, "not even read");
    assert_eq!(ctrl.servers().await, only_ourselves);

    ssdp.answer(vec![SsdpAnswer {
        usn: String::new(),
        ..SsdpAnswer::library(&us)
    }]);
    ctrl.discover_once().await;
    assert_eq!(
        us.description_gets("/media.xml"),
        1,
        "read, not knowing whose"
    );
    assert_eq!(ctrl.servers().await, only_ourselves);
    assert_eq!(
        us.soap_calls(),
        Vec::<(String, String)>::new(),
        "never browsed as a LAN server"
    );
}

/// What a description says is never what decides control. A cached
/// sighting of the remembered speaker, at an address someone else's
/// speaker now answers (its USN didn't change, so the cache stood), is
/// refused once the device there says who it is, and that speaker is never
/// polled or written to.
#[tokio::test]
async fn a_sighting_of_the_remembered_wiim_cannot_connect_to_whoever_answers_there() {
    let fake = Fake::start().await;
    let scratch = Scratch::new("ssdp", "remembered");
    let state_file = scratch.path().join("state.json");
    // Remembered from the last run, at an address where nothing answers now.
    std::fs::write(
        &state_file,
        format!(
            r#"{{"device":{{"host":"127.0.0.1:9","name":"Fake Room","uuid":"{FAKE_ROOM_UUID}"}}}}"#
        ),
    )
    .unwrap();
    let ssdp = SsdpResponder::start().await;
    ssdp.answer(vec![SsdpAnswer::renderer(&fake)]);
    let ctrl = Controller::new(Config {
        state_file: Some(state_file),
        ..cfg(&ssdp)
    });
    ctrl.discover_once().await;
    let sighting = [("Fake Room".to_string(), Host::from(fake.addr))];
    assert_eq!(listed(&ctrl).await, sighting);

    // Bedroom has the address now; the answer heard there still says Fake
    // Room's USN.
    fake.identity("bedroom", BEDROOM_UUID);
    ctrl.discover_once().await;
    assert_eq!(fake.description_gets("/description.xml"), 1, "from cache");
    assert_eq!(listed(&ctrl).await, sighting, "as the cache has it");

    for _ in 0..3 {
        ctrl.tick().await;
    }
    assert_eq!(ctrl.snapshot().connection, Connection::Searching);
    assert!(fake.count("getStatusEx") >= 1, "it did ask who was there");
    assert!(
        fake.count("getPlayerStatusEx") == 0 && fake.writes().is_empty(),
        "and never polled or commanded bedroom: {:?}",
        fake.writes()
    );
}

/// Another speaker can take the connected one's address with no poll
/// failing in between. Polls can't tell who answered them, but discovery
/// hears another UDN at that address, and the next poll asks who is there
/// before it reads anything: bedroom is never polled as the speaker
/// connected.
#[tokio::test]
async fn another_speaker_heard_at_the_connected_address_is_asked_before_it_is_polled() {
    let fake = Fake::start().await;
    fake.state.lock().unwrap().library = false;
    let ssdp = SsdpResponder::start().await;
    ssdp.answer(vec![SsdpAnswer::renderer(&fake)]);
    let ctrl = Controller::new(cfg(&ssdp));
    ctrl.discover_once().await;
    ctrl.tick().await;
    assert_eq!(connected_to(&ctrl), Some(Host::from(fake.addr)));
    ctrl.tick().await;
    assert_eq!(fake.count("getStatusEx"), 1, "asked once, to connect");

    fake.identity("bedroom", BEDROOM_UUID);
    ssdp.answer(vec![SsdpAnswer::renderer(&fake)]);
    fake.clear_log();
    ctrl.discover_once().await;
    ctrl.tick().await;
    assert_eq!(ctrl.snapshot().connection, Connection::Searching);
    assert_eq!(fake.count("getStatusEx"), 1, "it asked who was there");
    assert_eq!(
        fake.count("getPlayerStatusEx"),
        0,
        "bedroom was never polled"
    );
    assert!(fake.writes().is_empty(), "{:?}", fake.writes());
}

/// A false alarm costs one question: discovery heard another UDN at the
/// connected address, but by the time the poll asks, the connected speaker
/// answers there again. It stays connected, and later polls ask nothing
/// extra.
#[tokio::test]
async fn a_false_alarm_from_discovery_costs_the_poll_one_question() {
    let fake = Fake::start().await;
    fake.state.lock().unwrap().library = false;
    let ssdp = SsdpResponder::start().await;
    ssdp.answer(vec![SsdpAnswer::renderer(&fake)]);
    let ctrl = Controller::new(cfg(&ssdp));
    ctrl.discover_once().await;
    ctrl.tick().await;

    fake.identity("bedroom", BEDROOM_UUID);
    ssdp.answer(vec![SsdpAnswer::renderer(&fake)]);
    ctrl.discover_once().await;
    fake.identity("Fake Room", FAKE_ROOM_UUID);
    fake.clear_log();
    for _ in 0..3 {
        ctrl.tick().await;
    }
    assert_eq!(connected_to(&ctrl), Some(Host::from(fake.addr)));
    assert_eq!(fake.count("getStatusEx"), 1, "asked once");
    assert_eq!(fake.count("getPlayerStatusEx"), 3, "and polled as before");
}

/// Fake Room, found by SSDP alone and connected.
async fn connected_by_ssdp(fake: &Fake) -> (SsdpResponder, Controller) {
    fake.state.lock().unwrap().library = false;
    let ssdp = SsdpResponder::start().await;
    ssdp.answer(vec![SsdpAnswer::renderer(fake)]);
    let ctrl = Controller::new(cfg(&ssdp));
    ctrl.discover_once().await;
    ctrl.tick().await;
    assert_eq!(connected_to(&ctrl), Some(Host::from(fake.addr)));
    (ssdp, ctrl)
}

/// Bedroom answers at `fake`'s address now, and discovery hears it there.
async fn bedroom_heard_at(fake: &Fake, ssdp: &SsdpResponder, ctrl: &Controller) {
    fake.identity("bedroom", BEDROOM_UUID);
    ssdp.answer(vec![SsdpAnswer::renderer(fake)]);
    ctrl.discover_once().await;
}

/// A tick on its own task, so the test can act while it waits on the fake.
fn tick_in_background(ctrl: &Controller) -> tokio::task::JoinHandle<()> {
    let ctrl = ctrl.clone();
    tokio::spawn(async move { ctrl.tick().await })
}

/// Asking who answers at the connected address takes a round trip, and the
/// doubt stands until the answer is in. A write made while the poll is
/// still asking asks too: bedroom, which has the address, is sent nothing.
#[tokio::test]
async fn a_write_made_while_the_poll_asks_who_is_there_asks_too() {
    let fake = Fake::start().await;
    let (ssdp, ctrl) = connected_by_ssdp(&fake).await;
    bedroom_heard_at(&fake, &ssdp, &ctrl).await;

    let mut asking = fake.hold(Held::StatusEx);
    let poll = tick_in_background(&ctrl);
    asking.arrived().await;
    let err = ctrl
        .command(Command::Volume(Volume::new(30)))
        .await
        .unwrap_err();
    assert!(matches!(err, ControlError::WrongDevice { .. }), "{err}");
    asking.release();
    poll.await.unwrap();

    assert!(fake.writes().is_empty(), "{:?}", fake.writes());
    assert_eq!(ctrl.snapshot().connection, Connection::Searching);
}

/// Choosing the connected speaker keeps its session only while nothing is
/// in doubt, and a poll still asking who answers at its address has not
/// settled that yet: the choice is checked like any other, and refused.
#[tokio::test]
async fn choosing_the_connected_wiim_while_the_poll_asks_who_is_there_is_checked() {
    let fake = Fake::start().await;
    let (ssdp, ctrl) = connected_by_ssdp(&fake).await;
    bedroom_heard_at(&fake, &ssdp, &ctrl).await;

    let mut asking = fake.hold(Held::StatusEx);
    let poll = tick_in_background(&ctrl);
    asking.arrived().await;
    let err = ctrl
        .select_device(&DeviceSelector::Name("Fake Room".into()))
        .await
        .unwrap_err();
    assert!(matches!(err, ControlError::WrongDevice { .. }), "{err}");
    asking.release();
    poll.await.unwrap();

    assert_eq!(ctrl.snapshot().connection, Connection::Searching);
    assert!(fake.writes().is_empty(), "{:?}", fake.writes());
}

/// An answer settles only what was heard before it was asked for. The
/// first sighting is a false alarm (Fake Room answers the poll's question),
/// but bedroom takes the address while that answer is on its way, and is
/// heard there: the next write asks again, and is refused.
#[tokio::test]
async fn a_sighting_heard_while_the_poll_asks_is_not_settled_by_its_answer() {
    let fake = Fake::start().await;
    let (ssdp, ctrl) = connected_by_ssdp(&fake).await;
    bedroom_heard_at(&fake, &ssdp, &ctrl).await;
    fake.identity("Fake Room", FAKE_ROOM_UUID);

    let mut asking = fake.hold(Held::StatusEx);
    let poll = tick_in_background(&ctrl);
    asking.arrived().await;
    fake.identity("bedroom", BEDROOM_UUID);
    ctrl.discover_once().await;
    asking.release();
    poll.await.unwrap();

    let err = ctrl
        .command(Command::Volume(Volume::new(30)))
        .await
        .unwrap_err();
    assert!(matches!(err, ControlError::WrongDevice { .. }), "{err}");
    assert!(fake.writes().is_empty(), "{:?}", fake.writes());
    assert_eq!(ctrl.snapshot().connection, Connection::Searching);
}

/// A write that asks who is there and gets no answer sends nothing, and
/// settles nothing: no poll failed, so only the sighting still says to
/// ask, and the next write does. Bedroom, answering by then, is sent
/// nothing.
#[tokio::test]
async fn a_question_that_went_unanswered_leaves_the_doubt_for_the_next_write() {
    let fake = Fake::start().await;
    let (ssdp, ctrl) = connected_by_ssdp(&fake).await;
    bedroom_heard_at(&fake, &ssdp, &ctrl).await;

    fake.state.lock().unwrap().offline = true;
    let err = ctrl
        .command(Command::Volume(Volume::new(30)))
        .await
        .unwrap_err();
    assert!(matches!(err, ControlError::Device(_)), "{err}");
    fake.state.lock().unwrap().offline = false;
    let err = ctrl
        .command(Command::Volume(Volume::new(31)))
        .await
        .unwrap_err();
    assert!(matches!(err, ControlError::WrongDevice { .. }), "{err}");
    assert!(fake.writes().is_empty(), "{:?}", fake.writes());
    assert_eq!(ctrl.snapshot().connection, Connection::Searching);
}

/// The speaker connected moves (a new lease) and another takes its old
/// address before ten polls have failed. The newcomer is dropped as soon as
/// a poll gets an answer there again, and the speaker is reconnected where
/// discovery hears it now.
#[tokio::test]
async fn a_wiim_whose_address_was_taken_is_followed_to_where_it_is_now() {
    // Fake Room's address, until bedroom takes it.
    let old = Fake::start().await;
    // Where Fake Room (same name, same uuid) answers after its move.
    let new = Fake::start().await;
    let ssdp = SsdpResponder::start().await;
    ssdp.answer(vec![SsdpAnswer::renderer(&old)]);
    let ctrl = Controller::new(cfg(&ssdp));
    ctrl.discover_once().await;
    ctrl.tick().await;
    assert_eq!(connected_to(&ctrl), Some(Host::from(old.addr)));

    old.state.lock().unwrap().offline = true;
    ctrl.tick().await;
    old.identity("bedroom", BEDROOM_UUID);
    old.clear_log();
    old.state.lock().unwrap().offline = false;
    ssdp.answer(vec![SsdpAnswer::renderer(&old), SsdpAnswer::renderer(&new)]);
    ctrl.tick().await;
    assert_eq!(ctrl.snapshot().connection, Connection::Searching);

    ctrl.discover_once().await;
    ctrl.tick().await;
    assert_eq!(connected_to(&ctrl), Some(Host::from(new.addr)));
    assert_eq!(
        old.count("getPlayerStatusEx"),
        0,
        "bedroom was never polled"
    );
    assert!(old.writes().is_empty(), "{:?}", old.writes());
}

// ── Configured URLs ─────────────────────────────────────────────────────────

/// How old a configured URL's description gets before it is read again, in
/// the tests below.
const REREAD: Duration = Duration::from_secs(1);

/// Nothing searched: only `locations`, as `--media-server` gives them.
fn configured(locations: Vec<String>) -> Config {
    Config {
        discovery: Discovery::Off,
        ports: DevicePorts::Single,
        media_servers: locations,
        reread_after: REREAD,
        ..Config::default()
    }
}

/// A fake that is only a media server, "NAS".
async fn nas() -> Fake {
    let nas = Fake::start().await;
    let mut s = nas.state.lock().unwrap();
    s.renderer = false;
    s.library_udn = "uuid:nas".into();
    s.library_name = "NAS".into();
    drop(s);
    nas
}

/// The media servers listed, by id and name.
async fn servers_named(ctrl: &Controller) -> Vec<(String, String)> {
    ctrl.servers()
        .await
        .into_iter()
        .map(|s| (s.id.0, s.name))
        .collect()
}

fn named(id: &str, name: &str) -> (String, String) {
    (id.into(), name.into())
}

/// A configured URL has no USN to say who answers there, so its description
/// is read again once it is `reread_after` old, not every round: a rename
/// shows up without a restart, and so does another server at that URL. The
/// one it replaced is then kept only as long as SSDP would keep it.
#[tokio::test]
async fn a_configured_server_is_read_again_once_its_description_is_old() {
    let nas = nas().await;
    let ctrl = Controller::new(Config {
        // What only SSDP keeps goes at the end of the round that last saw it.
        seen_ttl: Duration::ZERO,
        ..configured(vec![nas.url("/media.xml")])
    });
    ctrl.discover_once().await;
    assert_eq!(servers_named(&ctrl).await, [named("uuid:nas", "NAS")]);
    assert_eq!(nas.description_gets("/media.xml"), 1);

    nas.state.lock().unwrap().library_name = "Big NAS".into();
    for _ in 0..3 {
        ctrl.discover_once().await;
    }
    assert_eq!(nas.description_gets("/media.xml"), 1, "not every round");
    assert_eq!(servers_named(&ctrl).await, [named("uuid:nas", "NAS")]);

    tokio::time::sleep(REREAD).await;
    let before = ctrl.snapshot().discovery;
    ctrl.discover_once().await;
    assert_eq!(nas.description_gets("/media.xml"), 2, "read again once old");
    assert_eq!(servers_named(&ctrl).await, [named("uuid:nas", "Big NAS")]);
    assert!(
        ctrl.snapshot().discovery > before,
        "the rename is announced"
    );

    // Someone else's server answers at that URL now.
    {
        let mut s = nas.state.lock().unwrap();
        s.library_udn = "uuid:other".into();
        s.library_name = "Other".into();
    }
    tokio::time::sleep(REREAD).await;
    ctrl.discover_once().await;
    assert_eq!(nas.description_gets("/media.xml"), 3);
    assert_eq!(
        servers_named(&ctrl).await,
        [named("uuid:other", "Other")],
        "the server it replaced is no longer configured"
    );
}

/// A configured WiiM and its library that don't answer when read again keep
/// what they said last: the server stays listed, and so does the WiiM,
/// which counts as seen. They are asked again after another
/// `reread_after`, not every round.
#[tokio::test]
async fn a_configured_device_that_fails_a_reread_keeps_its_entries() {
    let fake = Fake::start().await;
    let ctrl = Controller::new(Config {
        seen_ttl: REREAD,
        ..configured(vec![fake.url("/description.xml"), fake.url("/media.xml")])
    });
    ctrl.discover_once().await;
    let servers = ctrl.servers().await;
    assert_eq!(servers.len(), 1, "{servers:?}");
    let wiims = [("Fake Room".to_string(), Host::from(fake.addr))];
    assert_eq!(listed(&ctrl).await, wiims);

    {
        let mut s = fake.state.lock().unwrap();
        s.renderer = false;
        s.library = false;
    }
    tokio::time::sleep(REREAD).await;
    ctrl.discover_once().await;
    let gets = || {
        (
            fake.description_gets("/description.xml"),
            fake.description_gets("/media.xml"),
        )
    };
    assert_eq!(gets(), (2, 2), "both read again");
    assert_eq!(ctrl.servers().await, servers, "the server stays");
    assert_eq!(listed(&ctrl).await, wiims, "the WiiM stays");

    for _ in 0..3 {
        ctrl.discover_once().await;
    }
    assert_eq!(gets(), (2, 2), "not asked again every round");
    assert_eq!(ctrl.servers().await, servers);
    assert_eq!(listed(&ctrl).await, wiims);
}

/// A configured server that doesn't answer at start has nothing to keep: it
/// is asked again every round until it answers, as it always was.
#[tokio::test]
async fn a_configured_server_unreachable_at_start_is_asked_every_round_until_it_answers() {
    let nas = nas().await;
    nas.state.lock().unwrap().library = false;
    let ctrl = Controller::new(configured(vec![nas.url("/media.xml")]));
    ctrl.discover_once().await;
    ctrl.discover_once().await;
    assert_eq!(nas.description_gets("/media.xml"), 2, "asked every round");
    assert_eq!(servers_named(&ctrl).await, []);

    nas.state.lock().unwrap().library = true;
    ctrl.discover_once().await;
    assert_eq!(nas.description_gets("/media.xml"), 3);
    assert_eq!(servers_named(&ctrl).await, [named("uuid:nas", "NAS")]);
}

/// A `--media-server` URL that SSDP hears too has a USN after all. Another
/// device answering there under its own is read at once, not when the
/// configured description is next old enough; and when that is the
/// connected speaker's address, the next poll asks who is there.
#[tokio::test]
async fn a_configured_url_ssdp_also_hears_is_read_again_when_its_usn_changes() {
    let fake = Fake::start().await;
    fake.state.lock().unwrap().library = false;
    let ssdp = SsdpResponder::start().await;
    ssdp.answer(vec![SsdpAnswer::renderer(&fake)]);
    // Read again only on a new USN: the configured age is a long way off.
    let ctrl = Controller::new(Config {
        media_servers: vec![fake.url("/description.xml")],
        ..cfg(&ssdp)
    });
    ctrl.discover_once().await;
    ctrl.tick().await;
    assert_eq!(connected_to(&ctrl), Some(Host::from(fake.addr)));
    let gets = fake.description_gets("/description.xml");

    fake.identity("bedroom", BEDROOM_UUID);
    ssdp.answer(vec![SsdpAnswer::renderer(&fake)]);
    fake.clear_log();
    ctrl.discover_once().await;
    assert_eq!(
        fake.description_gets("/description.xml"),
        gets + 1,
        "a different USN at a configured URL is read again"
    );
    ctrl.tick().await;
    assert_eq!(ctrl.snapshot().connection, Connection::Searching);
    assert_eq!(
        listed(&ctrl).await,
        [("bedroom".into(), Host::from(fake.addr))]
    );
    assert_eq!(fake.count("getStatusEx"), 1, "it asked who was there");
    assert_eq!(
        fake.count("getPlayerStatusEx"),
        0,
        "bedroom was never polled"
    );
    assert!(fake.writes().is_empty(), "{:?}", fake.writes());
}

/// Heard by SSDP or not, a configured URL is still read again once its
/// description is old: a server renamed there shows up, though its USN
/// stayed the same.
#[tokio::test]
async fn a_configured_url_ssdp_also_hears_is_still_read_again_once_old() {
    let nas = nas().await;
    let ssdp = SsdpResponder::start().await;
    ssdp.answer(vec![SsdpAnswer::library(&nas)]);
    let ctrl = Controller::new(Config {
        media_servers: vec![nas.url("/media.xml")],
        reread_after: REREAD,
        ..cfg(&ssdp)
    });
    ctrl.discover_once().await;
    assert_eq!(servers_named(&ctrl).await, [named("uuid:nas", "NAS")]);
    assert_eq!(nas.description_gets("/media.xml"), 1);

    nas.state.lock().unwrap().library_name = "Big NAS".into();
    tokio::time::sleep(REREAD).await;
    ctrl.discover_once().await;
    assert_eq!(nas.description_gets("/media.xml"), 2, "read again once old");
    assert_eq!(servers_named(&ctrl).await, [named("uuid:nas", "Big NAS")]);
}

fn hit(a: &SsdpAnswer) -> SsdpHit {
    SsdpHit {
        location: a.location.clone(),
        st: a.st.clone(),
        usn: a.usn.clone(),
    }
}

/// Answers arrive more than once (every search is sent twice, and devices
/// repeat themselves): each is reported once.
#[tokio::test]
async fn ssdp_search_reports_each_answer_once() {
    let ssdp = SsdpResponder::start().await;
    let nas = SsdpAnswer {
        location: "http://127.0.0.1:9/nas.xml".into(),
        st: MEDIA_SERVER.into(),
        usn: format!("uuid:nas::{MEDIA_SERVER}"),
    };
    let usb = SsdpAnswer {
        location: "http://127.0.0.1:9/usb.xml".into(),
        st: MEDIA_SERVER.into(),
        usn: format!("uuid:usb::{MEDIA_SERVER}"),
    };
    ssdp.answer(vec![nas.clone(), nas.clone(), usb.clone()]);

    let mut hits = upnp::ssdp_search_at(ssdp.addr, &[MEDIA_SERVER], WAIT)
        .await
        .unwrap();
    hits.sort_by(|a, b| a.location.cmp(&b.location));
    assert_eq!(hits, [hit(&nas), hit(&usb)]);
}

/// SSDP is UDP and devices drop bursts: one that misses the first M-SEARCH
/// is still heard, because the search goes out again partway through.
#[tokio::test]
async fn a_device_that_misses_the_first_search_is_heard_on_the_second() {
    let ssdp = SsdpResponder::start().await;
    let nas = SsdpAnswer {
        location: "http://127.0.0.1:9/nas.xml".into(),
        st: MEDIA_SERVER.into(),
        usn: format!("uuid:nas::{MEDIA_SERVER}"),
    };
    ssdp.answer(vec![nas.clone()]);
    ssdp.miss(1);

    let hits = upnp::ssdp_search_at(ssdp.addr, &[MEDIA_SERVER], WAIT)
        .await
        .unwrap();
    assert_eq!(ssdp.searches(), [MEDIA_SERVER, MEDIA_SERVER], "asked twice");
    assert_eq!(hits, [hit(&nas)]);
}
