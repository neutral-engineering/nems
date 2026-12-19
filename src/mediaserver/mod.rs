//! nems as a standard UPnP/DLNA MediaServer: the local library, advertised
//! by SSDP ([`ssdp`]), described at `/upnp/device.xml`, browsed through
//! ContentDirectory:1 ([`cds`]), evented ([`gena`]), and streamed from
//! `/media` ([`media`]), all on the web UI's port. Read-only to UPnP: uploads
//! come through the web API ([`crate::ingest`]).
//!
//! The controller browses the library in-process ([`LocalServer::browse`])
//! and queues it on the WiiM with URLs built for the WiiM
//! ([`LocalServer::queue`]); everyone else gets the same tree over SOAP.

pub mod cds;
pub mod gena;
pub mod media;
pub mod ssdp;

use std::net::{IpAddr, Ipv4Addr, SocketAddr, UdpSocket};
use std::path::PathBuf;
use std::sync::Arc;

use axum::{
    Router,
    body::Body,
    extract::{ConnectInfo, Path as UrlPath, Request, State},
    http::{HeaderMap, HeaderValue, Method, StatusCode, header},
    response::{IntoResponse, Response},
    routing::{any, get, post},
};

use crate::ingest::Limits;
use crate::library::{AlbumKey, Catalog, Library, Node, Object, art_path, media_path};
use crate::model::{
    BrowseEntry, Host, LibraryInfo, LibraryStats, MediaServer, ObjectId, Playlist, PlaylistEntry,
    PlaylistId, PlaylistList, PlaylistSummary, ServerId, ServerOrigin, UpnpClass,
};
use crate::playlists::{self, Load, PlaylistError, SavedPlaylist};
use crate::upnp;

use cds::{Fault, Service};

/// What `--library`, `--name` and friends make of the local server.
#[derive(Debug, Clone)]
pub struct LocalConfig {
    pub dir: PathBuf,
    /// `uuid:…`, persisted across runs.
    pub udn: ServerId,
    /// friendlyName.
    pub name: String,
    /// The web server's port: media, SOAP and the description are on it.
    pub http_port: u16,
    /// The address `--bind` names, when it names one (not `0.0.0.0`).
    pub bind_ip: Option<IpAddr>,
    pub max_upload: u64,
}

/// This nems's own media server.
#[derive(Debug)]
pub struct LocalServer {
    pub library: Library,
    pub udn: ServerId,
    pub name: String,
    pub http_port: u16,
    pub bind_ip: Option<IpAddr>,
    pub limits: Limits,
    /// Where we are on the LAN, for listings.
    pub host: Host,
    pub events: gena::Events,
}

/// Why the library can't queue something.
#[derive(Debug, thiserror::Error)]
pub enum LocalError {
    #[error("no such object {0}")]
    NoSuchObject(ObjectId),
    #[error("{0}")]
    NotPlayable(String),
}

/// What an API read of the playlists may show.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Access {
    /// The library can't be written: it has no playlists.
    ReadOnly,
    /// Its database is unusable this run: none can be made, none are known.
    Broken,
    Writable,
}

/// A queue's worth of the library: what `Controller::play` sends the WiiM.
#[derive(Debug, Clone)]
pub struct Queue {
    pub title: Option<String>,
    pub tracks: Vec<upnp::Track>,
    pub index: usize,
}

impl LocalServer {
    pub fn new(cfg: LocalConfig) -> Self {
        let lan = cfg
            .bind_ip
            .filter(|ip| !ip.is_unspecified())
            .or_else(default_lan_ip)
            .unwrap_or(IpAddr::V4(Ipv4Addr::LOCALHOST));
        Self {
            library: Library::new(cfg.dir),
            udn: cfg.udn,
            name: cfg.name,
            http_port: cfg.http_port,
            bind_ip: cfg.bind_ip.filter(|ip| !ip.is_unspecified()),
            limits: Limits::for_upload(cfg.max_upload),
            host: Host::from(lan),
            events: gena::Events::new(),
        }
    }

    /// The listing entry (`/api/servers`).
    pub fn media_server(&self) -> MediaServer {
        MediaServer {
            id: self.udn.clone(),
            name: self.name.clone(),
            host: self.host.clone(),
            music_root: Some(ObjectId::root()),
            origin: ServerOrigin::Local,
        }
    }

    pub fn info(&self) -> LibraryInfo {
        let index = self.library.index();
        LibraryInfo {
            server: self.udn.clone(),
            root: ObjectId::root(),
            dir: self.library.dir().display().to_string(),
            albums: index.albums(),
            tracks: index.tracks(),
            bytes: index.bytes(),
            upload_limit_bytes: self.limits.max_upload,
            writable: self.library.check_writable().is_ok(),
            free_bytes: crate::ingest::available(self.library.dir()).unwrap_or(0),
        }
    }

    /// The library's totals, from one catalog so the counts agree.
    pub fn stats(&self) -> LibraryStats {
        let catalog = self.library.catalog();
        let index = catalog.index();
        LibraryStats {
            artists: index.artists(),
            albums: index.albums(),
            tracks: index.tracks(),
            duration_ms: index.duration_ms(),
            playlists: catalog.playlists().len() as u64,
        }
    }

    /// `http://ip:port` as `peer` (a renderer) reaches us: the address of
    /// the interface that routes to it, or the one `--bind` names.
    pub fn base_url_toward(&self, peer: IpAddr) -> String {
        let ip = self
            .bind_ip
            .or_else(|| local_ip_toward(peer))
            .unwrap_or(self.host.ip);
        base_url(ip, self.http_port)
    }

    /// The base for URLs in a SOAP answer: the address the asker used, if
    /// it's one a renderer elsewhere can use too; else the interface that
    /// routes to the asker; else our LAN address.
    pub fn base_url_for(&self, host_header: Option<&str>, peer: Option<IpAddr>) -> String {
        if let Some(ip) = self.bind_ip {
            return base_url(ip, self.http_port);
        }
        if let Some(h) = host_header {
            // A Host without a port means the scheme's (80): say ours.
            let addr = h
                .trim()
                .parse::<SocketAddr>()
                .map(|a| (a.ip(), a.port()))
                .or_else(|_| {
                    h.trim()
                        .trim_matches(['[', ']'])
                        .parse::<IpAddr>()
                        .map(|ip| (ip, self.http_port))
                });
            if let Ok((ip, port)) = addr
                && !ip.is_loopback()
                && !ip.is_unspecified()
            {
                return base_url(ip, port);
            }
        }
        let routed = peer
            .filter(|p| !p.is_loopback())
            .and_then(local_ip_toward)
            .filter(|ip| !ip.is_loopback());
        base_url(routed.unwrap_or(self.host.ip), self.http_port)
    }

    /// Direct children of `id`, for the web API and the TUI. Art is a path
    /// on our own origin.
    pub fn browse(&self, id: &ObjectId) -> Result<Vec<BrowseEntry>, LocalError> {
        let catalog = self.library.catalog();
        let node = Node::parse(&id.0).ok_or_else(|| LocalError::NoSuchObject(id.clone()))?;
        let kids = catalog
            .children(&node)
            .ok_or_else(|| LocalError::NoSuchObject(id.clone()))?;
        Ok(kids.iter().map(|o| o.entry(&catalog)).collect())
    }

    /// What playing `id` queues: a container's tracks from the first, or a
    /// track's siblings from it. URLs are built from `base`.
    pub fn queue(&self, id: &ObjectId, base: &str) -> Result<Queue, LocalError> {
        let catalog = self.library.catalog();
        let missing = || LocalError::NoSuchObject(id.clone());
        let node = Node::parse(&id.0).ok_or_else(missing)?;
        let obj = catalog.object(&node).ok_or_else(missing)?;
        let (container, at) = match obj {
            Object::Track { .. } => (node.parent().ok_or_else(missing)?, Some(node)),
            Object::Root
            | Object::Folder(_)
            | Object::Artist(_)
            | Object::Album(..)
            | Object::Playlist(_) => (node, None),
        };
        let parent = catalog.object(&container).ok_or_else(missing)?;
        let kids = catalog.children(&container).ok_or_else(missing)?;
        // By node, not by track: a playlist may hold the same track twice,
        // and playing the second starts there.
        let tracks: Vec<(Node, upnp::Track)> = kids
            .iter()
            .filter_map(|o| match o {
                Object::Track { .. } => Some((o.node(), device_track(o, base)?)),
                Object::Root
                | Object::Folder(_)
                | Object::Artist(_)
                | Object::Album(..)
                | Object::Playlist(_) => None,
            })
            .collect();
        if tracks.is_empty() {
            return Err(LocalError::NotPlayable(format!(
                "nothing playable in {:?}",
                parent.title()
            )));
        }
        let index = at
            .and_then(|n| tracks.iter().position(|(t, _)| *t == n))
            .unwrap_or(0);
        Ok(Queue {
            title: Some(parent.title().to_string()),
            tracks: tracks.into_iter().map(|(_, t)| t).collect(),
            index,
        })
    }

    /// Before an API read (blocking): the playlists brought up to date with
    /// the database, and whether changes can be made now.
    fn playlist_access(&self) -> Access {
        match playlists::load(&self.library) {
            Ok(Load::ReadOnly) => Access::ReadOnly,
            Ok(Load::NoDatabase | Load::Loaded { .. }) => Access::Writable,
            Err(PlaylistError::Unavailable(_)) => Access::Broken,
            // Couldn't look (another nems holding the database): what we had.
            Err(e) => {
                tracing::warn!("reading the playlists: {}", e.message());
                Access::Writable
            }
        }
    }

    /// `GET /api/playlists` (blocking): every playlist, in name order. A
    /// library that can't be written has none.
    pub fn playlists(&self) -> PlaylistList {
        let (writable, listed) = match self.playlist_access() {
            Access::ReadOnly => (false, false),
            Access::Broken => (false, true),
            Access::Writable => (true, true),
        };
        let catalog = self.library.catalog();
        PlaylistList {
            writable,
            playlists: match listed {
                true => catalog
                    .playlists()
                    .iter()
                    .map(|p| self.playlist_json(&catalog, p).summary)
                    .collect(),
                false => Vec::new(),
            },
        }
    }

    /// `GET /api/playlists/{id}` (blocking): as [`Self::playlists`] lists it.
    pub fn read_playlist(&self, id: PlaylistId) -> Option<Playlist> {
        match self.playlist_access() {
            Access::ReadOnly => None,
            Access::Broken | Access::Writable => self.playlist(id),
        }
    }

    /// One playlist as browsing sees it now, its entries as the library has
    /// them.
    pub fn playlist(&self, id: PlaylistId) -> Option<Playlist> {
        let catalog = self.library.catalog();
        let p = catalog.playlists().get(id)?;
        Some(self.playlist_json(&catalog, p))
    }

    fn playlist_json(&self, catalog: &Catalog, p: &SavedPlaylist) -> Playlist {
        let entries: Vec<PlaylistEntry> = p
            .entries()
            .iter()
            .map(|e| {
                let object_id = Node::Entry(p.id(), e.id()).id();
                match catalog.resolve(e) {
                    Some((track, album)) => PlaylistEntry {
                        entry: e.id(),
                        object_id,
                        title: track.title.clone(),
                        artist: Some(track.artist.clone()),
                        album: Some(album.title.clone()),
                        duration_ms: track.tags.duration_ms,
                        art_url: art_path(album),
                        available: true,
                    },
                    // Gone from the library: what it was when added.
                    None => PlaylistEntry {
                        entry: e.id(),
                        object_id,
                        title: e.title().to_string(),
                        artist: e.artist().map(str::to_string),
                        album: e.album().map(str::to_string),
                        duration_ms: e.duration_ms(),
                        art_url: None,
                        available: false,
                    },
                }
            })
            .collect();
        Playlist {
            summary: PlaylistSummary {
                id: p.id(),
                name: p.name().clone(),
                tracks: entries.len() as u64,
                duration_ms: entries.iter().filter_map(|e| e.duration_ms).sum(),
                updated_at: p.updated_at(),
                server: self.udn.clone(),
                object_id: Node::Playlist(p.id()).id(),
            },
            entries,
        }
    }

    /// The album whose art `url` is, when it is ours: `/media/art/<key>`
    /// relative (as the web API hands out), or absolute on our port at one
    /// of our addresses (as the WiiM reports back while playing from us).
    pub fn art_key(&self, url: &str) -> Option<AlbumKey> {
        let path = match url.strip_prefix('/') {
            Some(_) => url.to_string(),
            None => {
                let u = reqwest::Url::parse(url).ok()?;
                let ip: IpAddr = u.host_str()?.trim_matches(['[', ']']).parse().ok()?;
                let ours = u.scheme() == "http"
                    && u.port_or_known_default() == Some(self.http_port)
                    && (ip.is_loopback() || is_own_ip(ip));
                if !ours {
                    return None;
                }
                u.path().to_string()
            }
        };
        let name = path.split('?').next()?.strip_prefix("/media/art/")?;
        let key = crate::library::parse_media_name::<AlbumKey>(name)?;
        self.library.index().album(&key)?.art.as_ref()?;
        Some(key)
    }
}

/// An item as the WiiM gets it: absolute URLs from `base`.
fn device_track(obj: &Object<'_>, base: &str) -> Option<upnp::Track> {
    let Object::Track { track, album, .. } = obj else {
        return None;
    };
    let node = obj.node();
    Some(upnp::Track {
        meta: upnp::Meta {
            id: node.id(),
            parent_id: node.parent_id(),
            title: track.title.clone(),
            artist: Some(track.artist.clone()),
            album: Some(album.title.clone()),
            art_url: art_path(album).map(|p| format!("{base}{p}")),
            class: UpnpClass::Track,
        },
        res: upnp::Res {
            url: format!("{base}{}", media_path(track)),
            protocol_info: format!(
                "http-get:*:{}:{}",
                track.format.mime(),
                cds::content_features(track.format.dlna_profile())
            ),
            duration_ms: track.tags.duration_ms,
        },
    })
}

fn base_url(ip: IpAddr, port: u16) -> String {
    format!("http://{}", SocketAddr::new(ip, port))
}

/// The local address the kernel would send from to reach `peer` (a UDP
/// `connect` sends nothing).
pub fn local_ip_toward(peer: IpAddr) -> Option<IpAddr> {
    let any: SocketAddr = match peer {
        IpAddr::V4(_) => (Ipv4Addr::UNSPECIFIED, 0).into(),
        IpAddr::V6(_) => (std::net::Ipv6Addr::UNSPECIFIED, 0).into(),
    };
    let s = UdpSocket::bind(any).ok()?;
    s.connect((peer, 9)).ok()?;
    Some(s.local_addr().ok()?.ip())
}

/// This host's LAN address: the source for the SSDP multicast group.
pub fn default_lan_ip() -> Option<IpAddr> {
    local_ip_toward(IpAddr::V4(Ipv4Addr::new(239, 255, 255, 250))).filter(|ip| !ip.is_unspecified())
}

/// Whether `ip` is one of this host's interface addresses.
pub fn is_own_ip(ip: IpAddr) -> bool {
    if_addrs::get_if_addrs().is_ok_and(|addrs| addrs.iter().any(|a| a.ip() == ip))
}

/// `SERVER:` for our HTTP answers, as UDA wants it (the same as SSDP's).
pub fn server_header() -> HeaderValue {
    static SERVER: std::sync::OnceLock<HeaderValue> = std::sync::OnceLock::new();
    SERVER
        .get_or_init(|| {
            HeaderValue::from_str(ssdp::server_string()).unwrap_or_else(|_| {
                HeaderValue::from_str(&format!("UPnP/1.0 {}", crate::NAME))
                    .unwrap_or_else(|_| HeaderValue::from_static("UPnP/1.0"))
            })
        })
        .clone()
}

// ── HTTP ─────────────────────────────────────────────────────────────────────

/// The UPnP and media routes, for merging into the web server's router.
pub fn routes(local: Arc<LocalServer>) -> Router {
    Router::new()
        .route(ssdp::DESCRIPTION_PATH, get(device_xml))
        .route(cds::CD_SCPD_PATH, get(|| async { xml(cds::cd_scpd()) }))
        .route(cds::CM_SCPD_PATH, get(|| async { xml(cds::cm_scpd()) }))
        .route(
            cds::CD_CONTROL_PATH,
            post(|s, r| control(s, Service::ContentDirectory, r)),
        )
        .route(
            cds::CM_CONTROL_PATH,
            post(|s, r| control(s, Service::ConnectionManager, r)),
        )
        .route(
            cds::CD_EVENT_PATH,
            any(|s: State<Arc<LocalServer>>, r| events(s, Service::ContentDirectory, r)),
        )
        .route(
            cds::CM_EVENT_PATH,
            any(|s: State<Arc<LocalServer>>, r| events(s, Service::ConnectionManager, r)),
        )
        .route("/media/{name}", get(media_track))
        .route("/media/art/{name}", get(media_art))
        .with_state(local)
}

fn xml(body: String) -> Response {
    (
        [
            (
                header::CONTENT_TYPE,
                HeaderValue::from_static("text/xml; charset=\"utf-8\""),
            ),
            (header::SERVER, server_header()),
        ],
        body,
    )
        .into_response()
}

async fn device_xml(State(local): State<Arc<LocalServer>>) -> Response {
    xml(cds::description(&local.name, &local.udn.0))
}

async fn media_track(
    State(local): State<Arc<LocalServer>>,
    UrlPath(name): UrlPath<String>,
    req: Request,
) -> Response {
    let (parts, _) = req.into_parts();
    let r = media::track(&local.library, &name, &parts.method, &parts.headers).await;
    tracing::debug!(
        "{} /media/{name} from {}{}: {}",
        parts.method,
        parts
            .extensions
            .get::<ConnectInfo<SocketAddr>>()
            .map_or_else(|| "?".to_string(), |c| c.0.to_string()),
        parts
            .headers
            .get(header::RANGE)
            .and_then(|v| v.to_str().ok())
            .map(|r| format!(" ({r})"))
            .unwrap_or_default(),
        r.status()
    );
    r
}

async fn media_art(
    State(local): State<Arc<LocalServer>>,
    UrlPath(name): UrlPath<String>,
    method: Method,
    headers: HeaderMap,
) -> Response {
    media::art_named(&local.library, &name, &method, &headers).await
}

/// ContentDirectory's actions.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum CdAction {
    Browse,
    GetSearchCapabilities,
    GetSortCapabilities,
    GetSystemUpdateId,
}

/// ConnectionManager's actions (each a `Get…`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum CmAction {
    ProtocolInfo,
    CurrentConnectionIds,
    CurrentConnectionInfo,
}

impl CdAction {
    fn parse(s: &str) -> Option<Self> {
        Some(match s {
            "Browse" => Self::Browse,
            "GetSearchCapabilities" => Self::GetSearchCapabilities,
            "GetSortCapabilities" => Self::GetSortCapabilities,
            "GetSystemUpdateID" => Self::GetSystemUpdateId,
            _ => return None,
        })
    }
}

impl CmAction {
    fn parse(s: &str) -> Option<Self> {
        Some(match s {
            "GetProtocolInfo" => Self::ProtocolInfo,
            "GetCurrentConnectionIDs" => Self::CurrentConnectionIds,
            "GetCurrentConnectionInfo" => Self::CurrentConnectionInfo,
            _ => return None,
        })
    }
}

/// A SOAP body is a few hundred bytes; anything past this isn't one.
const MAX_SOAP: usize = 64 * 1024;

async fn control(
    State(local): State<Arc<LocalServer>>,
    service: Service,
    req: Request,
) -> Response {
    let peer = req
        .extensions()
        .get::<ConnectInfo<SocketAddr>>()
        .map(|c| c.0.ip());
    let headers = req.headers().clone();
    let host = headers.get(header::HOST).and_then(|h| h.to_str().ok());
    let Ok(body) = axum::body::to_bytes(req.into_body(), MAX_SOAP).await else {
        return soap_fault(Fault::InvalidAction);
    };
    let soap_action = headers.get("soapaction").and_then(|h| h.to_str().ok());
    let Some(call) = std::str::from_utf8(&body)
        .ok()
        .and_then(|b| cds::parse_call(b, soap_action))
    else {
        return soap_fault(Fault::InvalidAction);
    };
    let out = match service {
        Service::ContentDirectory => match CdAction::parse(&call.action) {
            None => Err(Fault::InvalidAction),
            Some(CdAction::Browse) => cds::Browse::parse(&call.args).and_then(|b| {
                let base = local.base_url_for(host, peer);
                let catalog = local.library.catalog();
                let r = cds::browse(&catalog, &b, &base)?;
                Ok(vec![
                    ("Result", r.didl),
                    ("NumberReturned", r.returned.to_string()),
                    ("TotalMatches", r.total.to_string()),
                    ("UpdateID", local.library.system_update_id().to_string()),
                ])
            }),
            Some(CdAction::GetSearchCapabilities) => Ok(vec![("SearchCaps", String::new())]),
            Some(CdAction::GetSortCapabilities) => Ok(vec![("SortCaps", cds::SORT_CAPS.into())]),
            Some(CdAction::GetSystemUpdateId) => {
                Ok(vec![("Id", local.library.system_update_id().to_string())])
            }
        },
        Service::ConnectionManager => match CmAction::parse(&call.action) {
            None => Err(Fault::InvalidAction),
            Some(CmAction::ProtocolInfo) => Ok(vec![
                ("Source", cds::source_protocol_info()),
                ("Sink", String::new()),
            ]),
            Some(CmAction::CurrentConnectionIds) => Ok(vec![("ConnectionIDs", "0".into())]),
            Some(CmAction::CurrentConnectionInfo) => {
                match call.args.get("ConnectionID").map(|s| s.trim()) {
                    Some("0") => Ok(vec![
                        ("RcsID", "-1".into()),
                        ("AVTransportID", "-1".into()),
                        ("ProtocolInfo", String::new()),
                        ("PeerConnectionManager", String::new()),
                        ("PeerConnectionID", "-1".into()),
                        ("Direction", "Output".into()),
                        ("Status", "OK".into()),
                    ]),
                    Some(_) => Err(Fault::InvalidConnectionReference),
                    None => Err(Fault::InvalidArgs),
                }
            }
        },
    };
    match out {
        Ok(out) => soap_ok(cds::response(service, &call.action, &out)),
        Err(f) => soap_fault(f),
    }
}

fn soap_headers(r: &mut Response) {
    let h = r.headers_mut();
    h.insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static("text/xml; charset=\"utf-8\""),
    );
    h.insert(header::SERVER, server_header());
    h.insert("ext", HeaderValue::from_static(""));
}

fn soap_ok(body: String) -> Response {
    let mut r = Response::new(Body::from(body));
    soap_headers(&mut r);
    r
}

fn soap_fault(f: Fault) -> Response {
    let mut r = Response::new(Body::from(f.envelope()));
    *r.status_mut() = StatusCode::INTERNAL_SERVER_ERROR;
    soap_headers(&mut r);
    r
}

async fn events(State(local): State<Arc<LocalServer>>, service: Service, req: Request) -> Response {
    let (parts, _) = req.into_parts();
    let peer = parts
        .extensions
        .get::<ConnectInfo<SocketAddr>>()
        .map(|c| c.0);
    gena::handle(&local, service, &parts.method, &parts.headers, peer)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn local(bind_ip: Option<IpAddr>) -> LocalServer {
        LocalServer::new(LocalConfig {
            dir: std::env::temp_dir().join("nems-mod-never-created"),
            udn: "uuid:mod-test".into(),
            name: "mod test".into(),
            http_port: 7373,
            bind_ip,
            max_upload: 1,
        })
    }

    /// The base for a SOAP answer's URLs comes from the Host the asker used,
    /// on our port when that Host has none, not port 80.
    #[test]
    fn soap_urls_follow_the_host_header_on_our_port() {
        let l = local(None);
        let base = |h: &str| l.base_url_for(Some(h), None);
        assert_eq!(base("192.168.77.5:7373"), "http://192.168.77.5:7373");
        assert_eq!(base("192.168.77.5"), "http://192.168.77.5:7373");
        assert_eq!(base(" 192.168.77.5 "), "http://192.168.77.5:7373");
        assert_eq!(
            base("192.168.77.5:8080"),
            "http://192.168.77.5:8080",
            "a proxy's port"
        );
        assert_eq!(base("[fe80::1]"), "http://[fe80::1]:7373");
        assert_eq!(base("[fe80::1]:7373"), "http://[fe80::1]:7373");
        let pinned = local(Some("192.168.77.9".parse().unwrap()));
        assert_eq!(
            pinned.base_url_for(Some("192.168.77.5"), None),
            "http://192.168.77.9:7373",
            "--bind wins"
        );
    }
}
