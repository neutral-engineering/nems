//! The local library over real sockets: uploads (and every way a zip can
//! be hostile), the browse tree and its ids, `/media` byte ranges, and the
//! ContentDirectory — browsed by our own `upnp.rs` client, the best interop
//! check there is short of a third-party control point.
//!
//! Hermetic: 127.0.0.1 only, no SSDP, audio made in memory (silence).

mod common;

use std::path::Path;
use std::time::Duration;

use common::Fake;
use common::audio::{self, Entry, bandcamp, flac, jpeg};
use common::scratch::Scratch;
use common::served::{self, Options, Served, between};
use nems::Config;
use nems::imports::{Fingerprint, TAIL};
use nems::ingest::{self, Limits};
use nems::library::{METADATA_DB, ScanEnd, is_metadata_file};
use nems::model::{BrowseEntry, DeviceSelector, ObjectId, ServerId, ServerOrigin};
use nems::upnp::{self, UpnpError};
use nems::wiim::urlencode;
use reqwest::StatusCode;
use reqwest::header::{CONTENT_TYPE, ORIGIN};
use serde_json::{Value, json};

const UDN: &str = "uuid:00000000-0000-4000-8000-00000000beef";

async fn serve_with(dir: &Path, cfg: Config, tweak: fn(&mut Limits)) -> Served {
    served::serve(
        dir,
        Options {
            udn: UDN,
            config: cfg,
            limits: tweak,
            ..Options::default()
        },
    )
    .await
}

async fn serve(dir: &Path) -> Served {
    serve_with(dir, Config::default(), |_| {}).await
}

impl Served {
    async fn upload(&self, filename: &str, body: Vec<u8>, replace: bool) -> (StatusCode, Value) {
        self.upload_as(filename, body, replace, "application/zip")
            .await
    }

    async fn upload_as(
        &self,
        filename: &str,
        body: Vec<u8>,
        replace: bool,
        ct: &str,
    ) -> (StatusCode, Value) {
        let url = format!(
            "{}/api/library/upload?filename={}{}",
            self.base,
            urlencode(filename),
            if replace { "&replace=true" } else { "" }
        );
        let r = self
            .http
            .post(url)
            .header(CONTENT_TYPE, ct)
            .body(body)
            .send()
            .await
            .unwrap();
        let status = r.status();
        (status, r.json().await.unwrap_or(Value::Null))
    }

    /// `GET /api/library/imports/{fingerprint}`.
    async fn imported(&self, fingerprint: &str) -> (StatusCode, Value) {
        let r = self
            .http
            .get(format!("{}/api/library/imports/{fingerprint}", self.base))
            .send()
            .await
            .unwrap();
        let status = r.status();
        (status, r.json().await.unwrap_or(Value::Null))
    }
}

/// A zip's fingerprint, as a page works it out before it uploads one.
fn fingerprint(zip: &[u8]) -> String {
    Fingerprint::of_file(&mut std::io::Cursor::new(zip))
        .unwrap()
        .to_string()
}

/// Every file under `dir` but the database (the first imported zip makes
/// it; the tests about it look for it themselves).
fn files_under(dir: &Path) -> Vec<String> {
    let mut out = Vec::new();
    let mut stack = vec![dir.to_path_buf()];
    while let Some(d) = stack.pop() {
        for e in std::fs::read_dir(&d).unwrap().flatten() {
            let p = e.path();
            if p.is_dir() {
                stack.push(p);
            } else if !(d == dir && is_metadata_file(&e.file_name().to_string_lossy())) {
                out.push(p.strip_prefix(dir).unwrap().display().to_string());
            }
        }
    }
    out.sort();
    out
}

const TITLES: [&str; 3] = ["Hush", "Nothing's Here (Reprise)", "Still & Calm"];

#[tokio::test]
async fn a_bandcamp_zip_becomes_an_album() {
    let tmp = Scratch::new("lib", "bandcamp");
    let s = serve(&tmp.lib()).await;
    let before = s.system_update_id().await;

    // Bandcamp's own layout, plus the junk zips collect on the way.
    let mut entries = vec![
        Entry::File("__MACOSX/._cover.jpg", vec![0; 10]),
        Entry::File(".DS_Store", vec![0; 10]),
        Entry::File("notes.txt", b"thanks for buying".to_vec()),
        Entry::File("Booklet.pdf", b"%PDF-1.7".to_vec()),
    ];
    let zipped = bandcamp("Quiet Artist", "Silent Flac", &TITLES);
    let mut z = zip::ZipArchive::new(std::io::Cursor::new(zipped)).unwrap();
    for i in 0..z.len() {
        let mut f = z.by_index(i).unwrap();
        let mut data = Vec::new();
        std::io::Read::read_to_end(&mut f, &mut data).unwrap();
        let name: &'static str = Box::leak(f.name().unwrap().into_owned().into_boxed_str());
        entries.push(Entry::File(name, data));
    }
    let zip = audio::zip(entries);

    let (status, body) = s
        .upload("Quiet Artist - Silent Flac.zip", zip.clone(), false)
        .await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    let album = &body["albums"][0];
    assert_eq!(body["albums"].as_array().unwrap().len(), 1);
    assert_eq!(album["artist"], "Quiet Artist");
    assert_eq!(album["title"], "Silent Flac");
    assert_eq!(album["tracks"], 3);
    assert_eq!(album["server"], UDN);
    assert_eq!(album["replaced"], false);
    // Junk is dropped quietly; things that aren't music are reported.
    assert_eq!(
        body["skipped"],
        json!([{"name": "notes.txt", "reason": "unsupported_type"},
               {"name": "Booklet.pdf", "reason": "unsupported_type"}])
    );
    assert_eq!(
        files_under(&tmp.lib()),
        vec![
            "Quiet Artist/Silent Flac/01 Hush.flac",
            "Quiet Artist/Silent Flac/02 Nothing's Here (Reprise).flac",
            "Quiet Artist/Silent Flac/03 Still & Calm.flac",
            "Quiet Artist/Silent Flac/cover.jpg",
        ],
        "and nothing left in .incoming"
    );
    assert_ne!(s.system_update_id().await, before, "SystemUpdateID moved");

    // The id it handed back browses (and plays) as is.
    let id = album["id"].as_str().unwrap().to_string();
    assert!(id.starts_with("albums$"), "{id}");
    let tracks = s.browse(&id).await;
    let titles: Vec<&str> = tracks
        .iter()
        .map(|t| t["title"].as_str().unwrap())
        .collect();
    assert_eq!(titles, TITLES);
    assert_eq!(tracks[0]["duration_ms"], 20_000);
    assert_eq!(tracks[0]["artist"], "Quiet Artist");
    assert_eq!(tracks[0]["album"], "Silent Flac");
    assert_eq!(tracks[0]["playable"], true);
    assert_eq!(tracks[0]["parent_id"], id.as_str());
    let art = tracks[0]["art_url"].as_str().unwrap().to_string();
    assert!(art.starts_with("/media/art/"), "{art}");

    let info: Value = s
        .http
        .get(format!("{}/api/library", s.base))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(
        (
            &info["albums"],
            &info["tracks"],
            &info["root"],
            &info["server"]
        ),
        (&json!(1), &json!(3), &json!("0"), &json!(UDN))
    );
    assert_eq!(info["upload_limit_bytes"], 64 << 20);

    // Again: a conflict, until asked to replace it.
    let (status, body) = s
        .upload("Quiet Artist - Silent Flac.zip", zip.clone(), false)
        .await;
    assert_eq!(status, StatusCode::CONFLICT, "{body}");
    assert_eq!(
        body["conflict"],
        json!({"artist": "Quiet Artist", "title": "Silent Flac", "track": null})
    );
    let (status, body) = s.upload("Quiet Artist - Silent Flac.zip", zip, true).await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    assert_eq!(body["albums"][0]["replaced"], true);
    assert_eq!(body["albums"][0]["id"], id.as_str(), "same album, same id");
    assert_eq!(files_under(&tmp.lib()).len(), 4);
}

#[tokio::test]
async fn info_counts_the_library() {
    let tmp = Scratch::new("lib", "info");
    let s = serve(&tmp.lib()).await;
    let info = |s: &Served| {
        let url = format!("{}/api/info", s.base);
        let http = s.http.clone();
        async move {
            http.get(url)
                .send()
                .await
                .unwrap()
                .json::<Value>()
                .await
                .unwrap()
        }
    };
    assert_eq!(
        info(&s).await["library"],
        json!({"artists": 0, "albums": 0, "tracks": 0, "duration_ms": 0, "playlists": 0})
    );
    let (status, body) = s
        .upload(
            "Quiet Artist - Silent Flac.zip",
            bandcamp("Quiet Artist", "Silent Flac", &TITLES),
            false,
        )
        .await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    let lib = info(&s).await["library"].clone();
    assert_eq!(lib["artists"], 1);
    assert_eq!(lib["albums"], 1);
    assert_eq!(lib["tracks"], 3);
    assert_eq!(lib["playlists"], 0);
    assert!(lib["duration_ms"].is_u64(), "{lib}");
}

#[tokio::test]
async fn hostile_zip_entries_never_land() {
    let tmp = Scratch::new("lib", "hostile");
    let s = serve(&tmp.lib()).await;
    let track = |t: &str| flac(&[("TITLE", t), ("ARTIST", "A"), ("ALBUM", "B")], 1, None);
    let zip = audio::zip(vec![
        Entry::File("../evil.flac", track("evil")),
        Entry::File("a/../../evil2.flac", track("evil")),
        Entry::File("/tmp/evil3.flac", track("evil")),
        Entry::File("C:\\evil4.flac", track("evil")),
        Entry::Symlink("link.flac", "../../../etc/passwd"),
        // 4 MiB of zeros that deflate to a few KB: a bomb's ratio.
        Entry::File("bomb.flac", vec![0u8; 4 << 20]),
        Entry::File("01 Fine.flac", track("Fine")),
    ]);
    let (status, body) = s.upload("x.zip", zip, false).await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    assert_eq!(body["albums"][0]["tracks"], 1);
    let mut skipped: Vec<(String, String)> = body["skipped"]
        .as_array()
        .unwrap()
        .iter()
        .map(|s| {
            (
                s["name"].as_str().unwrap().into(),
                s["reason"].as_str().unwrap().into(),
            )
        })
        .collect();
    skipped.sort();
    let want = |n: &str, r: &str| (n.to_string(), r.to_string());
    assert_eq!(
        skipped,
        vec![
            want("../evil.flac", "unsafe_path"),
            want("/tmp/evil3.flac", "unsafe_path"),
            want("C:\\evil4.flac", "unsafe_path"),
            want("a/../../evil2.flac", "unsafe_path"),
            want("bomb.flac", "too_large"),
            want("link.flac", "unsafe_path"),
        ]
    );
    // Nothing outside the library, nothing named evil anywhere.
    assert_eq!(
        std::fs::read_dir(tmp.path()).unwrap().count(),
        1,
        "only the library in its parent"
    );
    assert_eq!(files_under(&tmp.lib()), vec!["A/B/01 Fine.flac"]);
    assert!(!Path::new("/tmp/evil3.flac").exists());

    // The fixture shape from the live test: a zip of nothing but `../evil`.
    let only_evil = audio::zip(vec![Entry::File("../evil.flac", track("evil"))]);
    let (status, body) = s.upload("evil.zip", only_evil, false).await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
    assert_eq!(
        body["skipped"],
        json!([{"name": "../evil.flac", "reason": "unsafe_path"}])
    );
}

#[tokio::test]
async fn zip_size_and_count_caps() {
    let tmp = Scratch::new("lib", "caps");
    let s = serve_with(&tmp.lib(), Config::default(), |l| {
        l.max_entries = 10;
        l.max_expanded = 512 * 1024;
    })
    .await;
    // More entries than allowed: refused before any is looked at.
    let many: Vec<Entry> = (0..11)
        .map(|i| Entry::Stored(Box::leak(format!("{i}.txt").into_boxed_str()), vec![]))
        .collect();
    let (status, body) = s.upload("many.zip", audio::zip(many), false).await;
    assert_eq!(status, StatusCode::PAYLOAD_TOO_LARGE, "{body}");
    assert!(
        body["error"].as_str().unwrap().contains("11 entries"),
        "{body}"
    );

    // Small packed, too big unpacked (each entry under the bomb floor).
    let big: Vec<Entry> = (0..3)
        .map(|i| {
            Entry::File(
                Box::leak(format!("{i:02} t.flac").into_boxed_str()),
                vec![7u8; 200 * 1024],
            )
        })
        .collect();
    let (status, body) = s.upload("big.zip", audio::zip(big), false).await;
    assert_eq!(status, StatusCode::PAYLOAD_TOO_LARGE, "{body}");
    assert!(
        body["error"].as_str().unwrap().contains("unpacked"),
        "{body}"
    );

    // Nothing playable: 422, saying what was there. Not media at all: 415.
    let (status, body) = s
        .upload(
            "docs.zip",
            audio::zip(vec![Entry::File("a.txt", b"x".to_vec())]),
            false,
        )
        .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
    assert_eq!(body["skipped"][0]["reason"], "unsupported_type");
    let (status, _) = s
        .upload_as(
            "booklet.pdf",
            b"%PDF-1.7 ...".to_vec(),
            false,
            "application/octet-stream",
        )
        .await;
    assert_eq!(status, StatusCode::UNSUPPORTED_MEDIA_TYPE);
    // A `.flac` that isn't one is unreadable, so nothing playable.
    let (status, body) = s
        .upload_as("fake.flac", b"not really".to_vec(), false, "audio/flac")
        .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
    assert_eq!(body["skipped"][0]["reason"], "unreadable");
    assert!(
        files_under(&tmp.lib()).is_empty(),
        "{:?}",
        files_under(&tmp.lib())
    );
}

#[tokio::test]
async fn uploads_are_same_origin_and_never_a_simple_request() {
    let tmp = Scratch::new("lib", "origin");
    let s = serve_with(&tmp.lib(), Config::default(), |l| l.max_upload = 4096).await;
    let url = format!("{}/api/library/upload?filename=a.zip", s.base);
    let zip = bandcamp("A", "B", &["t"]);
    assert!(zip.len() < 4096, "{}", zip.len());
    let send = |origin: Option<&str>, ct: &str, body: Vec<u8>| {
        let mut r = s.http.post(&url).header(CONTENT_TYPE, ct).body(body);
        if let Some(o) = origin {
            r = r.header(ORIGIN, o);
        }
        r.send()
    };

    let r = send(Some("http://evil.example"), "application/zip", zip.clone())
        .await
        .unwrap();
    assert_eq!(r.status(), StatusCode::FORBIDDEN);
    assert_eq!(r.headers()["connection"], "close");
    for ct in [
        "multipart/form-data; boundary=x",
        "text/plain",
        "application/x-www-form-urlencoded",
    ] {
        let r = send(None, ct, zip.clone()).await.unwrap();
        assert_eq!(r.status(), StatusCode::UNSUPPORTED_MEDIA_TYPE, "{ct}");
    }
    // Too big by Content-Length: refused before a byte of it is read.
    let r = send(None, "application/zip", vec![0; 5000]).await.unwrap();
    assert_eq!(r.status(), StatusCode::PAYLOAD_TOO_LARGE);
    assert_eq!(r.headers()["connection"], "close");
    // Too big without one (chunked, so no Content-Length): cut off at the
    // limit while streaming.
    // What's left of it is read and dropped, so the answer arrives.
    let reply = raw_chunked(&s.base, "/api/library/upload?filename=a.zip", 3, 2000).await;
    assert!(reply.starts_with("HTTP/1.1 413"), "{reply:?}");
    // Our own page, by its own origin: fine.
    let origin = s.base.clone();
    let r = send(Some(&origin), "application/x-zip-compressed", zip)
        .await
        .unwrap();
    assert_eq!(r.status(), StatusCode::CREATED);
    assert!(
        files_under(&tmp.lib().join(".incoming")).is_empty(),
        "no leftovers"
    );
}

/// POST `chunks` chunks of `size` zeros with chunked encoding, by hand;
/// what came back (the status line on), or nothing if the server hung up.
async fn raw_chunked(base: &str, path: &str, chunks: usize, size: usize) -> String {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let addr = base.trim_start_matches("http://");
    let mut c = tokio::net::TcpStream::connect(addr).await.unwrap();
    let head = format!(
        "POST {path} HTTP/1.1\r\nHost: {addr}\r\nContent-Type: application/zip\r\n\
         Transfer-Encoding: chunked\r\n\r\n"
    );
    let _ = c.write_all(head.as_bytes()).await;
    for _ in 0..chunks {
        let mut chunk = format!("{size:x}\r\n").into_bytes();
        chunk.extend(std::iter::repeat_n(0u8, size));
        chunk.extend_from_slice(b"\r\n");
        if c.write_all(&chunk).await.is_err() {
            break;
        }
    }
    let _ = c.write_all(b"0\r\n\r\n").await;
    let mut out = Vec::new();
    let _ = tokio::time::timeout(Duration::from_secs(5), c.read_to_end(&mut out)).await;
    String::from_utf8_lossy(&out).into_owned()
}

#[tokio::test]
async fn loose_tracks_join_their_album() {
    let tmp = Scratch::new("lib", "loose");
    let s = serve(&tmp.lib()).await;
    let t = |n: &str, title: &str| {
        flac(
            &[
                ("TITLE", title),
                ("ARTIST", "Hush Band"),
                ("ALBUM", "Mute Sessions"),
                ("TRACKNUMBER", n),
            ],
            20,
            Some(&jpeg()),
        )
    };
    let (status, body) = s
        .upload_as("01 Zero.flac", t("1", "Zero"), false, "audio/flac")
        .await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    let id = body["albums"][0]["id"].as_str().unwrap().to_string();
    let (status, body) = s
        .upload_as(
            "02 Nil.flac",
            t("2", "Nil"),
            false,
            "application/octet-stream",
        )
        .await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    assert_eq!(body["albums"][0]["id"], id.as_str(), "the same album");
    assert_eq!(body["albums"][0]["tracks"], 1);
    let (status, body) = s
        .upload_as("02 Nil.flac", t("2", "Nil"), false, "audio/flac")
        .await;
    assert_eq!(status, StatusCode::CONFLICT, "{body}");
    assert_eq!(
        body["conflict"],
        json!({"artist": "Hush Band", "title": "Mute Sessions", "track": "Nil"}),
        "a loose track says which track"
    );
    assert_eq!(
        body["error"],
        "\"Nil\" is already in Hush Band — Mute Sessions"
    );
    let (status, body) = s
        .upload_as("02 Nil.flac", t("2", "Nil"), true, "audio/flac")
        .await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    assert_eq!(body["albums"][0]["replaced"], true);
    assert_eq!(
        files_under(&tmp.lib()),
        vec![
            "Hush Band/Mute Sessions/01 Zero.flac",
            "Hush Band/Mute Sessions/02 Nil.flac"
        ]
    );

    // No cover file: the embedded picture is the album's art.
    let tracks = s.browse(&id).await;
    let art = tracks[0]["art_url"].as_str().unwrap();
    let r = s.http.get(format!("{}{art}", s.base)).send().await.unwrap();
    assert_eq!(r.status(), StatusCode::OK);
    assert_eq!(r.headers()[CONTENT_TYPE], "image/jpeg");
    assert_eq!(r.bytes().await.unwrap().as_ref(), jpeg().as_slice());
}

#[tokio::test]
async fn media_honours_byte_ranges() {
    let tmp = Scratch::new("lib", "range");
    let s = serve(&tmp.lib()).await;
    let (status, body) = s.upload("a.zip", bandcamp("A", "B", &["t"]), false).await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    let path = tmp.lib().join("A/B/01 t.flac");
    let file = std::fs::read(&path).unwrap();
    let len = file.len();
    let id = body["albums"][0]["id"].as_str().unwrap().to_string();
    let track = s.browse(&id).await[0]["id"].as_str().unwrap().to_string();
    let key = track.rsplit('$').next().unwrap();
    let url = format!("{}/media/{key}.flac", s.base);
    let get = |range: Option<&str>| {
        let mut r = s.http.get(&url);
        if let Some(range) = range {
            r = r.header("Range", range);
        }
        r.send()
    };

    let r = get(None).await.unwrap();
    assert_eq!(r.status(), StatusCode::OK);
    assert_eq!(r.headers()["accept-ranges"], "bytes");
    assert_eq!(r.headers()[CONTENT_TYPE], "audio/flac");
    assert_eq!(r.headers()["transfermode.dlna.org"], "Streaming");
    assert_eq!(r.bytes().await.unwrap().as_ref(), file.as_slice());

    let r = get(Some("bytes=0-9")).await.unwrap();
    assert_eq!(r.status(), StatusCode::PARTIAL_CONTENT);
    assert_eq!(
        r.headers()["content-range"],
        format!("bytes 0-9/{len}").as_str()
    );
    assert_eq!(r.headers()["content-length"], "10");
    assert_eq!(r.bytes().await.unwrap().as_ref(), &file[..10]);

    let r = get(Some("bytes=10-")).await.unwrap();
    assert_eq!(r.status(), StatusCode::PARTIAL_CONTENT);
    assert_eq!(
        r.headers()["content-range"],
        format!("bytes 10-{}/{len}", len - 1).as_str()
    );
    assert_eq!(r.bytes().await.unwrap().as_ref(), &file[10..]);

    let r = get(Some("bytes=-5")).await.unwrap();
    assert_eq!(r.status(), StatusCode::PARTIAL_CONTENT);
    assert_eq!(r.bytes().await.unwrap().as_ref(), &file[len - 5..]);

    let r = get(Some(&format!("bytes={len}-"))).await.unwrap();
    assert_eq!(r.status(), StatusCode::RANGE_NOT_SATISFIABLE);
    assert_eq!(
        r.headers()["content-range"],
        format!("bytes */{len}").as_str()
    );

    // Several ranges, or nonsense: the whole file (RFC 9110 lets us).
    for range in ["bytes=0-1,4-5", "bytes=9-2", "lines=1-2"] {
        let r = get(Some(range)).await.unwrap();
        assert_eq!(r.status(), StatusCode::OK, "{range}");
        assert_eq!(r.bytes().await.unwrap().len(), len);
    }

    let r = s
        .http
        .head(&url)
        .header("getcontentFeatures.dlna.org", "1")
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), StatusCode::OK);
    assert_eq!(r.headers()["content-length"], len.to_string().as_str());
    assert!(
        r.headers()["contentfeatures.dlna.org"]
            .to_str()
            .unwrap()
            .starts_with("DLNA.ORG_OP=01"),
        "{:?}",
        r.headers()
    );
    let r = s
        .http
        .head(&url)
        .header("Range", "bytes=0-99")
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), StatusCode::PARTIAL_CONTENT);
    assert!(r.bytes().await.unwrap().is_empty());

    // Only indexed keys: no path a client sends reaches the disk.
    for bad in [
        "/media/..%2F..%2Fetc%2Fpasswd",
        "/media/0000000000000000.flac",
        "/media/art/zzz",
    ] {
        let r = s.http.get(format!("{}{bad}", s.base)).send().await.unwrap();
        assert_eq!(r.status(), StatusCode::NOT_FOUND, "{bad}");
    }
}

/// Our own ContentDirectory client against our own ContentDirectory server.
#[tokio::test]
async fn our_upnp_client_browses_our_content_directory() {
    let tmp = Scratch::new("lib", "soap");
    let s = serve(&tmp.lib()).await;
    let (status, _) = s
        .upload(
            "Quiet Artist - Silent Flac.zip",
            bandcamp("Quiet Artist", "Silent Flac", &TITLES),
            false,
        )
        .await;
    assert_eq!(status, StatusCode::CREATED);
    let http = &s.http;

    let desc = upnp::fetch_description(http, &format!("{}/upnp/device.xml", s.base))
        .await
        .unwrap();
    assert_eq!(desc.udn, UDN);
    assert_eq!(
        desc.device_type,
        "urn:schemas-upnp-org:device:MediaServer:1"
    );
    assert_eq!(desc.friendly_name, "nems on test");
    assert!(!desc.is_linkplay(), "never mistaken for a WiiM");
    let cd = desc.service(upnp::CONTENT_DIRECTORY).unwrap().clone();
    assert_eq!(cd.control_url, format!("{}/upnp/control/cd", s.base));
    for scpd in ["/upnp/cd.xml", "/upnp/cm.xml"] {
        let xml = http
            .get(format!("{}{scpd}", s.base))
            .send()
            .await
            .unwrap()
            .text()
            .await
            .unwrap();
        roxmltree::Document::parse(&xml).unwrap();
    }

    let root = upnp::browse_children(http, &cd, &ObjectId::root())
        .await
        .unwrap();
    let titles: Vec<&str> = root.iter().map(|o| o.meta.title.as_str()).collect();
    assert_eq!(
        titles,
        [
            "Albums",
            "Artists",
            "All Tracks",
            "Recently Added",
            "Playlists"
        ]
    );
    assert!(
        root.iter()
            .all(|o| o.is_container() && o.meta.parent_id.0 == "0")
    );

    let albums = upnp::browse_children(http, &cd, &root[0].meta.id)
        .await
        .unwrap();
    assert_eq!(albums.len(), 1);
    assert_eq!(albums[0].meta.title, "Silent Flac");
    assert_eq!(albums[0].meta.artist.as_deref(), Some("Quiet Artist"));
    let art = albums[0].meta.art_url.clone().unwrap();
    assert!(art.starts_with(&format!("{}/media/art/", s.base)), "{art}");

    let tracks = upnp::browse_children(http, &cd, &albums[0].meta.id)
        .await
        .unwrap();
    let tracks: Vec<upnp::Track> = tracks.into_iter().filter_map(|o| o.into_track()).collect();
    assert_eq!(tracks.len(), 3);
    assert_eq!(tracks[2].meta.title, "Still & Calm", "escaped and back");
    assert_eq!(tracks[1].meta.title, "Nothing's Here (Reprise)");
    assert_eq!(tracks[0].res.duration_ms, Some(20_000));
    assert!(
        tracks[0]
            .res
            .protocol_info
            .starts_with("http-get:*:audio/flac:DLNA.ORG_OP=01")
    );
    let media = http.get(&tracks[0].res.url).send().await.unwrap();
    assert_eq!(media.status(), StatusCode::OK, "{}", tracks[0].res.url);

    // Metadata of one object, by the id its listing gave.
    let one = upnp::browse_metadata(http, &cd, &tracks[1].meta.id)
        .await
        .unwrap();
    assert_eq!(one.meta.title, "Nothing's Here (Reprise)");
    assert_eq!(one.meta.parent_id, albums[0].meta.id);
    let top = upnp::browse_metadata(http, &cd, &ObjectId::root())
        .await
        .unwrap();
    assert_eq!(top.meta.parent_id.0, "-1");

    // Paging: TotalMatches is the whole container, whatever the window.
    let (page, total) = upnp::browse_page(http, &cd, &albums[0].meta.id, 1, 1)
        .await
        .unwrap();
    assert_eq!((page.len(), total), (1, 3));
    assert_eq!(page[0].meta.title, "Nothing's Here (Reprise)");
    let (page, total) = upnp::browse_page(http, &cd, &albums[0].meta.id, 2, 50)
        .await
        .unwrap();
    assert_eq!((page.len(), total), (1, 3));
    let (page, total) = upnp::browse_page(http, &cd, &albums[0].meta.id, 9, 5)
        .await
        .unwrap();
    assert_eq!((page.len(), total), (0, 3));

    // The same tree under Artists and All Tracks, with $-nested ids.
    let artists = upnp::browse_children(http, &cd, &root[1].meta.id)
        .await
        .unwrap();
    let theirs = upnp::browse_children(http, &cd, &artists[0].meta.id)
        .await
        .unwrap();
    assert!(
        theirs[0]
            .meta
            .id
            .0
            .starts_with(&format!("{}$", artists[0].meta.id))
    );
    let all = upnp::browse_children(http, &cd, &root[2].meta.id)
        .await
        .unwrap();
    assert_eq!(all.len(), 3);

    for missing in ["nope", "albums$0000000000000000", "albums$xyz", ""] {
        let err = upnp::browse_children(http, &cd, &ObjectId(missing.into()))
            .await
            .unwrap_err();
        assert!(
            matches!(err, UpnpError::NoSuchObject { .. }),
            "{missing:?}: {err:?}"
        );
    }
}

#[tokio::test]
async fn didl_filters_sorting_and_update_ids() {
    let tmp = Scratch::new("lib", "didl");
    let s = serve(&tmp.lib()).await;
    let first = s.system_update_id().await;
    s.upload("Q - S.zip", bandcamp("Q & Co", "S", &TITLES), false)
        .await;
    let second = s.system_update_id().await;
    assert_ne!(first, second);

    let browse = |id: &str, flag: &str, filter: &str, sort: &str| {
        format!(
            "<ObjectID>{id}</ObjectID><BrowseFlag>{flag}</BrowseFlag><Filter>{filter}</Filter>\
             <StartingIndex>0</StartingIndex><RequestedCount>0</RequestedCount><SortCriteria>{sort}</SortCriteria>"
        )
    };
    let album = s.browse("albums").await[0]["id"]
        .as_str()
        .unwrap()
        .to_string();
    let (status, body) = s
        .soap("Browse", &browse(&album, "BrowseDirectChildren", "*", ""))
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(between(&body, "<NumberReturned>", "<"), "3");
    assert_eq!(between(&body, "<UpdateID>", "<"), second.to_string());
    let didl = roxmltree::Document::parse(&body)
        .unwrap()
        .descendants()
        .find(|n| n.has_tag_name("Result"))
        .unwrap()
        .text()
        .unwrap()
        .to_string();
    let doc = roxmltree::Document::parse(&didl).unwrap();
    let item = doc.descendants().find(|n| n.has_tag_name("item")).unwrap();
    let text = |name: &str| {
        item.children()
            .find(|c| c.tag_name().name() == name)
            .and_then(|c| c.text())
            .unwrap_or_default()
    };
    assert_eq!(item.attribute("restricted"), Some("1"));
    assert_eq!(item.attribute("parentID"), Some(album.as_str()));
    assert_eq!(text("title"), "Hush");
    assert_eq!(text("class"), "object.item.audioItem.musicTrack");
    assert_eq!(text("artist"), "Q & Co");
    assert_eq!(text("creator"), "Q & Co");
    assert_eq!(text("album"), "S");
    assert_eq!(text("originalTrackNumber"), "1");
    assert_eq!(text("date"), "2024-01-01");
    let res = item.children().find(|c| c.has_tag_name("res")).unwrap();
    assert_eq!(res.attribute("duration"), Some("0:00:20.000"));
    assert_eq!(res.attribute("sampleFrequency"), Some("44100"));
    assert_eq!(res.attribute("bitsPerSample"), Some("16"));
    assert_eq!(res.attribute("nrAudioChannels"), Some("2"));
    assert!(res.attribute("size").unwrap().parse::<u64>().unwrap() > 0);
    assert!(
        res.text()
            .unwrap()
            .starts_with(&format!("{}/media/", s.base))
    );
    // Escaped once in the DIDL, and once more inside SOAP.
    assert!(body.contains("Q &amp;amp; Co"), "{body}");

    // A filter: required properties plus what was asked for.
    let (_, body) = s
        .soap(
            "Browse",
            &browse(&album, "BrowseDirectChildren", "dc:title,res@duration", ""),
        )
        .await;
    assert!(body.contains("duration=") && !body.contains("upnp:artist") && !body.contains("size="));
    assert!(body.contains("upnp:class"), "always there");

    // Sorting on what SortCapabilities offers.
    let (_, body) = s
        .soap(
            "Browse",
            &browse(
                &album,
                "BrowseDirectChildren",
                "dc:title",
                "-upnp:originalTrackNumber",
            ),
        )
        .await;
    let still = body.find("Still &amp;amp; Calm").unwrap();
    let hush = body.find("Hush").unwrap();
    assert!(still < hush, "descending");
    let (_, caps) = s.soap("GetSortCapabilities", "").await;
    assert!(caps.contains("dc:title"));
    let (_, caps) = s.soap("GetSearchCapabilities", "").await;
    assert!(caps.contains("<SearchCaps></SearchCaps>"));

    // BrowseMetadata of the album: one object, TotalMatches 1.
    let (_, body) = s
        .soap("Browse", &browse(&album, "BrowseMetadata", "*", ""))
        .await;
    assert_eq!(between(&body, "<TotalMatches>", "<"), "1");
    assert!(body.contains("childCount=&quot;3&quot;"));

    // Faults, as UPnP has them.
    let (status, body) = s
        .soap("Browse", &browse("nope", "BrowseMetadata", "*", ""))
        .await;
    assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR);
    assert!(body.contains("<errorCode>701</errorCode>"), "{body}");
    let (status, body) = s
        .soap("Browse", &browse("0", "BrowseSideways", "*", ""))
        .await;
    assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR);
    assert!(body.contains("<errorCode>402</errorCode>"), "{body}");
    let (status, body) = s.soap("DestroyObject", "<ObjectID>0</ObjectID>").await;
    assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR);
    assert!(
        body.contains("<errorCode>401</errorCode>"),
        "read-only: {body}"
    );

    // An unchanged rescan leaves SystemUpdateID alone; a change moves it.
    let r = s
        .http
        .post(format!("{}/api/library/rescan", s.base))
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), StatusCode::OK);
    assert_eq!(s.system_update_id().await, second);
    std::fs::remove_file(tmp.lib().join("Q & Co/S/03 Still & Calm.flac")).unwrap();
    let r: Value = s
        .http
        .post(format!("{}/api/library/rescan", s.base))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(r["tracks"], 2);
    assert_ne!(s.system_update_id().await, second);
}

#[tokio::test]
async fn ids_survive_rescans_and_restarts() {
    let tmp = Scratch::new("lib", "stable");
    let ids = {
        let s = serve(&tmp.lib()).await;
        s.upload("a.zip", bandcamp("A", "B", &TITLES), false).await;
        let album = s.browse("albums").await[0]["id"]
            .as_str()
            .unwrap()
            .to_string();
        let tracks: Vec<String> = s
            .browse(&album)
            .await
            .iter()
            .map(|t| t["id"].as_str().unwrap().to_string())
            .collect();
        (album, tracks, s.system_update_id().await)
    };
    // A new process: same directory, same ids, same SystemUpdateID.
    let s = serve(&tmp.lib()).await;
    let album = s.browse("albums").await[0]["id"]
        .as_str()
        .unwrap()
        .to_string();
    assert_eq!(album, ids.0);
    let tracks: Vec<String> = s
        .browse(&album)
        .await
        .iter()
        .map(|t| t["id"].as_str().unwrap().to_string())
        .collect();
    assert_eq!(tracks, ids.1);
    assert_eq!(
        s.system_update_id().await,
        ids.2,
        "an unchanged library keeps its id"
    );
    s.local.library.rescan();
    assert_eq!(s.browse(&album).await.len(), 3);
}

#[tokio::test]
async fn a_read_only_library_still_serves_and_says_why_it_cant_upload() {
    use std::os::unix::fs::PermissionsExt;
    let tmp = Scratch::new("lib", "ro");
    let lib = tmp.lib();
    std::fs::create_dir_all(lib.join("A/B")).unwrap();
    std::fs::write(lib.join("A/B/01 t.flac"), flac(&[("TITLE", "t")], 1, None)).unwrap();
    std::fs::set_permissions(&lib, std::fs::Permissions::from_mode(0o555)).unwrap();
    let s = serve(&lib).await;
    let (status, body) = s.upload("a.zip", bandcamp("C", "D", &["t"]), false).await;
    let _ = std::fs::set_permissions(&lib, std::fs::Permissions::from_mode(0o755));
    if status == StatusCode::CREATED {
        eprintln!("running as root: permissions don't bind, skipping");
        return;
    }
    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE, "{body}");
    let msg = body["error"].as_str().unwrap();
    assert!(
        msg.contains("not writable by uid") && msg.contains("chown"),
        "{msg}"
    );
    assert_eq!(s.browse("tracks").await.len(), 1, "browsing still works");
}

#[tokio::test]
async fn the_controller_lists_browses_and_plays_the_local_library() {
    let tmp = Scratch::new("lib", "ctrl");
    let fake = Fake::start().await;
    let s = serve_with(
        &tmp.lib(),
        Config {
            host: Some(DeviceSelector::Addr(fake.addr)),
            media_servers: vec![fake.url("/media.xml")],
            track_grace: Duration::ZERO,
            ..Config::default()
        },
        |_| {},
    )
    .await;
    s.ctrl.discover_once().await;
    s.ctrl.tick().await;
    s.upload("a.zip", bandcamp("A", "B", &TITLES), false).await;

    // The WiiM's own library, then ours, then the rest.
    let servers = s.ctrl.servers().await;
    let order: Vec<(&str, ServerOrigin)> = servers
        .iter()
        .map(|m| (m.id.0.as_str(), m.origin))
        .collect();
    assert_eq!(
        order,
        [
            ("uuid:fake-library", ServerOrigin::Lan),
            (UDN, ServerOrigin::Local)
        ]
    );
    assert_eq!(servers[1].music_root, Some(ObjectId::root()));

    let albums = s
        .ctrl
        .browse(&ServerId(UDN.into()), &ObjectId("albums".into()))
        .await
        .unwrap();
    let BrowseEntry::Container { id, .. } = &albums[0] else {
        panic!("{albums:?}");
    };
    let tracks = s.ctrl.browse(&ServerId(UDN.into()), id).await.unwrap();
    let second = tracks[1].id().clone();

    // Playing a track queues its album from there, with URLs the WiiM can
    // fetch from us.
    fake.clear_log();
    s.ctrl.play(&ServerId(UDN.into()), &second).await.unwrap();
    let sent = fake.soap_calls();
    let (action, args) = &sent[0];
    assert_eq!(action, "SetAVTransportURI");
    let uri = args.lines().next().unwrap();
    assert!(
        uri.starts_with(&format!("{}/media/", s.base)) && uri.ends_with(".flac"),
        "{uri}"
    );
    assert!(
        args.contains("Nothing&apos;s Here (Reprise)") || args.contains("Nothing's Here (Reprise)"),
        "{args}"
    );
    let r = reqwest::get(uri).await.unwrap();
    assert_eq!(r.status(), StatusCode::OK);
    assert_eq!(
        s.ctrl.snapshot().queue.map(|q| (q.index, q.len)),
        Some((1, 3))
    );
    s.ctrl.tick().await;
    let snap = s.ctrl.snapshot().player;
    assert_eq!(snap.track_id.as_ref(), Some(&second));
    assert_eq!(snap.title.as_deref(), Some("Nothing's Here (Reprise)"));

    // The art the WiiM was given (absolute, at our address) comes through
    // /api/art from our own disk, as does the web API's relative form.
    let art = snap.art_url.unwrap();
    assert!(art.starts_with(&s.base), "{art}");
    for url in [art.clone(), art.trim_start_matches(&s.base).to_string()] {
        let r = s
            .http
            .get(format!("{}/api/art?url={}", s.base, urlencode(&url)))
            .send()
            .await
            .unwrap();
        assert_eq!(r.status(), StatusCode::OK, "{url}");
        assert_eq!(r.headers()[CONTENT_TYPE], "image/jpeg");
        assert_eq!(r.bytes().await.unwrap().as_ref(), jpeg().as_slice());
    }

    // The same art at our LAN address (as a WiiM elsewhere would be told)
    // is ours too; another port or a stranger's address is not.
    let path = art.trim_start_matches(&s.base).to_string();
    let port = s.local.http_port;
    if let Some(lan) = nems::mediaserver::default_lan_ip() {
        assert!(
            s.local
                .art_key(&format!("http://{lan}:{port}{path}"))
                .is_some(),
            "{lan}"
        );
    }
    assert!(
        s.local
            .art_key(&format!("http://127.0.0.1:{}{path}", port + 1))
            .is_none()
    );
    assert!(
        s.local
            .art_key(&format!("http://192.0.2.1:{port}{path}"))
            .is_none()
    );

    // An artist has albums, not tracks: nothing to play there.
    let err = s
        .ctrl
        .play(&ServerId(UDN.into()), &ObjectId("artists".into()))
        .await
        .unwrap_err();
    assert!(matches!(err, nems::ControlError::NotPlayable(_)), "{err:?}");
    let err = s
        .ctrl
        .play(
            &ServerId(UDN.into()),
            &ObjectId("albums$0000000000000000".into()),
        )
        .await
        .unwrap_err();
    assert!(
        matches!(err, nems::ControlError::NoSuchObject(_)),
        "{err:?}"
    );
}

#[tokio::test]
async fn subscribers_get_the_initial_event_and_library_changes() {
    use axum::{Router, extract::State, http::HeaderMap, routing::any};
    let tmp = Scratch::new("lib", "gena");
    let s = serve(&tmp.lib()).await;
    tokio::spawn(nems::mediaserver::gena::run(s.local.clone()));

    // A control point's event sink.
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<(String, String)>();
    let sink = Router::new()
        .route(
            "/ev",
            any(
                |State(tx): State<tokio::sync::mpsc::UnboundedSender<(String, String)>>,
                 h: HeaderMap,
                 body: String| async move {
                    let seq = h
                        .get("seq")
                        .and_then(|v| v.to_str().ok())
                        .unwrap_or("")
                        .to_string();
                    let _ = tx.send((seq, body));
                },
            ),
        )
        .with_state(tx);
    let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let sink_addr = l.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(l, sink).await.unwrap() });

    let sub = reqwest::Method::from_bytes(b"SUBSCRIBE").unwrap();
    let r = s
        .http
        .request(sub.clone(), format!("{}/upnp/event/cd", s.base))
        .header("CALLBACK", format!("<http://{sink_addr}/ev>"))
        .header("NT", "upnp:event")
        .header("TIMEOUT", "Second-300")
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), StatusCode::OK);
    let sid = r.headers()["sid"].to_str().unwrap().to_string();
    assert!(sid.starts_with("uuid:"));
    let (seq, body) = tokio::time::timeout(Duration::from_secs(5), rx.recv())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(seq, "0");
    assert!(
        body.contains(&format!(
            "<SystemUpdateID>{}</SystemUpdateID>",
            s.local.library.system_update_id()
        )),
        "{body}"
    );

    s.upload("a.zip", bandcamp("A", "B", &["t"]), false).await;
    let (seq, body) = tokio::time::timeout(Duration::from_secs(8), rx.recv())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(seq, "1");
    assert!(
        body.contains(&format!(
            "<SystemUpdateID>{}</SystemUpdateID>",
            s.local.library.system_update_id()
        )),
        "{body}"
    );

    // Renew, then unsubscribe; an unknown SID is a 412.
    let renew = s
        .http
        .request(sub.clone(), format!("{}/upnp/event/cd", s.base))
        .header("SID", &sid)
        .send()
        .await
        .unwrap();
    assert_eq!(renew.status(), StatusCode::OK);
    let unsub = reqwest::Method::from_bytes(b"UNSUBSCRIBE").unwrap();
    let r = s
        .http
        .request(unsub.clone(), format!("{}/upnp/event/cd", s.base))
        .header("SID", &sid)
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), StatusCode::OK);
    let r = s
        .http
        .request(unsub, format!("{}/upnp/event/cd", s.base))
        .header("SID", &sid)
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), StatusCode::PRECONDITION_FAILED);
    // A callback that names a host instead of an address isn't taken.
    let r = s
        .http
        .request(sub, format!("{}/upnp/event/cd", s.base))
        .header("CALLBACK", "<http://evil.example/ev>")
        .header("NT", "upnp:event")
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), StatusCode::PRECONDITION_FAILED);
}

// ── Placing, admission, refusals ─────────────────────────────────────────────

/// A connection that has sent `head` (request line and headers) and then
/// `body`, all of it before reading anything back, as a browser's upload
/// does. Whether every byte went out, and what came back (the status line
/// on) within `wait`.
async fn send_then_read(base: &str, head: &str, body: &[u8], wait: Duration) -> (bool, String) {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let addr = base.trim_start_matches("http://");
    let mut c = tokio::net::TcpStream::connect(addr).await.unwrap();
    let head = format!("{head}Host: {addr}\r\n\r\n");
    let mut sent = c.write_all(head.as_bytes()).await.is_ok();
    if sent && !body.is_empty() {
        sent = c.write_all(body).await.is_ok();
    }
    let mut out = Vec::new();
    let _ = tokio::time::timeout(wait, c.read_to_end(&mut out)).await;
    (sent, String::from_utf8_lossy(&out).into_owned())
}

/// An upload that has sent its head and `sent` bytes of a `declared`-byte
/// body, then stalls (holding its turn) until the stream is dropped.
async fn stalled_upload(base: &str, declared: u64, sent: usize) -> tokio::net::TcpStream {
    use tokio::io::AsyncWriteExt;
    let addr = base.trim_start_matches("http://");
    let mut c = tokio::net::TcpStream::connect(addr).await.unwrap();
    let head = format!(
        "POST /api/library/upload?filename=slow.zip HTTP/1.1\r\nHost: {addr}\r\n\
         Content-Type: application/zip\r\nContent-Length: {declared}\r\n\r\n"
    );
    c.write_all(head.as_bytes()).await.unwrap();
    c.write_all(&vec![0u8; sent]).await.unwrap();
    c
}

/// The first line of whatever answers within `wait` on `c`.
async fn first_line(c: &mut tokio::net::TcpStream, wait: Duration) -> String {
    use tokio::io::AsyncReadExt;
    let mut buf = vec![0u8; 4096];
    let n = tokio::time::timeout(wait, c.read(&mut buf))
        .await
        .map_or(0, |r| r.unwrap_or(0));
    let text = String::from_utf8_lossy(&buf[..n]).into_owned();
    text.lines().next().unwrap_or("").to_string()
}

/// Tags spelled two ways (an album artist on one track, only
/// an artist on another; `X/Y` and `X:Y`) that land in one directory make
/// one album, not two where the second replaces the first.
#[tokio::test]
async fn tracks_that_land_in_one_directory_are_one_album() {
    let tmp = Scratch::new("lib", "merge");
    let s = serve(&tmp.lib()).await;
    let t = |tags: &[(&str, &str)]| flac(tags, 1, None);
    let zip = audio::zip(vec![
        Entry::File(
            "1.flac",
            t(&[
                ("TITLE", "One"),
                ("ARTIST", "A"),
                ("ALBUMARTIST", "A"),
                ("ALBUM", "X/Y"),
                ("TRACKNUMBER", "1"),
            ]),
        ),
        Entry::File(
            "2.flac",
            t(&[
                ("TITLE", "Two"),
                ("ARTIST", "A"),
                ("ALBUM", "X:Y"),
                ("TRACKNUMBER", "2"),
            ]),
        ),
        Entry::File(
            "3.flac",
            t(&[
                ("TITLE", "One"),
                ("ARTIST", "A"),
                ("ALBUM", "X:Y"),
                ("TRACKNUMBER", "1"),
            ]),
        ),
    ]);
    let (status, body) = s.upload("x.zip", zip, false).await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    assert_eq!(body["albums"].as_array().unwrap().len(), 1, "{body}");
    assert_eq!(body["albums"][0]["tracks"], 3);
    assert_eq!(body["albums"][0]["replaced"], false);
    assert_eq!(
        files_under(&tmp.lib()),
        vec![
            "A/X_Y/01 One (2).flac",
            "A/X_Y/01 One.flac",
            "A/X_Y/02 Two.flac"
        ],
        "every track kept, named apart"
    );
}

/// A replace that fails partway puts the old album back (and
/// the library is rescanned either way).
#[tokio::test]
async fn a_failed_upload_puts_the_replaced_album_back() {
    use std::os::unix::fs::PermissionsExt;
    let tmp = Scratch::new("lib", "rollback");
    let s = serve(&tmp.lib()).await;
    let (status, body) = s.upload("a.zip", bandcamp("A", "X", &["old"]), false).await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    let before = std::fs::read(tmp.lib().join("A/X/01 old.flac")).unwrap();

    // A second album that can't land: its artist directory is read-only.
    let locked = tmp.lib().join("B");
    std::fs::create_dir_all(&locked).unwrap();
    std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o555)).unwrap();
    let track = |artist: &str, album: &str, title: &str| {
        flac(
            &[
                ("TITLE", title),
                ("ALBUMARTIST", artist),
                ("ALBUM", album),
                ("TRACKNUMBER", "1"),
            ],
            1,
            None,
        )
    };
    let zip = audio::zip(vec![
        Entry::File("a.flac", track("A", "X", "new")),
        Entry::File("b.flac", track("B", "Y", "why")),
    ]);
    let (status, body) = s.upload("both.zip", zip, true).await;
    let _ = std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o755));
    if status == StatusCode::CREATED {
        eprintln!("running as root: permissions don't bind, skipping");
        return;
    }
    assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR, "{body}");
    assert_eq!(
        files_under(&tmp.lib()),
        vec!["A/X/01 old.flac", "A/X/cover.jpg"],
        "the old album, whole; nothing new; nothing left in .incoming"
    );
    assert_eq!(
        std::fs::read(tmp.lib().join("A/X/01 old.flac")).unwrap(),
        before
    );
    let albums = s.browse("albums").await;
    assert_eq!(albums.len(), 1);
    let tracks = s.browse(albums[0]["id"].as_str().unwrap()).await;
    assert_eq!(tracks[0]["title"], "old");
}

/// End to end: a zip whose comment holds a second end record is refused
/// before its directory is read.
#[tokio::test]
async fn a_zip_with_a_decoy_end_record_is_refused() {
    let tmp = Scratch::new("lib", "decoy");
    let s = serve(&tmp.lib()).await;
    let mut decoy = b"PK\x05\x06".to_vec();
    decoy.extend_from_slice(&[0, 0, 0, 0, 1, 0, 1, 0, 46, 0, 0, 0, 0, 0, 0, 0, 0, 0]);
    let mut w = zip::ZipWriter::new(std::io::Cursor::new(Vec::new()));
    w.start_file("01 t.flac", zip::write::SimpleFileOptions::default())
        .unwrap();
    std::io::Write::write_all(&mut w, &flac(&[("TITLE", "t")], 1, None)).unwrap();
    w.set_raw_comment(decoy.into()).unwrap();
    let zip = w.finish().unwrap().into_inner();
    let (status, body) = s.upload("decoy.zip", zip, false).await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
    assert_eq!(
        body["error"],
        "unreadable zip: more than one end-of-central-directory record"
    );
    assert!(body.get("skipped").is_none(), "{body}");
    assert!(files_under(&tmp.lib()).is_empty());
}

/// A loose file is named, and served, as what its bytes are, not as its
/// filename or its declared content type say.
#[tokio::test]
async fn a_loose_file_is_named_and_served_as_what_it_is() {
    let tmp = Scratch::new("lib", "sniffed");
    let s = serve(&tmp.lib()).await;
    let (status, body) = s
        .upload_as("A - B - 01 Song.flac", audio::wav(1), false, "audio/flac")
        .await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    assert_eq!(files_under(&tmp.lib()), vec!["A/B/01 Song.wav"]);
    let id = body["albums"][0]["id"].as_str().unwrap().to_string();
    let track = s.browse(&id).await[0]["id"].as_str().unwrap().to_string();
    let key = track.rsplit('$').next().unwrap();
    let r = s
        .http
        .get(format!("{}/media/{key}.wav", s.base))
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), StatusCode::OK);
    assert_eq!(r.headers()[CONTENT_TYPE], "audio/wav");

    // A zip entry too: named by its bytes, not its name.
    let zip = audio::zip(vec![Entry::File("01 Other.flac", audio::wav(1))]);
    let (status, body) = s.upload("C - D.zip", zip, false).await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    assert_eq!(
        files_under(&tmp.lib()),
        vec!["A/B/01 Song.wav", "C/D/01 Other.wav"]
    );
}

/// One tag with a character XML forbids can't break a DIDL page (our own
/// client is a strict parser).
#[tokio::test]
async fn control_characters_in_tags_never_reach_didl() {
    let tmp = Scratch::new("lib", "ctrl-chars");
    let s = serve(&tmp.lib()).await;
    let track = flac(
        &[
            ("TITLE", "Bad\u{1}Title"),
            ("ARTIST", "A\u{FFFF}"),
            ("ALBUM", "Odd\u{B}Album"),
        ],
        1,
        None,
    );
    let (status, body) = s.upload_as("x.flac", track, false, "audio/flac").await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    assert_eq!(body["albums"][0]["title"], "Odd Album");
    assert_eq!(body["albums"][0]["artist"], "A");
    let id = body["albums"][0]["id"].as_str().unwrap().to_string();
    assert_eq!(s.browse(&id).await[0]["title"], "Bad Title");

    let http = &s.http;
    let desc = upnp::fetch_description(http, &format!("{}/upnp/device.xml", s.base))
        .await
        .unwrap();
    let cd = desc.service(upnp::CONTENT_DIRECTORY).unwrap().clone();
    let all = upnp::browse_children(http, &cd, &ObjectId("tracks".into()))
        .await
        .unwrap();
    assert_eq!(all[0].meta.title, "Bad Title");
}

/// An upload that stops sending is given up after the idle time (not held
/// for ever), and its turn comes back.
#[tokio::test]
async fn a_stalled_upload_times_out() {
    let tmp = Scratch::new("lib", "idle");
    let s = serve_with(&tmp.lib(), Config::default(), |l| {
        l.body_idle = Duration::from_millis(300);
    })
    .await;
    let mut c = stalled_upload(&s.base, 1000, 10).await;
    let line = first_line(&mut c, Duration::from_secs(5)).await;
    assert!(line.starts_with("HTTP/1.1 408"), "{line:?}");
    let (status, body) = s.upload("a.zip", bandcamp("A", "B", &["t"]), false).await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
}

/// Past the uploads in flight, a new one is refused at once (503), not
/// left stalling with its body unread.
#[tokio::test]
async fn uploads_beyond_their_turns_are_refused_not_stalled() {
    let tmp = Scratch::new("lib", "turns");
    let s = serve(&tmp.lib()).await;
    let a = stalled_upload(&s.base, 100_000, 10).await;
    let b = stalled_upload(&s.base, 100_000, 10).await;
    tokio::time::sleep(Duration::from_millis(300)).await;
    let (status, body) = s.upload("c.zip", bandcamp("C", "D", &["t"]), false).await;
    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE, "{body}");
    assert!(
        body["error"].as_str().unwrap().contains("another upload"),
        "{body}"
    );
    // Once they go, their turns come back.
    drop((a, b));
    let mut last = (StatusCode::OK, Value::Null);
    for _ in 0..30 {
        last = s.upload("c.zip", bandcamp("C", "D", &["t"]), false).await;
        if last.0 == StatusCode::CREATED {
            break;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    assert_eq!(last.0, StatusCode::CREATED, "{}", last.1);
}

/// Uploads in flight claim the disk space they declared, so two that would
/// each fit can't both be taken when together they don't.
#[tokio::test]
async fn parallel_uploads_cannot_overcommit_the_disk() {
    let tmp = Scratch::new("lib", "space");
    let s = serve_with(&tmp.lib(), Config::default(), |l| {
        l.max_upload = u64::MAX / 4
    })
    .await;
    let free = ingest::available(tmp.path()).unwrap();
    let reserve = 64 << 20;
    assert!(free > 4 * reserve, "the test needs some room: {free}");
    let share = (free - reserve) / 3 * 2;

    let first = stalled_upload(&s.base, share, 10).await;
    tokio::time::sleep(Duration::from_millis(300)).await;
    // `Expect: 100-continue`: the refusal needn't wait for a body.
    let head = format!(
        "POST /api/library/upload?filename=b.zip HTTP/1.1\r\n\
         Content-Type: application/zip\r\nContent-Length: {share}\r\n\
         Expect: 100-continue\r\n"
    );
    let (_, reply) = send_then_read(&s.base, &head, &[], Duration::from_secs(5)).await;
    assert!(reply.starts_with("HTTP/1.1 507"), "{reply:?}");
    assert!(reply.contains("bytes needed"), "{reply:?}");

    // With the first gone, the same upload is let in.
    drop(first);
    tokio::time::sleep(Duration::from_millis(300)).await;
    let addr = s.base.trim_start_matches("http://");
    let mut c = tokio::net::TcpStream::connect(addr).await.unwrap();
    let head = format!("{head}Host: {addr}\r\n\r\n");
    tokio::io::AsyncWriteExt::write_all(&mut c, head.as_bytes())
        .await
        .unwrap();
    let line = first_line(&mut c, Duration::from_secs(5)).await;
    assert!(line.starts_with("HTTP/1.1 100"), "{line:?}");
}

/// The early-refusal drain: a client that sends its whole body before
/// reading (as a browser upload does) gets the answer, not a reset.
#[tokio::test]
async fn refused_uploads_still_deliver_their_answer() {
    let tmp = Scratch::new("lib", "drain");
    let s = serve(&tmp.lib()).await;
    let body = vec![0u8; 32 << 20];
    let head = format!(
        "POST /api/library/upload?filename=a.zip HTTP/1.1\r\nOrigin: http://evil.example\r\n\
         Content-Type: application/zip\r\nContent-Length: {}\r\n",
        body.len()
    );
    let (sent, reply) = send_then_read(&s.base, &head, &body, Duration::from_secs(10)).await;
    assert!(sent, "the body went out whole");
    assert!(
        reply.starts_with("HTTP/1.1 403"),
        "{:?}",
        &reply[..reply.len().min(200)]
    );
    assert!(reply.to_ascii_lowercase().contains("connection: close"));
}

/// A rescan is a POST any page could send; only our own may.
#[tokio::test]
async fn rescans_come_only_from_our_own_page() {
    let tmp = Scratch::new("lib", "rescan");
    let s = serve(&tmp.lib()).await;
    let url = format!("{}/api/library/rescan", s.base);
    let r = s
        .http
        .post(&url)
        .header(ORIGIN, "http://evil.example")
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), StatusCode::FORBIDDEN);
    for origin in [Some(s.base.as_str()), None] {
        let mut req = s.http.post(&url);
        if let Some(o) = origin {
            req = req.header(ORIGIN, o);
        }
        let r = req.send().await.unwrap();
        assert_eq!(r.status(), StatusCode::OK, "{origin:?}");
        let info: Value = r.json().await.unwrap();
        assert_eq!(info["writable"], true, "{info}");
        assert!(info["free_bytes"].as_u64().unwrap() > 0, "{info}");
    }
}

/// Shutting down: a scan gives up and keeps the index it had, and uploads
/// are refused.
#[tokio::test]
async fn after_stop_scans_keep_their_index_and_uploads_are_refused() {
    let tmp = Scratch::new("lib", "stop");
    let s = serve(&tmp.lib()).await;
    let (status, _) = s.upload("a.zip", bandcamp("A", "B", &["t"]), false).await;
    assert_eq!(status, StatusCode::CREATED);
    s.local.library.stop();
    std::fs::create_dir_all(tmp.lib().join("C/D")).unwrap();
    std::fs::write(
        tmp.lib().join("C/D/01 t.flac"),
        flac(&[("TITLE", "t")], 1, None),
    )
    .unwrap();
    assert_eq!(s.local.library.rescan().end, ScanEnd::Stopped);
    assert_eq!(s.browse("albums").await.len(), 1, "the index it had");
    let (status, body) = s.upload("e.zip", bandcamp("E", "F", &["t"]), false).await;
    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE, "{body}");
    assert_eq!(body["error"], "nems is shutting down");
}

// ── Imported zips ────────────────────────────────────────────────────────────

#[tokio::test]
async fn an_imported_zip_is_known_by_its_fingerprint_while_its_album_is_there() {
    let tmp = Scratch::new("lib", "imports");
    let s = serve(&tmp.lib()).await;
    let zip = bandcamp("Quiet Artist", "Silent Flac", &TITLES);
    let fp = fingerprint(&zip);

    // Never imported: said so, and no database made to say it.
    let (status, body) = s.imported(&fp).await;
    assert_eq!(
        (status, &body),
        (StatusCode::OK, &json!({"imported": null}))
    );
    assert!(!tmp.lib().join(METADATA_DB).exists());

    let (status, body) = s
        .upload("Quiet Artist - Silent Flac.zip", zip.clone(), false)
        .await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    assert!(
        tmp.lib().join(METADATA_DB).is_file(),
        "the list of imported zips"
    );
    let (status, body) = s.imported(&fp).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let imported = &body["imported"];
    assert_eq!(imported["filename"], "Quiet Artist - Silent Flac.zip");
    assert_eq!(
        imported["albums"],
        json!([{"artist": "Quiet Artist", "title": "Silent Flac"}])
    );
    assert!(imported["imported_at"].as_u64().unwrap() > 1_700_000_000);

    // Another zip isn't it, and neither is something that isn't a fingerprint.
    let other = bandcamp("Quiet Artist", "Louder", &["One"]);
    let (_, body) = s.imported(&fingerprint(&other)).await;
    assert_eq!(body, json!({"imported": null}));
    for bad in ["nope", &fp.to_uppercase(), &fp[1..]] {
        let (status, body) = s.imported(bad).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{bad}: {body}");
    }

    // The album goes (by hand): the zip that made it can bring it back.
    std::fs::remove_dir_all(tmp.lib().join("Quiet Artist/Silent Flac")).unwrap();
    let (_, body) = s.imported(&fp).await;
    assert_eq!(body, json!({"imported": null}));
    let (status, body) = s.upload("Quiet Artist - Silent Flac.zip", zip, false).await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    assert_eq!(body["albums"][0]["replaced"], false);
    let (_, body) = s.imported(&fp).await;
    assert_eq!(body["imported"]["albums"][0]["title"], "Silent Flac");
}

#[tokio::test]
async fn a_zip_imported_before_is_refused_without_being_unpacked() {
    let tmp = Scratch::new("lib", "reimport");
    let s = serve(&tmp.lib()).await;
    let track = flac(
        &[
            ("TITLE", "Song"),
            ("ALBUMARTIST", "A"),
            ("ALBUM", "X"),
            ("TRACKNUMBER", "1"),
        ],
        1,
        None,
    );
    // The audio first, then enough of something else that the fingerprint
    // (the zip's length and its last TAIL bytes) reads none of the audio.
    let zip = audio::zip(vec![
        Entry::Stored("01 Song.flac", track.clone()),
        Entry::Stored("booklet.pdf", vec![7; TAIL as usize]),
    ]);
    let (status, body) = s.upload("A - X.zip", zip.clone(), false).await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    let files = files_under(&tmp.lib());
    assert_eq!(files, vec!["A/X/01 Song.flac"]);

    // The same zip but for one byte of its track: the same fingerprint, and
    // a track that fails its CRC the moment it is unpacked.
    let mut damaged = zip.clone();
    let at = zip.windows(4).position(|w| w == b"fLaC").unwrap() + track.len() - 1;
    damaged[at] ^= 0xFF;
    assert_eq!(fingerprint(&damaged), fingerprint(&zip));

    // Unpacked, it is nothing playable: in a library that never saw it...
    let fresh_tmp = Scratch::new("lib", "reimport-fresh");
    let fresh = serve(&fresh_tmp.lib()).await;
    let (status, body) = fresh.upload("A - X.zip", damaged.clone(), false).await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
    // ...but here it is the zip that is already in, and is never opened.
    let (status, body) = s.upload("renamed.zip", damaged.clone(), false).await;
    assert_eq!(status, StatusCode::CONFLICT, "{body}");
    assert_eq!(
        body["conflict"],
        json!({"artist": "A", "title": "X", "track": null})
    );
    assert_eq!(files_under(&tmp.lib()), files);

    // `replace` never asks the list: it unpacks, and finds what it finds.
    let (status, body) = s.upload("A - X.zip", damaged, true).await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
    assert_eq!(files_under(&tmp.lib()), files, "the album it had stays");
    let (status, body) = s.upload("A - X.zip", zip, true).await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    assert_eq!(body["albums"][0]["replaced"], true);
}

#[tokio::test]
async fn replacing_an_album_forgets_the_zip_that_made_it() {
    let tmp = Scratch::new("lib", "superseded");
    let s = serve(&tmp.lib()).await;
    let first = bandcamp("A", "X", &["old"]);
    let second = bandcamp("A", "X", &["new", "newer"]);
    let (status, body) = s.upload("first.zip", first.clone(), false).await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    let (status, body) = s.upload("second.zip", second.clone(), true).await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    assert_eq!(body["albums"][0]["replaced"], true);

    // What is in A/X now came from the second zip, and only from it.
    let (_, body) = s.imported(&fingerprint(&first)).await;
    assert_eq!(body, json!({"imported": null}));
    let (_, body) = s.imported(&fingerprint(&second)).await;
    assert_eq!(body["imported"]["filename"], "second.zip");
    // The first is still a conflict, the way any album already there is:
    // found by its tags, once unpacked.
    let (status, body) = s.upload("first.zip", first, false).await;
    assert_eq!(status, StatusCode::CONFLICT, "{body}");
    assert_eq!(
        files_under(&tmp.lib()),
        vec!["A/X/01 new.flac", "A/X/02 newer.flac", "A/X/cover.jpg"]
    );
}
