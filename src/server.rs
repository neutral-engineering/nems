//! The JSON API under `/api`, and the embedded web UI on every other path.

use std::convert::Infallible;
use std::net::{IpAddr, SocketAddr};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use axum::{
    Json, Router,
    extract::{
        DefaultBodyLimit, Path, Query, Request, State,
        rejection::{JsonRejection, QueryRejection},
    },
    http::{HeaderMap, HeaderValue, Method, StatusCode, Uri, header},
    middleware::{self, Next},
    response::{
        IntoResponse, Response,
        sse::{Event, KeepAlive, Sse},
    },
    routing::{get, post},
};
use futures_util::StreamExt;
use futures_util::stream::{self, Stream};
use tracing::{info, warn};

use crate::controller::{Art, ArtError, ControlError, Controller};
use crate::imports::{self, Fingerprint};
use crate::ingest::{self, Cutoff, IngestError, Job};
use crate::library::AlbumKey;
use crate::mediaserver::{self, LocalServer};
use crate::model::{
    AddEntries, AddedAlbum, ArtQuery, BrowseQuery, CmdRequest, DeviceRequest, DeviceSelector,
    EntryOrder, ErrorBody, ImportStatus, ImportedAlbum, ImportedZip, NewPlaylist, PlayRequest,
    PlaylistId, RenamePlaylist, ServerInfo, SleevenotePairRequest, SleevenoteSyncRequest, Snapshot,
    UploadQuery, UploadResult, VersionInfo,
};
use crate::playlists::{self, PlaylistError};
use crate::sleevenote::SleevenoteError;
use crate::upnp::UpnpError;
use crate::wiim::WiimError;

/// The web UI, built by `build.rs` into `$OUT_DIR/site` (gzipped there, so
/// the source tree's `www/build` is never touched).
#[derive(sppl::RustEmbed)]
#[folder = "$OUT_DIR/site"]
#[crate_path = "sppl::rust_embed"]
struct Site;

#[derive(Clone)]
struct AppState {
    ctrl: Controller,
    hosts: AllowedHosts,
    /// When the router was built, which is at startup.
    started: Started,
    /// Open `/api/events` streams.
    listeners: Listeners,
    /// How long `/api/events` stays quiet before it repeats the snapshot.
    sse_idle_resend: Duration,
}

#[derive(Clone, Copy)]
struct Started {
    at: Instant,
    unix_s: u64,
}

impl Started {
    fn now() -> Self {
        Self {
            at: Instant::now(),
            unix_s: SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map_or(0, |d| d.as_secs()),
        }
    }
}

/// How many SSE streams are open. Each stream holds a [`Listening`], which
/// counts it out again when the stream is dropped, however it ends.
#[derive(Clone, Default)]
struct Listeners(Arc<AtomicU64>);

impl Listeners {
    fn join(&self) -> Listening {
        self.0.fetch_add(1, Ordering::Relaxed);
        Listening(self.0.clone())
    }

    fn count(&self) -> u64 {
        self.0.load(Ordering::Relaxed)
    }
}

struct Listening(Arc<AtomicU64>);

impl Drop for Listening {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::Relaxed);
    }
}

/// The `Host` names the API answers to, against DNS rebinding: a page on
/// `evil.example` that re-points its own name at this machine must not be
/// able to drive the speaker. IP literals (any port) and `localhost` always
/// pass; names must be this machine's, or allowed with `--allow-host`.
#[derive(Debug, Clone, Default)]
pub struct AllowedHosts {
    /// Lowercase, without a trailing dot.
    names: Vec<String>,
}

impl AllowedHosts {
    /// This machine's hostname (and `<hostname>.local`), plus `extra`.
    pub fn new(extra: impl IntoIterator<Item = String>) -> Self {
        let mut hosts = Self::only(extra);
        if let Some(name) = machine_hostname() {
            let name = normalize_name(&name);
            hosts.names.push(format!("{name}.local"));
            hosts.names.push(name);
        }
        hosts
    }

    /// Exactly `names`, without asking the machine its name (tests).
    pub fn only(names: impl IntoIterator<Item = String>) -> Self {
        Self {
            names: names
                .into_iter()
                .map(|n| normalize_name(&n))
                .filter(|n| !n.is_empty())
                .collect(),
        }
    }

    /// Whether a request whose `Host` header is `host` may use the API.
    pub fn permits(&self, host: &str) -> bool {
        let Some(name) = host_name(host) else {
            return false;
        };
        if name.trim_matches(['[', ']']).parse::<IpAddr>().is_ok() {
            return true;
        }
        let name = normalize_name(name);
        name == "localhost" || name.ends_with(".localhost") || self.names.contains(&name)
    }
}

fn normalize_name(name: &str) -> String {
    name.trim().trim_end_matches('.').to_ascii_lowercase()
}

/// The name part of a `Host` header (`[::1]:7373` → `[::1]`,
/// `localhost:7373` → `localhost`); `None` when it isn't one.
fn host_name(host: &str) -> Option<&str> {
    let host = host.trim();
    let (name, port) = if host.starts_with('[') {
        let end = host.find(']')?;
        let (name, rest) = host.split_at(end + 1);
        (name, rest.strip_prefix(':'))
    } else {
        match host.rsplit_once(':') {
            Some((name, port)) => (name, Some(port)),
            None => (host, None),
        }
    };
    let port_ok = port.is_none_or(|p| !p.is_empty() && p.bytes().all(|b| b.is_ascii_digit()));
    (port_ok && !name.is_empty()).then_some(name)
}

/// This machine's name, from the kernel.
pub fn machine_hostname() -> Option<String> {
    let from_file = |p: &str| std::fs::read_to_string(p).ok();
    let from_cmd = || {
        let out = std::process::Command::new("hostname").output().ok()?;
        out.status
            .success()
            .then(|| String::from_utf8_lossy(&out.stdout).into_owned())
    };
    from_file("/proc/sys/kernel/hostname")
        .or_else(|| from_file("/etc/hostname"))
        .or_else(from_cmd)
        .map(|h| h.trim().to_string())
        .filter(|h| !h.is_empty())
}

pub fn router(ctrl: Controller, hosts: AllowedHosts) -> Router {
    router_with(ctrl, hosts, SSE_IDLE_RESEND)
}

/// [`router`], with `/api/events` repeating the snapshot after
/// `sse_idle_resend` of quiet instead of [`SSE_IDLE_RESEND`], so a test can
/// see the resend without waiting 15 s for it.
pub fn router_with(ctrl: Controller, hosts: AllowedHosts, sse_idle_resend: Duration) -> Router {
    let state = AppState {
        ctrl,
        hosts,
        started: Started::now(),
        listeners: Listeners::default(),
        sse_idle_resend,
    };
    let api = Router::new()
        .route("/state", get(state_handler))
        .route("/events", get(events))
        .route("/cmd", post(cmd))
        .route("/servers", get(servers))
        .route("/browse", get(browse))
        .route("/play", post(play))
        .route("/presets", get(presets))
        .route("/devices", get(devices))
        .route("/device", post(device))
        .route("/art", get(art))
        .route("/version", get(version))
        .route("/info", get(info))
        .route("/library", get(library))
        .route("/library/rescan", post(rescan))
        .route("/library/imports/{fingerprint}", get(imported))
        // Its own limit, enforced while streaming to disk; never buffered,
        // and no timeout: unpacking a 1.5 GB album takes a while.
        .route(
            "/library/upload",
            post(upload).layer(DefaultBodyLimit::disable()),
        )
        .merge(
            Router::new()
                .route("/playlists", get(playlist_list).post(create_playlist))
                .route(
                    "/playlists/{id}",
                    get(playlist).patch(rename_playlist).delete(delete_playlist),
                )
                .route(
                    "/playlists/{id}/entries",
                    post(add_entries).put(order_entries),
                )
                .route_layer(middleware::from_fn(same_origin_changes)),
        );
    let api = if state.ctrl.sleevenote().is_some() {
        api.merge(
            Router::new()
                .route("/sleevenote", get(sleevenote_get))
                .route("/sleevenote/discover", post(sleevenote_discover))
                .route("/sleevenote/code", post(sleevenote_code))
                .route(
                    "/sleevenote/pair",
                    post(sleevenote_pair).delete(sleevenote_unpair),
                )
                .route("/sleevenote/sync", post(sleevenote_sync))
                .route_layer(middleware::from_fn(same_origin_changes)),
        )
    } else {
        api
    };
    let api = api
        // Unknown API paths answer in JSON, never with the SPA's index.html.
        .fallback(|| async { ApiError::NoRoute })
        // Every /api path, the fallback included.
        .layer(middleware::from_fn_with_state(state.clone(), check_host))
        .with_state(state.clone());

    let mut app = Router::new().nest("/api", api);
    if let Some(local) = state.ctrl.local() {
        // UPnP and media: renderers and control points, which reach us by
        // the IP our SSDP gave them. A rebinding page sends its own name.
        app = app.merge(
            mediaserver::routes(local.clone()).layer(middleware::from_fn_with_state(
                state.clone(),
                check_host_lenient,
            )),
        );
    }
    app.fallback_service(sppl::axum::router::<Site>())
}

/// Serve [`router`] on `listener` until `shutdown` resolves.
pub async fn serve(
    listener: tokio::net::TcpListener,
    ctrl: Controller,
    hosts: AllowedHosts,
    shutdown: impl Future<Output = ()> + Send + 'static,
) -> std::io::Result<()> {
    // The peer's address: a SOAP answer's URLs come from the interface
    // that routes to it.
    axum::serve(
        listener,
        router(ctrl, hosts).into_make_service_with_connect_info::<SocketAddr>(),
    )
    .with_graceful_shutdown(shutdown)
    .await
}

fn host_of(req: &Request) -> Option<&str> {
    host_in(req.headers(), req.uri())
}

fn host_in<'a>(headers: &'a HeaderMap, uri: &'a Uri) -> Option<&'a str> {
    headers
        .get(header::HOST)
        .and_then(|h| h.to_str().ok())
        .or_else(|| uri.authority().map(|a| a.as_str()))
}

async fn check_host(State(s): State<AppState>, req: Request, next: Next) -> Response {
    let host = host_of(&req).unwrap_or("");
    if s.hosts.permits(host) {
        next.run(req).await
    } else {
        ApiError::ForbiddenHost(host.to_string()).into_response()
    }
}

/// As [`check_host`], but a request without any `Host` passes: old DLNA
/// renderers speak HTTP/1.0 without one, and a browser always sends it.
async fn check_host_lenient(State(s): State<AppState>, req: Request, next: Next) -> Response {
    match host_of(&req) {
        Some(host) if !s.hosts.permits(host) => {
            ApiError::ForbiddenHost(host.to_string()).into_response()
        }
        Some(_) | None => next.run(req).await,
    }
}

/// Every way an API call fails. Rendered as `{"error": "..."}`.
#[derive(Debug, thiserror::Error)]
pub enum ApiError {
    #[error(transparent)]
    Control(#[from] ControlError),
    #[error("{0}")]
    Json(#[from] JsonRejection),
    #[error("{0}")]
    Query(#[from] QueryRejection),
    #[error("bad device: {0}")]
    BadSelector(String),
    #[error("no such endpoint")]
    NoRoute,
    #[error(
        "host {0:?} isn't allowed to use the API; start nems with --allow-host <name> to allow it"
    )]
    ForbiddenHost(String),
    /// A change (an upload, a rescan, a playlist edit) from a page on
    /// another origin.
    #[error("changes from {0:?} aren't accepted: only from this nems's own page")]
    CrossOrigin(String),
    #[error("this nems serves no library")]
    NoLibrary,
    /// A path's playlist id that isn't one of ours at all.
    #[error("no such playlist {0:?}")]
    BadPlaylistId(String),
    #[error("not a zip's fingerprint: {0:?} (64 lowercase hex digits)")]
    BadFingerprint(String),
    #[error(transparent)]
    Ingest(#[from] IngestError),
    #[error(transparent)]
    Playlist(#[from] PlaylistError),
    #[error(transparent)]
    Sleevenote(#[from] SleevenoteError),
    /// A blocking task (a scan, an unpack) panicked or was cancelled.
    #[error("an internal task failed")]
    Task(#[source] tokio::task::JoinError),
}

impl ApiError {
    fn status(&self) -> StatusCode {
        match self {
            Self::Control(e) => control_status(e),
            Self::Json(r) => r.status(),
            Self::Query(r) => r.status(),
            Self::BadSelector(_) | Self::BadFingerprint(_) => StatusCode::BAD_REQUEST,
            Self::NoRoute | Self::NoLibrary | Self::BadPlaylistId(_) => StatusCode::NOT_FOUND,
            Self::ForbiddenHost(_) | Self::CrossOrigin(_) => StatusCode::FORBIDDEN,
            Self::Ingest(e) => ingest_status(e),
            Self::Playlist(e) => playlist_status(e),
            Self::Sleevenote(e) => sleevenote_status(e),
            Self::Task(_) => StatusCode::INTERNAL_SERVER_ERROR,
        }
    }
}

/// Every way an upload fails, as a status.
pub fn ingest_status(e: &IngestError) -> StatusCode {
    match e {
        IngestError::Conflict(_) => StatusCode::CONFLICT,
        IngestError::TooLarge { .. }
        | IngestError::Expanded { .. }
        | IngestError::TooManyEntries { .. } => StatusCode::PAYLOAD_TOO_LARGE,
        IngestError::ContentType(_) | IngestError::NotMedia => StatusCode::UNSUPPORTED_MEDIA_TYPE,
        IngestError::NoAudio { .. } | IngestError::BadZip(_) => StatusCode::UNPROCESSABLE_ENTITY,
        IngestError::NoSpace { .. } => StatusCode::INSUFFICIENT_STORAGE,
        IngestError::ReadOnly { .. } | IngestError::Busy | IngestError::Stopping => {
            StatusCode::SERVICE_UNAVAILABLE
        }
        IngestError::Interrupted(Cutoff::Idle(_)) => StatusCode::REQUEST_TIMEOUT,
        IngestError::Interrupted(Cutoff::Stream(_)) => StatusCode::BAD_REQUEST,
        IngestError::Io { .. } => StatusCode::INTERNAL_SERVER_ERROR,
    }
}

/// Every way a playlist call fails, as a status.
pub fn playlist_status(e: &PlaylistError) -> StatusCode {
    match e {
        PlaylistError::NoSuchPlaylist(_) | PlaylistError::NoSuchObject(_) => StatusCode::NOT_FOUND,
        PlaylistError::UnknownEntry(_) | PlaylistError::DuplicateEntry(_) => {
            StatusCode::UNPROCESSABLE_ENTITY
        }
        // As a zip with too many entries is.
        PlaylistError::TooMany => StatusCode::PAYLOAD_TOO_LARGE,
        // As an upload to a library that can't be written is.
        PlaylistError::ReadOnly { .. } | PlaylistError::Unavailable(_) => {
            StatusCode::SERVICE_UNAVAILABLE
        }
        PlaylistError::Db(_) if e.is_unavailable() => StatusCode::SERVICE_UNAVAILABLE,
        PlaylistError::Db(_) => StatusCode::INTERNAL_SERVER_ERROR,
    }
}

/// Every way a Sleevenote sync call fails, as a status.
pub fn sleevenote_status(e: &SleevenoteError) -> StatusCode {
    match e {
        SleevenoteError::NoLibrary => StatusCode::NOT_FOUND,
        SleevenoteError::ReadOnly(_) => StatusCode::SERVICE_UNAVAILABLE,
        SleevenoteError::NotPaired | SleevenoteError::BadCode(_) | SleevenoteError::BadHost(_) => {
            StatusCode::BAD_REQUEST
        }
        SleevenoteError::Busy => StatusCode::CONFLICT,
        SleevenoteError::NotFound(_) => StatusCode::NOT_FOUND,
        SleevenoteError::WrongDevice { .. }
        | SleevenoteError::CertMismatch
        | SleevenoteError::Http(_)
        | SleevenoteError::Ftp(_) => StatusCode::BAD_GATEWAY,
        SleevenoteError::Db(p) => playlist_status(p),
        SleevenoteError::Io(_) => StatusCode::INTERNAL_SERVER_ERROR,
    }
}

fn control_status(e: &ControlError) -> StatusCode {
    match e {
        ControlError::NoDevice => StatusCode::SERVICE_UNAVAILABLE,
        ControlError::UnknownDevice(_)
        | ControlError::UnknownServer(_)
        | ControlError::NoSuchObject(_) => StatusCode::NOT_FOUND,
        ControlError::Superseded | ControlError::DeviceChanged { .. } => StatusCode::CONFLICT,
        ControlError::NotPlayable(_) => StatusCode::UNPROCESSABLE_ENTITY,
        ControlError::WrongDevice { .. } => StatusCode::BAD_GATEWAY,
        ControlError::Art(e) => match e {
            ArtError::NotShown | ArtError::NotArt => StatusCode::NOT_FOUND,
            ArtError::BadUrl(_) => StatusCode::BAD_REQUEST,
            ArtError::TooLarge => StatusCode::PAYLOAD_TOO_LARGE,
            ArtError::NotRaster => StatusCode::UNSUPPORTED_MEDIA_TYPE,
            ArtError::Timeout => StatusCode::GATEWAY_TIMEOUT,
            ArtError::Status(_) | ArtError::Fetch(_) => StatusCode::BAD_GATEWAY,
        },
        // The device or a server failing us.
        ControlError::Device(e) => match e {
            WiimError::Timeout { .. } => StatusCode::GATEWAY_TIMEOUT,
            WiimError::Unsupported { .. }
            | WiimError::DeviceFailed { .. }
            | WiimError::Http { .. }
            | WiimError::Parse { .. } => StatusCode::BAD_GATEWAY,
        },
        ControlError::Upnp(e) => match e {
            UpnpError::Timeout { .. } => StatusCode::GATEWAY_TIMEOUT,
            UpnpError::NoSuchObject { .. } => StatusCode::NOT_FOUND,
            UpnpError::Http { .. }
            | UpnpError::Status { .. }
            | UpnpError::Fault { .. }
            | UpnpError::Xml { .. }
            | UpnpError::Missing { .. }
            | UpnpError::Ssdp(_) => StatusCode::BAD_GATEWAY,
        },
    }
}

impl IntoResponse for ApiError {
    fn into_response(self) -> Response {
        let message = match &self {
            Self::Json(r) => r.body_text(),
            Self::Query(r) => r.body_text(),
            // With its causes: "unreadable zip: invalid Zip archive: …".
            Self::Ingest(e) => e.message(),
            Self::Playlist(e) => e.message(),
            Self::Sleevenote(e) => e.message(),
            Self::Control(_)
            | Self::BadSelector(_)
            | Self::NoRoute
            | Self::ForbiddenHost(_)
            | Self::CrossOrigin(_)
            | Self::NoLibrary
            | Self::BadPlaylistId(_)
            | Self::BadFingerprint(_)
            | Self::Task(_) => self.to_string(),
        };
        let mut body = ErrorBody {
            error: message,
            conflict: None,
            skipped: None,
        };
        // What a UI needs to offer "replace", or to say what was in there.
        match &self {
            Self::Ingest(IngestError::Conflict(c)) => body.conflict = Some(c.clone()),
            Self::Ingest(IngestError::NoAudio { skipped }) if !skipped.is_empty() => {
                body.skipped = Some(skipped.clone());
            }
            Self::Ingest(_)
            | Self::Playlist(_)
            | Self::Sleevenote(_)
            | Self::Json(_)
            | Self::Query(_)
            | Self::Control(_)
            | Self::BadSelector(_)
            | Self::NoRoute
            | Self::ForbiddenHost(_)
            | Self::CrossOrigin(_)
            | Self::NoLibrary
            | Self::BadPlaylistId(_)
            | Self::BadFingerprint(_)
            | Self::Task(_) => {}
        }
        (self.status(), Json(body)).into_response()
    }
}

type ApiResult<T> = Result<T, ApiError>;

async fn state_handler(State(s): State<AppState>) -> impl IntoResponse {
    Json(s.ctrl.snapshot())
}

/// With nothing new for this long, `/api/events` repeats the current
/// snapshot: browsers can't see `:` comment keep-alives, so the UI treats
/// silence as a dead stream. `SSE_IDLE_RESEND_MS` in
/// `www/src/lib/live.svelte.ts` mirrors it: change the two together.
pub const SSE_IDLE_RESEND: Duration = Duration::from_secs(15);

/// Where an SSE stream is: about to send its first snapshot, or waiting for
/// the next change.
enum Feed {
    First,
    Waiting,
}

async fn events(State(s): State<AppState>) -> Sse<impl Stream<Item = Result<Event, Infallible>>> {
    // The current snapshot first, so a new client draws immediately, then
    // one per change, or a repeat after `idle` (SSE_IDLE_RESEND) of quiet.
    // Ends when the controller does; axum drops it when the client goes.
    let rx = s.ctrl.subscribe();
    let listening = s.listeners.join();
    let idle = s.sse_idle_resend;
    let stream = stream::unfold(
        (rx, Feed::First, listening),
        move |(mut rx, feed, l)| async move {
            match feed {
                Feed::First => {}
                Feed::Waiting => match tokio::time::timeout(idle, rx.changed()).await {
                    Ok(Ok(())) | Err(_) => {}
                    Ok(Err(_)) => return None,
                },
            }
            let snap = rx.borrow_and_update().clone();
            Some((Ok(event(&snap)), (rx, Feed::Waiting, l)))
        },
    );
    Sse::new(stream).keep_alive(KeepAlive::default())
}

fn event(snap: &Snapshot) -> Event {
    Event::default()
        .json_data(snap)
        .unwrap_or_else(|_| Event::default().comment("unserializable snapshot"))
}

async fn cmd(
    State(s): State<AppState>,
    body: Result<Json<CmdRequest>, JsonRejection>,
) -> ApiResult<StatusCode> {
    let Json(CmdRequest { cmd, device }) = body?;
    match device {
        Some(host) => s.ctrl.command_on(&host, cmd).await?,
        None => s.ctrl.command(cmd).await?,
    }
    Ok(StatusCode::NO_CONTENT)
}

async fn servers(State(s): State<AppState>) -> impl IntoResponse {
    Json(s.ctrl.servers().await)
}

async fn browse(
    State(s): State<AppState>,
    q: Result<Query<BrowseQuery>, QueryRejection>,
) -> ApiResult<impl IntoResponse> {
    let Query(q) = q?;
    Ok(Json(s.ctrl.browse(&q.server, &q.id).await?))
}

async fn play(
    State(s): State<AppState>,
    body: Result<Json<PlayRequest>, JsonRejection>,
) -> ApiResult<StatusCode> {
    let Json(b) = body?;
    match &b.device {
        Some(host) => s.ctrl.play_on(host, &b.server, &b.id).await?,
        None => s.ctrl.play(&b.server, &b.id).await?,
    }
    Ok(StatusCode::NO_CONTENT)
}

async fn presets(State(s): State<AppState>) -> ApiResult<impl IntoResponse> {
    Ok(Json(s.ctrl.presets().await?))
}

async fn devices(State(s): State<AppState>) -> impl IntoResponse {
    Json(s.ctrl.devices().await)
}

async fn device(
    State(s): State<AppState>,
    body: Result<Json<DeviceRequest>, JsonRejection>,
) -> ApiResult<StatusCode> {
    let Json(b) = body?;
    let target: DeviceSelector = b.host.parse().map_err(ApiError::BadSelector)?;
    s.ctrl.select_device(&target).await?;
    Ok(StatusCode::NO_CONTENT)
}

/// Art the browser can't load itself (a WiiM's self-signed https) comes
/// through here; everything else is a redirect to where it lives. What we
/// serve is a raster image the browser must not reinterpret, and could
/// never run script if it did.
async fn art(
    State(s): State<AppState>,
    q: Result<Query<ArtQuery>, QueryRejection>,
    headers: HeaderMap,
) -> ApiResult<Response> {
    let Query(q) = q?;
    Ok(match s.ctrl.art(&q.url).await? {
        Art::Local(key) => local_art(&s, key, &headers).await?,
        Art::Image {
            content_type,
            bytes,
        } => (
            [
                (header::CONTENT_TYPE, HeaderValue::from_static(content_type)),
                (
                    header::CACHE_CONTROL,
                    HeaderValue::from_static("max-age=86400"),
                ),
                (
                    header::X_CONTENT_TYPE_OPTIONS,
                    HeaderValue::from_static("nosniff"),
                ),
                (
                    header::CONTENT_SECURITY_POLICY,
                    HeaderValue::from_static("sandbox"),
                ),
            ],
            bytes,
        )
            .into_response(),
        Art::Redirect(url) => {
            let loc = HeaderValue::from_str(&url)
                .map_err(|_| ControlError::from(ArtError::BadUrl("unusable URL")))?;
            (StatusCode::FOUND, [(header::LOCATION, loc)]).into_response()
        }
    })
}

/// A cover in our own library, straight off the disk (no size cap: a
/// Bandcamp cover can be 10 MB).
async fn local_art(s: &AppState, key: AlbumKey, headers: &HeaderMap) -> ApiResult<Response> {
    let local = s.ctrl.local().ok_or(ApiError::NoLibrary)?;
    Ok(mediaserver::media::art(&local.library, key, &Method::GET, headers).await)
}

async fn version() -> impl IntoResponse {
    Json(VersionInfo {
        version: crate::VERSION.to_string(),
    })
}

async fn info(State(s): State<AppState>) -> impl IntoResponse {
    Json(ServerInfo {
        version: crate::VERSION.to_string(),
        uptime_s: s.started.at.elapsed().as_secs(),
        started_at: s.started.unix_s,
        memory_rss_bytes: crate::process::rss_bytes(),
        // Hundredths of a second are plenty.
        cpu_s: crate::process::cpu_seconds().map(|c| (c * 100.0).round() / 100.0),
        listeners: s.listeners.count(),
        devices: s.ctrl.devices().await.len() as u64,
        discovery_in_s: s.ctrl.discovery_in_s(),
        library: s.ctrl.local().map(|l| l.stats()),
    })
}

fn local(s: &AppState) -> ApiResult<&Arc<LocalServer>> {
    s.ctrl.local().ok_or(ApiError::NoLibrary)
}

async fn library(State(s): State<AppState>) -> ApiResult<impl IntoResponse> {
    Ok(Json(local(&s)?.info()))
}

/// `POST /api/library/rescan`. A POST without a body is a "simple"
/// request any page could send, so a foreign `Origin` is refused.
async fn rescan(State(s): State<AppState>, req: Request) -> ApiResult<impl IntoResponse> {
    check_origin(&req)?;
    let local = local(&s)?.clone();
    let l = local.clone();
    let report = tokio::task::spawn_blocking(move || l.library.rescan())
        .await
        .map_err(ApiError::Task)?;
    crate::library::log_scan(local.library.dir(), &report);
    Ok(Json(local.info()))
}

// ── Playlists ────────────────────────────────────────────────────────────────

/// Off the async runtime: every playlist call does file or database I/O.
/// `GET /api/library/imports/{fingerprint}`: what the zip with that
/// fingerprint became, if it went into the library and is still all there.
/// What a page asks before it uploads a zip; nothing is changed, so any
/// origin may.
async fn imported(
    State(s): State<AppState>,
    Path(fingerprint): Path<String>,
) -> ApiResult<impl IntoResponse> {
    let fingerprint: Fingerprint = fingerprint
        .parse()
        .map_err(|()| ApiError::BadFingerprint(ingest::printable(&fingerprint)))?;
    let local = local(&s)?.clone();
    let found = blocking(move || imports::find(&local.library, fingerprint)).await??;
    Ok(Json(ImportStatus {
        imported: found.map(|i| ImportedZip {
            filename: i.filename,
            imported_at: i.imported_at,
            albums: i
                .albums
                .into_iter()
                .map(|a| ImportedAlbum {
                    artist: a.artist,
                    title: a.title,
                })
                .collect(),
        }),
    }))
}

async fn blocking<T: Send + 'static>(f: impl FnOnce() -> T + Send + 'static) -> ApiResult<T> {
    tokio::task::spawn_blocking(f).await.map_err(ApiError::Task)
}

/// The playlist a path names; anything that can't be one of our ids is no
/// such playlist, not a malformed request.
fn playlist_id(raw: &str) -> ApiResult<PlaylistId> {
    raw.parse()
        .map_err(|_| ApiError::BadPlaylistId(raw.to_string()))
}

/// What a change answers with: the playlist as it is now.
fn changed(local: &LocalServer, id: PlaylistId) -> ApiResult<crate::model::Playlist> {
    local
        .playlist(id)
        .ok_or(ApiError::Playlist(PlaylistError::NoSuchPlaylist(id)))
}

async fn playlist_list(State(s): State<AppState>) -> ApiResult<impl IntoResponse> {
    let local = local(&s)?.clone();
    Ok(Json(blocking(move || local.playlists()).await?))
}

async fn playlist(
    State(s): State<AppState>,
    Path(id): Path<String>,
) -> ApiResult<impl IntoResponse> {
    let id = playlist_id(&id)?;
    let local = local(&s)?.clone();
    let p = blocking(move || local.read_playlist(id)).await?;
    Ok(Json(p.ok_or(ApiError::Playlist(
        PlaylistError::NoSuchPlaylist(id),
    ))?))
}

async fn create_playlist(
    State(s): State<AppState>,
    body: Result<Json<NewPlaylist>, JsonRejection>,
) -> ApiResult<Response> {
    let local = local(&s)?.clone();
    let Json(b) = body?;
    let made = blocking(move || {
        let ids = b.ids.unwrap_or_default();
        let id = playlists::create(&local.library, &b.name, &ids)?;
        changed(&local, id)
    })
    .await??;
    info!(
        "made playlist {} {:?}",
        made.summary.id,
        made.summary.name.as_str()
    );
    Ok((StatusCode::CREATED, Json(made)).into_response())
}

async fn rename_playlist(
    State(s): State<AppState>,
    Path(id): Path<String>,
    body: Result<Json<RenamePlaylist>, JsonRejection>,
) -> ApiResult<impl IntoResponse> {
    let id = playlist_id(&id)?;
    let local = local(&s)?.clone();
    let Json(b) = body?;
    let p = blocking(move || {
        playlists::rename(&local.library, id, &b.name)?;
        changed(&local, id)
    })
    .await??;
    Ok(Json(p))
}

async fn delete_playlist(
    State(s): State<AppState>,
    Path(id): Path<String>,
) -> ApiResult<StatusCode> {
    let id = playlist_id(&id)?;
    let local = local(&s)?.clone();
    blocking(move || playlists::delete(&local.library, id)).await??;
    info!("deleted playlist {id}");
    Ok(StatusCode::NO_CONTENT)
}

async fn add_entries(
    State(s): State<AppState>,
    Path(id): Path<String>,
    body: Result<Json<AddEntries>, JsonRejection>,
) -> ApiResult<impl IntoResponse> {
    let id = playlist_id(&id)?;
    let local = local(&s)?.clone();
    let Json(b) = body?;
    let p = blocking(move || {
        playlists::add(&local.library, id, &b.ids)?;
        changed(&local, id)
    })
    .await??;
    Ok(Json(p))
}

fn sleevenote(s: &AppState) -> ApiResult<crate::sleevenote::SleevenoteSync> {
    s.ctrl.sleevenote().cloned().ok_or(ApiError::NoRoute)
}

async fn sleevenote_get(State(s): State<AppState>) -> ApiResult<impl IntoResponse> {
    let sn = sleevenote(&s)?;
    Ok(Json(blocking(move || sn.status()).await?))
}

fn optional_sync_req(body: axum::body::Bytes) -> ApiResult<SleevenoteSyncRequest> {
    if body.iter().all(u8::is_ascii_whitespace) {
        return Ok(SleevenoteSyncRequest::default());
    }
    serde_json::from_slice(&body)
        .map_err(|e| ApiError::Sleevenote(SleevenoteError::BadHost(format!("invalid JSON: {e}"))))
}

async fn sleevenote_discover(
    State(s): State<AppState>,
    body: axum::body::Bytes,
) -> ApiResult<impl IntoResponse> {
    let req = optional_sync_req(body)?;
    let status = sleevenote(&s)?.discover(req).await?;
    Ok(Json(status))
}

async fn sleevenote_code(
    State(s): State<AppState>,
    body: axum::body::Bytes,
) -> ApiResult<impl IntoResponse> {
    let req = optional_sync_req(body)?;
    let status = sleevenote(&s)?.request_code(req).await?;
    Ok(Json(status))
}

async fn sleevenote_pair(
    State(s): State<AppState>,
    body: Result<Json<SleevenotePairRequest>, JsonRejection>,
) -> ApiResult<impl IntoResponse> {
    let Json(req) = body?;
    let status = sleevenote(&s)?.pair(req).await?;
    Ok(Json(status))
}

async fn sleevenote_unpair(State(s): State<AppState>) -> ApiResult<impl IntoResponse> {
    let status = sleevenote(&s)?.unpair().await?;
    Ok(Json(status))
}

async fn sleevenote_sync(
    State(s): State<AppState>,
    body: axum::body::Bytes,
) -> ApiResult<Response> {
    let req = optional_sync_req(body)?;
    let status = sleevenote(&s)?.start_sync(req).await?;
    Ok((StatusCode::ACCEPTED, Json(status)).into_response())
}

async fn order_entries(
    State(s): State<AppState>,
    Path(id): Path<String>,
    body: Result<Json<EntryOrder>, JsonRejection>,
) -> ApiResult<impl IntoResponse> {
    let id = playlist_id(&id)?;
    let local = local(&s)?.clone();
    let Json(b) = body?;
    let p = blocking(move || {
        playlists::reorder(&local.library, id, &b.entries)?;
        changed(&local, id)
    })
    .await??;
    Ok(Json(p))
}

/// Whether `origin` (`http://10.0.0.150:7373`) is the page at `host`
/// (`10.0.0.150:7373`). A `Host` without a port matches either default.
fn same_origin(origin: &str, host: &str) -> bool {
    let Ok(o) = reqwest::Url::parse(origin) else {
        return false;
    };
    let (Some(o_host), Some(o_port)) = (o.host_str(), o.port_or_known_default()) else {
        return false;
    };
    if !matches!(o.scheme(), "http" | "https") {
        return false;
    }
    let Some(h_name) = host_name(host) else {
        return false;
    };
    let h_port = host[h_name.len()..]
        .strip_prefix(':')
        .and_then(|p| p.parse::<u16>().ok());
    let names_match = o_host
        .trim_matches(['[', ']'])
        .eq_ignore_ascii_case(h_name.trim_matches(['[', ']']).trim_end_matches('.'));
    names_match
        && match h_port {
            Some(p) => p == o_port,
            None => matches!(o_port, 80 | 443),
        }
}

/// A request that changes the library must come from our own page, when
/// it says where it comes from at all (a browser always does for a POST).
fn check_origin(req: &Request) -> ApiResult<()> {
    let Some(origin) = req.headers().get(header::ORIGIN) else {
        return Ok(());
    };
    let origin = origin.to_str().unwrap_or("");
    let host = host_of(req).unwrap_or("");
    if same_origin(origin, host) {
        Ok(())
    } else {
        warn!(
            "refused {} {} from origin {origin:?} (host {host:?})",
            req.method(),
            req.uri().path()
        );
        Err(ApiError::CrossOrigin(origin.to_string()))
    }
}

/// [`check_origin`] for every playlist route that changes something,
/// before its body is read.
async fn same_origin_changes(req: Request, next: Next) -> Response {
    let changes = !matches!(*req.method(), Method::GET | Method::HEAD);
    if changes && let Err(e) = check_origin(&req) {
        return e.into_response();
    }
    next.run(req).await
}

/// How much of a refused upload's body is read (and thrown away) before
/// the answer, and for how long at most. Closing on an unread body makes
/// the kernel reset the connection, and a browser that sees the reset
/// before the answer reports "status 0" instead of what we said.
const DRAIN_BYTES: u64 = 64 * 1024 * 1024;
const DRAIN_TIME: Duration = Duration::from_secs(5);

/// Refuse an upload: read what's left of the body (bounded), then answer
/// with `Connection: close`. A client that sent `Expect: 100-continue`
/// hasn't sent the body and is waiting for this answer: nothing to read.
async fn refuse<S, B, E>(e: ApiError, headers: &HeaderMap, body: &mut S) -> Response
where
    S: Stream<Item = Result<B, E>> + Unpin,
    B: AsRef<[u8]>,
{
    let waiting = headers
        .get(header::EXPECT)
        .and_then(|v| v.to_str().ok())
        .is_some_and(|v| v.trim().eq_ignore_ascii_case("100-continue"));
    if !waiting {
        let mut read: u64 = 0;
        let drained = tokio::time::timeout(DRAIN_TIME, async {
            while let Some(Ok(chunk)) = body.next().await {
                read += chunk.as_ref().len() as u64;
                if read >= DRAIN_BYTES {
                    break;
                }
            }
        })
        .await;
        if drained.is_err() {
            info!("gave up draining a refused upload after {read} bytes");
        }
    }
    let mut r = e.into_response();
    r.headers_mut()
        .insert(header::CONNECTION, HeaderValue::from_static("close"));
    r
}

/// Everything about an upload that can be checked before reading its
/// body; with a turn to upload and a job holding the disk space the
/// request declared.
fn admit(
    s: &AppState,
    q: Result<Query<UploadQuery>, QueryRejection>,
    req: &Request,
) -> ApiResult<(Arc<LocalServer>, UploadQuery, Job)> {
    let local = local(s)?.clone();
    let Query(q) = q?;
    check_origin(req)?;
    let headers = req.headers();
    let ct = headers
        .get(header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok());
    ingest::check_content_type(ct)?;
    let limits = local.limits;
    let declared = headers
        .get(header::CONTENT_LENGTH)
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.trim().parse::<u64>().ok());
    if let Some(n) = declared.filter(|n| *n > limits.max_upload) {
        info!("refused a {n}-byte upload (limit {})", limits.max_upload);
        return Err(IngestError::TooLarge {
            limit: limits.max_upload,
        }
        .into());
    }
    let slot = local.library.uploads().slot()?;
    let job = Job::create(&local.library, slot, declared)?;
    Ok((local, q, job))
}

/// Close a job off the async runtime, before answering: its scratch space
/// is gone by the time the client hears back.
async fn close(job: Job) {
    if let Err(e) = tokio::task::spawn_blocking(move || job.close()).await {
        warn!("cleaning up an upload: {e}");
    }
}

/// `POST /api/library/upload?filename=…[&replace=true]`, the raw file as
/// the body. Every check that doesn't need the body comes before reading
/// any of it; a refusal reads (and drops) what the client is sending
/// before it answers, with `Connection: close`.
async fn upload(
    State(s): State<AppState>,
    q: Result<Query<UploadQuery>, QueryRejection>,
    req: Request,
) -> Response {
    let admitted = admit(&s, q, &req);
    let (parts, body) = req.into_parts();
    let mut body = body.into_data_stream();
    let (local, q, mut job) = match admitted {
        Ok(a) => a,
        Err(e) => return refuse(e, &parts.headers, &mut body).await,
    };

    let filename = ingest::printable(&q.filename);
    let declared = parts
        .headers
        .get(header::CONTENT_LENGTH)
        .and_then(|v| v.to_str().ok());
    info!(
        "receiving {filename:?}{}",
        declared.map(|n| format!(", {n} bytes")).unwrap_or_default()
    );
    if let Err(e) = ingest::receive(&mut job, &mut body, &local.limits, &local.library).await {
        warn!("upload of {filename:?} failed: {}", e.message());
        close(job).await;
        return match e {
            // Nothing more is coming: there's nothing to drain.
            IngestError::Interrupted(_) => {
                let mut r = ApiError::from(e).into_response();
                r.headers_mut()
                    .insert(header::CONNECTION, HeaderValue::from_static("close"));
                r
            }
            e => refuse(e.into(), &parts.headers, &mut body).await,
        };
    }

    let l = local.clone();
    let name = filename.clone();
    let done = tokio::task::spawn_blocking(move || {
        let outcome = ingest::ingest(&l.library, &mut job, &name, q.replace, &l.limits);
        job.close();
        outcome
    })
    .await;
    let outcome = match done {
        Ok(Ok(o)) => o,
        Ok(Err(e)) => {
            info!("upload {filename:?} refused: {}", e.message());
            return ApiError::from(e).into_response();
        }
        Err(e) => return ApiError::Task(e).into_response(),
    };
    if !outcome.skipped.is_empty() {
        info!(
            "upload {filename:?}: skipped {}",
            ingest::summarize(&outcome.skipped)
        );
    }
    let result = UploadResult {
        albums: outcome
            .albums
            .into_iter()
            .map(|a| AddedAlbum {
                id: mediaserver::cds::album_id(AlbumKey::of(&a.rel_dir)),
                artist: a.artist,
                title: a.title,
                tracks: a.tracks,
                server: local.udn.clone(),
                replaced: a.replaced,
            })
            .collect(),
        skipped: outcome.skipped,
    };
    (StatusCode::CREATED, Json(result)).into_response()
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use crate::model::{Command, Host};

    use super::*;

    /// `device` sits flat beside `cmd`/`value` (and `server`/`id`), for
    /// every kind of command, unit variants included; without it, the old
    /// bodies still parse.
    #[test]
    fn cmd_and_play_bodies_take_a_flat_device() {
        let cmd = |v: serde_json::Value| {
            let b: CmdRequest = serde_json::from_value(v).unwrap();
            (b.cmd, b.device)
        };
        let a: Host = "10.0.0.41".parse().unwrap();
        assert_eq!(
            cmd(json!({"cmd": "volume", "value": 40, "device": "10.0.0.41"})),
            (
                Command::Volume(crate::model::Volume::new(40)),
                Some(a.clone())
            )
        );
        assert_eq!(
            cmd(json!({"cmd": "toggle", "device": "10.0.0.41"})),
            (Command::Toggle, Some(a.clone()))
        );
        assert_eq!(
            cmd(json!({"cmd": "seek_delta", "value": -10, "device": "[fe80::1]:80"})),
            (
                Command::SeekDelta(-10),
                Some("[fe80::1]:80".parse().unwrap())
            )
        );
        assert_eq!(cmd(json!({"cmd": "next"})), (Command::Next, None));
        assert!(
            serde_json::from_value::<CmdRequest>(json!({"cmd": "toggle", "device": "bedroom"}))
                .is_err(),
            "a device is an address, never a name to resolve"
        );
        let p: PlayRequest =
            serde_json::from_value(json!({"server": "uuid:x", "id": "1$2", "device": "10.0.0.41"}))
                .unwrap();
        assert_eq!((p.server.0.as_str(), p.id.0.as_str()), ("uuid:x", "1$2"));
        assert_eq!(p.device, Some(a));
        let p: PlayRequest =
            serde_json::from_value(json!({"server": "uuid:x", "id": "0"})).unwrap();
        assert_eq!(p.device, None);
    }

    #[test]
    fn origins() {
        assert!(same_origin("http://10.0.0.150:7373", "10.0.0.150:7373"));
        assert!(same_origin("http://NEMS.lan:7373", "nems.lan:7373"));
        assert!(same_origin("http://[::1]:7373", "[::1]:7373"));
        assert!(same_origin("http://10.0.0.150", "10.0.0.150"));
        assert!(
            same_origin("https://nems.lan", "nems.lan"),
            "behind a TLS proxy"
        );
        for (o, h) in [
            ("http://evil.example", "10.0.0.150:7373"),
            ("http://10.0.0.150:7374", "10.0.0.150:7373"),
            ("http://10.0.0.150", "10.0.0.150:7373"),
            ("null", "10.0.0.150:7373"),
            ("file://", "10.0.0.150:7373"),
            ("http://10.0.0.150.evil.example:7373", "10.0.0.150:7373"),
        ] {
            assert!(!same_origin(o, h), "{o} vs {h}");
        }
    }

    #[test]
    fn host_header_rules() {
        let hosts = AllowedHosts::only(["nems-box".to_string(), "Media.Lan.".to_string()]);
        for ok in [
            "10.0.0.150:7373",
            "10.0.0.150",
            "[::1]:7373",
            "[fe80::1]",
            "localhost:7373",
            "LOCALHOST",
            "app.localhost:7373",
            "nems-box:7373",
            "media.lan",
            "media.lan.:7373",
        ] {
            assert!(hosts.permits(ok), "{ok}");
        }
        for bad in [
            "evil.example",
            "evil.example:7373",
            "localhost.evil.example",
            "nems-box.evil.example",
            "",
            ":7373",
            "10.0.0.150:x",
            "[::1",
        ] {
            assert!(!hosts.permits(bad), "{bad:?}");
        }
    }
}
