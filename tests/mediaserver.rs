//! The MediaServer's network edges over real sockets: who GENA will send
//! events to, what a Browse says when tags carry characters XML forbids,
//! and the URLs a SOAP answer builds from the `Host` it was asked on.
//!
//! Hermetic: loopback only (127.0.0.1, and 127.0.0.2 or ::1 as "someone
//! else" where the system has them), no SSDP, audio made in memory.

mod common;

use std::net::{IpAddr, SocketAddr};
use std::path::Path;
use std::time::Duration;

use axum::{Router, extract::State, http::HeaderMap, routing::any};
use common::audio::flac;
use common::scratch::Scratch;
use common::served::{self, Options, Served};
use nems::model::ObjectId;
use nems::upnp;
use reqwest::StatusCode;
use reqwest::header::{CONTENT_TYPE, HOST};
use tokio::sync::mpsc;

const UDN: &str = "uuid:00000000-0000-4000-8000-00000000cafe";

/// Serve the library at `dir` on 127.0.0.1. `bind_ip` as `--bind` would
/// set it: `None` for a wildcard bind, where SOAP URLs follow the asker.
async fn serve(dir: &Path, bind_ip: Option<IpAddr>) -> Served {
    served::serve(
        dir,
        Options {
            udn: UDN,
            bind_ip,
            ..Options::default()
        },
    )
    .await
}

/// One album, one track, its tags as given.
fn one_track(dir: &Path, tags: &[(&str, &str)]) {
    let album = dir.join("Artist").join("Album");
    std::fs::create_dir_all(&album).unwrap();
    std::fs::write(album.join("01 Track.flac"), flac(tags, 2, None)).unwrap();
}

/// An event sink at `ip`: every NOTIFY's SEQ goes down the channel.
/// The error when `ip` can't be bound here, because the address doesn't
/// exist (127.0.0.2 is only a loopback address by default on Linux, and ::1
/// needs IPv6).
async fn sink(ip: &str) -> std::io::Result<(SocketAddr, mpsc::UnboundedReceiver<String>)> {
    let (tx, rx) = mpsc::unbounded_channel::<String>();
    let app = Router::new()
        .route(
            "/ev",
            any(
                |State(tx): State<mpsc::UnboundedSender<String>>, h: HeaderMap| async move {
                    let seq = h
                        .get("seq")
                        .and_then(|v| v.to_str().ok())
                        .unwrap_or("")
                        .to_string();
                    let _ = tx.send(seq);
                },
            ),
        )
        .with_state(tx);
    let l = tokio::net::TcpListener::bind((ip, 0)).await?;
    let addr = l.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(l, app).await.unwrap() });
    Ok((addr, rx))
}

/// CallStranger (CVE-2020-12695): a SUBSCRIBE from 127.0.0.1 may only have
/// events sent back to 127.0.0.1. A callback at another address is refused,
/// and nothing is ever sent there. Where the system has no other loopback
/// address to listen on, the refusal and the filtering are still checked,
/// against a callback nothing listens at.
#[tokio::test]
async fn events_go_only_to_the_subscriber_itself() {
    let tmp = Scratch::new("ms", "gena");
    let s = serve(&tmp.lib(), Some("127.0.0.1".parse().unwrap())).await;
    // Another host than the subscriber's 127.0.0.1, listening if it can be
    // (::1 is not 127.0.0.1 to `parse_callbacks`, which compares addresses).
    let mut other = match sink("127.0.0.2").await {
        Ok(found) => Some(found),
        Err(_) => sink("::1").await.ok(),
    };
    let elsewhere: SocketAddr = other
        .as_ref()
        .map_or_else(|| "127.0.0.2:9".parse().unwrap(), |(addr, _)| *addr);
    let (own, mut own_rx) = sink("127.0.0.1").await.expect("127.0.0.1 binds");
    let sub = reqwest::Method::from_bytes(b"SUBSCRIBE").unwrap();
    let subscribe = |callback: String| {
        s.http
            .request(sub.clone(), format!("{}/upnp/event/cd", s.base))
            .header("CALLBACK", callback)
            .header("NT", "upnp:event")
            .send()
    };

    let r = subscribe(format!("<http://{elsewhere}/ev>")).await.unwrap();
    assert_eq!(r.status(), StatusCode::PRECONDITION_FAILED);
    assert!(s.local.events.is_empty());

    // Someone else's first, then our own: only our own is kept.
    let r = subscribe(format!("<http://{elsewhere}/ev><http://{own}/ev>"))
        .await
        .unwrap();
    assert_eq!(r.status(), StatusCode::OK);
    let seq = tokio::time::timeout(Duration::from_secs(5), own_rx.recv())
        .await
        .expect("the initial event, at the subscriber")
        .unwrap();
    assert_eq!(seq, "0");

    tokio::time::sleep(Duration::from_millis(300)).await;
    if let Some((_, elsewhere_rx)) = &mut other {
        assert!(
            elsewhere_rx.try_recv().is_err(),
            "nothing was ever sent to the third party"
        );
    }
}

/// A tag holding characters XML 1.0 forbids must not make the Browse
/// answer unparseable: control points would see an empty library.
#[tokio::test]
async fn a_browse_with_control_characters_in_tags_still_parses() {
    let tmp = Scratch::new("ms", "xml");
    one_track(
        &tmp.lib(),
        &[
            ("TITLE", "Bad\u{1}Title\u{b}"),
            ("ARTIST", "Ar\u{1f}tist"),
            ("ALBUM", "Al\u{2}bum"),
            ("TRACKNUMBER", "1"),
        ],
    );
    let s = serve(&tmp.lib(), Some("127.0.0.1".parse().unwrap())).await;
    let http = &s.http;
    let desc = upnp::fetch_description(http, &format!("{}/upnp/device.xml", s.base))
        .await
        .unwrap();
    let cd = desc.service(upnp::CONTENT_DIRECTORY).unwrap().clone();
    let tracks = upnp::browse_children(http, &cd, &ObjectId("tracks".into()))
        .await
        .expect("a parseable DIDL page");
    assert_eq!(tracks.len(), 1);
    let m = &tracks[0].meta;
    for text in [Some(&m.title), m.artist.as_ref(), m.album.as_ref()] {
        let text = text.unwrap();
        assert!(!text.chars().any(char::is_control), "{text:?}");
    }
    assert!(m.title.starts_with("Bad") && m.title.ends_with("Title"));
    let albums = upnp::browse_children(http, &cd, &ObjectId("albums".into()))
        .await
        .expect("the album list parses too");
    assert_eq!(albums.len(), 1);
}

/// A SOAP request whose `Host` has no port: the URLs in the answer are on
/// our port, not port 80.
#[tokio::test]
async fn soap_urls_from_a_host_without_a_port_are_on_our_port() {
    let tmp = Scratch::new("ms", "host");
    one_track(
        &tmp.lib(),
        &[("TITLE", "T"), ("ALBUM", "A"), ("ARTIST", "R")],
    );
    // A wildcard bind: the answer's URLs follow the Host the asker used.
    let s = serve(&tmp.lib(), None).await;
    let body = r#"<?xml version="1.0"?><s:Envelope xmlns:s="http://schemas.xmlsoap.org/soap/envelope/" s:encodingStyle="http://schemas.xmlsoap.org/soap/encoding/"><s:Body><u:Browse xmlns:u="urn:schemas-upnp-org:service:ContentDirectory:1"><ObjectID>tracks</ObjectID><BrowseFlag>BrowseDirectChildren</BrowseFlag><Filter>*</Filter><StartingIndex>0</StartingIndex><RequestedCount>0</RequestedCount><SortCriteria></SortCriteria></u:Browse></s:Body></s:Envelope>"#;
    let r = s
        .http
        .post(format!("{}/upnp/control/cd", s.base))
        .header(HOST, "192.168.77.5")
        .header(CONTENT_TYPE, "text/xml; charset=\"utf-8\"")
        .header(
            "SOAPACTION",
            "\"urn:schemas-upnp-org:service:ContentDirectory:1#Browse\"",
        )
        .body(body)
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), StatusCode::OK);
    let text = r.text().await.unwrap();
    let doc = roxmltree::Document::parse(&text).unwrap();
    let didl = doc
        .descendants()
        .find(|n| n.has_tag_name("Result"))
        .and_then(|n| n.text())
        .unwrap()
        .to_string();
    let items = upnp::parse_didl(&didl).unwrap();
    let track = items[0].clone().into_track().unwrap();
    let want = format!("http://192.168.77.5:{}/media/", s.port);
    assert!(
        track.res.url.starts_with(&want),
        "{} vs {want}",
        track.res.url
    );
}
