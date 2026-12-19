//! Playlists over the real thing: the SQLite store (every change, what it
//! refuses, a restart, files that vanish and come back), the HTTP API's
//! statuses and Origin rule, the Playlists folder in the ContentDirectory,
//! and the play queue a playlist makes (duplicates included).
//!
//! Hermetic: 127.0.0.1 only, no SSDP, audio made in memory, and the only
//! "WiiM" is the fake.

mod common;

use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use common::Fake;
use common::audio::{bandcamp, flac, jpeg};
use common::scratch::Scratch;
use common::served::{self, Options, Served};
use nems::Config;
use nems::library::METADATA_DB;
use nems::mediaserver::LocalServer;
use nems::model::{
    BrowseEntry, DeviceSelector, EntryId, ObjectId, PlaylistId, PlaylistName, ServerId,
};
use nems::playlists::{self, Load, PlaylistError};
use nems::upnp;
use nems::wiim::urlencode;
use reqwest::header::CONTENT_TYPE;
use reqwest::{Method, StatusCode};
use serde_json::{Value, json};

const UDN: &str = "uuid:00000000-0000-4000-8000-0000000000ab";

/// Two albums written straight into the library, each with a cover:
/// `A/One` (Uno, Dos, Tres) and `B/Two` (Eins, Zwei). Track n of an album
/// is 10 + n seconds long.
fn fill(lib: &Path) {
    let album = |artist: &str, title: &str, tracks: &[&str]| {
        let dir = lib.join(artist).join(title);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("cover.jpg"), jpeg()).unwrap();
        for (i, t) in tracks.iter().enumerate() {
            let n = (i + 1).to_string();
            let tags = [
                ("TITLE", *t),
                ("ARTIST", artist),
                ("ALBUMARTIST", artist),
                ("ALBUM", title),
                ("TRACKNUMBER", n.as_str()),
            ];
            let file = dir.join(format!("{:02} {t}.flac", i + 1));
            std::fs::write(file, flac(&tags, 11 + i as u64, None)).unwrap();
        }
    };
    album("A", "One", &["Uno", "Dos", "Tres"]);
    album("B", "Two", &["Eins", "Zwei"]);
}

fn options() -> Options {
    Options {
        udn: UDN,
        ..Options::default()
    }
}

/// The local server, before anything is read.
fn unloaded(dir: &Path, port: u16) -> LocalServer {
    options().unloaded(dir, port)
}

/// The local server as `nems serve` starts it: playlists loaded, then
/// scanned.
fn local_server(dir: &Path, port: u16) -> Arc<LocalServer> {
    options().local_server(dir, port)
}

/// The id of the child of `parent` titled `title`.
fn child(local: &LocalServer, parent: &str, title: &str) -> ObjectId {
    local
        .browse(&ObjectId(parent.into()))
        .unwrap()
        .into_iter()
        .find(|e| e.title() == title)
        .unwrap_or_else(|| panic!("no {title:?} in {parent}"))
        .id()
        .clone()
}

/// What the store holds for `id`, as (entry, title, available) rows.
fn rows(local: &LocalServer, id: PlaylistId) -> Vec<(EntryId, String, bool)> {
    local
        .playlist(id)
        .unwrap()
        .entries
        .into_iter()
        .map(|e| (e.entry, e.title, e.available))
        .collect()
}

fn titles(local: &LocalServer, id: PlaylistId) -> Vec<String> {
    rows(local, id).into_iter().map(|(_, t, _)| t).collect()
}

fn name(s: &str) -> PlaylistName {
    PlaylistName::new(s).unwrap()
}

// ── The store ────────────────────────────────────────────────────────────────

#[test]
fn every_change_lands_in_order_and_refusals_change_nothing() {
    let tmp = Scratch::new("pl", "store");
    fill(&tmp.lib());
    let local = local_server(&tmp.lib(), 1);
    let lib = &local.library;
    assert!(
        !tmp.lib().join(METADATA_DB).exists(),
        "no playlists yet, no database"
    );
    let one = child(&local, "albums", "One");
    let two = child(&local, "albums", "Two");
    let dos = child(&local, one.0.as_str(), "Dos");

    // Created with one track, then an album appended in its order.
    let mix = playlists::create(lib, &name("Mix"), std::slice::from_ref(&dos)).unwrap();
    assert!(tmp.lib().join(METADATA_DB).is_file());
    assert_eq!(titles(&local, mix), ["Dos"]);
    playlists::add(lib, mix, std::slice::from_ref(&two)).unwrap();
    assert_eq!(titles(&local, mix), ["Dos", "Eins", "Zwei"]);

    // The same track again is a row of its own.
    playlists::add(lib, mix, std::slice::from_ref(&dos)).unwrap();
    let r = rows(&local, mix);
    assert_eq!(titles(&local, mix), ["Dos", "Eins", "Zwei", "Dos"]);
    assert_ne!(r[0].0, r[3].0, "two entries, one track");
    assert!(r.iter().all(|(_, _, available)| *available));

    // Containers of every kind: an artist (its albums' tracks), a folder,
    // another playlist (its entries, in its order).
    let artist_a = child(&local, "artists", "A");
    let other = playlists::create(lib, &name("Other"), &[artist_a]).unwrap();
    assert_eq!(titles(&local, other), ["Uno", "Dos", "Tres"]);
    playlists::add(lib, other, &[ObjectId(format!("playlists${mix}"))]).unwrap();
    assert_eq!(
        titles(&local, other),
        ["Uno", "Dos", "Tres", "Dos", "Eins", "Zwei", "Dos"]
    );
    let everything = playlists::create(lib, &name("All"), &[ObjectId::root()]).unwrap();
    assert_eq!(
        titles(&local, everything).len(),
        5,
        "the root is the library once"
    );

    // An id that names nothing fails the lot, before anything is added.
    let before = rows(&local, mix);
    for bad in ["albums$0000000000000000", "nope", "playlists$999", ""] {
        let e = playlists::add(lib, mix, &[two.clone(), ObjectId(bad.into())]).unwrap_err();
        assert!(
            matches!(&e, PlaylistError::NoSuchObject(id) if id.0 == bad),
            "{bad:?}: {e:?}"
        );
    }
    assert_eq!(rows(&local, mix), before);
    let e = playlists::create(lib, &name("Nope"), &[ObjectId("nope".into())]).unwrap_err();
    assert!(matches!(e, PlaylistError::NoSuchObject(_)), "{e:?}");
    assert_eq!(local.playlists().playlists.len(), 3, "and no playlist made");

    // Reorder: the new order, and whatever is left out goes.
    let ids: Vec<EntryId> = before.iter().map(|(e, _, _)| *e).collect();
    playlists::reorder(lib, mix, &[ids[3], ids[1], ids[0]]).unwrap();
    assert_eq!(titles(&local, mix), ["Dos", "Eins", "Dos"]);
    let kept: Vec<EntryId> = rows(&local, mix).iter().map(|(e, _, _)| *e).collect();
    assert_eq!(kept, [ids[3], ids[1], ids[0]], "entries keep their ids");
    // An entry that isn't there, or one listed twice: nothing changes.
    let e = playlists::reorder(lib, mix, &[ids[3], ids[2]]).unwrap_err();
    assert!(
        matches!(e, PlaylistError::UnknownEntry(x) if x == ids[2]),
        "{e:?}"
    );
    let e = playlists::reorder(lib, mix, &[ids[3], ids[3], ids[1]]).unwrap_err();
    assert!(
        matches!(e, PlaylistError::DuplicateEntry(x) if x == ids[3]),
        "{e:?}"
    );
    let foreign = rows(&local, other)[0].0;
    let e = playlists::reorder(lib, mix, &[foreign]).unwrap_err();
    assert!(matches!(e, PlaylistError::UnknownEntry(_)), "{e:?}");
    assert_eq!(titles(&local, mix), ["Dos", "Eins", "Dos"]);
    // Everything left out: an empty playlist, still there.
    playlists::reorder(lib, other, &[]).unwrap();
    assert!(rows(&local, other).is_empty());

    // Rename, then delete.
    playlists::rename(lib, mix, &name("Renamed")).unwrap();
    assert_eq!(
        local.playlist(mix).unwrap().summary.name.as_str(),
        "Renamed"
    );
    playlists::delete(lib, everything).unwrap();
    assert!(local.playlist(everything).is_none());
    for e in [
        playlists::delete(lib, everything).unwrap_err(),
        playlists::rename(lib, everything, &name("x")).unwrap_err(),
        playlists::add(lib, everything, std::slice::from_ref(&dos)).unwrap_err(),
        playlists::reorder(lib, everything, &[]).unwrap_err(),
    ] {
        assert!(
            matches!(e, PlaylistError::NoSuchPlaylist(id) if id == everything),
            "{e:?}"
        );
    }
    // Bounded: no playlist grows past MAX_ENTRIES, however it's asked.
    let whole = vec![ObjectId::root(); playlists::MAX_ENTRIES / 5 + 1];
    let e = playlists::create(lib, &name("Huge"), &whole).unwrap_err();
    assert!(matches!(e, PlaylistError::TooMany), "{e:?}");
    let e = playlists::add(lib, mix, &whole[1..]).unwrap_err();
    assert!(matches!(e, PlaylistError::TooMany), "{e:?}");
    assert_eq!(titles(&local, mix).len(), 3, "nothing added");

    // A deleted playlist's id is never handed out again.
    let next = playlists::create(lib, &name("Next"), &[]).unwrap();
    assert!(next > everything, "{next} after {everything}");

    // Names: two playlists may share one; the list is in name order.
    playlists::create(lib, &name("renamed"), &[]).unwrap();
    let names: Vec<String> = local
        .playlists()
        .playlists
        .iter()
        .map(|p| p.name.to_string())
        .collect();
    assert_eq!(names, ["Next", "Other", "Renamed", "renamed"]);
}

#[test]
fn playlists_survive_rescans_and_restarts() {
    let tmp = Scratch::new("pl", "restart");
    fill(&tmp.lib());
    let (mix, before, update_id) = {
        let local = local_server(&tmp.lib(), 1);
        let one = child(&local, "albums", "One");
        let two = child(&local, "albums", "Two");
        let mix = playlists::create(&local.library, &name("Mix"), &[two, one]).unwrap();
        playlists::create(&local.library, &name("Empty"), &[]).unwrap();
        // A rescan that finds a new album neither loses nor reorders them.
        let three = tmp.lib().join("C/Three");
        std::fs::create_dir_all(&three).unwrap();
        std::fs::write(
            three.join("01 Drei.flac"),
            flac(
                &[("TITLE", "Drei"), ("ARTIST", "C"), ("ALBUM", "Three")],
                1,
                None,
            ),
        )
        .unwrap();
        assert!(local.library.rescan().changed);
        assert_eq!(local.info().albums, 3);
        let before = local.playlist(mix).unwrap();
        assert_eq!(
            before
                .entries
                .iter()
                .map(|e| e.title.as_str())
                .collect::<Vec<_>>(),
            ["Eins", "Zwei", "Uno", "Dos", "Tres"]
        );
        (mix, before, local.library.system_update_id())
    };

    // A new process: the same playlists, entries and ids.
    let local = local_server(&tmp.lib(), 1);
    assert_eq!(local.playlist(mix).unwrap(), before);
    let names: Vec<String> = local
        .playlists()
        .playlists
        .iter()
        .map(|p| p.name.to_string())
        .collect();
    assert_eq!(names, ["Empty", "Mix"]);
    assert_eq!(
        local.library.system_update_id(),
        update_id,
        "an unchanged library and its playlists keep their id"
    );
    assert_eq!(
        playlists::load(&local.library).unwrap(),
        Load::Loaded { playlists: 2 }
    );
}

#[test]
fn an_entry_whose_file_goes_is_unavailable_until_it_returns() {
    let tmp = Scratch::new("pl", "vanish");
    fill(&tmp.lib());
    let local = local_server(&tmp.lib(), 1);
    let one = child(&local, "albums", "One");
    let mix = playlists::create(&local.library, &name("Mix"), &[one]).unwrap();
    let full = local.playlist(mix).unwrap();
    assert_eq!(full.summary.duration_ms, 11_000 + 12_000 + 13_000);
    let dos = full.entries[1].clone();
    assert!(dos.available && dos.art_url.is_some());
    let playlist_id = format!("playlists${mix}");

    let file = tmp.lib().join("A/One/02 Dos.flac");
    let aside = tmp.path().join("02 Dos.flac");
    std::fs::rename(&file, &aside).unwrap();
    local.library.rescan();

    let p = local.playlist(mix).unwrap();
    assert_eq!(p.summary.tracks, 3, "still listed");
    assert_eq!(p.summary.duration_ms, 36_000, "with its length as it was");
    let gone = &p.entries[1];
    assert_eq!(
        (
            gone.entry,
            gone.title.as_str(),
            gone.artist.as_deref(),
            gone.album.as_deref(),
            gone.duration_ms,
            gone.art_url.as_deref(),
            gone.available,
        ),
        (
            dos.entry,
            "Dos",
            Some("A"),
            Some("One"),
            Some(12_000),
            None,
            false
        )
    );
    // Browsing and playing skip it.
    let kids = local.browse(&ObjectId(playlist_id.clone())).unwrap();
    let kid_ids: Vec<&str> = kids.iter().map(|k| k.id().0.as_str()).collect();
    assert_eq!(
        kid_ids,
        [
            p.entries[0].object_id.0.as_str(),
            p.entries[2].object_id.0.as_str()
        ]
    );
    assert!(local.browse(&dos.object_id).is_err());
    let q = local
        .queue(&ObjectId(playlist_id.clone()), "http://127.0.0.1:1")
        .unwrap();
    assert_eq!(q.tracks.len(), 2);
    assert!(local.queue(&dos.object_id, "http://127.0.0.1:1").is_err());

    // Back where it was: the same entry, available again.
    std::fs::rename(&aside, &file).unwrap();
    local.library.rescan();
    let back = local.playlist(mix).unwrap();
    assert_eq!(back.entries[1], dos);
    assert_eq!(local.browse(&ObjectId(playlist_id)).unwrap().len(), 3);
}

#[test]
fn the_database_and_its_neighbours_are_never_music() {
    let tmp = Scratch::new("pl", "reserved");
    fill(&tmp.lib());
    let local = local_server(&tmp.lib(), 1);
    let two = child(&local, "albums", "Two");
    let mix = playlists::create(&local.library, &name("Mix"), std::slice::from_ref(&two)).unwrap();
    // Directories squatting on the names SQLite keeps beside the database,
    // with music in them (in any case): none of it is indexed.
    let squatters = ["nems-metadata.db-journal", "NEMS-METADATA.DB-WAL"];
    for dir in squatters {
        let album = tmp.lib().join(dir).join("Album");
        std::fs::create_dir_all(&album).unwrap();
        std::fs::write(
            album.join("01 x.flac"),
            flac(&[("TITLE", "x"), ("ALBUM", "Album")], 1, None),
        )
        .unwrap();
    }
    local.library.rescan();
    let info = local.info();
    assert_eq!((info.albums, info.tracks), (2, 5));
    // A journal-named directory is in SQLite's way: gone, the next change
    // works.
    for dir in squatters {
        std::fs::remove_dir_all(tmp.lib().join(dir)).unwrap();
    }
    playlists::add(&local.library, mix, &[two]).unwrap();
    assert_eq!(local.playlists().playlists[0].tracks, 4);
    assert_eq!(local.info().tracks, 5);
}

#[test]
fn a_second_nems_on_the_library_sees_the_others_changes() {
    let tmp = Scratch::new("pl", "two");
    fill(&tmp.lib());
    let a = local_server(&tmp.lib(), 1);
    let one = child(&a, "albums", "One");
    let first = playlists::create(&a.library, &name("From A"), &[]).unwrap();
    // B opened the database when it started; A changes it after.
    let b = local_server(&tmp.lib(), 2);
    let from_a = playlists::create(&a.library, &name("Later from A"), &[]).unwrap();
    playlists::delete(&a.library, first).unwrap();
    // B's next read, and B's next change, see that.
    let names: Vec<String> = b
        .playlists()
        .playlists
        .iter()
        .map(|p| p.name.to_string())
        .collect();
    assert_eq!(names, ["Later from A"]);
    playlists::add(&b.library, from_a, std::slice::from_ref(&one)).unwrap();
    let mine = playlists::create(
        &b.library,
        &name("From B"),
        &[ObjectId(format!("playlists${from_a}"))],
    )
    .unwrap();
    assert_eq!(titles(&b, mine), ["Uno", "Dos", "Tres"]);
    // And A sees B's.
    playlists::add(&a.library, mine, &[ObjectId(format!("playlists${from_a}"))]).unwrap();
    assert_eq!(
        titles(&a, mine),
        ["Uno", "Dos", "Tres", "Uno", "Dos", "Tres"]
    );
    assert_eq!(a.read_playlist(from_a), b.read_playlist(from_a));
}

#[test]
fn a_request_about_a_playlist_makes_no_database() {
    let tmp = Scratch::new("pl", "nodb");
    fill(&tmp.lib());
    let local = local_server(&tmp.lib(), 1);
    let id: PlaylistId = "1".parse().unwrap();
    for e in [
        playlists::rename(&local.library, id, &name("x")).unwrap_err(),
        playlists::delete(&local.library, id).unwrap_err(),
        playlists::add(&local.library, id, &[ObjectId::root()]).unwrap_err(),
        playlists::reorder(&local.library, id, &[]).unwrap_err(),
    ] {
        assert!(matches!(e, PlaylistError::NoSuchPlaylist(_)), "{e:?}");
    }
    assert!(local.read_playlist(id).is_none());
    assert!(local.playlists().playlists.is_empty());
    assert!(!tmp.lib().join(METADATA_DB).exists());
}

#[test]
fn a_database_this_process_cannot_write_is_unavailable_not_a_failure() {
    use std::os::unix::fs::PermissionsExt;
    let tmp = Scratch::new("pl", "rodb");
    fill(&tmp.lib());
    let db = tmp.lib().join(METADATA_DB);
    {
        let local = local_server(&tmp.lib(), 1);
        playlists::create(&local.library, &name("Theirs"), &[]).unwrap();
    }
    // Made by another user, say: the library is ours, the file isn't.
    std::fs::set_permissions(&db, std::fs::Permissions::from_mode(0o444)).unwrap();
    let local = unloaded(&tmp.lib(), 1);
    let loaded = playlists::load(&local.library);
    local.library.rescan();
    let made = playlists::create(&local.library, &name("Mine"), &[]);
    let list = local.playlists();
    std::fs::set_permissions(&db, std::fs::Permissions::from_mode(0o644)).unwrap();
    if made.is_ok() {
        eprintln!("running as root: permissions don't bind, skipping");
        return;
    }
    assert!(
        matches!(&loaded, Err(PlaylistError::Unavailable(_))),
        "{loaded:?}"
    );
    let e = made.unwrap_err();
    assert!(
        matches!(&e, PlaylistError::Unavailable(why) if why.contains("read-only")),
        "{e:?}"
    );
    assert!(e.is_unavailable());
    assert!(!list.writable);
}

// ── Over HTTP ────────────────────────────────────────────────────────────────

async fn serve_with(dir: &Path, cfg: Config) -> Served {
    served::serve(
        dir,
        Options {
            config: cfg,
            ..options()
        },
    )
    .await
}

async fn serve(dir: &Path) -> Served {
    serve_with(dir, Config::default()).await
}

impl Served {
    async fn get(&self, path: &str) -> (StatusCode, Value) {
        self.call(Method::GET, path, None, None).await
    }

    async fn send(&self, method: Method, path: &str, body: Value) -> (StatusCode, Value) {
        self.call(method, path, Some(body), None).await
    }
}

fn error_of(v: &Value) -> &str {
    v["error"]
        .as_str()
        .unwrap_or_else(|| panic!("no error in {v}"))
}

fn entry_ids(p: &Value) -> Vec<i64> {
    p["entries"]
        .as_array()
        .unwrap()
        .iter()
        .map(|e| e["entry"].as_i64().unwrap())
        .collect()
}

fn entry_titles(p: &Value) -> Vec<String> {
    p["entries"]
        .as_array()
        .unwrap()
        .iter()
        .map(|e| e["title"].as_str().unwrap().to_string())
        .collect()
}

#[tokio::test]
async fn the_api_answers_as_the_contract_says() {
    let tmp = Scratch::new("pl", "api");
    fill(&tmp.lib());
    let s = serve(&tmp.lib()).await;
    let one = child(&s.local, "albums", "One").0;
    let two = child(&s.local, "albums", "Two").0;
    let uno = child(&s.local, &one, "Uno").0;

    let (status, v) = s.get("/api/playlists").await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(v, json!({"writable": true, "playlists": []}));

    // Create: 201 and the playlist, shape for shape.
    let id_before = s.system_update_id().await;
    let (status, p) = s
        .send(
            Method::POST,
            "/api/playlists",
            json!({"name": "  Road\ttrip ", "ids": [uno, two]}),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED, "{p}");
    let id = p["id"].as_i64().unwrap();
    let path = format!("/api/playlists/{id}");
    assert_eq!(p["name"], "Roadtrip");
    assert_eq!(p["tracks"], 3);
    assert_eq!(p["duration_ms"], 11_000 + 11_000 + 12_000);
    assert!(p["updated_at"].as_u64().unwrap() > 1_700_000_000);
    assert_eq!(p["server"], UDN);
    assert_eq!(p["object_id"], format!("playlists${id}"));
    let first = &p["entries"][0];
    let entry = first["entry"].as_i64().unwrap();
    assert_eq!(
        first,
        &json!({"entry": entry, "object_id": format!("playlists${id}${entry}"),
            "title": "Uno", "artist": "A", "album": "One", "duration_ms": 11000,
            "art_url": first["art_url"], "available": true})
    );
    assert!(
        first["art_url"]
            .as_str()
            .unwrap()
            .starts_with("/media/art/")
    );
    assert_ne!(
        s.system_update_id().await,
        id_before,
        "a change moves SystemUpdateID"
    );

    // Without ids: empty. Names are checked; duplicates are fine.
    let (status, empty) = s
        .send(Method::POST, "/api/playlists", json!({"name": "Roadtrip"}))
        .await;
    assert_eq!(status, StatusCode::CREATED, "{empty}");
    assert_eq!(empty["entries"], json!([]));
    for bad in [json!({"name": " \t "}), json!({"name": "x".repeat(201)})] {
        let (status, v) = s.send(Method::POST, "/api/playlists", bad).await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{v}");
        error_of(&v);
    }
    let (status, v) = s
        .send(
            Method::POST,
            "/api/playlists",
            json!({"name": "x", "ids": ["nope"]}),
        )
        .await;
    assert_eq!(status, StatusCode::NOT_FOUND, "{v}");
    assert!(error_of(&v).contains("nope"), "{v}");
    let whole = vec!["0"; playlists::MAX_ENTRIES / 5 + 1];
    let (status, v) = s
        .send(
            Method::POST,
            "/api/playlists",
            json!({"name": "x", "ids": whole}),
        )
        .await;
    assert_eq!(status, StatusCode::PAYLOAD_TOO_LARGE, "{v}");
    let (_, list) = s.get("/api/playlists").await;
    assert_eq!(
        list["playlists"].as_array().unwrap().len(),
        2,
        "nothing made"
    );
    assert!(list["playlists"][0].get("entries").is_none(), "summaries");

    // Read one; 404 for anything else.
    let (status, got) = s.get(&path).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(got, p);
    for missing in [
        "/api/playlists/9999",
        "/api/playlists/abc",
        "/api/playlists/0",
    ] {
        let (status, v) = s.get(missing).await;
        assert_eq!(status, StatusCode::NOT_FOUND, "{missing}");
        error_of(&v);
    }

    // Rename.
    let (status, renamed) = s
        .send(Method::PATCH, &path, json!({"name": "Night drive"}))
        .await;
    assert_eq!(status, StatusCode::OK, "{renamed}");
    assert_eq!(renamed["name"], "Night drive");
    assert_eq!(renamed["entries"], p["entries"]);
    let (status, _) = s.send(Method::PATCH, &path, json!({"name": ""})).await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
    let (status, _) = s
        .send(Method::PATCH, "/api/playlists/9999", json!({"name": "x"}))
        .await;
    assert_eq!(status, StatusCode::NOT_FOUND);

    // Append: a track (again: a second row) and a container.
    let entries = format!("{path}/entries");
    let (status, added) = s
        .send(Method::POST, &entries, json!({"ids": [uno, one]}))
        .await;
    assert_eq!(status, StatusCode::OK, "{added}");
    assert_eq!(
        entry_titles(&added),
        ["Uno", "Eins", "Zwei", "Uno", "Uno", "Dos", "Tres"]
    );
    let (status, v) = s
        .send(
            Method::POST,
            &entries,
            json!({"ids": [uno, "albums$0000000000000000"]}),
        )
        .await;
    assert_eq!(status, StatusCode::NOT_FOUND, "{v}");
    assert_eq!(
        entry_titles(&s.get(&path).await.1).len(),
        7,
        "nothing added"
    );
    let (status, _) = s
        .send(
            Method::POST,
            "/api/playlists/9999/entries",
            json!({"ids": [uno]}),
        )
        .await;
    assert_eq!(status, StatusCode::NOT_FOUND);

    // Reorder and remove in one go.
    let ids = entry_ids(&added);
    let order = [ids[6], ids[0], ids[3]];
    let (status, reordered) = s
        .send(Method::PUT, &entries, json!({"entries": order}))
        .await;
    assert_eq!(status, StatusCode::OK, "{reordered}");
    assert_eq!(entry_ids(&reordered), order);
    assert_eq!(entry_titles(&reordered), ["Tres", "Uno", "Uno"]);
    for bad in [
        json!({"entries": [ids[6], ids[1]]}),
        json!({"entries": [ids[6], ids[6]]}),
        json!({"entries": [999_999]}),
        json!({"entries": [0]}),
    ] {
        let (status, v) = s.send(Method::PUT, &entries, bad.clone()).await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{bad}: {v}");
        error_of(&v);
    }
    assert_eq!(entry_ids(&s.get(&path).await.1), order, "nothing changed");

    // Bodies that aren't one.
    let r = s
        .http
        .post(format!("{}/api/playlists", s.base))
        .body(r#"{"name": "x"}"#)
        .send()
        .await
        .unwrap();
    assert_eq!(
        r.status(),
        StatusCode::UNSUPPORTED_MEDIA_TYPE,
        "no JSON type"
    );
    let r = s
        .http
        .post(format!("{}/api/playlists", s.base))
        .header(CONTENT_TYPE, "application/json")
        .body("{")
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), StatusCode::BAD_REQUEST);

    // Name order, case-insensitively.
    for n in ["b-side", "A-side"] {
        s.send(Method::POST, "/api/playlists", json!({"name": n}))
            .await;
    }
    let (_, list) = s.get("/api/playlists").await;
    let names: Vec<&str> = list["playlists"]
        .as_array()
        .unwrap()
        .iter()
        .map(|p| p["name"].as_str().unwrap())
        .collect();
    assert_eq!(names, ["A-side", "b-side", "Night drive", "Roadtrip"]);
    let night = &list["playlists"][2];
    assert_eq!(night["tracks"], 3);
    assert_eq!(night["object_id"], format!("playlists${id}"));

    // Delete: 204, then it's gone.
    let (status, v) = s.call(Method::DELETE, &path, None, None).await;
    assert_eq!(status, StatusCode::NO_CONTENT);
    assert_eq!(v, Value::Null);
    assert_eq!(s.get(&path).await.0, StatusCode::NOT_FOUND);
    assert_eq!(
        s.call(Method::DELETE, &path, None, None).await.0,
        StatusCode::NOT_FOUND
    );
}

#[tokio::test]
async fn changes_come_only_from_our_own_page() {
    let tmp = Scratch::new("pl", "origin");
    fill(&tmp.lib());
    let s = serve(&tmp.lib()).await;
    let two = child(&s.local, "albums", "Two").0;
    let (_, p) = s
        .send(Method::POST, "/api/playlists", json!({"name": "Mine"}))
        .await;
    let path = format!("/api/playlists/{}", p["id"]);
    let entries = format!("{path}/entries");
    let evil = Some("http://evil.example");

    let refused = [
        (
            Method::POST,
            "/api/playlists".to_string(),
            Some(json!({"name": "x"})),
        ),
        (Method::PATCH, path.clone(), Some(json!({"name": "pwned"}))),
        (Method::POST, entries.clone(), Some(json!({"ids": [two]}))),
        (Method::PUT, entries.clone(), Some(json!({"entries": []}))),
        (Method::DELETE, path.clone(), None),
    ];
    for (method, at, body) in refused {
        let (status, v) = s.call(method.clone(), &at, body, evil).await;
        assert_eq!(status, StatusCode::FORBIDDEN, "{method} {at}: {v}");
        assert!(error_of(&v).contains("evil.example"), "{v}");
    }
    let (_, list) = s.get("/api/playlists").await;
    assert_eq!(list["playlists"].as_array().unwrap().len(), 1);
    assert_eq!(list["playlists"][0]["name"], "Mine");
    assert_eq!(list["playlists"][0]["tracks"], 0);

    // Reads are anyone's; our own page may change things.
    let (status, _) = s.call(Method::GET, &path, None, evil).await;
    assert_eq!(status, StatusCode::OK);
    let own = s.base.clone();
    let (status, v) = s
        .call(
            Method::POST,
            &entries,
            Some(json!({"ids": [two]})),
            Some(&own),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{v}");
    assert_eq!(v["tracks"], 2);
}

#[tokio::test]
async fn a_read_only_library_has_no_playlists() {
    use std::os::unix::fs::PermissionsExt;
    let tmp = Scratch::new("pl", "ro");
    let lib = tmp.lib();
    fill(&lib);
    // A database from when it was writable: still not opened.
    {
        let local = local_server(&lib, 1);
        playlists::create(&local.library, &name("Old"), &[]).unwrap();
    }
    // As a host directory owned by someone else is: all of it.
    let mode = |m: u32| {
        for d in [lib.join(".incoming"), lib.clone()] {
            std::fs::set_permissions(d, std::fs::Permissions::from_mode(m)).unwrap();
        }
    };
    mode(0o555);
    let s = serve(&lib).await;
    let (list_status, list) = s.get("/api/playlists").await;
    let (create_status, made) = s
        .send(Method::POST, "/api/playlists", json!({"name": "New"}))
        .await;
    let kids = s.browse("playlists").await;
    mode(0o755);
    if create_status == StatusCode::CREATED {
        eprintln!("running as root: permissions don't bind, skipping");
        return;
    }
    assert_eq!(list_status, StatusCode::OK);
    assert_eq!(list, json!({"writable": false, "playlists": []}));
    assert_eq!(create_status, StatusCode::SERVICE_UNAVAILABLE, "{made}");
    assert!(error_of(&made).contains("not writable by uid"), "{made}");
    assert!(kids.is_empty(), "the folder is there, and empty");
    assert_eq!(s.browse("tracks").await.len(), 5, "browsing still works");
}

#[tokio::test]
async fn the_content_directory_has_a_playlists_folder() {
    let tmp = Scratch::new("pl", "cds");
    fill(&tmp.lib());
    let s = serve(&tmp.lib()).await;
    let one = child(&s.local, "albums", "One").0;
    let dos = child(&s.local, &one, "Dos").0;
    let (_, p) = s
        .send(
            Method::POST,
            "/api/playlists",
            json!({"name": "Dos & more", "ids": [dos, one]}),
        )
        .await;
    let id = p["id"].as_i64().unwrap();
    let pid = format!("playlists${id}");
    let ids = entry_ids(&p);

    // Over SOAP, through our own UPnP client: the fifth root folder.
    let http = &s.http;
    let desc = upnp::fetch_description(http, &format!("{}/upnp/device.xml", s.base))
        .await
        .unwrap();
    let cd = desc.service(upnp::CONTENT_DIRECTORY).unwrap().clone();
    let root = upnp::browse_children(http, &cd, &ObjectId::root())
        .await
        .unwrap();
    let folder = root.last().unwrap();
    assert_eq!(
        (folder.meta.title.as_str(), folder.meta.id.0.as_str()),
        ("Playlists", "playlists")
    );
    let lists = upnp::browse_children(http, &cd, &folder.meta.id)
        .await
        .unwrap();
    assert_eq!(lists.len(), 1);
    assert_eq!(lists[0].meta.title, "Dos & more");
    assert_eq!(lists[0].meta.id.0, pid);
    assert_eq!(lists[0].meta.parent_id.0, "playlists");
    assert_eq!(lists[0].meta.class, nems::model::UpnpClass::Playlist);
    let items = upnp::browse_children(http, &cd, &lists[0].meta.id)
        .await
        .unwrap();
    let tracks: Vec<upnp::Track> = items.into_iter().filter_map(|o| o.into_track()).collect();
    let got: Vec<(String, String, String)> = tracks
        .iter()
        .map(|t| {
            (
                t.meta.id.0.clone(),
                t.meta.parent_id.0.clone(),
                t.meta.title.clone(),
            )
        })
        .collect();
    let want: Vec<(String, String, String)> = ids
        .iter()
        .zip(["Dos", "Uno", "Dos", "Tres"])
        .map(|(e, t)| (format!("{pid}${e}"), pid.clone(), t.to_string()))
        .collect();
    assert_eq!(got, want);
    assert_eq!(tracks[0].res.url, tracks[2].res.url, "one track, twice");
    let media = http.get(&tracks[0].res.url).send().await.unwrap();
    assert_eq!(media.status(), StatusCode::OK);
    let one_item = upnp::browse_metadata(http, &cd, &tracks[2].meta.id)
        .await
        .unwrap();
    assert_eq!(one_item.meta.parent_id.0, pid);

    // The raw DIDL: a playlistContainer with its count.
    let browse = |id: &str, flag: &str| {
        format!(
            "<ObjectID>{id}</ObjectID><BrowseFlag>{flag}</BrowseFlag><Filter>*</Filter>\
             <StartingIndex>0</StartingIndex><RequestedCount>0</RequestedCount><SortCriteria></SortCriteria>"
        )
    };
    let (status, body) = s.soap("Browse", &browse(&pid, "BrowseMetadata")).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert!(
        body.contains("object.container.playlistContainer")
            && body.contains("childCount=&quot;4&quot;"),
        "{body}"
    );
    let (status, body) = s
        .soap(
            "Browse",
            &browse(&format!("{pid}$999999"), "BrowseMetadata"),
        )
        .await;
    assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR);
    assert!(body.contains("<errorCode>701</errorCode>"), "{body}");

    // The web API's browse sees the same tree.
    let kids = s.browse("playlists").await;
    assert_eq!(kids.len(), 1);
    assert_eq!(kids[0]["class"], "playlist");
    assert_eq!(kids[0]["child_count"], 4);
    let entries = s.browse(&pid).await;
    assert_eq!(entries.len(), 4);
    assert_eq!(entries[1]["id"], format!("{pid}${}", ids[1]));
    assert_eq!(entries[1]["playable"], true);

    // Every change moves SystemUpdateID; a rescan that finds nothing new
    // leaves it alone.
    let before = s.system_update_id().await;
    s.send(
        Method::PATCH,
        &format!("/api/playlists/{id}"),
        json!({"name": "Renamed"}),
    )
    .await;
    let renamed = s.system_update_id().await;
    assert_ne!(renamed, before);
    let (status, _) = s
        .call(Method::POST, "/api/library/rescan", None, None)
        .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(s.system_update_id().await, renamed);
    assert_eq!(s.browse("playlists").await[0]["title"], "Renamed");
}

#[tokio::test]
async fn subscribers_hear_of_playlist_changes() {
    use axum::{Router, extract::State, http::HeaderMap, routing::any};
    let tmp = Scratch::new("pl", "gena");
    fill(&tmp.lib());
    let s = serve(&tmp.lib()).await;
    tokio::spawn(nems::mediaserver::gena::run(s.local.clone()));
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<String>();
    let sink = Router::new()
        .route(
            "/ev",
            any(
                |State(tx): State<tokio::sync::mpsc::UnboundedSender<String>>,
                 _: HeaderMap,
                 body: String| async move {
                    let _ = tx.send(body);
                },
            ),
        )
        .with_state(tx);
    let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let sink_addr = l.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(l, sink).await.unwrap() });
    let r = s
        .http
        .request(
            Method::from_bytes(b"SUBSCRIBE").unwrap(),
            format!("{}/upnp/event/cd", s.base),
        )
        .header("CALLBACK", format!("<http://{sink_addr}/ev>"))
        .header("NT", "upnp:event")
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), StatusCode::OK);
    tokio::time::timeout(Duration::from_secs(5), rx.recv())
        .await
        .expect("the initial event")
        .unwrap();

    s.send(Method::POST, "/api/playlists", json!({"name": "Heard"}))
        .await;
    let body = tokio::time::timeout(Duration::from_secs(8), rx.recv())
        .await
        .expect("an event for the change")
        .unwrap();
    assert!(
        body.contains(&format!(
            "<SystemUpdateID>{}</SystemUpdateID>",
            s.local.library.system_update_id()
        )),
        "{body}"
    );
}

#[tokio::test]
async fn an_upload_never_lands_on_the_database() {
    let tmp = Scratch::new("pl", "upload");
    let s = serve(&tmp.lib()).await;
    let (_, p) = s
        .send(Method::POST, "/api/playlists", json!({"name": "First"}))
        .await;
    assert!(tmp.lib().join(METADATA_DB).is_file());
    let r = s
        .http
        .post(format!(
            "{}/api/library/upload?filename={}",
            s.base,
            urlencode("x.zip")
        ))
        .header(CONTENT_TYPE, "application/zip")
        .body(bandcamp(METADATA_DB, "Album", &["t"]))
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), StatusCode::CREATED);
    assert!(tmp.lib().join(METADATA_DB).is_file(), "still the database");
    assert!(tmp.lib().join(format!("{METADATA_DB}_/Album")).is_dir());
    // And it still works, with the new album in it.
    let album = child(&s.local, "albums", "Album").0;
    let (status, v) = s
        .send(
            Method::POST,
            &format!("/api/playlists/{}/entries", p["id"]),
            json!({"ids": [album]}),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{v}");
    assert_eq!(entry_titles(&v), ["t"]);
}

// ── Playing ──────────────────────────────────────────────────────────────────

#[tokio::test]
async fn playing_an_entry_queues_the_playlist_from_that_row() {
    let tmp = Scratch::new("pl", "play");
    fill(&tmp.lib());
    let fake = Fake::start().await;
    let s = serve_with(
        &tmp.lib(),
        Config {
            host: Some(DeviceSelector::Addr(fake.addr)),
            track_grace: Duration::ZERO,
            ..Config::default()
        },
    )
    .await;
    s.ctrl.discover_once().await;
    s.ctrl.tick().await;
    let one = child(&s.local, "albums", "One");
    let uno = child(&s.local, &one.0, "Uno");
    let dos = child(&s.local, &one.0, "Dos");
    let mix = playlists::create(
        &s.local.library,
        &name("Mix"),
        &[uno, dos, child(&s.local, &one.0, "Uno")],
    )
    .unwrap();
    let p = s.local.playlist(mix).unwrap();
    let server = ServerId(UDN.into());
    let sent_uri = |fake: &Fake| -> String {
        let calls = fake.soap_calls();
        let (action, args) = calls
            .iter()
            .find(|(a, _)| a == "SetAVTransportURI")
            .unwrap_or_else(|| panic!("{calls:?}"));
        assert_eq!(action, "SetAVTransportURI");
        args.lines().next().unwrap().to_string()
    };

    // The third row is the first's track: it starts there, not at the first.
    fake.clear_log();
    s.ctrl.play(&server, &p.entries[2].object_id).await.unwrap();
    let q = s.ctrl.snapshot().queue.unwrap();
    assert_eq!((q.index, q.len, q.title.as_deref()), (2, 3, Some("Mix")));
    let uno_uri = sent_uri(&fake);
    assert!(
        uno_uri.starts_with(&format!("{}/media/", s.base)),
        "{uno_uri}"
    );
    s.ctrl.tick().await;
    assert_eq!(
        s.ctrl.snapshot().player.track_id.as_ref(),
        Some(&p.entries[2].object_id),
        "the row, so a UI marks the right one"
    );

    // The playlist itself: from its first row.
    fake.clear_log();
    s.ctrl
        .play(&server, &ObjectId(format!("playlists${mix}")))
        .await
        .unwrap();
    assert_eq!(s.ctrl.snapshot().queue.map(|q| q.index), Some(0));
    assert_eq!(sent_uri(&fake), uno_uri);

    // The second row ends; the third (that same first track) follows.
    fake.clear_log();
    s.ctrl.play(&server, &p.entries[1].object_id).await.unwrap();
    let dos_uri = sent_uri(&fake);
    fake.playing_at(&dos_uri, "play", 11_000);
    s.ctrl.tick().await;
    fake.clear_log();
    fake.playing_at(&dos_uri, "stop", 0);
    s.ctrl.tick().await;
    assert_eq!(sent_uri(&fake), uno_uri);
    assert_eq!(s.ctrl.snapshot().queue.map(|q| q.index), Some(2));
    s.ctrl.tick().await;
    assert_eq!(
        s.ctrl.snapshot().player.track_id.as_ref(),
        Some(&p.entries[2].object_id)
    );

    // Browsing it through the controller, as the TUI does.
    let kids = s
        .ctrl
        .browse(&server, &ObjectId(format!("playlists${mix}")))
        .await
        .unwrap();
    assert!(
        kids.iter()
            .all(|k| matches!(k, BrowseEntry::Item { playable: true, .. })),
        "{kids:?}"
    );
}

#[cfg(unix)]
#[test]
fn the_metadata_database_is_created_with_owner_only_permissions() {
    use std::os::unix::fs::PermissionsExt;

    let tmp = Scratch::new("pl", "mode");
    fill(&tmp.lib());
    let local = local_server(&tmp.lib(), 1);
    let db = tmp.lib().join(METADATA_DB);
    assert!(!db.exists());
    playlists::create(&local.library, &name("Private"), &[]).unwrap();
    let mode = std::fs::metadata(&db).unwrap().permissions().mode() & 0o777;
    assert_eq!(mode, 0o600, "nems-metadata.db mode was {mode:04o}");
}
