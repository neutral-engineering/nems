//! The UPnP side: SSDP discovery, device descriptions, SOAP actions
//! (ContentDirectory browse, AVTransport playback) and DIDL-Lite.
//!
//! Every function takes the `reqwest::Client` to use, because the caller
//! decides the TLS policy: media servers get the normal client, while calls
//! to the WiiM's own UPnP endpoints go through the device-scoped client that
//! tolerates its self-signed cert.

use std::borrow::Cow;
use std::collections::{HashMap, HashSet};
use std::fmt;
use std::net::{IpAddr, Ipv4Addr, SocketAddr, SocketAddrV4};
use std::time::Duration;

use reqwest::Url;
use tokio::net::UdpSocket;

use crate::model::{BrowseEntry, ObjectId, UpnpClass};

/// The device type nems searches for, and the one its own media server
/// advertises: a server it finds is the kind it is.
pub const MEDIA_SERVER: &str = "urn:schemas-upnp-org:device:MediaServer:1";
pub const MEDIA_RENDERER: &str = "urn:schemas-upnp-org:device:MediaRenderer:1";
/// A prefix, without the version, for [`Description::service`] to match
/// whichever ContentDirectory a server speaks. What nems's own server
/// advertises is the full `:1` type, `mediaserver::ssdp::CONTENT_DIRECTORY`.
pub const CONTENT_DIRECTORY: &str = "urn:schemas-upnp-org:service:ContentDirectory:";
pub const AV_TRANSPORT: &str = "urn:schemas-upnp-org:service:AVTransport:";

const SSDP: SocketAddrV4 = SocketAddrV4::new(Ipv4Addr::new(239, 255, 255, 250), 1900);
/// ContentDirectory's fault for an object id the server doesn't have.
const NO_SUCH_OBJECT: u32 = 701;
/// Page size for Browse. Big enough that an album is one round trip, small
/// enough that a slow NAS answers within the request timeout.
const PAGE: u32 = 200;
/// Stop paging a container after this many children: a flat "All Music"
/// view of a large library is not something to load into a queue whole.
pub const MAX_CHILDREN: usize = 5000;
/// Ceiling on a UPnP device or service description XML document.
const MAX_DESCRIPTION_BYTES: usize = 2 * 1024 * 1024;
/// Ceiling on a single SOAP reply (a 200-item Browse page of DIDL-Lite fits
/// comfortably below this).
const MAX_SOAP_BYTES: usize = 16 * 1024 * 1024;

#[derive(Debug, thiserror::Error)]
pub enum UpnpError {
    #[error("{url}: {message}")]
    Http { url: String, message: String },
    #[error("{url}: timed out")]
    Timeout { url: String },
    #[error("{url}: HTTP {status}")]
    Status { url: String, status: u16 },
    /// A ContentDirectory has no object by that id (fault 701 to Browse).
    #[error("{action}: no such object")]
    NoSuchObject { action: Action },
    #[error("{action}: UPnP error {code}{}", description.as_ref().map(|d| format!(" ({d})")).unwrap_or_default())]
    Fault {
        action: Action,
        code: u32,
        description: Option<String>,
    },
    #[error("{what}: malformed XML: {message}")]
    Xml { what: String, message: String },
    #[error("{what}: missing {missing}")]
    Missing { what: String, missing: String },
    #[error("SSDP: {0}")]
    Ssdp(#[from] std::io::Error),
}

pub type Result<T> = std::result::Result<T, UpnpError>;

// ── SSDP ─────────────────────────────────────────────────────────────────────

/// One SSDP answer.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SsdpHit {
    pub location: String,
    pub st: String,
    /// `uuid:<UDN>::<type>`: who answered, so a cached description of
    /// whatever used to be at `location` can be told apart.
    pub usn: String,
}

impl SsdpHit {
    /// The UDN part of the USN (`uuid:FF10…`), if it says one.
    pub fn udn(&self) -> Option<&str> {
        let udn = self.usn.split("::").next()?.trim();
        (!udn.is_empty()).then_some(udn)
    }
}

/// M-SEARCH for each of `targets` and collect answers for `wait`. Passive:
/// it only asks who is there.
pub async fn ssdp_search(targets: &[&str], wait: Duration) -> Result<Vec<SsdpHit>> {
    ssdp_search_at(SocketAddr::V4(SSDP), targets, wait).await
}

/// How [`ssdp_search_at`] sets up its socket for a destination. Kept apart
/// from the socket itself because on loopback the source address looks the
/// same whichever was bound, so only the plan can be tested.
#[derive(Debug, PartialEq, Eq)]
struct SocketPlan {
    local: SocketAddr,
    multicast_ttl: Option<u32>,
}

impl SocketPlan {
    /// Refuses a non-loopback IPv6 `dest`: it would need an IPv6 wildcard
    /// bind, an interface scope for link-local groups and a hop limit
    /// rather than a TTL, none of which this module's SSDP has any use for
    /// (WiiMs and DLNA servers answer on IPv4), and tokio's
    /// `UdpSocket` can't set the hop limit. Planning an IPv4 socket for it would only fail later
    /// at `send_to`, with a worse message.
    fn for_dest(dest: SocketAddr) -> Result<Self> {
        let local = if dest.ip().is_loopback() {
            // Bound to loopback, nothing a test sends can reach the LAN.
            SocketAddr::new(dest.ip(), 0)
        } else if dest.is_ipv4() {
            SocketAddr::from((Ipv4Addr::UNSPECIFIED, 0))
        } else {
            return Err(UpnpError::Ssdp(std::io::Error::new(
                std::io::ErrorKind::Unsupported,
                format!("{dest}: only IPv4 or loopback destinations can be searched"),
            )));
        };
        // Two hops: past the router a device may sit behind, no further.
        let multicast_ttl = dest.ip().is_multicast().then_some(2);
        Ok(SocketPlan {
            local,
            multicast_ttl,
        })
    }
}

/// [`ssdp_search`], asking `dest` rather than the multicast group, so tests
/// can aim it at a responder of their own. A loopback `dest` is asked from
/// a socket bound to loopback, so nothing a test sends can reach the LAN. A
/// `dest` that is IPv6 and not loopback is refused with
/// [`UpnpError::Ssdp`] (`Unsupported`) before anything is bound or sent.
pub async fn ssdp_search_at(
    dest: SocketAddr,
    targets: &[&str],
    wait: Duration,
) -> Result<Vec<SsdpHit>> {
    let plan = SocketPlan::for_dest(dest)?;
    let sock = UdpSocket::bind(plan.local).await?;
    if let Some(ttl) = plan.multicast_ttl {
        sock.set_multicast_ttl_v4(ttl)?;
    }
    let mx = wait.as_secs().clamp(1, 5);
    let msgs: Vec<String> = targets
        .iter()
        .map(|target| {
            format!(
                "M-SEARCH * HTTP/1.1\r\nHOST: {dest}\r\nMAN: \"ssdp:discover\"\r\nMX: {mx}\r\nST: {target}\r\n\r\n"
            )
        })
        .collect();
    for msg in &msgs {
        sock.send_to(msg.as_bytes(), dest).await?;
    }

    // Search again a second in (a third of the way through a shorter wait,
    // so the resend still happens): it's UDP, devices drop bursts, and a
    // missed answer costs a whole discovery round.
    let start = tokio::time::Instant::now();
    let deadline = start + wait;
    let mut resend = Some(start + Duration::from_secs(1).min(wait / 3));
    let mut seen = HashSet::new();
    let mut hits = Vec::new();
    let mut buf = vec![0u8; 4096];
    loop {
        let until = resend.map_or(deadline, |r| r.min(deadline));
        let recv = tokio::time::timeout_at(until, sock.recv_from(&mut buf)).await;
        let (len, _from) = match recv {
            Ok(Ok(got)) => got,
            // Keep what we have rather than spin on a broken socket.
            Ok(Err(_)) => break,
            Err(_) if resend.is_some() && until < deadline => {
                resend = None;
                for msg in &msgs {
                    sock.send_to(msg.as_bytes(), dest).await?;
                }
                continue;
            }
            Err(_) => break,
        };
        let Some(hit) = parse_ssdp(&String::from_utf8_lossy(&buf[..len])) else {
            continue;
        };
        if seen.insert((hit.location.clone(), hit.st.clone())) {
            hits.push(hit);
        }
    }
    Ok(hits)
}

fn parse_ssdp(pkt: &str) -> Option<SsdpHit> {
    let mut lines = pkt.lines();
    let first = lines.next()?.trim();
    if !first.starts_with("HTTP/1.1 200") && !first.starts_with("NOTIFY") {
        return None;
    }
    let mut headers = HashMap::new();
    for line in lines {
        if let Some((k, v)) = line.split_once(':') {
            headers.insert(k.trim().to_ascii_uppercase(), v.trim().to_string());
        }
    }
    let location = headers.remove("LOCATION").filter(|l| !l.is_empty())?;
    Some(SsdpHit {
        location,
        st: headers
            .remove("ST")
            .or_else(|| headers.remove("NT"))
            .unwrap_or_default(),
        usn: headers.remove("USN").unwrap_or_default(),
    })
}

// ── Device description ───────────────────────────────────────────────────────

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Description {
    pub location: String,
    pub udn: String,
    pub device_type: String,
    pub friendly_name: String,
    pub manufacturer: String,
    pub model_name: String,
    pub services: Vec<Service>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Service {
    pub service_type: String,
    /// Absolute.
    pub control_url: String,
}

impl Description {
    /// The service whose type starts with `prefix` (e.g. [`AV_TRANSPORT`]),
    /// whatever its version.
    pub fn service(&self, prefix: &str) -> Option<&Service> {
        self.services
            .iter()
            .find(|s| s.service_type.starts_with(prefix))
    }

    /// Made by LinkPlay (WiiM, Arylic, Audio Pro, …): the only renderers we
    /// will ever talk the LinkPlay HTTP API to.
    pub fn is_linkplay(&self) -> bool {
        let m = self.manufacturer.to_ascii_lowercase();
        let model = self.model_name.to_ascii_lowercase();
        // Nothing is stripped first: our own media server's description
        // names the product, and the product's name does not contain
        // "wiim", so it is no WiiM without any special case. (It once did,
        // and had to be removed from the text before looking.)
        let wiim = |s: &str| s.contains("wiim");
        m.contains("linkplay") || wiim(&m) || wiim(&model)
    }
}

pub async fn fetch_description(http: &reqwest::Client, location: &str) -> Result<Description> {
    let body = get_text(http, location).await?;
    parse_description(&body, location)
}

/// The address a URL points at, resolving a host name if it has one
/// (SSDP hands out IPs; a configured `--media-server` may not). Bounded by
/// [`crate::DEFAULT_TIMEOUT`] so a broken DNS server can't stall discovery.
pub async fn resolve_url(url: &str) -> Option<SocketAddr> {
    let url = Url::parse(url).ok()?;
    let port = url.port_or_known_default()?;
    let host = url.host_str()?.trim_matches(['[', ']']);
    match host.parse::<IpAddr>() {
        Ok(ip) => Some(SocketAddr::new(ip, port)),
        Err(_) => tokio::time::timeout(
            crate::DEFAULT_TIMEOUT,
            tokio::net::lookup_host((host, port)),
        )
        .await
        .ok()?
        .ok()?
        .next(),
    }
}

pub fn parse_description(xml: &str, location: &str) -> Result<Description> {
    with_xml(xml, "device description", |doc| {
        description_from(doc, location)
    })?
}

fn description_from(doc: &roxmltree::Document, location: &str) -> Result<Description> {
    let missing = |m: &str| UpnpError::Missing {
        what: location.to_string(),
        missing: m.to_string(),
    };
    let root = doc.root_element();
    let device = child(root, "device").ok_or_else(|| missing("<device>"))?;
    let at = Url::parse(location).map_err(|_| missing("a valid location URL"))?;
    let base = match child_text(root, "URLBase").filter(|b| !b.is_empty()) {
        Some(b) => Url::parse(&b).map_err(|_| missing("a valid base URL"))?,
        None => at.clone(),
    };

    // Embedded devices carry services too; search them all, root first.
    // Only on the host the description came from: that's the device whose
    // identity was checked, and a URLBase or controlURL naming another
    // must not steer an AVTransport write somewhere else.
    let services = device
        .descendants()
        .filter(|n| n.tag_name().name() == "service")
        .filter_map(|s| {
            let service_type = child_text(s, "serviceType")?;
            let control = base.join(&child_text(s, "controlURL")?).ok()?;
            if control.host() != at.host() {
                tracing::warn!(
                    "{location}: ignoring {service_type} at {control}: not on the host the \
                     description came from"
                );
                return None;
            }
            Some(Service {
                service_type,
                control_url: control.to_string(),
            })
        })
        .collect();

    Ok(Description {
        location: location.to_string(),
        udn: child_text(device, "UDN").unwrap_or_default(),
        device_type: child_text(device, "deviceType").unwrap_or_default(),
        friendly_name: child_text(device, "friendlyName").unwrap_or_default(),
        manufacturer: child_text(device, "manufacturer").unwrap_or_default(),
        model_name: child_text(device, "modelName").unwrap_or_default(),
        services,
    })
}

// ── SOAP ─────────────────────────────────────────────────────────────────────

/// The SOAP actions we invoke.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Action {
    Browse,
    SetAvTransportUri,
    Play,
    GetPositionInfo,
}

impl Action {
    pub fn name(self) -> &'static str {
        match self {
            Self::Browse => "Browse",
            Self::SetAvTransportUri => "SetAVTransportURI",
            Self::Play => "Play",
            Self::GetPositionInfo => "GetPositionInfo",
        }
    }

    /// Whether sending it twice leaves things as sending it once would. A
    /// request that failed on the way can't tell whether it landed, so only
    /// these are ever retried.
    fn idempotent(self) -> bool {
        match self {
            // Read-only.
            Self::Browse | Self::GetPositionInfo => true,
            // State-setting: the same URI again, or Play while playing, is
            // where the first one left the renderer.
            Self::SetAvTransportUri | Self::Play => true,
        }
    }
}

impl fmt::Display for Action {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.name())
    }
}

/// Invoke `action` and return the response's out-arguments by name.
pub async fn soap(
    http: &reqwest::Client,
    service: &Service,
    action: Action,
    args: &[(&str, &str)],
) -> Result<HashMap<String, String>> {
    let st = &service.service_type;
    let url = &service.control_url;
    let mut body = format!(
        "<?xml version=\"1.0\" encoding=\"utf-8\"?>\r\n\
         <s:Envelope xmlns:s=\"http://schemas.xmlsoap.org/soap/envelope/\" \
         s:encodingStyle=\"http://schemas.xmlsoap.org/soap/encoding/\">\
         <s:Body><u:{action} xmlns:u=\"{st}\">"
    );
    for (name, value) in args {
        body.push_str(&format!("<{name}>{}</{name}>", xml_escape(value)));
    }
    body.push_str(&format!("</u:{action}></s:Body></s:Envelope>"));

    let http_err = |e: reqwest::Error| http_error(format!("{url} ({action})"), &e);
    // A request-level failure (the connection dropped under it) can't tell
    // whether the request landed first, so only an idempotent action is
    // sent again. The WiiM drops kept-alive connections between calls (seen
    // live: SetAVTransportURI fine, the Play right after it "connection
    // closed before message completed"); the device's client keeps no idle
    // connections, which is the actual cure for that.
    let mut attempt = 0;
    let resp = loop {
        let sent = http
            .post(url)
            .header("Content-Type", "text/xml; charset=\"utf-8\"")
            .header("SOAPACTION", format!("\"{st}#{action}\""))
            .body(body.clone())
            .send()
            .await;
        match sent {
            Ok(resp) => break resp,
            Err(e)
                if action.idempotent()
                    && attempt < 2
                    && e.is_request()
                    && !e.is_timeout()
                    && !e.is_connect() =>
            {
                attempt += 1;
                tokio::time::sleep(Duration::from_millis(100)).await;
            }
            Err(e) => return Err(http_err(e)),
        }
    };
    let status = resp.status();
    let label = format!("{url} ({action})");
    let text = read_text(resp, &label, MAX_SOAP_BYTES).await?;
    if !status.is_success() {
        return Err(soap_fault(&text, action).unwrap_or(UpnpError::Status {
            url: format!("{url} ({action})"),
            status: status.as_u16(),
        }));
    }
    parse_soap_response(&text, action)
}

fn parse_soap_response(xml: &str, action: Action) -> Result<HashMap<String, String>> {
    let want = format!("{action}Response");
    with_xml(xml, action.name(), |doc| {
        let resp = doc.descendants().find(|n| n.tag_name().name() == want)?;
        Some(
            resp.children()
                .filter(|n| n.is_element())
                .map(|n| (n.tag_name().name().to_string(), node_text(n)))
                .collect(),
        )
    })?
    .ok_or_else(|| UpnpError::Missing {
        what: action.to_string(),
        missing: format!("<{want}>"),
    })
}

fn soap_fault(xml: &str, action: Action) -> Option<UpnpError> {
    with_xml(xml, action.name(), |doc| {
        let find = |name: &str| {
            doc.descendants()
                .find(|n| n.tag_name().name() == name)
                .map(node_text)
        };
        let code: u32 = find("errorCode")?.parse().ok()?;
        // Fault codes are per service (701 is "transition not available" to
        // AVTransport), so only Browse's 701 means a missing object.
        Some(match (action, code) {
            (Action::Browse, NO_SUCH_OBJECT) => UpnpError::NoSuchObject { action },
            (
                Action::Browse | Action::SetAvTransportUri | Action::Play | Action::GetPositionInfo,
                _,
            ) => UpnpError::Fault {
                action,
                code,
                description: find("errorDescription").filter(|d| !d.is_empty()),
            },
        })
    })
    .ok()?
}

// ── ContentDirectory ─────────────────────────────────────────────────────────

/// One page of `BrowseDirectChildren`, plus the server's `TotalMatches`.
pub async fn browse_page(
    http: &reqwest::Client,
    cd: &Service,
    id: &ObjectId,
    start: u32,
    count: u32,
) -> Result<(Vec<DidlObject>, u32)> {
    let out = soap(
        http,
        cd,
        Action::Browse,
        &[
            ("ObjectID", &id.0),
            ("BrowseFlag", "BrowseDirectChildren"),
            ("Filter", "*"),
            ("StartingIndex", &start.to_string()),
            ("RequestedCount", &count.to_string()),
            ("SortCriteria", ""),
        ],
    )
    .await?;
    let objects = parse_didl(out.get("Result").map_or("", String::as_str))?;
    let total = out
        .get("TotalMatches")
        .and_then(|t| t.trim().parse().ok())
        .unwrap_or(0);
    Ok((objects, total))
}

/// All direct children of `id`, capped at [`MAX_CHILDREN`].
///
/// A server that reports a `TotalMatches` is paged until that many have
/// arrived, with no request past it. One that reports none (0) is paged until
/// a page comes back empty: a short page is no sign of the end, since servers
/// have page sizes of their own. That costs one more round trip a folder, paid
/// only by servers that don't count. A page that starts with an object already
/// held means the server ignores `StartingIndex`: it is dropped and paging
/// ends, so such a server shows its first page once rather than for ever.
pub async fn browse_children(
    http: &reqwest::Client,
    cd: &Service,
    id: &ObjectId,
) -> Result<Vec<DidlObject>> {
    let mut all: Vec<DidlObject> = Vec::new();
    loop {
        let (page, total) = browse_page(http, cd, id, all.len() as u32, PAGE).await?;
        // An empty page always ends it, so a server that miscounts can't
        // loop us forever.
        let Some(first) = page.first() else { break };
        if all.iter().any(|o| o.meta.id == first.meta.id) {
            break;
        }
        all.extend(page);
        // TotalMatches of 0 means "unknown" on some servers: ask on until
        // a page is empty.
        let counted_all = total > 0 && all.len() >= total as usize;
        if counted_all || all.len() >= MAX_CHILDREN {
            break;
        }
    }
    all.truncate(MAX_CHILDREN);
    Ok(all)
}

/// `BrowseMetadata` for a single object.
pub async fn browse_metadata(
    http: &reqwest::Client,
    cd: &Service,
    id: &ObjectId,
) -> Result<DidlObject> {
    let out = soap(
        http,
        cd,
        Action::Browse,
        &[
            ("ObjectID", &id.0),
            ("BrowseFlag", "BrowseMetadata"),
            ("Filter", "*"),
            ("StartingIndex", "0"),
            ("RequestedCount", "0"),
            ("SortCriteria", ""),
        ],
    )
    .await?;
    parse_didl(out.get("Result").map_or("", String::as_str))?
        .into_iter()
        .next()
        .ok_or_else(|| UpnpError::Missing {
            what: format!("Browse {id}"),
            missing: "the object".into(),
        })
}

// ── AVTransport ──────────────────────────────────────────────────────────────

/// Load `track` into the renderer, with its metadata, and start it.
pub async fn av_play_track(http: &reqwest::Client, avt: &Service, track: &Track) -> Result<()> {
    let meta = didl_for(track);
    soap(
        http,
        avt,
        Action::SetAvTransportUri,
        &[
            ("InstanceID", "0"),
            ("CurrentURI", &track.res.url),
            ("CurrentURIMetaData", &meta),
        ],
    )
    .await?;
    soap(
        http,
        avt,
        Action::Play,
        &[("InstanceID", "0"), ("Speed", "1")],
    )
    .await?;
    Ok(())
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct PositionInfo {
    pub track_uri: Option<String>,
    pub duration_ms: Option<u64>,
    pub position_ms: Option<u64>,
}

/// `GetPositionInfo` (read-only).
pub async fn position_info(http: &reqwest::Client, avt: &Service) -> Result<PositionInfo> {
    let out = soap(http, avt, Action::GetPositionInfo, &[("InstanceID", "0")]).await?;
    Ok(PositionInfo {
        track_uri: out.get("TrackURI").filter(|u| !u.is_empty()).cloned(),
        duration_ms: out.get("TrackDuration").and_then(|d| parse_duration(d)),
        position_ms: out.get("RelTime").and_then(|d| parse_duration(d)),
    })
}

// ── DIDL-Lite ────────────────────────────────────────────────────────────────

/// What a DIDL-Lite object's id, titles and class say, whatever it is.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Meta {
    pub id: ObjectId,
    pub parent_id: ObjectId,
    pub title: String,
    pub artist: Option<String>,
    pub album: Option<String>,
    pub art_url: Option<String>,
    pub class: UpnpClass,
}

/// A container or item from a DIDL-Lite document, with what we need to play
/// it (the `res`), which the web contract's [`BrowseEntry`] leaves out.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DidlObject {
    pub meta: Meta,
    pub kind: DidlKind,
}

/// Only an item has resources, and only a container has children.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DidlKind {
    Container { child_count: Option<u32> },
    Item { res: Option<Res> },
}

/// An item with a resource the WiiM can play: what a queue holds.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Track {
    pub meta: Meta,
    pub res: Res,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Res {
    pub url: String,
    pub protocol_info: String,
    pub duration_ms: Option<u64>,
}

impl Res {
    fn mime(&self) -> String {
        self.protocol_info
            .split(':')
            .nth(2)
            .unwrap_or("")
            .to_ascii_lowercase()
    }
}

impl DidlObject {
    pub fn entry(&self) -> BrowseEntry {
        let m = &self.meta;
        match &self.kind {
            DidlKind::Container { child_count } => BrowseEntry::Container {
                id: m.id.clone(),
                parent_id: m.parent_id.clone(),
                title: m.title.clone(),
                artist: m.artist.clone(),
                art_url: m.art_url.clone(),
                child_count: *child_count,
                class: m.class.clone(),
            },
            DidlKind::Item { res } => BrowseEntry::Item {
                id: m.id.clone(),
                parent_id: m.parent_id.clone(),
                title: m.title.clone(),
                artist: m.artist.clone(),
                album: m.album.clone(),
                art_url: m.art_url.clone(),
                duration_ms: res.as_ref().and_then(|r| r.duration_ms),
                class: m.class.clone(),
                playable: self.playable_res().is_some(),
            },
        }
    }

    pub fn is_container(&self) -> bool {
        match self.kind {
            DidlKind::Container { .. } => true,
            DidlKind::Item { .. } => false,
        }
    }

    /// The resource a WiiM can play: an audio item's, never a picture's or
    /// a video's.
    pub fn playable_res(&self) -> Option<&Res> {
        let res = match &self.kind {
            DidlKind::Item { res: Some(res) } => res,
            DidlKind::Item { res: None } | DidlKind::Container { .. } => return None,
        };
        let audio = match &self.meta.class {
            UpnpClass::Track | UpnpClass::Audio => true,
            UpnpClass::Other(_) => res.mime().starts_with("audio/"),
            UpnpClass::Video
            | UpnpClass::Image
            | UpnpClass::Album
            | UpnpClass::Artist
            | UpnpClass::Genre
            | UpnpClass::Playlist
            | UpnpClass::Folder => false,
        };
        audio.then_some(res)
    }

    /// This item as something to queue, if the WiiM can play it.
    pub fn into_track(self) -> Option<Track> {
        let res = self.playable_res()?.clone();
        Some(Track {
            meta: self.meta,
            res,
        })
    }
}

pub fn parse_didl(xml: &str) -> Result<Vec<DidlObject>> {
    if xml.trim().is_empty() {
        return Ok(Vec::new());
    }
    with_xml(xml, "DIDL-Lite", |doc| {
        doc.root_element()
            .children()
            .filter(|n| n.is_element())
            .filter_map(|n| {
                let kind = match n.tag_name().name() {
                    "container" => DidlKind::Container {
                        child_count: n
                            .attribute("childCount")
                            .and_then(|c| c.trim().parse().ok()),
                    },
                    "item" => DidlKind::Item { res: pick_res(n) },
                    _ => return None,
                };
                Some(DidlObject {
                    meta: didl_meta(n),
                    kind,
                })
            })
            .collect()
    })
}

fn didl_meta(n: roxmltree::Node) -> Meta {
    let texts = |name: &'static str| {
        n.children()
            .filter(move |c| c.is_element() && c.tag_name().name() == name)
    };
    let first = |name: &'static str| texts(name).map(node_text).find(|t| !t.is_empty());
    // `upnp:artist` may repeat with roles; the unqualified or performer one
    // is the track artist, `dc:creator` the fallback.
    let artist = texts("artist")
        .find(|a| matches!(a.attribute("role"), None | Some("Performer")))
        .map(node_text)
        .filter(|t| !t.is_empty())
        .or_else(|| first("artist"))
        .or_else(|| first("creator"));

    Meta {
        id: ObjectId(n.attribute("id").unwrap_or_default().to_string()),
        parent_id: ObjectId(n.attribute("parentID").unwrap_or_default().to_string()),
        title: first("title").unwrap_or_default(),
        artist,
        album: first("album"),
        art_url: first("albumArtURI").map(|u| unescape_amp(&u)),
        class: UpnpClass::parse(&first("class").unwrap_or_default()),
    }
}

/// Servers often offer several `<res>` (original, transcodes, a cover
/// thumbnail). Take the first audio one, else the first that isn't a
/// picture.
fn pick_res(n: roxmltree::Node) -> Option<Res> {
    let all: Vec<Res> = n
        .children()
        .filter(|c| c.is_element() && c.tag_name().name() == "res")
        .filter_map(|c| {
            let url = unescape_amp(&node_text(c));
            (!url.is_empty()).then(|| Res {
                url,
                protocol_info: c.attribute("protocolInfo").unwrap_or_default().to_string(),
                duration_ms: c.attribute("duration").and_then(parse_duration),
            })
        })
        .collect();
    all.iter()
        .find(|r| r.mime().starts_with("audio/"))
        .or_else(|| all.iter().find(|r| !r.mime().starts_with("image/")))
        .cloned()
}

/// DIDL-Lite metadata describing `track`, for `SetAVTransportURI`, so the
/// renderer shows title/artist/art instead of a bare URL.
pub fn didl_for(track: &Track) -> String {
    let e = xml_escape;
    let obj = &track.meta;
    let mut s = String::from(
        "<DIDL-Lite xmlns=\"urn:schemas-upnp-org:metadata-1-0/DIDL-Lite/\" \
         xmlns:dc=\"http://purl.org/dc/elements/1.1/\" \
         xmlns:upnp=\"urn:schemas-upnp-org:metadata-1-0/upnp/\">",
    );
    s.push_str(&format!(
        "<item id=\"{}\" parentID=\"{}\" restricted=\"1\">",
        e(&obj.id.0),
        e(&obj.parent_id.0)
    ));
    s.push_str(&format!("<dc:title>{}</dc:title>", e(&obj.title)));
    if let Some(a) = &obj.artist {
        s.push_str(&format!(
            "<dc:creator>{0}</dc:creator><upnp:artist>{0}</upnp:artist>",
            e(a)
        ));
    }
    if let Some(a) = &obj.album {
        s.push_str(&format!("<upnp:album>{}</upnp:album>", e(a)));
    }
    if let Some(a) = &obj.art_url {
        s.push_str(&format!("<upnp:albumArtURI>{}</upnp:albumArtURI>", e(a)));
    }
    s.push_str(&format!(
        "<upnp:class>{}</upnp:class>",
        e(obj.class.as_upnp())
    ));
    let r = &track.res;
    let duration = r
        .duration_ms
        .map(|d| format!(" duration=\"{}\"", format_duration(d)))
        .unwrap_or_default();
    s.push_str(&format!(
        "<res protocolInfo=\"{}\"{duration}>{}</res>",
        e(&r.protocol_info),
        e(&r.url)
    ));
    s.push_str("</item></DIDL-Lite>");
    s
}

/// `H:MM:SS[.fff]` (and `MM:SS`) to milliseconds. `NOT_IMPLEMENTED` and
/// friends are `None`.
pub fn parse_duration(s: &str) -> Option<u64> {
    let s = s.trim();
    let (hms, frac) = s.split_once('.').unwrap_or((s, ""));
    let parts: Vec<u64> = hms
        .split(':')
        .map(|p| p.trim().parse().ok())
        .collect::<Option<_>>()?;
    // Checked: a garbage `99999999999999999:00:00` is no duration, not an
    // overflow.
    let hms = |h: u64, m: u64, s: u64| {
        h.checked_mul(3600)?
            .checked_add(m.checked_mul(60)?)?
            .checked_add(s)
    };
    let secs = match parts.as_slice() {
        [h, m, s] => hms(*h, *m, *s)?,
        [m, s] => hms(0, *m, *s)?,
        _ => return None,
    };
    // Fractions come as decimal digits (".346") or, per the DLNA spec, as
    // F0/F1 ("1/2"); only the former is worth the bother.
    let ms = if !frac.is_empty() && frac.bytes().all(|b| b.is_ascii_digit()) {
        let digits: String = frac.chars().chain("000".chars()).take(3).collect();
        digits.parse().unwrap_or(0)
    } else {
        0
    };
    secs.checked_mul(1000)?.checked_add(ms)
}

pub fn format_duration(ms: u64) -> String {
    let s = ms / 1000;
    format!(
        "{}:{:02}:{:02}.{:03}",
        s / 3600,
        (s / 60) % 60,
        s % 60,
        ms % 1000
    )
}

// ── XML helpers ──────────────────────────────────────────────────────────────

/// `s` as XML text or an attribute value. Characters XML 1.0 forbids
/// outright (C0 controls but tab, LF and CR; U+FFFE, U+FFFF) are dropped:
/// escaped or not, one of them makes the whole document unparseable, and a
/// stray one in a tag would blank a control point's entire Browse page.
pub fn xml_escape(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for c in s.chars() {
        match c {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&apos;"),
            '\u{0}'..='\u{8}'
            | '\u{B}'
            | '\u{C}'
            | '\u{E}'..='\u{1F}'
            | '\u{FFFE}'
            | '\u{FFFF}' => {}
            c => out.push(c),
        }
    }
    out
}

/// Parse leniently and hand the document to `f`: some media servers emit a
/// bare `&` in titles, which a strict parser rejects outright, so retry once
/// with those escaped.
fn with_xml<T>(xml: &str, what: &str, f: impl FnOnce(&roxmltree::Document) -> T) -> Result<T> {
    let trimmed = xml.trim_start_matches('\u{feff}').trim();
    let err = |e: roxmltree::Error| UpnpError::Xml {
        what: what.to_string(),
        message: e.to_string(),
    };
    match roxmltree::Document::parse(trimmed) {
        Ok(doc) => Ok(f(&doc)),
        Err(first) => {
            let Cow::Owned(fixed) = escape_bare_amps(trimmed) else {
                return Err(err(first));
            };
            let doc = roxmltree::Document::parse(&fixed).map_err(|_| err(first))?;
            Ok(f(&doc))
        }
    }
}

fn escape_bare_amps(s: &str) -> Cow<'_, str> {
    let is_entity = |rest: &str| {
        let Some(end) = rest[1..].find(';') else {
            return false;
        };
        let name = &rest[1..1 + end];
        !name.is_empty()
            && name.len() <= 10
            && (name.chars().all(|c| c.is_ascii_alphanumeric())
                || (name.starts_with('#')
                    && name[1..].chars().all(|c| c.is_ascii_hexdigit() || c == 'x')))
    };
    if !s.match_indices('&').any(|(i, _)| !is_entity(&s[i..])) {
        return Cow::Borrowed(s);
    }
    let mut out = String::with_capacity(s.len() + 16);
    for (i, c) in s.char_indices() {
        if c == '&' && !is_entity(&s[i..]) {
            out.push_str("&amp;");
        } else {
            out.push(c);
        }
    }
    Cow::Owned(out)
}

/// Some servers double-escape `&` inside URLs, leaving `&amp;` after the
/// XML layer is decoded. The controller reads a renderer's echo of a URI
/// through this too, so what it takes for "the URI we queued" can't drift
/// from what the parser made of it.
pub(crate) fn unescape_amp(s: &str) -> String {
    s.trim().replace("&amp;", "&")
}

fn child<'a, 'i>(n: roxmltree::Node<'a, 'i>, name: &str) -> Option<roxmltree::Node<'a, 'i>> {
    n.children()
        .find(|c| c.is_element() && c.tag_name().name() == name)
}

fn child_text(n: roxmltree::Node, name: &str) -> Option<String> {
    child(n, name).map(node_text)
}

fn node_text(n: roxmltree::Node) -> String {
    n.descendants()
        .filter(|d| d.is_text())
        .filter_map(|d| d.text())
        .collect::<String>()
        .trim()
        .to_string()
}

fn http_error(url: String, e: &reqwest::Error) -> UpnpError {
    if e.is_timeout() {
        UpnpError::Timeout { url }
    } else {
        UpnpError::Http {
            url,
            message: crate::wiim::describe(e),
        }
    }
}

async fn get_text(http: &reqwest::Client, url: &str) -> Result<String> {
    let http_err = |e: reqwest::Error| http_error(url.to_string(), &e);
    let resp = http.get(url).send().await.map_err(http_err)?;
    if !resp.status().is_success() {
        return Err(UpnpError::Status {
            url: url.to_string(),
            status: resp.status().as_u16(),
        });
    }
    read_text(resp, url, MAX_DESCRIPTION_BYTES).await
}

/// Read an HTTP reply into text with an upper bound on bytes buffered.
async fn read_text(mut resp: reqwest::Response, url: &str, limit: usize) -> Result<String> {
    if resp.content_length().is_some_and(|n| n > limit as u64) {
        return Err(UpnpError::Http {
            url: url.to_string(),
            message: format!("response larger than {limit} bytes"),
        });
    }
    let mut bytes = Vec::new();
    while let Some(chunk) = resp
        .chunk()
        .await
        .map_err(|e| http_error(url.to_string(), &e))?
    {
        if bytes.len().saturating_add(chunk.len()) > limit {
            return Err(UpnpError::Http {
                url: url.to_string(),
                message: format!("response larger than {limit} bytes"),
            });
        }
        bytes.extend_from_slice(&chunk);
    }
    Ok(String::from_utf8_lossy(&bytes).into_owned())
}

#[cfg(test)]
mod tests {
    use super::*;

    const SYNOLOGY_ROOT: &str = r#"<DIDL-Lite xmlns="urn:schemas-upnp-org:metadata-1-0/DIDL-Lite/" xmlns:dc="http://purl.org/dc/elements/1.1/" xmlns:upnp="urn:schemas-upnp-org:metadata-1-0/upnp/" xmlns:sec="http://www.sec.co.kr/" xmlns:dlna="urn:schemas-dlna-org:metadata-1-0/"><container id="21"  parentID="0"  restricted="1">
<dc:title>Music</dc:title>
<upnp:class>object.container</upnp:class>
</container>
<container id="32"  parentID="0"  restricted="1" childCount="4">
<dc:title>Photo</dc:title>
<upnp:class>object.container.storageFolder</upnp:class>
</container>
</DIDL-Lite>"#;

    #[test]
    fn ssdp_sockets_are_planned_per_destination() {
        let plan = |dest: &str| SocketPlan::for_dest(dest.parse().unwrap()).unwrap();
        let any = SocketAddr::from((Ipv4Addr::UNSPECIFIED, 0));
        assert_eq!(
            plan("127.0.0.1:1900"),
            SocketPlan {
                local: "127.0.0.1:0".parse().unwrap(),
                multicast_ttl: None
            },
            "a loopback destination is asked from loopback"
        );
        assert_eq!(
            plan("239.255.255.250:1900"),
            SocketPlan {
                local: any,
                multicast_ttl: Some(2)
            }
        );
        assert_eq!(
            plan("192.168.1.20:1900"),
            SocketPlan {
                local: any,
                multicast_ttl: None
            }
        );
        assert_eq!(
            plan("[::1]:1900"),
            SocketPlan {
                local: "[::1]:0".parse().unwrap(),
                multicast_ttl: None
            },
            "an IPv6 loopback destination is asked from IPv6 loopback"
        );
    }

    #[test]
    fn ssdp_refuses_ipv6_destinations_beyond_loopback_by_name() {
        for dest in ["[ff02::c]:1900", "[fe80::1]:1900", "[2001:db8::1]:1900"] {
            let err = SocketPlan::for_dest(dest.parse().unwrap()).unwrap_err();
            assert!(
                matches!(&err, UpnpError::Ssdp(e) if e.kind() == std::io::ErrorKind::Unsupported),
                "{dest}: {err:?}"
            );
            assert!(err.to_string().contains(dest), "{err}");
        }
    }

    #[test]
    fn didl_containers() {
        let objs = parse_didl(SYNOLOGY_ROOT).unwrap();
        assert_eq!(objs.len(), 2);
        assert_eq!(objs[0].meta.id, ObjectId("21".into()));
        assert_eq!(objs[0].meta.parent_id, ObjectId::root());
        assert_eq!(objs[0].meta.title, "Music");
        assert_eq!(
            (&objs[0].kind, &objs[0].meta.class),
            (
                &DidlKind::Container { child_count: None },
                &UpnpClass::Folder
            )
        );
        assert_eq!(
            objs[1].kind,
            DidlKind::Container {
                child_count: Some(4)
            }
        );
    }

    #[test]
    fn didl_item_with_res_choice_and_double_escaped_art() {
        let xml = r#"<DIDL-Lite xmlns="urn:schemas-upnp-org:metadata-1-0/DIDL-Lite/" xmlns:dc="http://purl.org/dc/elements/1.1/" xmlns:upnp="urn:schemas-upnp-org:metadata-1-0/upnp/">
<item id="t1" parentID="a1" restricted="1">
  <dc:title>Doralice &amp; Friends</dc:title>
  <dc:creator>Creator</dc:creator>
  <upnp:artist role="AlbumArtist">Album Artist</upnp:artist>
  <upnp:artist>Stan Getz</upnp:artist>
  <upnp:album>Getz/Gilberto</upnp:album>
  <upnp:albumArtURI>http://nas/art?id=1&amp;amp;size=512</upnp:albumArtURI>
  <upnp:class>object.item.audioItem.musicTrack</upnp:class>
  <res protocolInfo="http-get:*:image/jpeg:*">http://nas/cover.jpg</res>
  <res protocolInfo="http-get:*:audio/mpeg:*" duration="0:06:55.346">http://10.0.0.41:8200/MediaItems/22.mp3</res>
</item>
<item id="p1" parentID="a1"><dc:title>Pic</dc:title><upnp:class>object.item.imageItem.photo</upnp:class>
  <res protocolInfo="http-get:*:image/jpeg:*">http://nas/p.jpg</res></item>
</DIDL-Lite>"#;
        let objs = parse_didl(xml).unwrap();
        let o = &objs[0];
        assert_eq!(o.meta.title, "Doralice & Friends");
        assert_eq!(o.meta.artist.as_deref(), Some("Stan Getz"));
        assert_eq!(
            o.meta.art_url.as_deref(),
            Some("http://nas/art?id=1&size=512")
        );
        let res = o.playable_res().unwrap();
        assert_eq!(res.url, "http://10.0.0.41:8200/MediaItems/22.mp3");
        assert_eq!(res.duration_ms, Some(415_346));
        assert!(
            objs[1].playable_res().is_none(),
            "the WiiM can't play pictures"
        );
        // The metadata we hand the renderer round-trips through our parser.
        let track = o.clone().into_track().unwrap();
        let back = parse_didl(&didl_for(&track)).unwrap()[0]
            .clone()
            .into_track()
            .unwrap();
        assert_eq!(
            (&back.meta.title, &back.meta.class),
            (&o.meta.title, &UpnpClass::Track)
        );
        assert_eq!(back.res.url, res.url);
    }

    #[test]
    fn bare_ampersand_is_tolerated() {
        let xml = r#"<DIDL-Lite xmlns="urn:schemas-upnp-org:metadata-1-0/DIDL-Lite/" xmlns:dc="http://purl.org/dc/elements/1.1/"><container id="1" parentID="0"><dc:title>Simon & Garfunkel &amp; co</dc:title></container></DIDL-Lite>"#;
        assert_eq!(
            parse_didl(xml).unwrap()[0].meta.title,
            "Simon & Garfunkel & co"
        );
    }

    #[test]
    fn durations() {
        assert_eq!(parse_duration("00:02:46"), Some(166_000));
        assert_eq!(parse_duration("1:00:00.25"), Some(3_600_250));
        assert_eq!(parse_duration("03:05"), Some(185_000));
        assert_eq!(parse_duration("NOT_IMPLEMENTED"), None);
        assert_eq!(format_duration(166_500), "0:02:46.500");
        // Garbage that would overflow is no duration (and no debug panic).
        assert_eq!(parse_duration("18446744073709551615:00:00"), None);
        assert_eq!(parse_duration("0:00:18446744073709551615"), None);
        assert_eq!(parse_duration("5124095576030431:00:00"), None);
    }

    #[test]
    fn description_and_soap_response() {
        let xml = r#"<?xml version="1.0"?>
<root xmlns="urn:schemas-upnp-org:device-1-0"><device>
<deviceType>urn:schemas-upnp-org:device:MediaRenderer:1</deviceType>
<friendlyName>someone&apos;s room</friendlyName><manufacturer>Linkplay Technology Inc.</manufacturer>
<modelName>WiiM Sound Speaker</modelName><UDN>uuid:abc</UDN>
<serviceList><service><serviceType>urn:schemas-upnp-org:service:AVTransport:1</serviceType>
<controlURL>/upnp/control/rendertransport1</controlURL></service></serviceList>
</device></root>"#;
        let d = parse_description(xml, "http://10.0.0.203:49152/description.xml").unwrap();
        assert!(d.is_linkplay());
        // Our own media server says what it is everywhere in its
        // description, and none of it is taken for a WiiM.
        let ours = parse_description(
            &crate::mediaserver::cds::description("nems on box", "uuid:x"),
            "http://10.0.0.5:7373/upnp/device.xml",
        )
        .unwrap();
        assert!(!ours.is_linkplay(), "{ours:?}");
        // A real WiiM is recognised by either of its two names: the maker
        // alone, or the model alone, is enough; neither is not.
        let at = "http://10.0.0.203:49152/description.xml";
        let linkplay = |maker: &str, model: &str| {
            let xml = xml
                .replace("Linkplay Technology Inc.", maker)
                .replace("WiiM Sound Speaker", model);
            parse_description(&xml, at).unwrap().is_linkplay()
        };
        assert!(linkplay("Linkplay Technology Inc.", "Sound Speaker"));
        assert!(linkplay("Acme", "WiiM Sound Speaker"));
        assert!(!linkplay("Acme", "Sound Speaker"));
        assert_eq!(d.friendly_name, "someone's room");
        assert_eq!(
            d.service(AV_TRANSPORT).unwrap().control_url,
            "http://10.0.0.203:49152/upnp/control/rendertransport1"
        );

        let resp = "<s:Envelope xmlns:s=\"http://schemas.xmlsoap.org/soap/envelope/\"><s:Body>\n<u:GetPositionInfoResponse xmlns:u=\"urn:schemas-upnp-org:service:AVTransport:1\">\r\n<Track>0</Track>\r\n<TrackDuration>00:02:46</TrackDuration>\r\n<TrackURI>http://x/a.flac</TrackURI>\r\n<RelTime>00:01:52</RelTime>\r\n</u:GetPositionInfoResponse>\r\n</s:Body> </s:Envelope>";
        let out = parse_soap_response(resp, Action::GetPositionInfo).unwrap();
        assert_eq!(out["TrackURI"], "http://x/a.flac");
        assert_eq!(parse_duration(&out["RelTime"]), Some(112_000));

        let fault = "<s:Envelope xmlns:s=\"http://schemas.xmlsoap.org/soap/envelope/\"><s:Body><s:Fault><detail><UPnPError><errorCode>701</errorCode><errorDescription>No such object</errorDescription></UPnPError></detail></s:Fault></s:Body></s:Envelope>";
        let e = soap_fault(fault, Action::Browse).unwrap();
        assert!(matches!(e, UpnpError::NoSuchObject { .. }), "{e:?}");
        // The same code from AVTransport is something else entirely.
        let e = soap_fault(fault, Action::Play).unwrap();
        assert_eq!(e.to_string(), "Play: UPnP error 701 (No such object)");
    }

    /// The control URL is only ever on the host the description came from
    /// (T10): a URLBase or absolute controlURL elsewhere loses the service.
    #[test]
    fn services_are_pinned_to_the_descriptions_host() {
        let doc = |url_base: &str, control: &str| {
            format!(
                r#"<root xmlns="urn:schemas-upnp-org:device-1-0">{url_base}<device>
<manufacturer>Linkplay</manufacturer><UDN>uuid:abc</UDN><serviceList>
<service><serviceType>urn:schemas-upnp-org:service:AVTransport:1</serviceType>
<controlURL>{control}</controlURL></service></serviceList></device></root>"#
            )
        };
        let at = "http://192.168.77.38:49152/description.xml";
        let avt = |xml: String| {
            parse_description(&xml, at)
                .unwrap()
                .service(AV_TRANSPORT)
                .map(|s| s.control_url.clone())
        };
        assert_eq!(
            avt(doc("", "/upnp/control/rendertransport1")),
            Some("http://192.168.77.38:49152/upnp/control/rendertransport1".into())
        );
        assert_eq!(
            avt(doc(
                "<URLBase>http://192.168.77.38:59152/</URLBase>",
                "ctl/avt"
            )),
            Some("http://192.168.77.38:59152/ctl/avt".into()),
            "the same host on another port is the same device"
        );
        assert_eq!(
            avt(doc(
                "<URLBase>http://192.168.77.99:49152/</URLBase>",
                "/ctl"
            )),
            None,
            "URLBase on another host"
        );
        assert_eq!(
            avt(doc("", "http://192.168.77.99:49152/ctl")),
            None,
            "absolute controlURL on another host"
        );
        assert_eq!(avt(doc("", "http://evil.example/ctl")), None);
    }

    /// Control characters XML forbids never reach a document we emit: a
    /// title with them still parses.
    #[test]
    fn forbidden_xml_characters_are_dropped() {
        let nasty = "a\u{1}b\u{8}c\u{b}d\u{c}e\u{1f}f\u{fffe}g\u{ffff}h\u{0}";
        assert_eq!(xml_escape(nasty), "abcdefgh");
        assert_eq!(xml_escape("tab\there\nnew\rline"), "tab\there\nnew\rline");
        assert_eq!(xml_escape("<&>"), "&lt;&amp;&gt;");
        let track = Track {
            meta: Meta {
                id: ObjectId("t\u{2}1".into()),
                parent_id: ObjectId::root(),
                title: nasty.into(),
                artist: Some("x\u{7}y".into()),
                album: None,
                art_url: None,
                class: UpnpClass::Track,
            },
            res: Res {
                url: "http://192.168.77.5:7373/media/x.flac".into(),
                protocol_info: "http-get:*:audio/flac:*".into(),
                duration_ms: None,
            },
        };
        let didl = didl_for(&track);
        roxmltree::Document::parse(&didl).unwrap();
        assert_eq!(parse_didl(&didl).unwrap()[0].meta.title, "abcdefgh");
    }

    #[test]
    fn ssdp_response_headers() {
        let pkt = "HTTP/1.1 200 OK\r\nCACHE-CONTROL: max-age=1800\r\nLocation: http://10.0.0.41:8200/rootDesc.xml\r\nST: urn:schemas-upnp-org:device:MediaServer:1\r\nUSN: uuid:FF10A1B2::urn:schemas-upnp-org:device:MediaServer:1\r\n\r\n";
        let hit = parse_ssdp(pkt).unwrap();
        assert_eq!(hit.location, "http://10.0.0.41:8200/rootDesc.xml");
        assert_eq!(hit.st, MEDIA_SERVER);
        assert_eq!(hit.udn(), Some("uuid:FF10A1B2"));
    }

    #[tokio::test]
    async fn oversized_upnp_reply_is_refused() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        use tokio::net::TcpListener;

        async fn serve_once(response: &'static [u8]) -> (String, reqwest::Response) {
            let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
            let addr = listener.local_addr().unwrap();
            tokio::spawn(async move {
                let (mut sock, _) = listener.accept().await.unwrap();
                let mut req = [0u8; 512];
                let _ = sock.read(&mut req).await;
                let _ = sock.write_all(response).await;
                let _ = sock.shutdown().await;
            });
            let url = format!("http://{addr}/description.xml");
            let resp = crate::http_client_builder()
                .build()
                .unwrap()
                .get(&url)
                .send()
                .await
                .unwrap();
            (url, resp)
        }

        // Declared Content-Length past the cap is refused immediately.
        let (url, resp) =
            serve_once(b"HTTP/1.1 200 OK\r\nContent-Length: 99999999\r\nConnection: close\r\n\r\n")
                .await;
        let err = read_text(resp, &url, 64).await.unwrap_err();
        assert!(matches!(err, UpnpError::Http { .. }), "{err:?}");

        // Unannounced streaming body past the cap is stopped.
        let (url, resp) = serve_once(
            b"HTTP/1.1 200 OK\r\nConnection: close\r\n\r\n<root>0123456789012345678901234567890123456789</root>",
        )
        .await;
        let err = read_text(resp, &url, 24).await.unwrap_err();
        assert!(matches!(err, UpnpError::Http { .. }), "{err:?}");

        // A reply within the cap succeeds.
        let (url, resp) = serve_once(b"HTTP/1.1 200 OK\r\nContent-Length: 7\r\n\r\n<root/>").await;
        assert_eq!(read_text(resp, &url, 24).await.unwrap(), "<root/>");
    }
}
