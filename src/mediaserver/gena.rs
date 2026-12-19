//! GENA eventing, as little as the description promises: SUBSCRIBE, renew,
//! UNSUBSCRIBE, the initial event, and a `SystemUpdateID` event (at most
//! one per two seconds) whenever the library changes. Control points use it
//! to notice uploads without polling.
//!
//! A `CALLBACK` is only ever the subscriber itself: we send events to the
//! address the SUBSCRIBE came from and nowhere else, so a SUBSCRIBE can't
//! point our NOTIFYs at a third host (CallStranger, CVE-2020-12695).

use std::collections::HashMap;
use std::net::{IpAddr, SocketAddr};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use axum::http::{HeaderMap, HeaderValue, Method, StatusCode, header};
use axum::response::{IntoResponse, Response};
use reqwest::Url;
use tokio::sync::Semaphore;
use tracing::debug;

use super::LocalServer;
use super::cds::{Service, source_protocol_info};

/// Subscriptions last this long unless renewed (and at most this long).
const TIMEOUT: Duration = Duration::from_secs(1800);
/// Subscriptions kept at once; the oldest goes first.
const MAX_SUBS: usize = 64;
/// Callback URLs kept per subscription (UDA tries them in order until one
/// takes the event).
const MAX_CALLBACKS: usize = 3;
/// Initial events in flight at once; a SUBSCRIBE beyond it is refused (503)
/// rather than queued.
const MAX_INITIAL: usize = 8;
/// How long one NOTIFY may take, connect to answer.
const NOTIFY_TIMEOUT: Duration = Duration::from_secs(3);
/// SystemUpdateID is moderated to 0.5 Hz.
const MODERATION: Duration = Duration::from_secs(2);

#[derive(Debug)]
pub struct Events {
    subs: Mutex<HashMap<String, Sub>>,
    http: reqwest::Client,
    initial: Arc<Semaphore>,
}

#[derive(Debug, Clone)]
struct Sub {
    service: Service,
    callbacks: Vec<Url>,
    expires: Instant,
    seq: u32,
}

impl Default for Events {
    fn default() -> Self {
        Self::new()
    }
}

impl Events {
    pub fn new() -> Self {
        Self {
            subs: Mutex::new(HashMap::new()),
            http: crate::http_client_builder()
                .timeout(NOTIFY_TIMEOUT)
                .redirect(reqwest::redirect::Policy::none())
                .build()
                .expect("reqwest client"),
            initial: Arc::new(Semaphore::new(MAX_INITIAL)),
        }
    }

    pub fn len(&self) -> usize {
        self.subs.lock().unwrap().len()
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }
}

/// `CALLBACK: <http://10.0.0.5:4000/ev><…>`, as the subscriber at `peer`
/// may give it: http URLs at `peer`'s own address (no names to resolve, no
/// other host), the first [`MAX_CALLBACKS`] of them.
fn parse_callbacks(h: &str, peer: IpAddr) -> Vec<Url> {
    let peer = peer.to_canonical();
    h.split('<')
        .filter_map(|p| p.split_once('>').map(|(u, _)| u.trim()))
        .filter_map(|u| Url::parse(u).ok())
        .filter(|url| {
            url.scheme() == "http"
                && url
                    .host_str()
                    .and_then(|h| h.trim_matches(['[', ']']).parse::<IpAddr>().ok())
                    .is_some_and(|ip| ip.to_canonical() == peer)
        })
        .take(MAX_CALLBACKS)
        .collect()
}

fn timeout_header() -> HeaderValue {
    HeaderValue::from_str(&format!("Second-{}", TIMEOUT.as_secs())).expect("ascii")
}

fn answer(sid: &str) -> Response {
    let mut r = StatusCode::OK.into_response();
    let h = r.headers_mut();
    if let Ok(v) = HeaderValue::from_str(sid) {
        h.insert("sid", v);
    }
    h.insert("timeout", timeout_header());
    h.insert(header::SERVER, super::server_header());
    h.insert(header::CONTENT_LENGTH, HeaderValue::from(0));
    r
}

fn precondition_failed() -> Response {
    StatusCode::PRECONDITION_FAILED.into_response()
}

/// SUBSCRIBE / UNSUBSCRIBE on an event URL, from `peer` (the TCP peer;
/// `None` when the server wasn't told, and then no subscription is made).
pub fn handle(
    local: &Arc<LocalServer>,
    service: Service,
    method: &Method,
    headers: &HeaderMap,
    peer: Option<SocketAddr>,
) -> Response {
    let get = |k: &str| headers.get(k).and_then(|v| v.to_str().ok()).map(str::trim);
    let events = &local.events;
    let now = Instant::now();
    match method.as_str() {
        "SUBSCRIBE" => match get("sid") {
            // A renewal names its subscription and nothing else.
            Some(sid) => {
                if get("nt").is_some() || get("callback").is_some() {
                    return StatusCode::BAD_REQUEST.into_response();
                }
                let mut subs = events.subs.lock().unwrap();
                match subs.get_mut(sid).filter(|s| s.service == service) {
                    Some(s) => {
                        s.expires = now + TIMEOUT;
                        answer(sid)
                    }
                    None => precondition_failed(),
                }
            }
            None => {
                let callbacks = match (get("callback"), peer) {
                    (Some(h), Some(peer)) => parse_callbacks(h, peer.ip()),
                    (Some(_), None) | (None, Some(_) | None) => Vec::new(),
                };
                if get("nt") != Some("upnp:event") || callbacks.is_empty() {
                    debug!(
                        "SUBSCRIBE from {} refused: no callback at its own address",
                        peer.map_or_else(|| "?".to_string(), |p| p.to_string())
                    );
                    return precondition_failed();
                }
                // The initial event's slot first: no slot, no subscription.
                let Ok(permit) = events.initial.clone().try_acquire_owned() else {
                    return StatusCode::SERVICE_UNAVAILABLE.into_response();
                };
                let sid = format!(
                    "uuid:{}",
                    crate::library::uuid_string(crate::library::random_u128())
                );
                {
                    let mut subs = events.subs.lock().unwrap();
                    subs.retain(|_, s| s.expires > now);
                    while subs.len() >= MAX_SUBS {
                        let oldest = subs
                            .iter()
                            .min_by_key(|(_, s)| s.expires)
                            .map(|(k, _)| k.clone());
                        match oldest {
                            Some(k) => subs.remove(&k),
                            None => break,
                        };
                    }
                    subs.insert(
                        sid.clone(),
                        Sub {
                            service,
                            callbacks,
                            expires: now + TIMEOUT,
                            seq: 0,
                        },
                    );
                }
                // The initial event, once they've had our answer.
                let (local, sid2) = (local.clone(), sid.clone());
                tokio::spawn(async move {
                    tokio::time::sleep(Duration::from_millis(100)).await;
                    notify(&local, &sid2).await;
                    drop(permit);
                });
                answer(&sid)
            }
        },
        "UNSUBSCRIBE" => match get("sid") {
            Some(sid) if events.subs.lock().unwrap().remove(sid).is_some() => {
                StatusCode::OK.into_response()
            }
            Some(_) | None => precondition_failed(),
        },
        _ => StatusCode::METHOD_NOT_ALLOWED.into_response(),
    }
}

/// The state variables `service` events, now.
fn propertyset(local: &LocalServer, service: Service) -> String {
    let props: Vec<(&str, String)> = match service {
        Service::ContentDirectory => vec![
            (
                "SystemUpdateID",
                local.library.system_update_id().to_string(),
            ),
            ("TransferIDs", String::new()),
        ],
        Service::ConnectionManager => vec![
            ("SourceProtocolInfo", source_protocol_info()),
            ("SinkProtocolInfo", String::new()),
            ("CurrentConnectionIDs", "0".into()),
        ],
    };
    let body: String = props
        .iter()
        .map(|(k, v)| {
            format!(
                "<e:property><{k}>{}</{k}></e:property>",
                crate::upnp::xml_escape(v)
            )
        })
        .collect();
    format!(
        "<?xml version=\"1.0\" encoding=\"utf-8\"?>\n<e:propertyset xmlns:e=\"urn:schemas-upnp-org:event-1-0\">{body}</e:propertyset>\n"
    )
}

/// Send subscription `sid` its next event.
async fn notify(local: &LocalServer, sid: &str) {
    let (sub, seq) = {
        let mut subs = local.events.subs.lock().unwrap();
        let Some(s) = subs.get_mut(sid) else {
            return;
        };
        let seq = s.seq;
        // SEQ wraps to 1, never back to the initial event's 0.
        s.seq = s.seq.checked_add(1).unwrap_or(1);
        (s.clone(), seq)
    };
    let body = propertyset(local, sub.service);
    let method = Method::from_bytes(b"NOTIFY").expect("token");
    // In order, until one takes it (UDA); each bounded by NOTIFY_TIMEOUT.
    for url in &sub.callbacks {
        let sent = local
            .events
            .http
            .request(method.clone(), url.clone())
            .header(header::CONTENT_TYPE, "text/xml; charset=\"utf-8\"")
            .header("NT", "upnp:event")
            .header("NTS", "upnp:propchange")
            .header("SID", sid)
            .header("SEQ", seq.to_string())
            .body(body.clone())
            .send()
            .await;
        match sent {
            Ok(r) if r.status().is_success() => return,
            Ok(r) => debug!("event to {url}: HTTP {}", r.status()),
            Err(e) => debug!("event to {url}: {e}"),
        }
    }
}

/// Event every ContentDirectory subscriber when `SystemUpdateID` moves.
/// Runs for as long as the library does.
pub async fn run(local: Arc<LocalServer>) {
    let mut updates = local.library.watch_updates();
    while updates.changed().await.is_ok() {
        tokio::time::sleep(MODERATION).await;
        updates.borrow_and_update();
        let sids: Vec<String> = {
            let mut subs = local.events.subs.lock().unwrap();
            let now = Instant::now();
            subs.retain(|_, s| s.expires > now);
            subs.iter()
                .filter(|(_, s)| s.service == Service::ContentDirectory)
                .map(|(k, _)| k.clone())
                .collect()
        };
        notify_all(&local, &sids).await;
    }
}

/// Send each of `sids` its next event, all at once: a subscriber that
/// stopped answering costs the others nothing.
async fn notify_all(local: &LocalServer, sids: &[String]) {
    futures_util::future::join_all(sids.iter().map(|sid| notify(local, sid))).await;
}

#[cfg(test)]
mod tests {
    use super::*;

    fn urls(v: Vec<Url>) -> Vec<String> {
        v.into_iter().map(String::from).collect()
    }

    #[test]
    fn callbacks_are_http_urls_at_the_subscribers_own_address() {
        let peer: IpAddr = "10.0.0.5".parse().unwrap();
        assert_eq!(
            urls(parse_callbacks(
                "<http://10.0.0.5:4000/ev><http://nas.local/x><https://10.0.0.5/><file:///etc>",
                peer
            )),
            ["http://10.0.0.5:4000/ev"]
        );
        // CallStranger: an event URL at anyone else is never taken.
        assert!(parse_callbacks("<http://10.0.0.6:4000/ev>", peer).is_empty());
        assert!(parse_callbacks("<http://127.0.0.1/ev>", peer).is_empty());
        assert_eq!(
            urls(parse_callbacks(
                "<http://192.168.1.1/x><http://10.0.0.5/ev>",
                peer
            )),
            ["http://10.0.0.5/ev"],
            "only the subscriber's own"
        );
        assert_eq!(
            urls(parse_callbacks(
                "<http://[fe80::1]:80/e>",
                "fe80::1".parse().unwrap()
            )),
            ["http://[fe80::1]/e"]
        );
        // An IPv4 peer on a dual-stack socket arrives mapped.
        assert_eq!(
            parse_callbacks("<http://10.0.0.5/ev>", "::ffff:10.0.0.5".parse().unwrap()).len(),
            1
        );
        assert!(
            parse_callbacks("http://10.0.0.5/ev", peer).is_empty(),
            "no angle brackets"
        );
        let many: String = (0..10).map(|i| format!("<http://10.0.0.5/{i}>")).collect();
        assert_eq!(
            urls(parse_callbacks(&many, peer)),
            [
                "http://10.0.0.5/0",
                "http://10.0.0.5/1",
                "http://10.0.0.5/2"
            ],
            "at most MAX_CALLBACKS"
        );
    }

    fn local() -> Arc<LocalServer> {
        Arc::new(LocalServer::new(super::super::LocalConfig {
            dir: std::env::temp_dir().join("nems-gena-never-created"),
            udn: "uuid:gena-test".into(),
            name: "gena test".into(),
            http_port: 1,
            bind_ip: Some(std::net::Ipv4Addr::LOCALHOST.into()),
            max_upload: 1,
        }))
    }

    fn subscribe(local: &Arc<LocalServer>, callback: &str, peer: Option<SocketAddr>) -> Response {
        let mut h = HeaderMap::new();
        h.insert("callback", HeaderValue::from_str(callback).unwrap());
        h.insert("nt", HeaderValue::from_static("upnp:event"));
        handle(
            local,
            Service::ContentDirectory,
            &Method::from_bytes(b"SUBSCRIBE").unwrap(),
            &h,
            peer,
        )
    }

    #[tokio::test]
    async fn subscribe_needs_a_known_peer_and_a_callback_there() {
        let local = local();
        let peer: SocketAddr = "127.0.0.1:5555".parse().unwrap();
        let r = subscribe(&local, "<http://127.0.0.1:9/ev>", None);
        assert_eq!(r.status(), StatusCode::PRECONDITION_FAILED, "peer unknown");
        let r = subscribe(&local, "<http://127.0.0.2:9/ev>", Some(peer));
        assert_eq!(r.status(), StatusCode::PRECONDITION_FAILED, "someone else");
        assert!(local.events.is_empty());
        let r = subscribe(&local, "<http://127.0.0.1:9/ev>", Some(peer));
        assert_eq!(r.status(), StatusCode::OK);
        assert_eq!(local.events.len(), 1);
    }

    #[tokio::test]
    async fn initial_events_in_flight_are_bounded() {
        let local = local();
        let peer: SocketAddr = "127.0.0.1:5555".parse().unwrap();
        // Hold every slot, as MAX_INITIAL slow initial events would.
        let held = local
            .events
            .initial
            .clone()
            .acquire_many_owned(MAX_INITIAL as u32)
            .await
            .unwrap();
        let r = subscribe(&local, "<http://127.0.0.1:9/ev>", Some(peer));
        assert_eq!(r.status(), StatusCode::SERVICE_UNAVAILABLE);
        assert!(local.events.is_empty(), "and nothing was subscribed");
        drop(held);
        let r = subscribe(&local, "<http://127.0.0.1:9/ev>", Some(peer));
        assert_eq!(r.status(), StatusCode::OK);
    }

    /// A subscriber whose callback takes the connection and never answers
    /// must not hold up anyone else's event.
    #[tokio::test]
    async fn a_dead_subscriber_does_not_stall_the_rest() {
        use axum::{Router, routing::any};
        let local = local();
        // Accepted by the kernel, never answered.
        let dead = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let dead_url = format!("http://{}/ev", dead.local_addr().unwrap());
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<()>();
        let sink = Router::new().route(
            "/ev",
            any(move || {
                let _ = tx.send(());
                async {}
            }),
        );
        let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let live_url = format!("http://{}/ev", l.local_addr().unwrap());
        tokio::spawn(async move { axum::serve(l, sink).await.unwrap() });

        let sub = |url: &str| Sub {
            service: Service::ContentDirectory,
            callbacks: vec![Url::parse(url).unwrap()],
            expires: Instant::now() + TIMEOUT,
            seq: 1,
        };
        {
            let mut subs = local.events.subs.lock().unwrap();
            subs.insert("dead".into(), sub(&dead_url));
            subs.insert("live".into(), sub(&live_url));
        }
        let started = Instant::now();
        let round = tokio::spawn({
            let local = local.clone();
            async move { notify_all(&local, &["dead".into(), "live".into()]).await }
        });
        tokio::time::timeout(Duration::from_secs(2), rx.recv())
            .await
            .expect("the live subscriber's event, without waiting on the dead one")
            .unwrap();
        assert!(started.elapsed() < NOTIFY_TIMEOUT);
        round.await.unwrap();
        drop(dead);
    }
}
