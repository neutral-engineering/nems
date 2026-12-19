//! Loopback integration tests for Sleevenote two-way union sync: pairing via
//! HTTP, listing and pulling tracks (and covers) over passive FTP, pushing
//! tracks via multipart HTTP upload, post-upload FTP `SIZE` verification,
//! content-based XXH3-64 deduplication, fault-injected byte-size mismatches,
//! device-ID pinning, and same-origin enforcement.
//!
//! Hermetic: 127.0.0.1 only, `Discovery::Off`, audio and artwork generated in
//! memory, and every Sleevenote player is an in-process fake backed by a
//! scratch directory.

mod common;

use std::collections::HashMap;
use std::net::SocketAddr;
use std::path::{Component, Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime};

use axum::body::Bytes;
use axum::extract::State;
use axum::http::{HeaderMap, StatusCode as AxumStatus};
use axum::response::IntoResponse;
use axum::routing::{get, post};
use axum::{Json, Router};
use common::audio::{flac, jpeg};
use common::scratch::Scratch;
use common::served::{self, Options, Served};
use nems::library::ScanEnd;
use nems::model::{
    SleevenoteProgress, SleevenoteStatus, SleevenoteSyncRequest, SleevenoteSyncState,
};
use nems::server;
use nems::sleevenote::{SleevenoteError, hash_file_xxh3};
use nems::{Config, SleevenoteConfig};
use reqwest::{Method, StatusCode};
use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::net::{TcpListener, TcpStream, UdpSocket};
use tokio::sync::Semaphore;
use tokio::task::JoinHandle;

const UDN: &str = "uuid:00000000-0000-4000-8000-000000000055";
const PAIR_PIN: &str = "123456";
const REMEMBERED_TOKEN: &str = "test-remembered-token-0123456789abcdef";

/// Where a fake player keeps its files.
fn player_dir(tmp: &Scratch, label: &str) -> PathBuf {
    tmp.create_dir(&format!("sleevenote-{label}"))
}

fn write_file(root: &Path, rel: &str, bytes: &[u8]) -> PathBuf {
    let path = root.join(rel);
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).unwrap();
    }
    std::fs::write(&path, bytes).unwrap();
    path
}

fn overwrite_file_bump_mtime(path: &Path, bytes: &[u8]) {
    let prev_mtime = std::fs::metadata(path).ok().and_then(|m| m.modified().ok());
    std::fs::write(path, bytes).unwrap();
    // Advance mtime explicitly so coarse-tick filesystems never keep the same
    // (size, mtime) pair when a file is replaced in place at identical length.
    let next_mtime = prev_mtime
        .map_or_else(SystemTime::now, |t| t + Duration::from_secs(2))
        .max(SystemTime::now() + Duration::from_secs(2));
    std::fs::File::options()
        .write(true)
        .open(path)
        .unwrap()
        .set_modified(next_mtime)
        .unwrap();
}

fn make_track(artist: &str, album: &str, title: &str, track_no: u32, secs: u64) -> Vec<u8> {
    let n = track_no.to_string();
    flac(
        &[
            ("TITLE", title),
            ("ARTIST", artist),
            ("ALBUMARTIST", artist),
            ("ALBUM", album),
            ("TRACKNUMBER", n.as_str()),
        ],
        secs,
        None,
    )
}

// ── In-process fake Sleevenote player (HTTP + passive FTP) ───────────────────

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
enum UploadFault {
    #[default]
    None,
    /// Write the uploaded file truncated by `n` bytes while still returning 200 OK.
    TruncateBy(usize),
    /// Acknowledge the upload with 200 OK without writing the file to disk.
    Omit,
}

#[derive(Clone, Debug)]
struct RecordedUpload {
    artist: String,
    album: String,
    filename: String,
    is_audio: bool,
    album_complete: bool,
    received_len: usize,
}

struct FakePlayerState {
    device_id: String,
    device_name: String,
    pin: String,
    token: String,
    http_port: u16,
    music_dir: PathBuf,
    batch_starts: usize,
    batch_completes: Vec<Option<u64>>,
    uploads: Vec<RecordedUpload>,
    upload_fault: UploadFault,
    /// Truncate bytes sent on FTP `RETR` while `MLSD` still reports full size.
    truncate_retr_by: usize,
    /// When set to `(suffix, extra)`, FTP `RETR` for paths ending in `suffix`
    /// streams `extra` extra bytes past the file's `MLSD`-declared size.
    retr_overflow: Option<(String, usize)>,
    /// Override the `size=` reported by `MLSD` for every file.
    mlsd_size_override: Option<u64>,
    /// Stream at least this many bytes in `MLSD /` to exercise listing caps.
    mlsd_pad_bytes: Option<usize>,
    /// Total number of FTP `RETR` commands received by the fake player.
    retr_calls: usize,
    /// While set, an upload is answered only once it has taken a permit, so
    /// a test decides how far a push has got when it looks.
    upload_gate: Option<Arc<Semaphore>>,
    /// The same for FTP `RETR`, which is every pull and every verification
    /// of an upload.
    retr_gate: Option<Arc<Semaphore>>,
}

struct FakeSleevenote {
    http_port: u16,
    ftp_port: u16,
    state: Arc<Mutex<FakePlayerState>>,
    tasks: Vec<JoinHandle<()>>,
}

impl FakeSleevenote {
    async fn start(device_id: &str, music_dir: PathBuf) -> Self {
        std::fs::create_dir_all(&music_dir).unwrap();
        let http_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let http_port = http_listener.local_addr().unwrap().port();
        let ftp_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let ftp_port = ftp_listener.local_addr().unwrap().port();

        let state = Arc::new(Mutex::new(FakePlayerState {
            device_id: device_id.to_string(),
            device_name: "Test Sleevenote".to_string(),
            pin: PAIR_PIN.to_string(),
            token: REMEMBERED_TOKEN.to_string(),
            http_port,
            music_dir,
            batch_starts: 0,
            batch_completes: Vec::new(),
            uploads: Vec::new(),
            upload_fault: UploadFault::None,
            truncate_retr_by: 0,
            retr_overflow: None,
            mlsd_size_override: None,
            mlsd_pad_bytes: None,
            retr_calls: 0,
            upload_gate: None,
            retr_gate: None,
        }));

        let app = Router::new()
            .route("/api/info", get(fake_info))
            .route("/api/pair", post(fake_pair))
            .route("/api/transfer/batch-start", post(fake_batch_start))
            .route("/api/transfer/batch-complete", post(fake_batch_complete))
            .route("/api/upload", post(fake_upload))
            .with_state(state.clone());

        let http_task = tokio::spawn(async move {
            let _ = axum::serve(http_listener, app).await;
        });

        let ftp_task = tokio::spawn(run_ftp_server(ftp_listener, state.clone()));

        Self {
            http_port,
            ftp_port,
            state,
            tasks: vec![http_task, ftp_task],
        }
    }

    async fn stop(mut self) {
        for task in self.tasks.drain(..) {
            task.abort();
            let _ = task.await;
        }
    }

    fn http_host(&self) -> String {
        format!("127.0.0.1:{}", self.http_port)
    }

    fn set_upload_fault(&self, fault: UploadFault) {
        self.state.lock().unwrap().upload_fault = fault;
    }

    fn set_truncate_retr_by(&self, cut: usize) {
        self.state.lock().unwrap().truncate_retr_by = cut;
    }

    fn set_retr_overflow(&self, path_suffix: &str, extra_bytes: usize) {
        self.state.lock().unwrap().retr_overflow = Some((path_suffix.to_string(), extra_bytes));
    }

    fn set_mlsd_size_override(&self, size: Option<u64>) {
        self.state.lock().unwrap().mlsd_size_override = size;
    }

    fn set_mlsd_pad_bytes(&self, bytes: Option<usize>) {
        self.state.lock().unwrap().mlsd_pad_bytes = bytes;
    }

    fn retr_calls(&self) -> usize {
        self.state.lock().unwrap().retr_calls
    }

    /// Hold every upload from here on. Each permit added to the gate this
    /// returns lets one through.
    fn hold_uploads(&self) -> Arc<Semaphore> {
        let gate = Arc::new(Semaphore::new(0));
        self.state.lock().unwrap().upload_gate = Some(gate.clone());
        gate
    }

    /// Hold every `RETR` from here on, a permit letting one through.
    fn hold_retrs(&self) -> Arc<Semaphore> {
        let gate = Arc::new(Semaphore::new(0));
        self.state.lock().unwrap().retr_gate = Some(gate.clone());
        gate
    }

    fn uploads(&self) -> Vec<RecordedUpload> {
        self.state.lock().unwrap().uploads.clone()
    }

    fn batch_counts(&self) -> (usize, Vec<Option<u64>>) {
        let s = self.state.lock().unwrap();
        (s.batch_starts, s.batch_completes.clone())
    }
}

impl Drop for FakeSleevenote {
    fn drop(&mut self) {
        for task in &self.tasks {
            task.abort();
        }
    }
}

struct UdpTargetInfo {
    http_port: u16,
    ftp_port: u16,
    hostname: String,
}

/// Loopback UDP responder for `SLEEVENOTE_DISCOVERY` and
/// `REQUEST_TRANSFER_CODE`, so discovery tests never broadcast on the LAN.
struct FakeUdpResponder {
    addr: SocketAddr,
    target: Arc<Mutex<UdpTargetInfo>>,
    discovery_requests: Arc<AtomicUsize>,
    code_requests: Arc<AtomicUsize>,
    task: JoinHandle<()>,
}

impl FakeUdpResponder {
    async fn start(fake: &FakeSleevenote) -> Self {
        let sock = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let addr = sock.local_addr().unwrap();
        let hostname = fake.state.lock().unwrap().device_name.clone();
        let target = Arc::new(Mutex::new(UdpTargetInfo {
            http_port: fake.http_port,
            ftp_port: fake.ftp_port,
            hostname,
        }));
        let discovery_requests = Arc::new(AtomicUsize::new(0));
        let code_requests = Arc::new(AtomicUsize::new(0));

        let target_loop = target.clone();
        let disc_loop = discovery_requests.clone();
        let code_loop = code_requests.clone();
        let task = tokio::spawn(async move {
            let mut buf = [0u8; 1024];
            while let Ok((n, peer)) = sock.recv_from(&mut buf).await {
                let payload = &buf[..n];
                if payload == b"SLEEVENOTE_DISCOVERY" {
                    disc_loop.fetch_add(1, Ordering::SeqCst);
                    let reply = {
                        let t = target_loop.lock().unwrap();
                        json!({
                            "ip": "127.0.0.1",
                            "port": t.http_port,
                            "ftp_port": t.ftp_port,
                            "ssl": false,
                            "hostname": t.hostname,
                        })
                        .to_string()
                    };
                    let _ = sock.send_to(reply.as_bytes(), peer).await;
                } else if payload == b"REQUEST_TRANSFER_CODE" {
                    code_loop.fetch_add(1, Ordering::SeqCst);
                    let _ = sock.send_to(br#"{"status":"success"}"#, peer).await;
                }
            }
        });

        Self {
            addr,
            target,
            discovery_requests,
            code_requests,
            task,
        }
    }

    fn addr(&self) -> SocketAddr {
        self.addr
    }

    fn point_at(&self, fake: &FakeSleevenote) {
        let hostname = fake.state.lock().unwrap().device_name.clone();
        let mut t = self.target.lock().unwrap();
        t.http_port = fake.http_port;
        t.ftp_port = fake.ftp_port;
        t.hostname = hostname;
    }

    fn discovery_requests(&self) -> usize {
        self.discovery_requests.load(Ordering::SeqCst)
    }

    fn code_requests(&self) -> usize {
        self.code_requests.load(Ordering::SeqCst)
    }
}

impl Drop for FakeUdpResponder {
    fn drop(&mut self) {
        self.task.abort();
    }
}

fn header_str<'a>(headers: &'a HeaderMap, name: &str) -> Option<&'a str> {
    headers.get(name).and_then(|v| v.to_str().ok())
}

async fn fake_info(State(state): State<Arc<Mutex<FakePlayerState>>>) -> impl IntoResponse {
    let s = state.lock().unwrap();
    Json(json!({
        "buildNumber": 743,
        "deviceId": s.device_id,
        "deviceName": s.device_name,
        "ipAddress": "127.0.0.1",
        "port": s.http_port,
        "version": "1.0.0",
    }))
}

async fn fake_pair(
    State(state): State<Arc<Mutex<FakePlayerState>>>,
    headers: HeaderMap,
) -> impl IntoResponse {
    let code = header_str(&headers, "x-sleevenote-code").unwrap_or("");
    let s = state.lock().unwrap();
    if code == s.pin {
        (AxumStatus::OK, Json(json!({ "token": s.token }))).into_response()
    } else {
        (
            AxumStatus::UNAUTHORIZED,
            Json(json!({ "error": "invalid transfer code" })),
        )
            .into_response()
    }
}

async fn fake_batch_start(
    State(state): State<Arc<Mutex<FakePlayerState>>>,
    headers: HeaderMap,
) -> impl IntoResponse {
    let code = header_str(&headers, "x-sleevenote-code").unwrap_or("");
    let mut s = state.lock().unwrap();
    if code != s.token {
        return AxumStatus::UNAUTHORIZED.into_response();
    }
    s.batch_starts += 1;
    AxumStatus::OK.into_response()
}

async fn fake_batch_complete(
    State(state): State<Arc<Mutex<FakePlayerState>>>,
    headers: HeaderMap,
    body: Bytes,
) -> impl IntoResponse {
    let code = header_str(&headers, "x-sleevenote-code").unwrap_or("");
    let mut s = state.lock().unwrap();
    if code != s.token {
        return AxumStatus::UNAUTHORIZED.into_response();
    }
    let count = serde_json::from_slice::<Value>(&body)
        .ok()
        .and_then(|v| v.get("releaseCount").and_then(Value::as_u64));
    s.batch_completes.push(count);
    AxumStatus::OK.into_response()
}

async fn fake_upload(
    State(state): State<Arc<Mutex<FakePlayerState>>>,
    headers: HeaderMap,
    body: Bytes,
) -> impl IntoResponse {
    let code = header_str(&headers, "x-sleevenote-code").unwrap_or("");
    let (token, music_dir, fault, gate) = {
        let s = state.lock().unwrap();
        (
            s.token.clone(),
            s.music_dir.clone(),
            s.upload_fault,
            s.upload_gate.clone(),
        )
    };
    if let Some(gate) = gate {
        // Spent, not handed back: a permit is for one upload.
        gate.acquire().await.unwrap().forget();
    }
    if code != token {
        return (
            AxumStatus::UNAUTHORIZED,
            Json(json!({ "error": "unauthorized" })),
        )
            .into_response();
    }

    let Some(content_type) = header_str(&headers, "content-type") else {
        return (
            AxumStatus::BAD_REQUEST,
            Json(json!({ "error": "missing Content-Type" })),
        )
            .into_response();
    };
    let Some(boundary) = parse_boundary(content_type) else {
        return (
            AxumStatus::BAD_REQUEST,
            Json(json!({ "error": "missing multipart boundary" })),
        )
            .into_response();
    };
    let Some(parsed) = parse_multipart(&body, &boundary) else {
        return (
            AxumStatus::BAD_REQUEST,
            Json(json!({ "error": "malformed multipart body" })),
        )
            .into_response();
    };

    let artist = parsed.fields.get("artist").cloned().unwrap_or_default();
    let album = parsed.fields.get("album").cloned().unwrap_or_default();
    let is_audio = parsed.fields.get("isAudio").is_some_and(|v| v == "true");
    let album_complete = parsed
        .fields
        .get("albumComplete")
        .is_some_and(|v| v == "true");
    let Some((filename, file_bytes)) = parsed.file else {
        return (
            AxumStatus::BAD_REQUEST,
            Json(json!({ "error": "missing file field" })),
        )
            .into_response();
    };

    let dest = music_dir.join(&artist).join(&album).join(&filename);
    match fault {
        UploadFault::None => {
            if let Some(parent) = dest.parent() {
                std::fs::create_dir_all(parent).unwrap();
            }
            std::fs::write(&dest, &file_bytes).unwrap();
        }
        UploadFault::TruncateBy(cut) => {
            if let Some(parent) = dest.parent() {
                std::fs::create_dir_all(parent).unwrap();
            }
            let keep = file_bytes.len().saturating_sub(cut);
            std::fs::write(&dest, &file_bytes[..keep]).unwrap();
        }
        UploadFault::Omit => {}
    }

    state.lock().unwrap().uploads.push(RecordedUpload {
        artist,
        album,
        filename,
        is_audio,
        album_complete,
        received_len: file_bytes.len(),
    });

    (AxumStatus::OK, Json(json!({ "success": true }))).into_response()
}

struct ParsedMultipart {
    fields: HashMap<String, String>,
    file: Option<(String, Vec<u8>)>,
}

fn parse_boundary(content_type: &str) -> Option<String> {
    for part in content_type.split(';').skip(1) {
        let trimmed = part.trim();
        if let Some(val) = trimmed.strip_prefix("boundary=") {
            let clean = val.trim().trim_matches('"');
            if !clean.is_empty() {
                return Some(clean.to_string());
            }
        }
    }
    None
}

fn find_bytes(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    haystack.windows(needle.len()).position(|w| w == needle)
}

fn extract_quoted_param(header: &str, key: &str) -> Option<String> {
    let pattern = format!("{key}=\"");
    let start = header.find(&pattern)? + pattern.len();
    let rest = &header[start..];
    let end = rest.find('"')?;
    Some(rest[..end].to_string())
}

fn parse_multipart(body: &[u8], boundary: &str) -> Option<ParsedMultipart> {
    let delim = format!("--{boundary}").into_bytes();
    let next_delim = format!("\r\n--{boundary}").into_bytes();
    let mut pos = find_bytes(body, &delim)? + delim.len();
    let mut fields = HashMap::new();
    let mut file = None;

    loop {
        if body[pos..].starts_with(b"--") {
            break;
        }
        if !body[pos..].starts_with(b"\r\n") {
            return None;
        }
        pos += 2;
        let part_end_rel = find_bytes(&body[pos..], &next_delim)?;
        let part = &body[pos..pos + part_end_rel];
        let hdr_end = find_bytes(part, b"\r\n\r\n")?;
        let hdr_str = std::str::from_utf8(&part[..hdr_end]).ok()?;
        let data = &part[hdr_end + 4..];

        let mut name = None;
        let mut filename = None;
        for line in hdr_str.split("\r\n") {
            if line
                .to_ascii_lowercase()
                .starts_with("content-disposition:")
            {
                name = extract_quoted_param(line, "name");
                filename = extract_quoted_param(line, "filename");
            }
        }
        if let Some(field_name) = name {
            if let Some(fname) = filename {
                file = Some((fname, data.to_vec()));
            } else {
                fields.insert(field_name, String::from_utf8_lossy(data).into_owned());
            }
        }

        pos += part_end_rel + next_delim.len();
    }

    Some(ParsedMultipart { fields, file })
}

// ── Minimal passive-mode FTP server ──────────────────────────────────────────

async fn run_ftp_server(listener: TcpListener, state: Arc<Mutex<FakePlayerState>>) {
    while let Ok((stream, _)) = listener.accept().await {
        let st = state.clone();
        tokio::spawn(async move {
            let _ = handle_ftp_conn(stream, st).await;
        });
    }
}

fn resolve_ftp_path(root: &Path, raw: &str) -> Option<PathBuf> {
    let trimmed = raw.trim().trim_start_matches('/');
    let mut path = root.to_path_buf();
    if trimmed.is_empty() {
        return Some(path);
    }
    for comp in Path::new(trimmed).components() {
        match comp {
            Component::Normal(c) => path.push(c),
            Component::CurDir => {}
            Component::ParentDir | Component::RootDir | Component::Prefix(_) => return None,
        }
    }
    Some(path)
}

async fn handle_ftp_conn(
    stream: TcpStream,
    state: Arc<Mutex<FakePlayerState>>,
) -> std::io::Result<()> {
    let (r, mut w) = stream.into_split();
    let mut reader = BufReader::new(r);
    w.write_all(b"220 Sleevenote Fake FTP ready\r\n").await?;

    let mut logged_in = false;
    let mut pending_pasv: Option<TcpListener> = None;

    let mut line = String::new();
    loop {
        line.clear();
        if reader.read_line(&mut line).await? == 0 {
            break;
        }
        let trimmed = line.trim_end_matches(['\r', '\n']);
        let (verb, arg) = match trimmed.split_once(' ') {
            Some((v, a)) => (v.to_ascii_uppercase(), a),
            None => (trimmed.to_ascii_uppercase(), ""),
        };

        match verb.as_str() {
            "USER" => {
                w.write_all(b"331 Password required\r\n").await?;
            }
            "PASS" => {
                let expected = state.lock().unwrap().token.clone();
                if arg == expected {
                    logged_in = true;
                    w.write_all(b"230 Logged in\r\n").await?;
                } else {
                    w.write_all(b"530 Login incorrect\r\n").await?;
                }
            }
            "OPTS" => {
                w.write_all(b"200 UTF8 enabled\r\n").await?;
            }
            "TYPE" => {
                w.write_all(b"200 Type set to I\r\n").await?;
            }
            "PASV" => {
                if !logged_in {
                    w.write_all(b"530 Not logged in\r\n").await?;
                    continue;
                }
                let data_listener = TcpListener::bind("127.0.0.1:0").await?;
                let port = data_listener.local_addr()?.port();
                let p1 = port >> 8;
                let p2 = port & 0xff;
                pending_pasv = Some(data_listener);
                let reply = format!("227 Entering Passive Mode (127,0,0,1,{p1},{p2}).\r\n");
                w.write_all(reply.as_bytes()).await?;
            }
            "MLSD" => {
                if !logged_in {
                    w.write_all(b"530 Not logged in\r\n").await?;
                    continue;
                }
                let Some(data_listener) = pending_pasv.take() else {
                    w.write_all(b"425 Use PASV first\r\n").await?;
                    continue;
                };
                let (music_dir, size_override, pad_bytes) = {
                    let s = state.lock().unwrap();
                    (s.music_dir.clone(), s.mlsd_size_override, s.mlsd_pad_bytes)
                };
                if let Some(target) = pad_bytes {
                    w.write_all(b"150 Opening data connection for MLSD\r\n")
                        .await?;
                    let (mut data, _) = data_listener.accept().await?;
                    let chunk = "type=file;size=100; pad.flac\r\n".repeat(2048);
                    let mut sent = 0usize;
                    while sent < target {
                        if data.write_all(chunk.as_bytes()).await.is_err() {
                            break;
                        }
                        sent += chunk.len();
                    }
                    let _ = data.shutdown().await;
                    drop(data);
                    let _ = w.write_all(b"226 Transfer complete\r\n").await;
                    continue;
                }
                let Some(dir_path) = resolve_ftp_path(&music_dir, arg) else {
                    w.write_all(b"550 Invalid path\r\n").await?;
                    continue;
                };
                let Ok(read_dir) = std::fs::read_dir(&dir_path) else {
                    w.write_all(b"550 Directory not found\r\n").await?;
                    continue;
                };
                let mut lines = Vec::new();
                for entry in read_dir.flatten() {
                    let name = entry.file_name().to_string_lossy().into_owned();
                    let Ok(meta) = entry.metadata() else {
                        continue;
                    };
                    if meta.is_dir() {
                        lines.push(format!("type=dir; {name}\r\n"));
                    } else if meta.is_file() {
                        let reported_size = size_override.unwrap_or(meta.len());
                        lines.push(format!("type=file;size={reported_size}; {name}\r\n"));
                    }
                }
                lines.sort();
                w.write_all(b"150 Opening data connection for MLSD\r\n")
                    .await?;
                let (mut data, _) = data_listener.accept().await?;
                for l in lines {
                    data.write_all(l.as_bytes()).await?;
                }
                data.shutdown().await?;
                drop(data);
                w.write_all(b"226 Transfer complete\r\n").await?;
            }
            "SIZE" => {
                if !logged_in {
                    w.write_all(b"530 Not logged in\r\n").await?;
                    continue;
                }
                let music_dir = state.lock().unwrap().music_dir.clone();
                let meta = resolve_ftp_path(&music_dir, arg)
                    .and_then(|p| std::fs::metadata(p).ok())
                    .filter(std::fs::Metadata::is_file);
                if let Some(m) = meta {
                    let reply = format!("213 {}\r\n", m.len());
                    w.write_all(reply.as_bytes()).await?;
                } else {
                    w.write_all(b"550 File not found\r\n").await?;
                }
            }
            "RETR" => {
                if !logged_in {
                    w.write_all(b"530 Not logged in\r\n").await?;
                    continue;
                }
                let Some(data_listener) = pending_pasv.take() else {
                    w.write_all(b"425 Use PASV first\r\n").await?;
                    continue;
                };
                let (music_dir, truncate_by, overflow, gate) = {
                    let mut s = state.lock().unwrap();
                    s.retr_calls += 1;
                    (
                        s.music_dir.clone(),
                        s.truncate_retr_by,
                        s.retr_overflow.clone(),
                        s.retr_gate.clone(),
                    )
                };
                if let Some(gate) = gate {
                    gate.acquire().await.unwrap().forget();
                }
                let data_bytes =
                    resolve_ftp_path(&music_dir, arg).and_then(|p| std::fs::read(p).ok());
                let Some(mut bytes) = data_bytes else {
                    w.write_all(b"550 File not found\r\n").await?;
                    continue;
                };
                if truncate_by > 0 {
                    let keep = bytes.len().saturating_sub(truncate_by);
                    bytes.truncate(keep);
                }
                w.write_all(b"150 Opening binary mode data connection\r\n")
                    .await?;
                let (mut data, _) = data_listener.accept().await?;
                let mut write_ok = data.write_all(&bytes).await.is_ok();
                if write_ok
                    && let Some((suffix, extra)) = overflow
                    && arg.ends_with(&suffix)
                {
                    let pad = vec![0xABu8; 64 * 1024];
                    let mut left = extra;
                    while left > 0 {
                        let n = left.min(pad.len());
                        if data.write_all(&pad[..n]).await.is_err() {
                            write_ok = false;
                            break;
                        }
                        left -= n;
                    }
                }
                let _ = data.shutdown().await;
                drop(data);
                let reply: &[u8] = if write_ok {
                    b"226 Transfer complete\r\n"
                } else {
                    b"426 Transfer aborted\r\n"
                };
                let _ = w.write_all(reply).await;
            }
            "QUIT" => {
                w.write_all(b"221 Goodbye\r\n").await?;
                break;
            }
            _ => {
                w.write_all(b"502 Command not implemented\r\n").await?;
            }
        }
    }
    Ok(())
}

// ── nems HTTP server harness ────────────────────────────────────────────────

async fn serve(dir: &Path) -> Served {
    serve_with(
        dir,
        SleevenoteConfig::On {
            host: None,
            discover: false,
        },
    )
    .await
}

async fn serve_with(dir: &Path, sleevenote: SleevenoteConfig) -> Served {
    serve_with_limits(dir, sleevenote, |_| {}).await
}

async fn serve_with_limits(
    dir: &Path,
    sleevenote: SleevenoteConfig,
    limits: fn(&mut nems::ingest::Limits),
) -> Served {
    served::serve(
        dir,
        Options {
            udn: UDN,
            name: "nems sleevenote test",
            config: Config {
                sleevenote,
                ..Config::default()
            },
            limits,
            ..Options::default()
        },
    )
    .await
}

impl Served {
    async fn get_status(&self) -> SleevenoteStatus {
        let (status, v) = self.call(Method::GET, "/api/sleevenote", None, None).await;
        assert_eq!(status, StatusCode::OK, "{v}");
        serde_json::from_value(v).unwrap()
    }

    async fn pair(&self, fake: &FakeSleevenote, code: &str) -> (StatusCode, Value) {
        self.call(
            Method::POST,
            "/api/sleevenote/pair",
            Some(json!({
                "host": fake.http_host(),
                "ftp_port": fake.ftp_port,
                "code": code,
            })),
            None,
        )
        .await
    }

    async fn sync(&self, fake: &FakeSleevenote) -> nems::model::SleevenoteSummary {
        self.ctrl
            .sleevenote()
            .unwrap()
            .sync_now(SleevenoteSyncRequest {
                host: Some(fake.http_host()),
                ftp_port: Some(fake.ftp_port),
            })
            .await
            .unwrap()
    }

    async fn sync_via_http_and_wait(&self, body: Option<Value>) -> SleevenoteStatus {
        let (status, v) = self
            .call(Method::POST, "/api/sleevenote/sync", body, None)
            .await;
        assert_eq!(status, StatusCode::ACCEPTED, "{v}");

        let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
        loop {
            let st = self.get_status().await;
            if st.state == SleevenoteSyncState::Idle {
                return st;
            }
            assert!(
                tokio::time::Instant::now() < deadline,
                "timed out waiting for sync to finish: {st:?}"
            );
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
    }

    /// The progress of the running sync, once it is what the caller is
    /// waiting for. Fails if the sync ends first.
    async fn wait_for_progress(
        &self,
        want: impl Fn(&SleevenoteProgress) -> bool,
    ) -> SleevenoteProgress {
        let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
        loop {
            let st = self.get_status().await;
            if let Some(p) = st.progress.as_ref().filter(|p| want(p)) {
                return p.clone();
            }
            assert_eq!(
                st.state,
                SleevenoteSyncState::Syncing,
                "the sync ended before its progress got there: {st:?}"
            );
            assert!(
                tokio::time::Instant::now() < deadline,
                "timed out waiting for the sync's progress: {st:?}"
            );
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
    }

    /// The status once the running sync has ended. On the way there, no
    /// progress it reports may claim more than there is: more done than the
    /// phase holds, or more pulled or pushed than the phase is done with.
    async fn wait_for_sync_to_end(&self) -> SleevenoteStatus {
        let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
        loop {
            let st = self.get_status().await;
            if st.state == SleevenoteSyncState::Idle {
                return st;
            }
            let p = st.progress.as_ref().expect("a running sync has progress");
            assert!(p.phase_done <= p.phase_total, "{p:?}");
            match p.phase.as_str() {
                "pulling" => assert!(p.pulled <= p.phase_done, "{p:?}"),
                "verifying" => assert!(p.pushed <= p.phase_done, "{p:?}"),
                _ => {}
            }
            assert!(
                tokio::time::Instant::now() < deadline,
                "timed out waiting for sync to finish: {st:?}"
            );
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
    }
}

fn collect_audio_files(root: &Path) -> Vec<PathBuf> {
    let mut out = Vec::new();
    let mut stack = vec![root.to_path_buf()];
    while let Some(dir) = stack.pop() {
        let Ok(entries) = std::fs::read_dir(&dir) else {
            continue;
        };
        for entry in entries.flatten() {
            let name = entry.file_name().to_string_lossy().into_owned();
            if name.starts_with('.') {
                continue;
            }
            let p = entry.path();
            if p.is_dir() {
                stack.push(p);
            } else if p.extension().is_some_and(|e| e == "flac") {
                out.push(p);
            }
        }
    }
    out.sort();
    out
}

// ── Tests ────────────────────────────────────────────────────────────────────

#[tokio::test]
async fn two_way_sync_pulls_remote_and_pushes_local_with_exact_byte_sizes() {
    let tmp = Scratch::new("sn", "twoway");
    let lib = tmp.create_lib();
    let sn_dir = player_dir(&tmp, "a");

    // Track A + cover.jpg only on the fake Sleevenote; Track B only in nems.
    let track_a_bytes = make_track("Remote Artist", "Remote Album", "Track A", 1, 12);
    let cover_a_bytes = jpeg();
    let remote_a_path = write_file(
        &sn_dir,
        "Remote Artist/Remote Album/01 Track A.flac",
        &track_a_bytes,
    );
    write_file(
        &sn_dir,
        "Remote Artist/Remote Album/cover.jpg",
        &cover_a_bytes,
    );

    let track_b_bytes = make_track("Local Artist", "Local Album", "Track B", 1, 15);
    let local_b_path = write_file(
        &lib,
        "Local Artist/Local Album/01 Track B.flac",
        &track_b_bytes,
    );

    let fake = FakeSleevenote::start("sn-device-a", sn_dir.clone()).await;
    let s = serve(&lib).await;

    // Bad PIN is rejected and leaves no paired device persisted.
    let (status, err_body) = s.pair(&fake, "000000").await;
    assert_eq!(status, StatusCode::BAD_GATEWAY, "{err_body}");
    assert!(s.get_status().await.paired.is_none());

    // Valid PIN pairs and persists the device in SQLite.
    let (status, paired_json) = s.pair(&fake, PAIR_PIN).await;
    assert_eq!(status, StatusCode::OK, "{paired_json}");
    let st = s.get_status().await;
    let paired = st.paired.expect("paired device should be persisted");
    assert_eq!(paired.device_id, "sn-device-a");
    assert_eq!(paired.name, "Test Sleevenote");
    assert_eq!(paired.http_port, fake.http_port);
    assert_eq!(paired.ftp_port, fake.ftp_port);

    // First sync: pulls Track A (+ cover.jpg) and pushes Track B.
    let after_first = s.sync_via_http_and_wait(None).await;
    let summary = after_first.last_sync.expect("sync summary present");
    assert_eq!(summary.pulled, 1, "{summary:?}");
    assert_eq!(summary.pushed, 1, "{summary:?}");
    assert_eq!(summary.failed, 0, "{summary:?}");
    assert!(summary.errors.is_empty(), "{summary:?}");
    assert_eq!(after_first.paired.as_ref().unwrap().synced_tracks, 2);

    // Track A and cover.jpg landed in nems with identical bytes and XXH3-64.
    let pulled_a = lib.join("Remote Artist/Remote Album/01 Track A.flac");
    assert!(
        pulled_a.is_file(),
        "Track A should exist at {}",
        pulled_a.display()
    );
    assert_eq!(std::fs::read(&pulled_a).unwrap(), track_a_bytes);
    assert_eq!(
        hash_file_xxh3(&pulled_a).unwrap(),
        hash_file_xxh3(&remote_a_path).unwrap()
    );
    let pulled_cover = lib.join("Remote Artist/Remote Album/cover.jpg");
    assert!(
        pulled_cover.is_file(),
        "cover.jpg should be pulled with Track A"
    );
    assert_eq!(std::fs::read(&pulled_cover).unwrap(), cover_a_bytes);
    assert_eq!(s.local.info().tracks, 2);

    // Track B landed on fake Sleevenote with identical bytes and XXH3-64.
    let pushed_b = sn_dir.join("Local Artist/Local Album/01 Track B.flac");
    assert!(
        pushed_b.is_file(),
        "Track B should exist at {}",
        pushed_b.display()
    );
    assert_eq!(std::fs::read(&pushed_b).unwrap(), track_b_bytes);
    assert_eq!(
        hash_file_xxh3(&pushed_b).unwrap(),
        hash_file_xxh3(&local_b_path).unwrap()
    );

    // Upload metadata signaled batch-start, batch-complete, and albumComplete=true on last file.
    let uploads = fake.uploads();
    assert_eq!(uploads.len(), 1, "{uploads:?}");
    assert_eq!(uploads[0].artist, "Local Artist");
    assert_eq!(uploads[0].album, "Local Album");
    assert_eq!(uploads[0].filename, "01 Track B.flac");
    assert!(uploads[0].is_audio);
    assert!(
        uploads[0].album_complete,
        "last file of the album must send albumComplete=true"
    );
    assert_eq!(uploads[0].received_len, track_b_bytes.len());
    let (starts, completes) = fake.batch_counts();
    assert_eq!(starts, 1);
    assert_eq!(completes, vec![Some(1)]);

    // Second sync: both sides already match the ledger -> complete no-op.
    let after_second = s.sync_via_http_and_wait(None).await;
    let second = after_second.last_sync.expect("second sync summary");
    assert_eq!(second.pulled, 0, "{second:?}");
    assert_eq!(second.pushed, 0, "{second:?}");
    assert_eq!(second.verified, 2, "{second:?}");
    assert_eq!(second.failed, 0, "{second:?}");
    assert!(second.errors.is_empty(), "{second:?}");
    assert_eq!(fake.uploads().len(), 1, "no re-upload on second sync");
}

#[tokio::test]
async fn progress_through_a_push_moves_as_each_upload_ends_not_when_it_is_verified() {
    let tmp = Scratch::new("sn", "push-progress");
    let lib = tmp.create_lib();
    let sn_dir = player_dir(&tmp, "push-progress");

    // Three tracks only in nems, nothing on the player: a sync that is all push.
    for n in 1..=3u32 {
        let title = format!("Track {n}");
        write_file(
            &lib,
            &format!("Local Artist/Local Album/0{n} {title}.flac"),
            &make_track("Local Artist", "Local Album", &title, n, 10 + u64::from(n)),
        );
    }

    let fake = FakeSleevenote::start("sn-device-progress", sn_dir).await;
    let s = serve(&lib).await;
    let (status, body) = s.pair(&fake, PAIR_PIN).await;
    assert_eq!(status, StatusCode::OK, "{body}");

    let gate = fake.hold_uploads();
    let (status, v) = s
        .call(Method::POST, "/api/sleevenote/sync", None, None)
        .await;
    assert_eq!(status, StatusCode::ACCEPTED, "{v}");

    // The first upload is held at the player: nothing is done yet.
    let p = s.wait_for_progress(|p| p.phase == "pushing").await;
    assert_eq!((p.phase_done, p.phase_total), (0, 3), "{p:?}");
    assert_eq!(p.total_to_push, 3, "{p:?}");

    // Each upload let through moves the count by one, while the sync is
    // still pushing: a page drawing phase_done / phase_total has a bar that
    // moves. Nothing is pushed yet in the sense of the summary, which
    // counts a track only once it has been read back and verified.
    for done in 1..=2u64 {
        gate.add_permits(1);
        let p = s
            .wait_for_progress(|p| p.phase == "pushing" && p.phase_done == done)
            .await;
        assert_eq!(p.phase_total, 3, "{p:?}");
        assert_eq!(p.pushed, 0, "{p:?}");
    }

    gate.add_permits(1);
    let finished = s.wait_for_sync_to_end().await;
    assert!(finished.progress.is_none(), "{finished:?}");
    let summary = finished.last_sync.expect("sync summary present");
    assert_eq!(summary.pushed, 3, "{summary:?}");
    assert_eq!(summary.failed, 0, "{summary:?}");
    assert_eq!(fake.uploads().len(), 3);
}

#[tokio::test]
async fn progress_through_a_pull_counts_a_duplicate_that_is_not_kept() {
    let tmp = Scratch::new("sn", "pull-progress");
    let lib = tmp.create_lib();
    let sn_dir = player_dir(&tmp, "pull-progress");

    // Three tracks on the player. nems already has the bytes of the second
    // under another name, so that one is fetched, found to be a duplicate
    // and dropped: a pull that is over without anything being pulled.
    let mut second = Vec::new();
    for n in 1..=3u32 {
        let title = format!("Track {n}");
        let bytes = make_track(
            "Remote Artist",
            "Remote Album",
            &title,
            n,
            10 + u64::from(n),
        );
        write_file(
            &sn_dir,
            &format!("Remote Artist/Remote Album/0{n} {title}.flac"),
            &bytes,
        );
        if n == 2 {
            second = bytes;
        }
    }
    write_file(&lib, "Remote Artist/Remote Album/second.flac", &second);

    let fake = FakeSleevenote::start("sn-device-pull-progress", sn_dir).await;
    let s = serve(&lib).await;
    let (status, body) = s.pair(&fake, PAIR_PIN).await;
    assert_eq!(status, StatusCode::OK, "{body}");

    let gate = fake.hold_retrs();
    let (status, v) = s
        .call(Method::POST, "/api/sleevenote/sync", None, None)
        .await;
    assert_eq!(status, StatusCode::ACCEPTED, "{v}");

    let p = s.wait_for_progress(|p| p.phase == "pulling").await;
    assert_eq!((p.phase_done, p.phase_total), (0, 3), "{p:?}");

    // One of the first two let through may be the duplicate; the count
    // moves by one either way.
    for done in 1..=2u64 {
        gate.add_permits(1);
        let p = s
            .wait_for_progress(|p| p.phase == "pulling" && p.phase_done == done)
            .await;
        assert_eq!(p.phase_total, 3, "{p:?}");
        assert!(p.pulled <= done, "{p:?}");
    }

    gate.add_permits(1);
    let finished = s.wait_for_sync_to_end().await;
    let summary = finished.last_sync.expect("sync summary present");
    assert_eq!(summary.pulled, 2, "{summary:?}");
    assert_eq!(summary.deduplicated, 1, "{summary:?}");
    assert_eq!(summary.pushed, 0, "{summary:?}");
    assert_eq!(summary.failed, 0, "{summary:?}");
}

#[tokio::test]
async fn progress_through_verifying_counts_each_upload_read_back() {
    let tmp = Scratch::new("sn", "verify-progress");
    let lib = tmp.create_lib();
    let sn_dir = player_dir(&tmp, "verify-progress");

    for n in 1..=2u32 {
        let title = format!("Track {n}");
        write_file(
            &lib,
            &format!("Local Artist/Local Album/0{n} {title}.flac"),
            &make_track("Local Artist", "Local Album", &title, n, 10 + u64::from(n)),
        );
    }

    let fake = FakeSleevenote::start("sn-device-verify-progress", sn_dir).await;
    let s = serve(&lib).await;
    let (status, body) = s.pair(&fake, PAIR_PIN).await;
    assert_eq!(status, StatusCode::OK, "{body}");

    // The player is empty, so the only RETRs of this sync are the ones that
    // read each upload back: both uploads go through, then it waits here.
    let gate = fake.hold_retrs();
    let (status, v) = s
        .call(Method::POST, "/api/sleevenote/sync", None, None)
        .await;
    assert_eq!(status, StatusCode::ACCEPTED, "{v}");

    let p = s.wait_for_progress(|p| p.phase == "verifying").await;
    assert_eq!((p.phase_done, p.phase_total, p.pushed), (0, 2, 0), "{p:?}");
    assert_eq!(p.current_item, None, "{p:?}");

    gate.add_permits(1);
    let p = s
        .wait_for_progress(|p| p.phase == "verifying" && p.phase_done == 1)
        .await;
    assert_eq!((p.phase_total, p.pushed), (2, 1), "{p:?}");

    gate.add_permits(1);
    let finished = s.wait_for_sync_to_end().await;
    let summary = finished.last_sync.expect("sync summary present");
    assert_eq!(summary.pushed, 2, "{summary:?}");
    assert_eq!(summary.failed, 0, "{summary:?}");
}

#[tokio::test]
async fn content_identical_tracks_under_different_filenames_are_deduplicated_by_xxh3() {
    let tmp = Scratch::new("sn", "dedup");
    let lib = tmp.create_lib();
    let sn_dir = player_dir(&tmp, "dedup");

    // Exact same FLAC bytes stored under different filenames on each side.
    let song_bytes = make_track("Artist", "Album", "Song", 1, 18);
    write_file(&lib, "Artist/Album/01 Song.flac", &song_bytes);
    write_file(
        &sn_dir,
        "Artist/Album/Artist - Album - 01 Song.flac",
        &song_bytes,
    );

    let fake = FakeSleevenote::start("sn-device-dedup", sn_dir).await;
    let s = serve(&lib).await;

    let (status, body) = s.pair(&fake, PAIR_PIN).await;
    assert_eq!(status, StatusCode::OK, "{body}");

    let summary = s
        .ctrl
        .sleevenote()
        .unwrap()
        .sync_now(SleevenoteSyncRequest::default())
        .await
        .unwrap();
    assert_eq!(summary.deduplicated, 1, "{summary:?}");
    assert_eq!(summary.pulled, 0, "{summary:?}");
    assert_eq!(summary.pushed, 0, "{summary:?}");
    assert_eq!(summary.verified, 1, "{summary:?}");
    assert_eq!(summary.failed, 0, "{summary:?}");

    // nems still has only the one original file and nothing was uploaded.
    assert_eq!(s.local.info().tracks, 1);
    let flacs = collect_audio_files(&lib);
    assert_eq!(flacs, vec![lib.join("Artist/Album/01 Song.flac")]);
    assert!(fake.uploads().is_empty());
}

#[tokio::test]
async fn byte_size_mismatch_during_pull_or_push_is_rejected_and_not_recorded_as_synced() {
    // (a) Pull mismatch: FTP MLSD reports full size N, but RETR sends truncated bytes.
    {
        let tmp = Scratch::new("sn", "pull-mismatch");
        let lib = tmp.create_lib();
        let sn_dir = player_dir(&tmp, "pull-fault");

        let track_a_bytes = make_track("Fault Artist", "Fault Album", "Short Pull", 1, 14);
        write_file(
            &sn_dir,
            "Fault Artist/Fault Album/01 Short Pull.flac",
            &track_a_bytes,
        );

        let fake = FakeSleevenote::start("sn-pull-fault", sn_dir).await;
        fake.set_truncate_retr_by(16);
        let s = serve(&lib).await;

        let (status, body) = s.pair(&fake, PAIR_PIN).await;
        assert_eq!(status, StatusCode::OK, "{body}");

        let summary = s
            .ctrl
            .sleevenote()
            .unwrap()
            .sync_now(SleevenoteSyncRequest::default())
            .await
            .unwrap();
        assert_eq!(summary.pulled, 0, "{summary:?}");
        assert_eq!(summary.failed, 1, "{summary:?}");
        assert!(
            summary
                .errors
                .iter()
                .any(|e| e.contains("size mismatch pulling")),
            "{summary:?}"
        );

        // Corrupted file was never placed into nems and was not recorded as synced.
        assert_eq!(s.local.info().tracks, 0);
        assert!(collect_audio_files(&lib).is_empty());
        assert_eq!(s.get_status().await.paired.unwrap().synced_tracks, 0);
    }

    // (b) Push mismatch: HTTP /api/upload truncates the saved file on disk, so
    //     post-upload FTP SIZE catches the mismatch and refuses to record it as synced.
    {
        let tmp = Scratch::new("sn", "push-mismatch");
        let lib = tmp.create_lib();
        let sn_dir = player_dir(&tmp, "push-fault");

        let track_b_bytes = make_track("Push Artist", "Push Album", "Short Push", 1, 16);
        write_file(
            &lib,
            "Push Artist/Push Album/01 Short Push.flac",
            &track_b_bytes,
        );

        let fake = FakeSleevenote::start("sn-push-fault", sn_dir.clone()).await;
        fake.set_upload_fault(UploadFault::TruncateBy(16));
        let s = serve(&lib).await;

        let (status, body) = s.pair(&fake, PAIR_PIN).await;
        assert_eq!(status, StatusCode::OK, "{body}");

        let summary = s
            .ctrl
            .sleevenote()
            .unwrap()
            .sync_now(SleevenoteSyncRequest::default())
            .await
            .unwrap();
        assert_eq!(summary.pushed, 0, "{summary:?}");
        assert_eq!(summary.failed, 1, "{summary:?}");
        assert!(
            summary
                .errors
                .iter()
                .any(|e| e.contains("remote byte size mismatch after upload")),
            "{summary:?}"
        );

        // File on fake player is indeed truncated, and ledger has zero synced rows.
        let truncated_path = sn_dir.join("Push Artist/Push Album/01 Short Push.flac");
        assert_eq!(
            std::fs::metadata(&truncated_path).unwrap().len(),
            (track_b_bytes.len() - 16) as u64
        );
        assert_eq!(s.get_status().await.paired.unwrap().synced_tracks, 0);

        // (c) If /api/upload acknowledges 200 OK but omits the file completely,
        //     post-upload FTP verification also rejects it and leaves the ledger empty.
        std::fs::remove_file(&truncated_path).unwrap();
        fake.set_upload_fault(UploadFault::Omit);
        let omit_summary = s
            .ctrl
            .sleevenote()
            .unwrap()
            .sync_now(SleevenoteSyncRequest::default())
            .await
            .unwrap();
        assert_eq!(omit_summary.pushed, 0, "{omit_summary:?}");
        assert_eq!(omit_summary.failed, 1, "{omit_summary:?}");
        assert!(
            omit_summary
                .errors
                .iter()
                .any(|e| e.contains("could not verify uploaded file")),
            "{omit_summary:?}"
        );
        assert_eq!(s.get_status().await.paired.unwrap().synced_tracks, 0);
    }
}

#[tokio::test]
async fn sync_refuses_wrong_device_id_and_enforces_same_origin() {
    let tmp = Scratch::new("sn", "safety");
    let lib = tmp.create_lib();
    let sn_a_dir = player_dir(&tmp, "dev-a");
    let sn_b_dir = player_dir(&tmp, "dev-b");

    // Put distinct tracks in nems and on device B so any unintended sync is observable.
    let local_bytes = make_track("Local", "Only", "Stay Put", 1, 10);
    write_file(&lib, "Local/Only/01 Stay Put.flac", &local_bytes);
    let dev_b_bytes = make_track("Other", "Device", "Do Not Pull", 1, 10);
    write_file(&sn_b_dir, "Other/Device/01 Do Not Pull.flac", &dev_b_bytes);

    let dev_a = FakeSleevenote::start("device-a", sn_a_dir).await;
    let dev_b = FakeSleevenote::start("device-b", sn_b_dir.clone()).await;
    let s = serve(&lib).await;

    // Pair with device A.
    let (status, body) = s.pair(&dev_a, PAIR_PIN).await;
    assert_eq!(status, StatusCode::OK, "{body}");

    // Pointing sync at device B refuses with WrongDevice (HTTP 502) and syncs nothing.
    let err = s
        .ctrl
        .sleevenote()
        .unwrap()
        .sync_now(SleevenoteSyncRequest {
            host: Some(dev_b.http_host()),
            ftp_port: Some(dev_b.ftp_port),
        })
        .await
        .expect_err("syncing against a different deviceId must fail");
    assert!(
        matches!(
            &err,
            SleevenoteError::WrongDevice { expected, found }
                if expected == "device-a" && found == "device-b"
        ),
        "unexpected error: {err:?}"
    );
    assert_eq!(server::sleevenote_status(&err), StatusCode::BAD_GATEWAY);
    assert!(dev_b.uploads().is_empty(), "nothing pushed to device B");
    assert_eq!(
        collect_audio_files(&lib),
        vec![lib.join("Local/Only/01 Stay Put.flac")],
        "nothing pulled from device B"
    );
    assert!(s.get_status().await.last_sync.is_none());

    // Cross-origin POST /api/sleevenote/sync is refused with 403 Forbidden.
    let (status, body) = s
        .call(
            Method::POST,
            "/api/sleevenote/sync",
            Some(json!({})),
            Some("http://evil.example"),
        )
        .await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
    assert!(
        body["error"]
            .as_str()
            .is_some_and(|e| e.contains("evil.example")),
        "{body}"
    );
}

#[tokio::test]
async fn sleevenote_routes_are_absent_unless_enabled() {
    let tmp = Scratch::new("sn", "disabled");
    let lib = tmp.create_lib();
    let s = serve_with(&lib, SleevenoteConfig::Off).await;
    assert!(s.ctrl.sleevenote().is_none());
    let (status, _) = s.call(Method::GET, "/api/sleevenote", None, None).await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    let (status, _) = s
        .call(Method::POST, "/api/sleevenote/sync", Some(json!({})), None)
        .await;
    assert_eq!(status, StatusCode::NOT_FOUND);

    // Parsing NEMS_SLEEVENOTE values.
    assert_eq!(
        "false".parse::<SleevenoteConfig>(),
        Ok(SleevenoteConfig::Off)
    );
    assert_eq!("0".parse::<SleevenoteConfig>(), Ok(SleevenoteConfig::Off));
    assert_eq!(
        "true".parse::<SleevenoteConfig>(),
        Ok(SleevenoteConfig::On {
            host: None,
            discover: true,
        })
    );
    assert_eq!(
        "10.0.0.80".parse::<SleevenoteConfig>(),
        Ok(SleevenoteConfig::On {
            host: Some("10.0.0.80".into()),
            discover: true,
        })
    );
    assert!("not-a-host".parse::<SleevenoteConfig>().is_err());
}

#[tokio::test]
async fn upload_verification_rejects_same_size_stale_file_at_direct_path() {
    let tmp = Scratch::new("sn", "same-size-stale");
    let lib = tmp.create_lib();
    let sn_dir = player_dir(&tmp, "same-size-stale");

    // Initial sync establishes matching content (v1) on both sides.
    let v1 = make_track("Verify Artist", "Verify Album", "Track", 1, 10);
    let v2 = make_track("Verify Artist", "Verify Album", "Track", 1, 20);
    assert_eq!(
        v1.len(),
        v2.len(),
        "v1 and v2 must have identical byte size"
    );
    assert_ne!(v1, v2, "v1 and v2 must differ in content");

    let local_path = write_file(&lib, "Verify Artist/Verify Album/01 Track.flac", &v1);
    let fake = FakeSleevenote::start("sn-verify-direct", sn_dir.clone()).await;
    let s = serve(&lib).await;

    let (status, body) = s.pair(&fake, PAIR_PIN).await;
    assert_eq!(status, StatusCode::OK, "{body}");

    let initial = s
        .ctrl
        .sleevenote()
        .unwrap()
        .sync_now(SleevenoteSyncRequest::default())
        .await
        .unwrap();
    assert_eq!(initial.pushed, 1, "{initial:?}");
    assert_eq!(initial.failed, 0, "{initial:?}");

    // Replace the local file with different content of the exact same length,
    // then drop uploads so POST /api/upload returns 200 without overwriting the
    // stale v1 bytes sitting at the direct remote path.
    overwrite_file_bump_mtime(&local_path, &v2);
    assert_eq!(s.local.library.rescan().end, ScanEnd::Complete);
    fake.set_upload_fault(UploadFault::Omit);

    let failed_sync = s
        .ctrl
        .sleevenote()
        .unwrap()
        .sync_now(SleevenoteSyncRequest::default())
        .await
        .unwrap();
    assert_eq!(failed_sync.pushed, 0, "{failed_sync:?}");
    assert_eq!(failed_sync.pulled, 0, "{failed_sync:?}");
    assert_eq!(failed_sync.failed, 1, "{failed_sync:?}");
    assert!(
        failed_sync
            .errors
            .iter()
            .any(|e| e.contains("remote content mismatch after upload")),
        "{failed_sync:?}"
    );
    let remote_path = sn_dir.join("Verify Artist/Verify Album/01 Track.flac");
    assert_eq!(std::fs::read(&remote_path).unwrap(), v1);

    // Because the ledger was NOT updated to v2, clearing the fault lets the
    // follow-up sync push and verify v2 cleanly.
    fake.set_upload_fault(UploadFault::None);
    let retry = s
        .ctrl
        .sleevenote()
        .unwrap()
        .sync_now(SleevenoteSyncRequest::default())
        .await
        .unwrap();
    assert_eq!(retry.pushed, 1, "{retry:?}");
    assert_eq!(retry.pulled, 0, "{retry:?}");
    assert_eq!(retry.failed, 0, "{retry:?}");
    assert!(retry.errors.is_empty(), "{retry:?}");
    assert_eq!(std::fs::read(&remote_path).unwrap(), v2);

    let converged = s
        .ctrl
        .sleevenote()
        .unwrap()
        .sync_now(SleevenoteSyncRequest::default())
        .await
        .unwrap();
    assert_eq!(converged.pushed, 0, "{converged:?}");
    assert_eq!(converged.pulled, 0, "{converged:?}");
    assert_eq!(converged.verified, 1, "{converged:?}");
    assert_eq!(converged.failed, 0, "{converged:?}");
}

#[tokio::test]
async fn upload_verification_fallback_never_matches_unrelated_albums_file() {
    // (a) An unrelated album already on Sleevenote shares the exact same
    //     filename and byte length (different content). When the real upload is
    //     silently dropped, fallback verification must reject it rather than
    //     matching the unrelated file.
    {
        let tmp = Scratch::new("sn", "fallback-diff");
        let lib = tmp.create_lib();
        let sn_dir = player_dir(&tmp, "fallback-diff");

        let other_bytes = make_track("Other Artist", "Other Album", "Track", 1, 10);
        let alpha_bytes = make_track("Alpha Artist", "Alpha Album", "Track", 1, 10);
        assert_eq!(
            other_bytes.len(),
            alpha_bytes.len(),
            "unrelated tracks must have identical byte size"
        );
        assert_ne!(other_bytes, alpha_bytes);

        write_file(
            &sn_dir,
            "Other Artist/Other Album/01 Track.flac",
            &other_bytes,
        );
        write_file(&lib, "Alpha Artist/Alpha Album/01 Track.flac", &alpha_bytes);

        let fake = FakeSleevenote::start("sn-fallback-diff", sn_dir.clone()).await;
        fake.set_upload_fault(UploadFault::Omit);
        let s = serve(&lib).await;

        let (status, body) = s.pair(&fake, PAIR_PIN).await;
        assert_eq!(status, StatusCode::OK, "{body}");

        let summary = s
            .ctrl
            .sleevenote()
            .unwrap()
            .sync_now(SleevenoteSyncRequest::default())
            .await
            .unwrap();
        assert_eq!(summary.pulled, 1, "{summary:?}");
        assert_eq!(summary.pushed, 0, "{summary:?}");
        assert_eq!(summary.failed, 1, "{summary:?}");
        assert!(
            summary
                .errors
                .iter()
                .any(|e| e.contains("could not verify uploaded file")),
            "{summary:?}"
        );
        assert_eq!(s.get_status().await.paired.unwrap().synced_tracks, 1);
        assert!(
            !sn_dir
                .join("Alpha Artist/Alpha Album/01 Track.flac")
                .exists()
        );

        // Clearing the fault lets the unverified track push on the next sync.
        fake.set_upload_fault(UploadFault::None);
        let retry = s
            .ctrl
            .sleevenote()
            .unwrap()
            .sync_now(SleevenoteSyncRequest::default())
            .await
            .unwrap();
        assert_eq!(retry.pulled, 0, "{retry:?}");
        assert_eq!(retry.pushed, 1, "{retry:?}");
        assert_eq!(retry.verified, 1, "{retry:?}");
        assert_eq!(retry.failed, 0, "{retry:?}");
        assert_eq!(
            std::fs::read(sn_dir.join("Alpha Artist/Alpha Album/01 Track.flac")).unwrap(),
            alpha_bytes
        );
    }

    // (b) Even when an unrelated pre-existing remote file has identical
    //     filename, byte size, AND XXH3-64 bytes, fallback verification must
    //     never claim it as the destination for a silently dropped upload.
    {
        let tmp = Scratch::new("sn", "fallback-same-bytes");
        let lib = tmp.create_lib();
        let sn_dir = player_dir(&tmp, "fallback-same-bytes");

        // Untagged FLACs inherit artist/album from their folder names so both
        // directories keep distinct album identities despite identical bytes.
        let identical = flac(&[("TITLE", "Track"), ("TRACKNUMBER", "1")], 12, None);
        write_file(&lib, "Other Artist/Other Album/01 Track.flac", &identical);

        let fake = FakeSleevenote::start("sn-fallback-same", sn_dir.clone()).await;
        let s = serve(&lib).await;

        let (status, body) = s.pair(&fake, PAIR_PIN).await;
        assert_eq!(status, StatusCode::OK, "{body}");

        let first = s
            .ctrl
            .sleevenote()
            .unwrap()
            .sync_now(SleevenoteSyncRequest::default())
            .await
            .unwrap();
        assert_eq!(first.pushed, 1, "{first:?}");
        assert_eq!(first.failed, 0, "{first:?}");

        // Add a second local album holding the exact same bytes and filename,
        // then silently drop uploads.
        write_file(&lib, "Alpha Artist/Alpha Album/01 Track.flac", &identical);
        assert_eq!(s.local.library.rescan().end, ScanEnd::Complete);
        fake.set_upload_fault(UploadFault::Omit);

        let second = s
            .ctrl
            .sleevenote()
            .unwrap()
            .sync_now(SleevenoteSyncRequest::default())
            .await
            .unwrap();
        assert_eq!(second.verified, 1, "{second:?}");
        assert_eq!(second.pushed, 0, "{second:?}");
        assert_eq!(second.failed, 1, "{second:?}");
        assert!(
            second
                .errors
                .iter()
                .any(|e| e.contains("could not verify uploaded file")),
            "{second:?}"
        );
        assert_eq!(s.get_status().await.paired.unwrap().synced_tracks, 1);
    }
}

#[tokio::test]
async fn local_only_file_edit_updates_remote_in_place_without_duplicates() {
    let tmp = Scratch::new("sn", "local-edit");
    let lib = tmp.create_lib();
    let sn_dir = player_dir(&tmp, "local-edit");

    let v1 = make_track("Edit Artist", "Edit Album", "Song", 1, 10);
    let v2 = make_track("Edit Artist", "Edit Album", "Song (Remastered)", 1, 16);
    assert_ne!(v1.len(), v2.len());

    let local_path = write_file(&lib, "Edit Artist/Edit Album/01 Song.flac", &v1);
    let fake = FakeSleevenote::start("sn-local-edit", sn_dir.clone()).await;
    let s = serve(&lib).await;

    let (status, body) = s.pair(&fake, PAIR_PIN).await;
    assert_eq!(status, StatusCode::OK, "{body}");

    let sync1 = s
        .ctrl
        .sleevenote()
        .unwrap()
        .sync_now(SleevenoteSyncRequest::default())
        .await
        .unwrap();
    assert_eq!(sync1.pushed, 1, "{sync1:?}");
    assert_eq!(sync1.pulled, 0, "{sync1:?}");
    assert_eq!(sync1.failed, 0, "{sync1:?}");

    let sync2 = s
        .ctrl
        .sleevenote()
        .unwrap()
        .sync_now(SleevenoteSyncRequest::default())
        .await
        .unwrap();
    assert_eq!(sync2.verified, 1, "{sync2:?}");
    assert_eq!(sync2.pushed, 0, "{sync2:?}");
    assert_eq!(sync2.pulled, 0, "{sync2:?}");
    assert_eq!(sync2.failed, 0, "{sync2:?}");

    // Edit the local file in place (new content and size) and rescan.
    overwrite_file_bump_mtime(&local_path, &v2);
    assert_eq!(s.local.library.rescan().end, ScanEnd::Complete);

    let sync3 = s
        .ctrl
        .sleevenote()
        .unwrap()
        .sync_now(SleevenoteSyncRequest::default())
        .await
        .unwrap();
    assert_eq!(sync3.pulled, 0, "{sync3:?}");
    assert_eq!(sync3.pushed, 1, "{sync3:?}");
    assert_eq!(sync3.failed, 0, "{sync3:?}");
    assert!(sync3.errors.is_empty(), "{sync3:?}");

    // Neither side has duplicates, and Sleevenote now stores the updated bytes.
    assert_eq!(s.local.info().tracks, 1);
    assert_eq!(collect_audio_files(&lib), vec![local_path]);
    let remote_path = sn_dir.join("Edit Artist/Edit Album/01 Song.flac");
    assert_eq!(collect_audio_files(&sn_dir), vec![remote_path.clone()]);
    assert_eq!(std::fs::read(&remote_path).unwrap(), v2);

    // Follow-up sync converges with zero transfers.
    let uploads_before = fake.uploads().len();
    let sync4 = s
        .ctrl
        .sleevenote()
        .unwrap()
        .sync_now(SleevenoteSyncRequest::default())
        .await
        .unwrap();
    assert_eq!(sync4.pulled, 0, "{sync4:?}");
    assert_eq!(sync4.pushed, 0, "{sync4:?}");
    assert_eq!(sync4.verified, 1, "{sync4:?}");
    assert_eq!(sync4.failed, 0, "{sync4:?}");
    assert_eq!(fake.uploads().len(), uploads_before);
}

#[tokio::test]
async fn remote_only_file_edit_replaces_local_in_place_without_duplicates() {
    let tmp = Scratch::new("sn", "remote-edit");
    let lib = tmp.create_lib();
    let sn_dir = player_dir(&tmp, "remote-edit");

    let v1 = make_track("Remote Edit", "Album One", "Song", 1, 10);
    let v2 = make_track("Remote Edit", "Album One", "Song (Updated Tag)", 1, 18);
    assert_ne!(v1.len(), v2.len());

    let local_path = write_file(&lib, "Remote Edit/Album One/01 Song.flac", &v1);
    let fake = FakeSleevenote::start("sn-remote-edit", sn_dir.clone()).await;
    let s = serve(&lib).await;

    let (status, body) = s.pair(&fake, PAIR_PIN).await;
    assert_eq!(status, StatusCode::OK, "{body}");

    let sync1 = s
        .ctrl
        .sleevenote()
        .unwrap()
        .sync_now(SleevenoteSyncRequest::default())
        .await
        .unwrap();
    assert_eq!(sync1.pushed, 1, "{sync1:?}");
    assert_eq!(sync1.failed, 0, "{sync1:?}");

    // Replace the remote copy with new valid FLAC bytes of a different size.
    let remote_path = sn_dir.join("Remote Edit/Album One/01 Song.flac");
    std::fs::write(&remote_path, &v2).unwrap();

    let sync2 = s
        .ctrl
        .sleevenote()
        .unwrap()
        .sync_now(SleevenoteSyncRequest::default())
        .await
        .unwrap();
    assert_eq!(sync2.pulled, 1, "{sync2:?}");
    assert_eq!(sync2.pushed, 0, "{sync2:?}");
    assert_eq!(sync2.failed, 0, "{sync2:?}");
    assert!(sync2.errors.is_empty(), "{sync2:?}");

    // Local track was replaced in place without creating a duplicate.
    assert_eq!(s.local.info().tracks, 1);
    assert_eq!(collect_audio_files(&lib), vec![local_path.clone()]);
    assert_eq!(std::fs::read(&local_path).unwrap(), v2);

    // Follow-up sync converges cleanly.
    let sync3 = s
        .ctrl
        .sleevenote()
        .unwrap()
        .sync_now(SleevenoteSyncRequest::default())
        .await
        .unwrap();
    assert_eq!(sync3.pulled, 0, "{sync3:?}");
    assert_eq!(sync3.pushed, 0, "{sync3:?}");
    assert_eq!(sync3.verified, 1, "{sync3:?}");
    assert_eq!(sync3.failed, 0, "{sync3:?}");
}

#[tokio::test]
async fn both_sides_edited_conflict_keeps_both_and_converges_on_next_sync() {
    let tmp = Scratch::new("sn", "conflict");
    let lib = tmp.create_lib();
    let sn_dir = player_dir(&tmp, "conflict");

    let v1 = make_track("Conflict Artist", "Conflict Album", "Song", 1, 10);
    let local_v2 = make_track(
        "Conflict Artist",
        "Conflict Album",
        "Song (Local Edit)",
        1,
        14,
    );
    let remote_v2 = make_track(
        "Conflict Artist",
        "Conflict Album",
        "Song (Remote Edit Extra)",
        1,
        22,
    );
    assert_ne!(v1.len(), local_v2.len());
    assert_ne!(v1.len(), remote_v2.len());
    assert_ne!(local_v2.len(), remote_v2.len());

    let local_path = write_file(&lib, "Conflict Artist/Conflict Album/01 Song.flac", &v1);
    let fake = FakeSleevenote::start("sn-conflict", sn_dir.clone()).await;
    let s = serve(&lib).await;

    let (status, body) = s.pair(&fake, PAIR_PIN).await;
    assert_eq!(status, StatusCode::OK, "{body}");

    let sync1 = s
        .ctrl
        .sleevenote()
        .unwrap()
        .sync_now(SleevenoteSyncRequest::default())
        .await
        .unwrap();
    assert_eq!(sync1.pushed, 1, "{sync1:?}");
    assert_eq!(sync1.failed, 0, "{sync1:?}");

    // Modify both sides independently with distinct sizes and contents.
    overwrite_file_bump_mtime(&local_path, &local_v2);
    assert_eq!(s.local.library.rescan().end, ScanEnd::Complete);
    let remote_orig = sn_dir.join("Conflict Artist/Conflict Album/01 Song.flac");
    std::fs::write(&remote_orig, &remote_v2).unwrap();

    let sync2 = s
        .ctrl
        .sleevenote()
        .unwrap()
        .sync_now(SleevenoteSyncRequest::default())
        .await
        .unwrap();
    assert_eq!(sync2.pulled, 1, "{sync2:?}");
    assert_eq!(sync2.pushed, 1, "{sync2:?}");
    assert_eq!(sync2.failed, 0, "{sync2:?}");
    assert!(sync2.errors.is_empty(), "{sync2:?}");

    // nems preserves both distinct versions.
    assert_eq!(s.local.info().tracks, 2);
    let local_files = collect_audio_files(&lib);
    assert_eq!(local_files.len(), 2, "{local_files:?}");
    let local_blobs: Vec<Vec<u8>> = local_files
        .iter()
        .map(|p| std::fs::read(p).unwrap())
        .collect();
    assert!(local_blobs.contains(&local_v2));
    assert!(local_blobs.contains(&remote_v2));

    // Sleevenote keeps its original path and receives the local edit under
    // the non-colliding `... (nems).flac` filename.
    let remote_conflict = sn_dir.join("Conflict Artist/Conflict Album/01 Song (nems).flac");
    let remote_files = collect_audio_files(&sn_dir);
    assert_eq!(
        remote_files,
        vec![remote_conflict.clone(), remote_orig.clone()]
    );
    assert_eq!(std::fs::read(&remote_orig).unwrap(), remote_v2);
    assert_eq!(std::fs::read(&remote_conflict).unwrap(), local_v2);

    // Next sync converges with zero transfers and zero oscillation.
    let uploads_before = fake.uploads().len();
    let sync3 = s
        .ctrl
        .sleevenote()
        .unwrap()
        .sync_now(SleevenoteSyncRequest::default())
        .await
        .unwrap();
    assert_eq!(sync3.pulled, 0, "{sync3:?}");
    assert_eq!(sync3.pushed, 0, "{sync3:?}");
    assert_eq!(sync3.verified, 2, "{sync3:?}");
    assert_eq!(sync3.failed, 0, "{sync3:?}");
    assert_eq!(fake.uploads().len(), uploads_before);
}

#[tokio::test]
async fn stale_cached_discovery_recovers_via_fresh_udp_discovery_after_port_change() {
    let tmp = Scratch::new("sn", "stale-discovery");
    let lib = tmp.create_lib();
    let sn_dir = player_dir(&tmp, "roaming");

    let fake_a = FakeSleevenote::start("sn-roaming", sn_dir.clone()).await;
    let udp = FakeUdpResponder::start(&fake_a).await;

    let s = serve_with(
        &lib,
        SleevenoteConfig::On {
            host: None,
            discover: true,
        },
    )
    .await;
    s.ctrl
        .sleevenote()
        .unwrap()
        .set_discovery_target(Some(udp.addr()));

    // Discover and pair via loopback UDP (no explicit host override) so both
    // the in-memory discovery cache and SQLite store fake_a's ports.
    let (disc_status, disc_body) = s
        .call(
            Method::POST,
            "/api/sleevenote/discover",
            Some(json!({})),
            None,
        )
        .await;
    assert_eq!(disc_status, StatusCode::OK, "{disc_body}");
    assert_eq!(disc_body["discovered"]["http_port"], fake_a.http_port);
    assert_eq!(disc_body["discovered"]["ftp_port"], fake_a.ftp_port);

    let (pair_status, pair_body) = s
        .call(
            Method::POST,
            "/api/sleevenote/pair",
            Some(json!({ "code": PAIR_PIN })),
            None,
        )
        .await;
    assert_eq!(pair_status, StatusCode::OK, "{pair_body}");
    let paired_before = s.get_status().await.paired.unwrap();
    assert_eq!(paired_before.device_id, "sn-roaming");
    assert_eq!(paired_before.http_port, fake_a.http_port);
    assert_eq!(paired_before.ftp_port, fake_a.ftp_port);

    // Start fake_b with the same device_id and token on fresh loopback ports
    // before shutting fake_a down, guaranteeing distinct ports and immediate
    // connection refusal on the stale cached address.
    let fake_b = FakeSleevenote::start("sn-roaming", sn_dir.clone()).await;
    assert_ne!(fake_b.http_port, fake_a.http_port);
    assert_ne!(fake_b.ftp_port, fake_a.ftp_port);
    fake_a.stop().await;
    udp.point_at(&fake_b);

    let moved_track = make_track("Roam Artist", "Roam Album", "Moved Track", 1, 11);
    write_file(
        &lib,
        "Roam Artist/Roam Album/01 Moved Track.flac",
        &moved_track,
    );
    assert_eq!(s.local.library.rescan().end, ScanEnd::Complete);

    // Sync without a host override: stale cached discovery fails fast, triggers
    // fresh UDP discovery, reconnects to fake_b, transfers the track, and
    // persists the new ports.
    let summary = s
        .ctrl
        .sleevenote()
        .unwrap()
        .sync_now(SleevenoteSyncRequest::default())
        .await
        .unwrap();
    assert_eq!(summary.pushed, 1, "{summary:?}");
    assert_eq!(summary.failed, 0, "{summary:?}");
    assert!(summary.errors.is_empty(), "{summary:?}");
    assert_eq!(fake_b.uploads().len(), 1);
    assert_eq!(
        std::fs::read(sn_dir.join("Roam Artist/Roam Album/01 Moved Track.flac")).unwrap(),
        moved_track
    );

    let after = s.get_status().await;
    let discovered = after.discovered.expect("discovered status updated");
    assert_eq!(discovered.http_port, fake_b.http_port);
    assert_eq!(discovered.ftp_port, fake_b.ftp_port);
    let paired = after.paired.expect("paired status updated");
    assert_eq!(paired.http_port, fake_b.http_port);
    assert_eq!(paired.ftp_port, fake_b.ftp_port);
}

#[tokio::test]
async fn upnp_discovery_off_does_not_disable_sleevenote_udp_discovery() {
    let tmp = Scratch::new("sn", "no-upnp-discover");
    let lib = tmp.create_lib();
    let sn_dir = player_dir(&tmp, "no-upnp");

    let fake = FakeSleevenote::start("sn-no-upnp", sn_dir).await;
    let udp = FakeUdpResponder::start(&fake).await;

    // `serve_with` configures `Discovery::Off`: no SSDP search at all.
    // Sleevenote UDP discovery must still work when `discover: true`.
    let s = serve_with(
        &lib,
        SleevenoteConfig::On {
            host: None,
            discover: true,
        },
    )
    .await;
    s.ctrl
        .sleevenote()
        .unwrap()
        .set_discovery_target(Some(udp.addr()));

    let (status, body) = s
        .call(
            Method::POST,
            "/api/sleevenote/discover",
            Some(json!({})),
            None,
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["discovered"]["ip"], "127.0.0.1");
    assert_eq!(body["discovered"]["http_port"], fake.http_port);
    assert_eq!(body["discovered"]["ftp_port"], fake.ftp_port);
    assert_eq!(body["discovered"]["device_id"], "sn-no-upnp");
    assert!(udp.discovery_requests() >= 1);
    assert_eq!(
        udp.code_requests(),
        1,
        "discovering an unpaired player should send REQUEST_TRANSFER_CODE over UDP"
    );

    // Conversely, setting `discover: false` disables Sleevenote UDP probes even
    // when a loopback discovery target is wired.
    let lib_off = tmp.path().join("library-discover-off");
    std::fs::create_dir_all(&lib_off).unwrap();
    let s_off = serve_with(
        &lib_off,
        SleevenoteConfig::On {
            host: None,
            discover: false,
        },
    )
    .await;
    s_off
        .ctrl
        .sleevenote()
        .unwrap()
        .set_discovery_target(Some(udp.addr()));

    let disc_before = udp.discovery_requests();
    let code_before = udp.code_requests();
    let (status_off, body_off) = s_off
        .call(
            Method::POST,
            "/api/sleevenote/discover",
            Some(json!({})),
            None,
        )
        .await;
    assert_eq!(status_off, StatusCode::OK, "{body_off}");
    assert!(body_off["discovered"].is_null(), "{body_off}");
    assert_eq!(udp.discovery_requests(), disc_before);
    assert_eq!(udp.code_requests(), code_before);
}

#[tokio::test]
async fn oversized_ftp_retr_is_aborted_at_declared_size_and_sync_continues_cleanly() {
    let tmp = Scratch::new("sn", "retr-cap");
    let lib = tmp.create_lib();
    let sn_dir = player_dir(&tmp, "retr-cap");

    write_file(
        &sn_dir,
        "Cap Artist/Cap Album/01 Overflow.flac",
        &make_track("Cap Artist", "Cap Album", "Overflow", 1, 10),
    );
    write_file(
        &sn_dir,
        "Cap Artist/Cap Album/02 Clean.flac",
        &make_track("Cap Artist", "Cap Album", "Clean", 2, 12),
    );

    let fake = FakeSleevenote::start("sn-retr-cap", sn_dir).await;
    // Stream 4 MiB past the MLSD-declared size on the first track only.
    fake.set_retr_overflow("01 Overflow.flac", 4 * 1024 * 1024);

    let s = serve(&lib).await;
    let (status, body) = s.pair(&fake, PAIR_PIN).await;
    assert_eq!(status, StatusCode::OK, "{body}");

    let summary = s.sync(&fake).await;
    assert_eq!(summary.failed, 1, "{summary:?}");
    assert_eq!(summary.pulled, 1, "{summary:?}");
    assert!(
        summary.errors[0].contains("exceeded limit"),
        "{:?}",
        summary.errors
    );
    assert!(!lib.join("Cap Artist/Cap Album/01 Overflow.flac").exists());
    assert!(lib.join("Cap Artist/Cap Album/02 Clean.flac").is_file());
    // Neither scratch temp files nor job directories leaked in `.incoming`.
    let leftover: Vec<_> = std::fs::read_dir(lib.join(".incoming"))
        .unwrap()
        .flatten()
        .collect();
    assert!(
        leftover.is_empty(),
        "leftover incoming entries: {leftover:?}"
    );
}

#[tokio::test]
async fn oversized_ftp_listing_is_rejected_during_sync() {
    let tmp = Scratch::new("sn", "list-cap");
    let lib = tmp.create_lib();
    let sn_dir = player_dir(&tmp, "list-cap");

    let fake = FakeSleevenote::start("sn-list-cap", sn_dir).await;
    // Exceed the 16 MiB FTP listing cap.
    fake.set_mlsd_pad_bytes(Some(16 * 1024 * 1024 + 4096));

    let s = serve(&lib).await;
    let (status, body) = s.pair(&fake, PAIR_PIN).await;
    assert_eq!(status, StatusCode::OK, "{body}");

    let err = s
        .ctrl
        .sleevenote()
        .unwrap()
        .sync_now(SleevenoteSyncRequest {
            host: Some(fake.http_host()),
            ftp_port: Some(fake.ftp_port),
        })
        .await
        .unwrap_err();
    assert!(
        matches!(err, SleevenoteError::Ftp(ref m) if m.contains("exceeded limit")),
        "{err:?}"
    );
}

#[tokio::test]
async fn upload_limit_and_insufficient_disk_space_refuse_pull_before_ftp_retr() {
    // Part 1: track exceeds `limits.max_upload` — refused before any FTP RETR.
    {
        let tmp = Scratch::new("sn", "limit-refuse");
        let lib = tmp.create_lib();
        let sn_dir = player_dir(&tmp, "limit-refuse");
        let track = make_track("Limit Artist", "Limit Album", "Too Big", 1, 10);
        assert!(track.len() > 64);
        write_file(&sn_dir, "Limit Artist/Limit Album/01 Too Big.flac", &track);

        let fake = FakeSleevenote::start("sn-limit", sn_dir).await;
        let s = serve_with_limits(
            &lib,
            SleevenoteConfig::On {
                host: None,
                discover: false,
            },
            |l| l.max_upload = 64,
        )
        .await;
        let (status, body) = s.pair(&fake, PAIR_PIN).await;
        assert_eq!(status, StatusCode::OK, "{body}");

        let summary = s.sync(&fake).await;
        assert_eq!(summary.pulled, 0, "{summary:?}");
        assert_eq!(summary.failed, 1, "{summary:?}");
        assert!(
            summary.errors[0].contains("upload limit"),
            "{:?}",
            summary.errors
        );
        assert_eq!(
            fake.retr_calls(),
            0,
            "FTP RETR must not be called when declared size exceeds max_upload"
        );
    }

    // Part 2: declared size fits `max_upload` but exceeds free disk space —
    // `Job::create` refuses it before any FTP RETR.
    {
        let tmp = Scratch::new("sn", "nospace-refuse");
        let lib = tmp.create_lib();
        let sn_dir = player_dir(&tmp, "nospace-refuse");
        write_file(
            &sn_dir,
            "Space Artist/Space Album/01 Giant.flac",
            &make_track("Space Artist", "Space Album", "Giant", 1, 10),
        );

        let fake = FakeSleevenote::start("sn-nospace", sn_dir).await;
        fake.set_mlsd_size_override(Some(u64::MAX / 8));
        let s = serve_with_limits(
            &lib,
            SleevenoteConfig::On {
                host: None,
                discover: false,
            },
            |l| l.max_upload = u64::MAX / 4,
        )
        .await;
        let (status, body) = s.pair(&fake, PAIR_PIN).await;
        assert_eq!(status, StatusCode::OK, "{body}");

        let summary = s.sync(&fake).await;
        assert_eq!(summary.pulled, 0, "{summary:?}");
        assert_eq!(summary.failed, 1, "{summary:?}");
        assert!(
            summary.errors[0].contains("not enough disk space"),
            "{:?}",
            summary.errors
        );
        assert_eq!(
            fake.retr_calls(),
            0,
            "FTP RETR must not be called when disk space reservation fails"
        );
        // Verify upload slots and disk claims were not leaked: both slots are
        // still free, and a normal file pulls cleanly afterwards.
        let slot1 = s.local.library.uploads().slot().unwrap();
        let slot2 = s.local.library.uploads().slot().unwrap();
        drop((slot1, slot2));
        fake.set_mlsd_size_override(None);
        let after = s.sync(&fake).await;
        assert_eq!(after.pulled, 1, "{after:?}");
        assert_eq!(after.failed, 0, "{after:?}");
        let slot1 = s.local.library.uploads().slot().unwrap();
        let slot2 = s.local.library.uploads().slot().unwrap();
        drop((slot1, slot2));
    }
}
