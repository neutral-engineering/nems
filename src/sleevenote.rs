//! Two-way union sync with a Sleevenote music player over its Transfer Mode
//! protocols: UDP discovery (`:9999`), HTTP/HTTPS API (`:8080` / `:8443`) for
//! pairing and uploads, and FTP (`:2121`) for listing files, exact byte-size
//! verification, and downloading tracks.
//!
//! What is here was worked out by debugging against a live player, not from
//! a specification, so a firmware update may change it.
//!
//! Both `nems` and the Sleevenote converge to holding every music track
//! (union sync: nothing is deleted on either side). Local track content hashes
//! (XXH3-64) and the per-device sync ledger live in `nems-metadata.db`
//! alongside playlists and zip imports ([`crate::playlists`]).
//!
//! Safety rules:
//! - Only syncs with the paired Sleevenote whose `deviceId` matches what was
//!   paired, even if its LAN IP moved.
//! - Over HTTPS (`:8443`), the player's self-signed certificate is pinned by
//!   SHA-256 on first pair (TOFU) and checked on every later connection.
//! - Every downloaded track is checked against the FTP-reported byte size and
//!   hashed with XXH3-64 before placement; exact `(size, xxh3)` matches link
//!   to the existing local track instead of duplicating it.
//! - Every uploaded track is verified over FTP `SIZE` to confirm the player
//!   stored the exact same byte count before recording it as synced.

use std::collections::{HashMap, HashSet};
use std::io::{self, Read};
use std::net::{IpAddr, Ipv4Addr, SocketAddr, SocketAddrV4};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use futures_util::stream;
use reqwest::header::{CONTENT_LENGTH, CONTENT_TYPE, HeaderMap, HeaderValue};
use rusqlite::{OptionalExtension, params};
use rustls::client::danger::{HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier};
use rustls::pki_types::{CertificateDer, ServerName, UnixTime};
use rustls::{DigitallySignedStruct, SignatureScheme};
use serde::Deserialize;
use sha2::{Digest, Sha256};
use socket2::{Domain, Protocol, Socket, Type};
use tokio::io::{AsyncBufRead, AsyncBufReadExt, AsyncRead, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::net::TcpStream;
use tracing::{debug, info, warn};
use xxhash_rust::xxh3::Xxh3;

use crate::ingest::{self, Job};
use crate::library::{AlbumArt, AudioFormat, ImageFormat, Library, extension, stem};
use crate::mediaserver::LocalServer;
use crate::model::{
    SleevenoteDiscovered, SleevenotePairRequest, SleevenotePaired, SleevenoteProgress,
    SleevenoteStatus, SleevenoteSummary, SleevenoteSyncRequest, SleevenoteSyncState,
};
use crate::playlists::{self, PlaylistError};

pub const DISCOVERY_PORT: u16 = 9999;
pub const DEFAULT_HTTP_PORT: u16 = 8080;
pub const DEFAULT_HTTPS_PORT: u16 = 8443;
pub const DEFAULT_FTP_PORT: u16 = 2121;

const DISCOVERY_MAGIC: &[u8] = b"SLEEVENOTE_DISCOVERY";
const REQUEST_TRANSFER_CODE: &[u8] = b"REQUEST_TRANSFER_CODE";
const DISCOVERY_TIMEOUT: Duration = Duration::from_millis(2500);
const CODE_REQUEST_TIMEOUT: Duration = Duration::from_secs(6);
const CODE_REQUEST_ATTEMPT_TIMEOUT: Duration = Duration::from_secs(2);
const HTTP_TIMEOUT: Duration = Duration::from_secs(120);
const PROBE_TIMEOUT: Duration = Duration::from_secs(5);
const FTP_TIMEOUT: Duration = Duration::from_secs(60);
const CONNECT_TIMEOUT: Duration = crate::DEFAULT_TIMEOUT;
const MAX_WALK_DEPTH: usize = 6;
const UPLOAD_RETRIES: usize = 3;
const CHUNK_SIZE: usize = 64 * 1024;
/// Cap on a single album cover downloaded over FTP during sync.
const MAX_COVER_BYTES: u64 = 16 * 1024 * 1024;
/// Cap on a single FTP directory listing (`MLSD` / `LIST`).
const MAX_LIST_BYTES: u64 = 16 * 1024 * 1024;
/// Cap on a single FTP control-channel reply (including multi-line replies).
const MAX_FTP_REPLY_BYTES: usize = 64 * 1024;
/// Cap on Sleevenote HTTP JSON / text API response bodies.
const MAX_HTTP_BODY_BYTES: usize = 1024 * 1024;

// ── Errors ───────────────────────────────────────────────────────────────────

#[derive(Debug, thiserror::Error)]
pub enum SleevenoteError {
    #[error("this nems serves no library")]
    NoLibrary,
    #[error("{0}")]
    ReadOnly(String),
    #[error("no Sleevenote is paired yet")]
    NotPaired,
    #[error("{0}")]
    NotFound(String),
    #[error("a Sleevenote sync is already running")]
    Busy,
    #[error("{0}")]
    BadCode(String),
    #[error("{0}")]
    BadHost(String),
    #[error("found Sleevenote {found:?}, but this library is paired with {expected:?}")]
    WrongDevice { expected: String, found: String },
    #[error("Sleevenote TLS certificate changed since pairing; unpair and pair again")]
    CertMismatch,
    #[error("Sleevenote HTTP error: {0}")]
    Http(String),
    #[error("Sleevenote FTP error: {0}")]
    Ftp(String),
    #[error(transparent)]
    Db(#[from] PlaylistError),
    #[error("I/O error: {0}")]
    Io(String),
}

impl SleevenoteError {
    pub fn message(&self) -> String {
        self.to_string()
    }
}

// ── Hashing & format helpers ─────────────────────────────────────────────────

/// Compute exact byte length and 64-bit XXH3 hex digest of `path` by streaming
/// in 64 KiB chunks.
pub fn hash_file_xxh3(path: &Path) -> io::Result<(u64, String)> {
    let mut file = std::fs::File::open(path)?;
    let mut hasher = Xxh3::new();
    let mut buf = vec![0u8; CHUNK_SIZE];
    let mut total: u64 = 0;
    loop {
        let n = file.read(&mut buf)?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
        total = total.saturating_add(n as u64);
    }
    Ok((total, format!("{:016x}", hasher.digest())))
}

/// Formats accepted by the Sleevenote player's upload API.
pub fn sleevenote_accepts(format: AudioFormat) -> bool {
    matches!(
        format,
        AudioFormat::Flac
            | AudioFormat::Mp3
            | AudioFormat::Mp4
            | AudioFormat::Aac
            | AudioFormat::Vorbis
            | AudioFormat::Wav
            | AudioFormat::Aiff
    )
}

fn is_sleevenote_generated_art(filename: &str) -> bool {
    matches!(
        filename.to_ascii_lowercase().as_str(),
        "front_cover.jpg" | "front_cover_thumb.jpg" | "front_cover.png" | "front_cover_thumb.png"
    )
}

fn is_cover_image(filename: &str) -> Option<ImageFormat> {
    if is_sleevenote_generated_art(filename) {
        return None;
    }
    let fmt = extension(filename).and_then(ImageFormat::from_ext)?;
    matches!(
        stem(filename).to_ascii_lowercase().as_str(),
        "cover" | "folder" | "front" | "album" | "albumart"
    )
    .then_some(fmt)
}

/// Parse an optional user-supplied host override: `10.0.0.80`, `10.0.0.80:8080`,
/// `https://10.0.0.80:8443`, `[::1]:8080`, etc.
pub fn parse_host_override(
    raw: &str,
) -> Result<(String, Option<u16>, Option<bool>), SleevenoteError> {
    let s = raw.trim();
    if s.is_empty() {
        return Err(SleevenoteError::BadHost("host cannot be empty".into()));
    }
    let (scheme_https, rest) = if let Some(r) = s.strip_prefix("https://") {
        (Some(true), r)
    } else if let Some(r) = s.strip_prefix("http://") {
        (Some(false), r)
    } else {
        (None, s)
    };
    let rest = rest.trim_end_matches('/');
    if rest.contains('/') || rest.contains('@') || rest.contains('?') {
        return Err(SleevenoteError::BadHost(format!("invalid host {raw:?}")));
    }
    if let Ok(addr) = rest.parse::<SocketAddr>() {
        let https = scheme_https.or(Some(addr.port() == DEFAULT_HTTPS_PORT));
        return Ok((addr.ip().to_string(), Some(addr.port()), https));
    }
    if let Ok(ip) = rest.parse::<IpAddr>() {
        return Ok((ip.to_string(), None, scheme_https));
    }
    Err(SleevenoteError::BadHost(format!(
        "expected an IP address or ip:port, got {raw:?}"
    )))
}

// ── SQLite persistence (via playlists::read / playlists::write) ──────────────

#[derive(Debug, Clone)]
struct StoredDevice {
    device_id: String,
    name: String,
    last_ip: String,
    http_port: u16,
    ftp_port: u16,
    use_https: bool,
    token: String,
    cert_sha256: Option<String>,
    paired_at: u64,
    last_synced_at: Option<u64>,
}

#[derive(Debug, Clone)]
struct LedgerRow {
    remote_path: String,
    local_rel: String,
    size: u64,
    xxh3: String,
}

fn load_paired(library: &Library) -> Result<Option<(StoredDevice, u64)>, PlaylistError> {
    let out = playlists::read(library, |conn| {
        let row = conn
            .query_row(
                "SELECT device_id, name, last_ip, http_port, ftp_port, use_https, token,
                        cert_sha256, paired_at, last_synced_at
                 FROM sleevenote_devices
                 ORDER BY paired_at DESC
                 LIMIT 1",
                [],
                |r| {
                    Ok(StoredDevice {
                        device_id: r.get(0)?,
                        name: r.get(1)?,
                        last_ip: r.get(2)?,
                        http_port: u16::try_from(r.get::<_, i64>(3)?).unwrap_or(DEFAULT_HTTP_PORT),
                        ftp_port: u16::try_from(r.get::<_, i64>(4)?).unwrap_or(DEFAULT_FTP_PORT),
                        use_https: r.get::<_, i64>(5)? != 0,
                        token: r.get(6)?,
                        cert_sha256: r.get(7)?,
                        paired_at: u64::try_from(r.get::<_, i64>(8)?).unwrap_or(0),
                        last_synced_at: r
                            .get::<_, Option<i64>>(9)?
                            .and_then(|v| u64::try_from(v).ok()),
                    })
                },
            )
            .optional()?;
        let Some(dev) = row else {
            return Ok(None);
        };
        let count: i64 = conn.query_row(
            "SELECT COUNT(*) FROM sleevenote_synced WHERE device_id = ?1",
            [&dev.device_id],
            |r| r.get(0),
        )?;
        Ok(Some((dev, u64::try_from(count).unwrap_or(0))))
    })?;
    Ok(out.flatten())
}

fn save_paired(library: &Library, dev: &StoredDevice) -> Result<(), PlaylistError> {
    playlists::write(library, |tx| {
        // Single paired Sleevenote per library: replace any prior device row.
        tx.execute(
            "DELETE FROM sleevenote_devices WHERE device_id != ?1",
            [&dev.device_id],
        )?;
        tx.execute(
            "INSERT INTO sleevenote_devices
                (device_id, name, last_ip, http_port, ftp_port, use_https, token, cert_sha256,
                 paired_at, last_synced_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10)
             ON CONFLICT(device_id) DO UPDATE SET
                name = excluded.name,
                last_ip = excluded.last_ip,
                http_port = excluded.http_port,
                ftp_port = excluded.ftp_port,
                use_https = excluded.use_https,
                token = excluded.token,
                cert_sha256 = excluded.cert_sha256,
                paired_at = excluded.paired_at",
            params![
                dev.device_id,
                dev.name,
                dev.last_ip,
                i64::from(dev.http_port),
                i64::from(dev.ftp_port),
                i64::from(dev.use_https),
                dev.token,
                dev.cert_sha256,
                dev.paired_at as i64,
                dev.last_synced_at.map(|v| v as i64),
            ],
        )?;
        Ok(())
    })
}

fn update_device_seen(
    library: &Library,
    device_id: &str,
    disc: &SleevenoteDiscovered,
    synced_at: Option<u64>,
) -> Result<(), PlaylistError> {
    playlists::write(library, |tx| {
        tx.execute(
            "UPDATE sleevenote_devices
             SET name = ?2, last_ip = ?3, http_port = ?4, ftp_port = ?5, use_https = ?6,
                 last_synced_at = COALESCE(?7, last_synced_at)
             WHERE device_id = ?1",
            params![
                device_id,
                disc.name,
                disc.ip,
                i64::from(disc.http_port),
                i64::from(disc.ftp_port),
                i64::from(disc.use_https),
                synced_at.map(|v| v as i64),
            ],
        )?;
        Ok(())
    })
}

fn delete_paired(library: &Library) -> Result<(), PlaylistError> {
    playlists::write(library, |tx| {
        tx.execute("DELETE FROM sleevenote_devices", [])?;
        Ok(())
    })
}

fn load_ledger(
    library: &Library,
    device_id: &str,
) -> Result<HashMap<String, LedgerRow>, PlaylistError> {
    let out = playlists::read(library, |conn| {
        let mut stmt = conn.prepare(
            "SELECT remote_path, local_rel, size, xxh3
             FROM sleevenote_synced
             WHERE device_id = ?1",
        )?;
        let rows = stmt
            .query_map([device_id], |r| {
                Ok(LedgerRow {
                    remote_path: r.get(0)?,
                    local_rel: r.get(1)?,
                    size: u64::try_from(r.get::<_, i64>(2)?).unwrap_or(0),
                    xxh3: r.get(3)?,
                })
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        Ok(rows
            .into_iter()
            .map(|r| (r.remote_path.clone(), r))
            .collect::<HashMap<_, _>>())
    })?;
    Ok(out.unwrap_or_default())
}

fn record_synced_row(
    library: &Library,
    device_id: &str,
    remote_path: &str,
    local_rel: &str,
    size: u64,
    xxh3: &str,
) -> Result<(), PlaylistError> {
    let now = playlists::now();
    playlists::write(library, |tx| {
        tx.execute(
            "INSERT INTO sleevenote_synced
                (device_id, remote_path, local_rel, size, xxh3, synced_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6)
             ON CONFLICT(device_id, remote_path) DO UPDATE SET
                local_rel = excluded.local_rel,
                size = excluded.size,
                xxh3 = excluded.xxh3,
                synced_at = excluded.synced_at",
            params![device_id, remote_path, local_rel, size as i64, xxh3, now],
        )?;
        Ok(())
    })
}

fn record_local_hash(
    library: &Library,
    rel: &str,
    size: u64,
    mtime: u64,
    xxh3: &str,
) -> Result<(), PlaylistError> {
    playlists::write(library, |tx| {
        tx.execute(
            "INSERT INTO track_hashes (rel, size, mtime, xxh3)
             VALUES (?1, ?2, ?3, ?4)
             ON CONFLICT(rel) DO UPDATE SET
                size = excluded.size,
                mtime = excluded.mtime,
                xxh3 = excluded.xxh3",
            params![rel, size as i64, mtime as i64, xxh3],
        )?;
        Ok(())
    })
}

#[derive(Debug, Clone)]
struct LocalTrackInfo {
    rel: String,
    abs_path: PathBuf,
    artist: String,
    album: String,
    album_rel_dir: String,
    filename: String,
    format: AudioFormat,
    size: u64,
    xxh3: String,
    cover_abs: Option<PathBuf>,
}

/// Ensure every indexed local track has an up-to-date XXH3-64 hash in
/// `track_hashes`, reusing cached values whenever `(size, mtime)` still match.
fn collect_local_tracks_with_hashes(
    library: &Library,
) -> Result<Vec<LocalTrackInfo>, SleevenoteError> {
    let cached: HashMap<String, (u64, u64, String)> = playlists::read(library, |conn| {
        let mut stmt = conn.prepare("SELECT rel, size, mtime, xxh3 FROM track_hashes")?;
        let rows = stmt
            .query_map([], |r| {
                Ok((
                    r.get::<_, String>(0)?,
                    (
                        u64::try_from(r.get::<_, i64>(1)?).unwrap_or(0),
                        u64::try_from(r.get::<_, i64>(2)?).unwrap_or(0),
                        r.get::<_, String>(3)?,
                    ),
                ))
            })?
            .collect::<rusqlite::Result<HashMap<_, _>>>()?;
        Ok(rows)
    })?
    .unwrap_or_default();

    let index = library.index();
    let pairs = index.all_tracks();
    let mut out = Vec::with_capacity(pairs.len());
    let mut dirty: Vec<(String, u64, u64, String)> = Vec::new();
    let mut live_rels: HashSet<String> = HashSet::with_capacity(pairs.len());

    for (track, album) in pairs {
        let abs_path = library.path_of(&track.rel);
        let Ok(meta) = std::fs::metadata(&abs_path) else {
            continue;
        };
        let size = meta.len();
        let mtime = track.mtime;
        let xxh3 = match cached.get(&track.rel) {
            Some((cs, cm, ch)) if *cs == size && *cm == mtime => ch.clone(),
            _ => {
                let (actual_size, digest) =
                    hash_file_xxh3(&abs_path).map_err(|e| SleevenoteError::Io(e.to_string()))?;
                dirty.push((track.rel.clone(), actual_size, mtime, digest.clone()));
                digest
            }
        };
        let filename = Path::new(&track.rel)
            .file_name()
            .and_then(|s| s.to_str())
            .unwrap_or(&track.rel)
            .to_string();
        let cover_abs = match &album.art {
            Some(AlbumArt::File { rel, .. }) => {
                let p = library.path_of(rel);
                p.is_file().then_some(p)
            }
            Some(AlbumArt::Embedded { .. }) | None => None,
        };
        live_rels.insert(track.rel.clone());
        out.push(LocalTrackInfo {
            rel: track.rel.clone(),
            abs_path,
            artist: album.artist.clone(),
            album: album.title.clone(),
            album_rel_dir: album.rel_dir.clone(),
            filename,
            format: track.format,
            size,
            xxh3,
            cover_abs,
        });
    }

    let stale: Vec<String> = cached
        .keys()
        .filter(|rel| !live_rels.contains(*rel))
        .cloned()
        .collect();
    if !dirty.is_empty() || !stale.is_empty() {
        playlists::write(library, |tx| {
            let mut ins = tx.prepare(
                "INSERT INTO track_hashes (rel, size, mtime, xxh3)
                 VALUES (?1, ?2, ?3, ?4)
                 ON CONFLICT(rel) DO UPDATE SET
                    size = excluded.size,
                    mtime = excluded.mtime,
                    xxh3 = excluded.xxh3",
            )?;
            for (rel, size, mtime, xxh3) in &dirty {
                ins.execute(params![rel, *size as i64, *mtime as i64, xxh3])?;
            }
            let mut del = tx.prepare("DELETE FROM track_hashes WHERE rel = ?1")?;
            for rel in &stale {
                del.execute([rel])?;
            }
            Ok(())
        })?;
    }

    Ok(out)
}

// ── TLS certificate pinning for Sleevenote HTTPS (:8443) ─────────────────────

/// Accepts a Sleevenote player's self-signed HTTPS certificate when its leaf
/// DER SHA-256 matches `expected` (or, during initial pairing when `expected`
/// is `None`, captures the presented fingerprint for TOFU pinning).
#[derive(Debug)]
struct PinnedCertVerifier {
    expected: Option<String>,
    captured: Arc<Mutex<Option<String>>>,
}

impl ServerCertVerifier for PinnedCertVerifier {
    fn verify_server_cert(
        &self,
        end_entity: &CertificateDer<'_>,
        _intermediates: &[CertificateDer<'_>],
        _server_name: &ServerName<'_>,
        _ocsp_response: &[u8],
        _now: UnixTime,
    ) -> Result<ServerCertVerified, rustls::Error> {
        let mut h = Sha256::new();
        h.update(end_entity.as_ref());
        let fp: String = h.finalize().iter().map(|b| format!("{b:02x}")).collect();
        *self.captured.lock().unwrap_or_else(PoisonError::into_inner) = Some(fp.clone());
        if let Some(want) = &self.expected
            && !fp.eq_ignore_ascii_case(want)
        {
            return Err(rustls::Error::General(format!(
                "PLAYER_CERT_MISMATCH: expected {want}, got {fp}"
            )));
        }
        Ok(ServerCertVerified::assertion())
    }

    fn verify_tls12_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        rustls::crypto::verify_tls12_signature(
            message,
            cert,
            dss,
            &crate::crypto_provider().signature_verification_algorithms,
        )
    }

    fn verify_tls13_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        rustls::crypto::verify_tls13_signature(
            message,
            cert,
            dss,
            &crate::crypto_provider().signature_verification_algorithms,
        )
    }

    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        crate::crypto_provider()
            .signature_verification_algorithms
            .supported_schemes()
    }
}

type CapturedCert = Arc<Mutex<Option<String>>>;

fn build_http_client(
    use_https: bool,
    pinned_sha256: Option<String>,
    timeout: Duration,
) -> Result<(reqwest::Client, CapturedCert), SleevenoteError> {
    let captured = Arc::new(Mutex::new(None));
    let mut builder = crate::http_client_builder()
        .connect_timeout(timeout.min(CONNECT_TIMEOUT))
        .timeout(timeout);
    if use_https {
        let verifier = Arc::new(PinnedCertVerifier {
            expected: pinned_sha256,
            captured: captured.clone(),
        });
        let tls = rustls::ClientConfig::builder_with_provider(Arc::new(crate::crypto_provider()))
            .with_safe_default_protocol_versions()
            .map_err(|e| SleevenoteError::Http(e.to_string()))?
            .dangerous()
            .with_custom_certificate_verifier(verifier)
            .with_no_client_auth();
        builder = builder.use_preconfigured_tls(tls);
    }
    let client = builder
        .build()
        .map_err(|e| SleevenoteError::Http(e.to_string()))?;
    Ok((client, captured))
}

fn map_reqwest_err(e: reqwest::Error) -> SleevenoteError {
    let msg = e.to_string();
    if msg.contains("PLAYER_CERT_MISMATCH") {
        SleevenoteError::CertMismatch
    } else {
        SleevenoteError::Http(msg)
    }
}

// ── Sleevenote HTTP API client ───────────────────────────────────────────────

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct DeviceInfoResponse {
    device_id: Option<String>,
    device_name: Option<String>,
    version: Option<String>,
    build_number: Option<u64>,
    #[allow(dead_code)]
    ip_address: Option<String>,
    #[allow(dead_code)]
    port: Option<u16>,
}

#[derive(Debug, Deserialize)]
struct PairResponse {
    token: Option<String>,
}

#[derive(Debug, Deserialize)]
struct UdpDiscoveryResponse {
    ip: Option<String>,
    http_port: Option<u16>,
    port: Option<u16>,
    ftp_port: Option<u16>,
    hostname: Option<String>,
    device: Option<String>,
    ssl: Option<bool>,
}

/// `host:port`, with an IPv6 literal in brackets so its own colons aren't
/// read as the port's. A literal that arrives already bracketed is left so.
fn host_port(host: &str, port: u16) -> String {
    if host.contains(':') && !host.starts_with('[') {
        format!("[{host}]:{port}")
    } else {
        format!("{host}:{port}")
    }
}

fn base_url(ip: &str, port: u16, use_https: bool) -> String {
    let scheme = if use_https { "https" } else { "http" };
    format!("{scheme}://{}", host_port(ip, port))
}

/// Read an HTTP response body as text up to `max_bytes`, rejecting bodies
/// larger than the cap by `Content-Length` up front and while streaming chunks.
async fn read_response_text(
    mut resp: reqwest::Response,
    max_bytes: usize,
) -> Result<String, SleevenoteError> {
    if resp.content_length().is_some_and(|n| n > max_bytes as u64) {
        return Err(SleevenoteError::Http(format!(
            "response body exceeded {max_bytes} bytes"
        )));
    }
    let mut bytes = Vec::new();
    while let Some(chunk) = resp.chunk().await.map_err(map_reqwest_err)? {
        if bytes.len().saturating_add(chunk.len()) > max_bytes {
            return Err(SleevenoteError::Http(format!(
                "response body exceeded {max_bytes} bytes"
            )));
        }
        bytes.extend_from_slice(&chunk);
    }
    Ok(String::from_utf8_lossy(&bytes).into_owned())
}

/// Truncate and sanitize an untrusted peer body before embedding it in an error.
fn body_snippet(text: &str) -> String {
    let clean = ingest::printable(text.trim());
    match clean.char_indices().nth(200) {
        Some((i, _)) => format!("{}…", &clean[..i]),
        None => clean,
    }
}

async fn fetch_device_info(
    ip: &str,
    port: u16,
    use_https: bool,
    pinned_sha256: Option<String>,
) -> Result<(DeviceInfoResponse, Option<String>), SleevenoteError> {
    let (client, captured) = build_http_client(use_https, pinned_sha256, PROBE_TIMEOUT)?;
    let url = format!("{}/api/info", base_url(ip, port, use_https));
    let resp = client.get(&url).send().await.map_err(map_reqwest_err)?;
    let status = resp.status();
    if !status.is_success() {
        let text = read_response_text(resp, MAX_HTTP_BODY_BYTES)
            .await
            .unwrap_or_default();
        return Err(SleevenoteError::Http(format!(
            "GET /api/info -> {status}: {}",
            body_snippet(&text)
        )));
    }
    let text = read_response_text(resp, MAX_HTTP_BODY_BYTES).await?;
    let info: DeviceInfoResponse = serde_json::from_str(&text)
        .map_err(|e| SleevenoteError::Http(format!("invalid /api/info JSON: {e}")))?;
    let cert_fp = captured
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .clone();
    Ok((info, cert_fp))
}

async fn pair_with_player(
    ip: &str,
    port: u16,
    use_https: bool,
    pinned_sha256: Option<String>,
    code: &str,
) -> Result<(String, Option<String>), SleevenoteError> {
    let (client, captured) =
        build_http_client(use_https, pinned_sha256.clone(), Duration::from_secs(15))?;
    let url = format!("{}/api/pair", base_url(ip, port, use_https));
    let label = crate::server::machine_hostname().unwrap_or_else(|| crate::NAME.into());
    let body = serde_json::json!({
        "label": format!("{} ({label})", crate::NAME),
        "secureTransport": false,
    });
    let resp = client
        .post(&url)
        .header("X-Sleevenote-Code", code.trim())
        .header(CONTENT_TYPE, "application/json")
        .body(body.to_string())
        .send()
        .await
        .map_err(map_reqwest_err)?;
    let status = resp.status();
    if !status.is_success() {
        let text = read_response_text(resp, MAX_HTTP_BODY_BYTES)
            .await
            .unwrap_or_default();
        return Err(SleevenoteError::Http(format!(
            "POST /api/pair -> {status}: {}",
            body_snippet(&text)
        )));
    }
    let text = read_response_text(resp, MAX_HTTP_BODY_BYTES).await?;
    let parsed: PairResponse = serde_json::from_str(&text)
        .map_err(|e| SleevenoteError::Http(format!("invalid /api/pair JSON: {e}")))?;
    let token = parsed
        .token
        .map(|t| t.trim().to_string())
        .filter(|t| t.len() >= 16)
        .ok_or_else(|| SleevenoteError::Http("pair response missing token".into()))?;
    let cert_fp = captured
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .clone()
        .or(pinned_sha256);
    Ok((token, cert_fp))
}

async fn post_batch_signal(
    client: &reqwest::Client,
    base: &str,
    token: &str,
    path: &str,
    release_count: Option<u64>,
) {
    let url = format!("{base}{path}");
    let mut req = client
        .post(&url)
        .header("X-Sleevenote-Code", token)
        .timeout(Duration::from_secs(10));
    if let Some(count) = release_count {
        req = req
            .header(CONTENT_TYPE, "application/json")
            .body(serde_json::json!({ "releaseCount": count }).to_string());
    }
    match req.send().await {
        Ok(resp) => {
            // Drain up to the cap so keep-alive connections can be reused
            // without letting a misbehaving server buffer unbounded memory.
            let _ = read_response_text(resp, MAX_HTTP_BODY_BYTES).await;
        }
        Err(e) => {
            debug!("sleevenote batch signal {path} failed: {e}");
        }
    }
}

struct UploadItem<'a> {
    local_path: &'a Path,
    filename: &'a str,
    artist: &'a str,
    album: &'a str,
    is_audio: bool,
    album_complete: bool,
}

/// Stream a single file to `POST /api/upload` as multipart/form-data with exact
/// `Content-Length` (no chunked transfer, no full-file buffering in RAM).
async fn upload_file_http(
    client: &reqwest::Client,
    base: &str,
    token: &str,
    item: &UploadItem<'_>,
) -> Result<u64, SleevenoteError> {
    let meta = tokio::fs::metadata(item.local_path)
        .await
        .map_err(|e| SleevenoteError::Io(format!("{}: {e}", item.local_path.display())))?;
    let file_len = meta.len();

    let boundary = format!(
        "----{}-sn-{:016x}",
        crate::NAME,
        crate::library::random_u128() as u64
    );
    let safe_filename = item.filename.replace(['"', '\r', '\n'], "_");

    let mut prefix = Vec::with_capacity(512);
    let mut append_field = |name: &str, val: &str| {
        prefix.extend_from_slice(
            format!(
                "--{boundary}\r\nContent-Disposition: form-data; name=\"{name}\"\r\n\r\n{val}\r\n"
            )
            .as_bytes(),
        );
    };
    append_field("artist", item.artist);
    append_field("album", item.album);
    append_field("isAudio", if item.is_audio { "true" } else { "false" });
    append_field(
        "albumComplete",
        if item.album_complete { "true" } else { "false" },
    );
    prefix.extend_from_slice(
        format!(
            "--{boundary}\r\nContent-Disposition: form-data; name=\"file\"; filename=\"{safe_filename}\"\r\nContent-Type: application/octet-stream\r\n\r\n"
        )
        .as_bytes(),
    );
    let suffix = format!("\r\n--{boundary}--\r\n").into_bytes();
    let total_len = prefix.len() as u64 + file_len + suffix.len() as u64;

    let mut last_err = None;
    for attempt in 0..UPLOAD_RETRIES {
        if attempt > 0 {
            tokio::time::sleep(Duration::from_millis(500 * (1 << attempt))).await;
        }
        let file = tokio::fs::File::open(item.local_path)
            .await
            .map_err(|e| SleevenoteError::Io(format!("{}: {e}", item.local_path.display())))?;

        enum Phase {
            Prefix(Option<Vec<u8>>, tokio::fs::File, Vec<u8>),
            File(tokio::fs::File, Vec<u8>),
            Done,
        }

        let body_stream = stream::unfold(
            Phase::Prefix(Some(prefix.clone()), file, suffix.clone()),
            |state| async move {
                match state {
                    Phase::Prefix(Some(p), f, s) => {
                        Some((Ok::<Vec<u8>, io::Error>(p), Phase::File(f, s)))
                    }
                    Phase::Prefix(None, f, s) => Some((Ok(Vec::new()), Phase::File(f, s))),
                    Phase::File(mut f, s) => {
                        let mut buf = vec![0u8; CHUNK_SIZE];
                        match f.read(&mut buf).await {
                            Ok(0) => Some((Ok(s), Phase::Done)),
                            Ok(n) => {
                                buf.truncate(n);
                                Some((Ok(buf), Phase::File(f, s)))
                            }
                            Err(e) => Some((Err(e), Phase::Done)),
                        }
                    }
                    Phase::Done => None,
                }
            },
        );

        let mut headers = HeaderMap::new();
        headers.insert(
            CONTENT_TYPE,
            HeaderValue::from_str(&format!("multipart/form-data; boundary={boundary}"))
                .map_err(|e| SleevenoteError::Http(e.to_string()))?,
        );
        headers.insert(
            CONTENT_LENGTH,
            HeaderValue::from_str(&total_len.to_string())
                .map_err(|e| SleevenoteError::Http(e.to_string()))?,
        );
        headers.insert(
            "X-Sleevenote-Code",
            HeaderValue::from_str(token).map_err(|e| SleevenoteError::Http(e.to_string()))?,
        );

        let url = format!("{base}/api/upload");
        match client
            .post(&url)
            .headers(headers)
            .body(reqwest::Body::wrap_stream(body_stream))
            .send()
            .await
        {
            Ok(resp) => {
                let status = resp.status();
                if status.is_success() {
                    let text = read_response_text(resp, MAX_HTTP_BODY_BYTES)
                        .await
                        .unwrap_or_default();
                    if let Ok(v) = serde_json::from_str::<serde_json::Value>(&text)
                        && v.get("success").and_then(serde_json::Value::as_bool) == Some(false)
                    {
                        return Err(SleevenoteError::Http(format!(
                            "upload rejected for {:?}: {}",
                            item.filename,
                            body_snippet(&text)
                        )));
                    }
                    return Ok(file_len);
                }
                let text = read_response_text(resp, MAX_HTTP_BODY_BYTES)
                    .await
                    .unwrap_or_default();
                let err = SleevenoteError::Http(format!(
                    "POST /api/upload ({}) -> {status}: {}",
                    item.filename,
                    body_snippet(&text)
                ));
                if matches!(status.as_u16(), 502..=504) && attempt + 1 < UPLOAD_RETRIES {
                    last_err = Some(err);
                    continue;
                }
                return Err(err);
            }
            Err(e) => {
                let mapped = map_reqwest_err(e);
                if matches!(mapped, SleevenoteError::CertMismatch) {
                    return Err(mapped);
                }
                last_err = Some(mapped);
            }
        }
    }
    Err(last_err.unwrap_or_else(|| SleevenoteError::Http("upload failed".into())))
}

// ── UDP LAN discovery (:9999) ────────────────────────────────────────────────

/// Ask the Sleevenote at `ip` to display a fresh 6-digit transfer code on its
/// screen by sending `REQUEST_TRANSFER_CODE` over UDP to `discovery_port`
/// (normally 9999), the same datagram the Sleevenote Manager app sends.
pub async fn request_transfer_code(ip: &str, discovery_port: u16) -> Result<(), SleevenoteError> {
    let ip_addr: IpAddr = ip
        .parse()
        .map_err(|_| SleevenoteError::BadHost(format!("invalid Sleevenote IP {ip:?}")))?;
    let target = SocketAddr::new(ip_addr, discovery_port);
    tokio::task::spawn_blocking(move || request_transfer_code_blocking(target))
        .await
        .map_err(|e| SleevenoteError::Io(e.to_string()))?
}

fn request_transfer_code_blocking(target: SocketAddr) -> Result<(), SleevenoteError> {
    let bind_addr: SocketAddr = match target {
        SocketAddr::V4(_) => SocketAddr::new(IpAddr::V4(Ipv4Addr::UNSPECIFIED), 0),
        SocketAddr::V6(_) => SocketAddr::new(IpAddr::V6(std::net::Ipv6Addr::UNSPECIFIED), 0),
    };
    let deadline = std::time::Instant::now() + CODE_REQUEST_TIMEOUT;
    let mut last_err = String::from("transfer-code request timed out");
    while std::time::Instant::now() < deadline {
        let sock = std::net::UdpSocket::bind(bind_addr)
            .map_err(|e| SleevenoteError::Io(format!("UDP bind: {e}")))?;
        let remaining = deadline.saturating_duration_since(std::time::Instant::now());
        let attempt_timeout = remaining
            .min(CODE_REQUEST_ATTEMPT_TIMEOUT)
            .max(Duration::from_millis(200));
        sock.set_read_timeout(Some(attempt_timeout))
            .map_err(|e| SleevenoteError::Io(format!("UDP timeout: {e}")))?;
        if let Err(e) = sock.send_to(REQUEST_TRANSFER_CODE, target) {
            last_err = format!("UDP send to {target}: {e}");
            std::thread::sleep(Duration::from_millis(400));
            continue;
        }
        let mut buf = [0u8; 2048];
        match sock.recv_from(&mut buf) {
            Ok((n, _)) => {
                let text = std::str::from_utf8(&buf[..n]).unwrap_or("");
                let parsed: serde_json::Value = serde_json::from_str(text).map_err(|e| {
                    SleevenoteError::Http(format!("invalid transfer-code UDP reply: {e}"))
                })?;
                let status = parsed.get("status").and_then(serde_json::Value::as_str);
                if status.is_none() || status == Some("success") {
                    return Ok(());
                }
                let msg = parsed
                    .get("message")
                    .and_then(serde_json::Value::as_str)
                    .unwrap_or("transfer-code request rejected");
                return Err(SleevenoteError::Http(msg.to_string()));
            }
            Err(e)
                if matches!(
                    e.kind(),
                    io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut
                ) =>
            {
                last_err = format!("no UDP reply from {target} for REQUEST_TRANSFER_CODE");
            }
            Err(e) => {
                last_err = format!("UDP recv from {target}: {e}");
            }
        }
        std::thread::sleep(Duration::from_millis(300));
    }
    Err(SleevenoteError::Http(last_err))
}

/// Broadcast `SLEEVENOTE_DISCOVERY` to UDP `:9999` on every IPv4 interface and
/// wait up to `timeout` for the first valid Sleevenote reply.
pub async fn discover_lan(timeout: Duration) -> Option<SleevenoteDiscovered> {
    discover_lan_at(timeout, None).await
}

async fn discover_lan_at(
    timeout: Duration,
    override_target: Option<SocketAddr>,
) -> Option<SleevenoteDiscovered> {
    let raw = tokio::task::spawn_blocking(move || discover_lan_blocking(timeout, override_target))
        .await
        .ok()??;
    // Enrich with `/api/info` if reachable so we have deviceId and buildNumber.
    match fetch_device_info(&raw.ip, raw.http_port, raw.use_https, None).await {
        Ok((info, _)) => Some(SleevenoteDiscovered {
            ip: raw.ip,
            http_port: raw.http_port,
            ftp_port: raw.ftp_port,
            use_https: raw.use_https,
            name: info.device_name.unwrap_or(raw.name),
            device_id: info.device_id,
            version: info.version,
            build_number: info.build_number,
        }),
        Err(_) => Some(raw),
    }
}

fn discover_lan_blocking(
    timeout: Duration,
    override_target: Option<SocketAddr>,
) -> Option<SleevenoteDiscovered> {
    let socket = Socket::new(Domain::IPV4, Type::DGRAM, Some(Protocol::UDP)).ok()?;
    socket.set_broadcast(true).ok()?;
    socket
        .bind(&SocketAddrV4::new(Ipv4Addr::UNSPECIFIED, 0).into())
        .ok()?;
    let std_sock: std::net::UdpSocket = socket.into();
    std_sock
        .set_read_timeout(Some(Duration::from_millis(250)))
        .ok()?;

    let targets: Vec<SocketAddr> = if let Some(explicit) = override_target {
        vec![explicit]
    } else {
        let mut addrs: Vec<Ipv4Addr> = vec![Ipv4Addr::BROADCAST];
        if let Ok(ifaces) = if_addrs::get_if_addrs() {
            for iface in ifaces {
                if let if_addrs::IfAddr::V4(v4) = iface.addr
                    && !v4.ip.is_loopback()
                    && let Some(bcast) = v4.broadcast
                    && !addrs.contains(&bcast)
                {
                    addrs.push(bcast);
                }
            }
        }
        addrs
            .into_iter()
            .map(|ip| SocketAddr::V4(SocketAddrV4::new(ip, DISCOVERY_PORT)))
            .collect()
    };

    let deadline = std::time::Instant::now() + timeout;
    let mut buf = [0u8; 4096];
    let mut last_send = std::time::Instant::now()
        .checked_sub(Duration::from_secs(10))
        .unwrap_or_else(std::time::Instant::now);

    while std::time::Instant::now() < deadline {
        if last_send.elapsed() >= Duration::from_millis(800) {
            for target in &targets {
                let _ = std_sock.send_to(DISCOVERY_MAGIC, target);
            }
            last_send = std::time::Instant::now();
        }
        match std_sock.recv_from(&mut buf) {
            Ok((n, src)) => {
                if let Ok(text) = std::str::from_utf8(&buf[..n])
                    && let Some(found) = parse_udp_discovery(text, src.ip())
                {
                    return Some(found);
                }
            }
            Err(e)
                if matches!(
                    e.kind(),
                    io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut
                ) => {}
            Err(_) => break,
        }
    }
    None
}

fn parse_udp_discovery(text: &str, src_ip: IpAddr) -> Option<SleevenoteDiscovered> {
    let obj: UdpDiscoveryResponse = serde_json::from_str(text).ok()?;
    let ip = obj
        .ip
        .filter(|s| s.parse::<IpAddr>().is_ok())
        .unwrap_or_else(|| src_ip.to_string());
    let http_port = obj.http_port.or(obj.port).unwrap_or(DEFAULT_HTTP_PORT);
    let use_https = obj.ssl.unwrap_or(http_port == DEFAULT_HTTPS_PORT);
    let ftp_port = obj.ftp_port.unwrap_or(DEFAULT_FTP_PORT);
    let name = obj
        .hostname
        .or(obj.device)
        .filter(|s| !s.trim().is_empty())
        .unwrap_or_else(|| "Sleevenote".into());
    Some(SleevenoteDiscovered {
        ip,
        http_port,
        ftp_port,
        use_https,
        name,
        device_id: None,
        version: None,
        build_number: None,
    })
}

fn probe_candidates(port_hint: Option<u16>, https_hint: Option<bool>) -> Vec<(u16, bool)> {
    match (port_hint, https_hint) {
        (Some(p), Some(h)) => vec![(p, h)],
        (Some(p), None) => vec![(p, p == DEFAULT_HTTPS_PORT)],
        (None, Some(true)) => vec![(DEFAULT_HTTPS_PORT, true)],
        (None, Some(false)) => vec![(DEFAULT_HTTP_PORT, false)],
        (None, None) => vec![(DEFAULT_HTTPS_PORT, true), (DEFAULT_HTTP_PORT, false)],
    }
}

async fn probe_host(
    ip: &str,
    port_hint: Option<u16>,
    https_hint: Option<bool>,
    ftp_port_hint: Option<u16>,
    pinned_sha256: Option<String>,
) -> Result<(SleevenoteDiscovered, Option<String>), SleevenoteError> {
    let candidates = probe_candidates(port_hint, https_hint);
    let mut last_err = None;
    for (port, use_https) in candidates {
        match fetch_device_info(ip, port, use_https, pinned_sha256.clone()).await {
            Ok((info, cert_fp)) => {
                let discovered = SleevenoteDiscovered {
                    ip: ip.to_string(),
                    http_port: port,
                    ftp_port: ftp_port_hint.unwrap_or(DEFAULT_FTP_PORT),
                    use_https,
                    name: info.device_name.unwrap_or_else(|| "Sleevenote".into()),
                    device_id: info.device_id,
                    version: info.version,
                    build_number: info.build_number,
                };
                return Ok((discovered, cert_fp));
            }
            Err(e) => {
                if matches!(e, SleevenoteError::CertMismatch) {
                    return Err(e);
                }
                last_err = Some(e);
            }
        }
    }
    Err(last_err.unwrap_or_else(|| {
        SleevenoteError::NotFound(format!("could not reach Sleevenote at {ip}"))
    }))
}

// ── Minimal async passive-mode FTP client (:2121) ────────────────────────────

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FtpEntryKind {
    File,
    Dir,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FtpEntry {
    pub name: String,
    pub kind: FtpEntryKind,
    pub size: u64,
}

#[derive(Debug, Clone)]
struct RemoteAudio {
    /// Path relative to the FTP root (`Artist/Album/01 Track.flac`).
    remote_path: String,
    album_dir: String,
    artist_dir: Option<String>,
    album_name: Option<String>,
    filename: String,
    size: u64,
}

#[derive(Debug, Clone)]
struct RemoteCover {
    remote_path: String,
    format: ImageFormat,
}

/// Read one `\n`-terminated FTP reply line, consuming at most `max_bytes`.
/// Returns `Ok(None)` at EOF, or an error if the line exceeds `max_bytes`.
async fn read_line_bounded<R: AsyncBufRead + Unpin>(
    reader: &mut R,
    max_bytes: usize,
) -> Result<Option<(String, usize)>, SleevenoteError> {
    let mut raw = Vec::new();
    loop {
        let avail = reader
            .fill_buf()
            .await
            .map_err(|e| SleevenoteError::Ftp(format!("read reply: {e}")))?;
        if avail.is_empty() {
            if raw.is_empty() {
                return Ok(None);
            }
            break;
        }
        let newline_pos = avail.iter().position(|&b| b == b'\n');
        let take = match newline_pos {
            Some(pos) => pos + 1,
            None => avail.len(),
        };
        if raw.len().saturating_add(take) > max_bytes {
            return Err(SleevenoteError::Ftp(format!(
                "FTP reply exceeded {max_bytes} bytes"
            )));
        }
        raw.extend_from_slice(&avail[..take]);
        reader.consume(take);
        if newline_pos.is_some() {
            break;
        }
    }
    let len = raw.len();
    Ok(Some((String::from_utf8_lossy(&raw).into_owned(), len)))
}

/// Read an FTP data stream into memory up to `limit` bytes, rejecting streams
/// that exceed `limit` without buffering more than `limit + 1` bytes.
async fn read_bounded_stream<R: AsyncRead + Unpin>(
    reader: R,
    limit: u64,
    label: &str,
) -> Result<Vec<u8>, SleevenoteError> {
    let mut buf = Vec::new();
    let mut limited = reader.take(limit.saturating_add(1));
    tokio::time::timeout(FTP_TIMEOUT, limited.read_to_end(&mut buf))
        .await
        .map_err(|_| SleevenoteError::Ftp(format!("{label} data timed out")))?
        .map_err(|e| SleevenoteError::Ftp(format!("{label} read: {e}")))?;
    if buf.len() as u64 > limit {
        return Err(SleevenoteError::Ftp(format!(
            "{label} exceeded limit of {limit} bytes"
        )));
    }
    Ok(buf)
}

struct FtpConn {
    reader: BufReader<tokio::net::tcp::OwnedReadHalf>,
    writer: tokio::net::tcp::OwnedWriteHalf,
}

impl FtpConn {
    async fn connect(ip: &str, port: u16, password: &str) -> Result<Self, SleevenoteError> {
        let addr = host_port(ip, port);
        let stream = tokio::time::timeout(CONNECT_TIMEOUT, TcpStream::connect(&addr))
            .await
            .map_err(|_| SleevenoteError::Ftp(format!("timed out connecting to {addr}")))?
            .map_err(|e| SleevenoteError::Ftp(format!("connect {addr}: {e}")))?;
        let (r, w) = stream.into_split();
        let mut conn = Self {
            reader: BufReader::new(r),
            writer: w,
        };
        let (code, msg) = conn.read_reply().await?;
        if code != 220 {
            return Err(SleevenoteError::Ftp(format!(
                "unexpected greeting {code}: {msg}"
            )));
        }
        let (code, msg) = conn.command("USER sleevenote").await?;
        if code != 331 && code != 230 {
            return Err(SleevenoteError::Ftp(format!("USER failed ({code}): {msg}")));
        }
        if code == 331 {
            let (code, msg) = conn.command(&format!("PASS {password}")).await?;
            if code != 230 {
                return Err(SleevenoteError::Ftp(format!(
                    "FTP login failed ({code}): {msg}"
                )));
            }
        }
        let _ = conn.command("OPTS UTF8 ON").await;
        let (code, msg) = conn.command("TYPE I").await?;
        if code != 200 {
            return Err(SleevenoteError::Ftp(format!(
                "TYPE I failed ({code}): {msg}"
            )));
        }
        Ok(conn)
    }

    async fn read_reply(&mut self) -> Result<(u16, String), SleevenoteError> {
        tokio::time::timeout(FTP_TIMEOUT, self.read_reply_inner())
            .await
            .map_err(|_| SleevenoteError::Ftp("timed out reading FTP reply".into()))?
    }

    async fn read_reply_inner(&mut self) -> Result<(u16, String), SleevenoteError> {
        let mut remaining = MAX_FTP_REPLY_BYTES;
        let Some((line, consumed)) = read_line_bounded(&mut self.reader, remaining).await? else {
            return Err(SleevenoteError::Ftp("FTP server closed connection".into()));
        };
        remaining = remaining.saturating_sub(consumed);
        let trimmed = line.trim_end_matches(['\r', '\n']);
        if trimmed.len() < 3 {
            return Err(SleevenoteError::Ftp(format!(
                "malformed reply: {trimmed:?}"
            )));
        }
        let code: u16 = trimmed[..3]
            .parse()
            .map_err(|_| SleevenoteError::Ftp(format!("bad reply code: {trimmed:?}")))?;
        let mut body = trimmed[3..].trim_start_matches([' ', '-']).to_string();
        // Multi-line reply (`220-...` until `220 ...`).
        if trimmed.as_bytes().get(3) == Some(&b'-') {
            let end_prefix = format!("{code:03} ");
            loop {
                if remaining == 0 {
                    return Err(SleevenoteError::Ftp(format!(
                        "FTP reply exceeded {MAX_FTP_REPLY_BYTES} bytes"
                    )));
                }
                let Some((next, next_consumed)) =
                    read_line_bounded(&mut self.reader, remaining).await?
                else {
                    return Err(SleevenoteError::Ftp(
                        "FTP server closed connection during multi-line reply".into(),
                    ));
                };
                remaining = remaining.saturating_sub(next_consumed);
                let t = next.trim_end_matches(['\r', '\n']);
                body.push('\n');
                body.push_str(t);
                if t.starts_with(&end_prefix) {
                    break;
                }
            }
        }
        Ok((code, body))
    }

    async fn command(&mut self, cmd: &str) -> Result<(u16, String), SleevenoteError> {
        let wire = format!("{cmd}\r\n");
        tokio::time::timeout(FTP_TIMEOUT, self.writer.write_all(wire.as_bytes()))
            .await
            .map_err(|_| SleevenoteError::Ftp("timed out sending FTP command".into()))?
            .map_err(|e| SleevenoteError::Ftp(format!("write command: {e}")))?;
        self.read_reply().await
    }
}

struct FtpClient {
    peer_ip: String,
    port: u16,
    password: String,
    conn: Option<FtpConn>,
    max_list_bytes: u64,
}

impl FtpClient {
    async fn connect(ip: &str, port: u16, password: &str) -> Result<Self, SleevenoteError> {
        let conn = FtpConn::connect(ip, port, password).await?;
        Ok(Self {
            peer_ip: ip.to_string(),
            port,
            password: password.to_string(),
            conn: Some(conn),
            max_list_bytes: MAX_LIST_BYTES,
        })
    }

    async fn ensure_connected(&mut self) -> Result<&mut FtpConn, SleevenoteError> {
        if self.conn.is_none() {
            self.conn = Some(FtpConn::connect(&self.peer_ip, self.port, &self.password).await?);
        }
        Ok(self.conn.as_mut().expect("connected above"))
    }

    async fn read_reply(&mut self) -> Result<(u16, String), SleevenoteError> {
        let conn = self
            .conn
            .as_mut()
            .ok_or_else(|| SleevenoteError::Ftp("FTP control connection is not open".into()))?;
        match conn.read_reply().await {
            Ok(reply) => Ok(reply),
            Err(e) => {
                self.conn = None;
                Err(e)
            }
        }
    }

    async fn command(&mut self, cmd: &str) -> Result<(u16, String), SleevenoteError> {
        let conn = self.ensure_connected().await?;
        match conn.command(cmd).await {
            Ok(reply) => Ok(reply),
            Err(e) => {
                self.conn = None;
                Err(e)
            }
        }
    }

    async fn open_pasv(&mut self) -> Result<TcpStream, SleevenoteError> {
        let (code, msg) = self.command("PASV").await?;
        if code != 227 {
            return Err(SleevenoteError::Ftp(format!("PASV failed ({code}): {msg}")));
        }
        let port = parse_pasv_port(&msg)
            .ok_or_else(|| SleevenoteError::Ftp(format!("unparseable PASV reply: {msg:?}")))?;
        let data_addr = host_port(&self.peer_ip, port);
        tokio::time::timeout(CONNECT_TIMEOUT, TcpStream::connect(&data_addr))
            .await
            .map_err(|_| {
                SleevenoteError::Ftp(format!("timed out opening data socket {data_addr}"))
            })?
            .map_err(|e| SleevenoteError::Ftp(format!("data socket {data_addr}: {e}")))
    }

    async fn list_dir(&mut self, dir: &str) -> Result<Vec<FtpEntry>, SleevenoteError> {
        let path_arg = if dir.is_empty() {
            "/".to_string()
        } else {
            format!("/{dir}")
        };
        // Prefer RFC 3659 MLSD for unambiguous sizes and UTF-8 names.
        if let Some(entries) = self.try_mlsd(&path_arg).await? {
            return Ok(entries);
        }
        self.list_unix(&path_arg).await
    }

    async fn try_mlsd(&mut self, path_arg: &str) -> Result<Option<Vec<FtpEntry>>, SleevenoteError> {
        let mut data = self.open_pasv().await?;
        let (code, msg) = self.command(&format!("MLSD {path_arg}")).await?;
        if matches!(code, 500 | 502 | 504) {
            drop(data);
            return Ok(None);
        }
        if code != 150 && code != 125 {
            drop(data);
            return Err(SleevenoteError::Ftp(format!(
                "MLSD {path_arg} ({code}): {msg}"
            )));
        }
        let label = format!("MLSD {path_arg}");
        let buf = match read_bounded_stream(&mut data, self.max_list_bytes, &label).await {
            Ok(b) => b,
            Err(e) => {
                drop(data);
                self.conn = None;
                return Err(e);
            }
        };
        drop(data);
        let (done_code, done_msg) = self.read_reply().await?;
        if done_code != 226 && done_code != 250 {
            return Err(SleevenoteError::Ftp(format!(
                "MLSD {path_arg} completion ({done_code}): {done_msg}"
            )));
        }
        let text = String::from_utf8_lossy(&buf);
        let entries = text.lines().filter_map(parse_mlsd_line).collect();
        Ok(Some(entries))
    }

    async fn list_unix(&mut self, path_arg: &str) -> Result<Vec<FtpEntry>, SleevenoteError> {
        let mut data = self.open_pasv().await?;
        let (code, msg) = self.command(&format!("LIST {path_arg}")).await?;
        if code != 150 && code != 125 {
            drop(data);
            return Err(SleevenoteError::Ftp(format!(
                "LIST {path_arg} ({code}): {msg}"
            )));
        }
        let label = format!("LIST {path_arg}");
        let buf = match read_bounded_stream(&mut data, self.max_list_bytes, &label).await {
            Ok(b) => b,
            Err(e) => {
                drop(data);
                self.conn = None;
                return Err(e);
            }
        };
        drop(data);
        let (done_code, done_msg) = self.read_reply().await?;
        if done_code != 226 && done_code != 250 {
            return Err(SleevenoteError::Ftp(format!(
                "LIST {path_arg} completion ({done_code}): {done_msg}"
            )));
        }
        let text = String::from_utf8_lossy(&buf);
        Ok(text.lines().filter_map(parse_list_line).collect())
    }

    async fn size(&mut self, remote_path: &str) -> Result<Option<u64>, SleevenoteError> {
        let arg = if remote_path.starts_with('/') {
            remote_path.to_string()
        } else {
            format!("/{remote_path}")
        };
        let (code, msg) = self.command(&format!("SIZE {arg}")).await?;
        if code == 213 {
            let n = msg
                .trim()
                .parse::<u64>()
                .map_err(|_| SleevenoteError::Ftp(format!("invalid SIZE reply: {msg:?}")))?;
            Ok(Some(n))
        } else if code == 550 {
            Ok(None)
        } else {
            Err(SleevenoteError::Ftp(format!("SIZE {arg} ({code}): {msg}")))
        }
    }

    /// Download `remote_path` straight to `dest`, streaming through XXH3-64 and
    /// stopping immediately if the server sends more than `max_bytes`. When
    /// `claim` is given, each chunk is spent against it right before writing so
    /// disk space is never double-counted with bytes already on disk.
    async fn retr_to_file(
        &mut self,
        remote_path: &str,
        dest: &Path,
        max_bytes: u64,
        mut claim: Option<(&mut ingest::Claim, &Path)>,
    ) -> Result<(u64, String), SleevenoteError> {
        let arg = if remote_path.starts_with('/') {
            remote_path.to_string()
        } else {
            format!("/{remote_path}")
        };
        let mut data = self.open_pasv().await?;
        let (code, msg) = self.command(&format!("RETR {arg}")).await?;
        if code != 150 && code != 125 {
            drop(data);
            return Err(SleevenoteError::Ftp(format!("RETR {arg} ({code}): {msg}")));
        }
        let transfer = async {
            let mut out = tokio::fs::File::create(dest)
                .await
                .map_err(|e| SleevenoteError::Io(format!("{}: {e}", dest.display())))?;
            let mut hasher = Xxh3::new();
            let mut buf = vec![0u8; CHUNK_SIZE];
            let mut total: u64 = 0;
            loop {
                let n = tokio::time::timeout(FTP_TIMEOUT, data.read(&mut buf))
                    .await
                    .map_err(|_| SleevenoteError::Ftp(format!("RETR {arg} timed out")))?
                    .map_err(|e| SleevenoteError::Ftp(format!("RETR {arg} read: {e}")))?;
                if n == 0 {
                    break;
                }
                let next_total = total.saturating_add(n as u64);
                if next_total > max_bytes {
                    return Err(SleevenoteError::Ftp(format!(
                        "RETR {arg} exceeded limit of {max_bytes} bytes"
                    )));
                }
                if let Some((c, dir)) = claim.as_mut() {
                    c.spend(dir, n as u64)
                        .map_err(|e| SleevenoteError::Io(e.message()))?;
                }
                hasher.update(&buf[..n]);
                out.write_all(&buf[..n])
                    .await
                    .map_err(|e| SleevenoteError::Io(format!("{}: {e}", dest.display())))?;
                total = next_total;
            }
            out.flush()
                .await
                .map_err(|e| SleevenoteError::Io(format!("{}: {e}", dest.display())))?;
            Ok((total, format!("{:016x}", hasher.digest())))
        }
        .await;
        drop(data);
        let (total, digest) = match transfer {
            Ok(v) => v,
            Err(e) => {
                // Aborting a data transfer mid-stream leaves the control
                // channel with an unread 426/226 reply; drop it so the next
                // command opens a clean session.
                self.conn = None;
                let _ = tokio::fs::remove_file(dest).await;
                return Err(e);
            }
        };
        let (done_code, done_msg) = self.read_reply().await?;
        if done_code != 226 && done_code != 250 {
            let _ = tokio::fs::remove_file(dest).await;
            return Err(SleevenoteError::Ftp(format!(
                "RETR {arg} completion ({done_code}): {done_msg}"
            )));
        }
        Ok((total, digest))
    }

    /// Stream `remote_path` through XXH3-64 without writing to disk, returning
    /// its exact byte length and 64-bit XXH3 digest. Stops immediately if the
    /// server sends more than `max_bytes`. Used to verify uploaded files
    /// actually contain the uploaded bytes rather than a stale file of the
    /// same size.
    async fn hash_remote(
        &mut self,
        remote_path: &str,
        max_bytes: u64,
    ) -> Result<(u64, String), SleevenoteError> {
        let arg = if remote_path.starts_with('/') {
            remote_path.to_string()
        } else {
            format!("/{remote_path}")
        };
        let mut data = self.open_pasv().await?;
        let (code, msg) = self.command(&format!("RETR {arg}")).await?;
        if code != 150 && code != 125 {
            drop(data);
            return Err(SleevenoteError::Ftp(format!("RETR {arg} ({code}): {msg}")));
        }
        let transfer = async {
            let mut hasher = Xxh3::new();
            let mut buf = vec![0u8; CHUNK_SIZE];
            let mut total: u64 = 0;
            loop {
                let n = tokio::time::timeout(FTP_TIMEOUT, data.read(&mut buf))
                    .await
                    .map_err(|_| SleevenoteError::Ftp(format!("RETR {arg} timed out")))?
                    .map_err(|e| SleevenoteError::Ftp(format!("RETR {arg} read: {e}")))?;
                if n == 0 {
                    break;
                }
                let next_total = total.saturating_add(n as u64);
                if next_total > max_bytes {
                    return Err(SleevenoteError::Ftp(format!(
                        "RETR {arg} exceeded limit of {max_bytes} bytes"
                    )));
                }
                hasher.update(&buf[..n]);
                total = next_total;
            }
            Ok((total, format!("{:016x}", hasher.digest())))
        }
        .await;
        drop(data);
        let (total, digest) = match transfer {
            Ok(v) => v,
            Err(e) => {
                self.conn = None;
                return Err(e);
            }
        };
        let (done_code, done_msg) = self.read_reply().await?;
        if done_code != 226 && done_code != 250 {
            return Err(SleevenoteError::Ftp(format!(
                "RETR {arg} completion ({done_code}): {done_msg}"
            )));
        }
        Ok((total, digest))
    }

    async fn walk_music(
        &mut self,
    ) -> Result<(Vec<RemoteAudio>, HashMap<String, RemoteCover>), SleevenoteError> {
        let mut audio = Vec::new();
        let mut covers: HashMap<String, RemoteCover> = HashMap::new();
        let mut stack: Vec<(String, usize)> = vec![(String::new(), 0)];
        while let Some((dir, depth)) = stack.pop() {
            if depth > MAX_WALK_DEPTH {
                continue;
            }
            let entries = self.list_dir(&dir).await?;
            for entry in entries {
                if entry.name.is_empty()
                    || entry.name == "."
                    || entry.name == ".."
                    || entry.name.starts_with('.')
                {
                    continue;
                }
                let full = if dir.is_empty() {
                    entry.name.clone()
                } else {
                    format!("{dir}/{}", entry.name)
                };
                match entry.kind {
                    FtpEntryKind::Dir => {
                        stack.push((full, depth + 1));
                    }
                    FtpEntryKind::File => {
                        if let Some(ext) = extension(&entry.name)
                            && AudioFormat::from_ext(ext).is_some()
                        {
                            let parts: Vec<&str> =
                                dir.split('/').filter(|s| !s.is_empty()).collect();
                            let (artist_dir, album_name) = match parts.as_slice() {
                                [a, b, ..] => (Some((*a).to_string()), Some((*b).to_string())),
                                [a] => (Some((*a).to_string()), None),
                                [] => (None, None),
                            };
                            audio.push(RemoteAudio {
                                remote_path: full,
                                album_dir: dir.clone(),
                                artist_dir,
                                album_name,
                                filename: entry.name,
                                size: entry.size,
                            });
                        } else if let Some(img_fmt) = is_cover_image(&entry.name) {
                            covers.entry(dir.clone()).or_insert(RemoteCover {
                                remote_path: full,
                                format: img_fmt,
                            });
                        }
                    }
                }
            }
        }
        audio.sort_by(|a, b| a.remote_path.cmp(&b.remote_path));
        Ok((audio, covers))
    }

    async fn quit(mut self) {
        if let Some(mut conn) = self.conn.take() {
            let _ = conn.command("QUIT").await;
        }
    }
}

/// Parse the passive data port from a `227 Entering Passive Mode (a,b,c,d,p1,p2)` reply.
pub fn parse_pasv_port(resp: &str) -> Option<u16> {
    let start = resp.find('(')?;
    let end = resp[start + 1..].find(')')?;
    let parts: Vec<u16> = resp[start + 1..start + 1 + end]
        .split(',')
        .map(|p| p.trim().parse::<u16>().ok())
        .collect::<Option<Vec<_>>>()?;
    if parts.len() != 6 || parts.iter().any(|&v| v > 255) {
        return None;
    }
    Some((parts[4] << 8) | parts[5])
}

/// Parse one RFC 3659 `MLSD` line (`type=file;size=12345;... filename`).
pub fn parse_mlsd_line(line: &str) -> Option<FtpEntry> {
    let line = line.trim_end_matches(['\r', '\n']);
    let (facts, name) = line.split_once(' ')?;
    if name.is_empty() || name == "." || name == ".." {
        return None;
    }
    let mut kind = None;
    let mut size: u64 = 0;
    for fact in facts.split(';').filter(|s| !s.is_empty()) {
        if let Some((k, v)) = fact.split_once('=') {
            if k.eq_ignore_ascii_case("type") {
                if v.eq_ignore_ascii_case("file") {
                    kind = Some(FtpEntryKind::File);
                } else if v.eq_ignore_ascii_case("dir") {
                    kind = Some(FtpEntryKind::Dir);
                } else {
                    return None; // cdir / pdir
                }
            } else if k.eq_ignore_ascii_case("size")
                && let Ok(n) = v.parse::<u64>()
            {
                size = n;
            }
        }
    }
    Some(FtpEntry {
        name: name.to_string(),
        kind: kind?,
        size,
    })
}

/// Parse a Unix-style `LIST` line (`-rw-r--r-- 1 u g 12345 Jul 3 15:45 Track Name.flac`).
pub fn parse_list_line(line: &str) -> Option<FtpEntry> {
    let line = line.trim_end_matches(['\r', '\n']);
    let kind = match line.as_bytes().first()? {
        b'-' => FtpEntryKind::File,
        b'd' => FtpEntryKind::Dir,
        _ => return None,
    };
    // Skip 8 whitespace-separated columns; everything after column 8 is the filename
    // (preserving spaces inside the filename).
    let mut rest = line;
    let mut size: u64 = 0;
    for col in 0..8 {
        rest = rest.trim_start();
        let end = rest.find(char::is_whitespace)?;
        let token = &rest[..end];
        if col == 4 {
            size = token.parse().unwrap_or(0);
        }
        rest = &rest[end..];
    }
    let name = rest.trim_start();
    if name.is_empty() || name == "." || name == ".." {
        return None;
    }
    Some(FtpEntry {
        name: name.to_string(),
        kind,
        size,
    })
}

// ── Public manager handle ────────────────────────────────────────────────────

#[derive(Clone)]
pub struct SleevenoteSync {
    inner: Arc<Inner>,
}

struct Inner {
    local: Option<Arc<LocalServer>>,
    configured_host: Option<String>,
    discovery_enabled: bool,
    state: Mutex<RuntimeState>,
}

#[derive(Default)]
struct RuntimeState {
    discovered: Option<SleevenoteDiscovered>,
    /// Optional loopback UDP target for hermetic tests (defaults to LAN broadcast on :9999).
    discovery_target: Option<SocketAddr>,
    sync_state: SleevenoteSyncState,
    progress: Option<SleevenoteProgress>,
    last_sync: Option<SleevenoteSummary>,
    error: Option<String>,
}

impl SleevenoteSync {
    pub fn new(
        local: Option<Arc<LocalServer>>,
        configured_host: Option<String>,
        discovery_enabled: bool,
    ) -> Self {
        Self {
            inner: Arc::new(Inner {
                local,
                configured_host,
                discovery_enabled,
                state: Mutex::new(RuntimeState::default()),
            }),
        }
    }

    /// Direct UDP discovery and `REQUEST_TRANSFER_CODE` probes at a specific
    /// `SocketAddr` instead of LAN broadcast `:9999`. Intended for hermetic
    /// loopback tests.
    pub fn set_discovery_target(&self, target: Option<SocketAddr>) {
        self.inner
            .state
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .discovery_target = target;
    }

    fn discovery_target(&self) -> Option<SocketAddr> {
        self.inner
            .state
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .discovery_target
    }

    fn discovery_port(&self) -> u16 {
        self.discovery_target().map_or(DISCOVERY_PORT, |a| a.port())
    }

    fn require_local(&self) -> Result<Arc<LocalServer>, SleevenoteError> {
        let local = self.inner.local.clone().ok_or(SleevenoteError::NoLibrary)?;
        if let Err(e) = local.library.check_writable() {
            return Err(SleevenoteError::ReadOnly(ingest::read_only_message(
                local.library.dir(),
                &e,
            )));
        }
        Ok(local)
    }

    pub fn status(&self) -> SleevenoteStatus {
        let (available, paired) = match &self.inner.local {
            Some(local) if local.library.check_writable().is_ok() => {
                let paired = load_paired(&local.library)
                    .ok()
                    .flatten()
                    .map(|(d, count)| SleevenotePaired {
                        device_id: d.device_id,
                        name: d.name,
                        last_ip: d.last_ip,
                        http_port: d.http_port,
                        ftp_port: d.ftp_port,
                        use_https: d.use_https,
                        paired_at: d.paired_at,
                        last_synced_at: d.last_synced_at,
                        synced_tracks: count,
                    });
                (true, paired)
            }
            _ => (false, None),
        };
        let rt = self
            .inner
            .state
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        SleevenoteStatus {
            available,
            paired,
            discovered: rt.discovered.clone(),
            state: rt.sync_state,
            progress: rt.progress.clone(),
            last_sync: rt.last_sync.clone(),
            error: rt.error.clone(),
        }
    }

    /// Probe the LAN (or configured/requested host) for a Sleevenote in Transfer mode.
    pub async fn discover(
        &self,
        req: SleevenoteSyncRequest,
    ) -> Result<SleevenoteStatus, SleevenoteError> {
        let local = self.require_local()?;
        {
            let mut rt = self
                .inner
                .state
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            if rt.sync_state == SleevenoteSyncState::Syncing {
                return Err(SleevenoteError::Busy);
            }
            rt.sync_state = SleevenoteSyncState::Discovering;
            rt.error = None;
        }

        let explicit = req.host.or_else(|| self.inner.configured_host.clone());
        let found: Result<Option<SleevenoteDiscovered>, SleevenoteError> = async {
            if let Some(raw) = explicit {
                let (ip, port, https) = parse_host_override(&raw)?;
                let (d, _) = probe_host(&ip, port, https, req.ftp_port, None).await?;
                return Ok(Some(d));
            }
            if self.inner.discovery_enabled
                && let Some(d) = discover_lan_at(DISCOVERY_TIMEOUT, self.discovery_target()).await
            {
                return Ok(Some(d));
            }
            // Fall back to probing the paired player's last known IP directly.
            let local_for_read = local.clone();
            if let Ok(Some((paired, _))) =
                tokio::task::spawn_blocking(move || load_paired(&local_for_read.library))
                    .await
                    .unwrap_or(Ok(None))
                && let Ok((d, _)) = probe_host(
                    &paired.last_ip,
                    Some(paired.http_port),
                    Some(paired.use_https),
                    Some(paired.ftp_port),
                    paired.cert_sha256,
                )
                .await
            {
                return Ok(Some(d));
            }
            Ok(None)
        }
        .await;

        {
            let mut rt = self
                .inner
                .state
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            rt.sync_state = SleevenoteSyncState::Idle;
            match &found {
                Ok(Some(d)) => {
                    rt.discovered = Some(d.clone());
                    rt.error = None;
                }
                Ok(None) => {
                    rt.discovered = None;
                    rt.error = Some(
                        "no Sleevenote found — open Transfer mode on the player or enter its IP"
                            .into(),
                    );
                }
                Err(e) => {
                    rt.error = Some(e.message());
                }
            }
        }
        let found_device = found?;
        // If we found an unpaired Sleevenote on the LAN, automatically ask it
        // to display the 6-digit transfer code on its screen so the user can
        // type it straight into the pair box.
        if let Some(d) = found_device
            && self.inner.discovery_enabled
        {
            let local_p = local.clone();
            let paired_id = tokio::task::spawn_blocking(move || load_paired(&local_p.library))
                .await
                .ok()
                .and_then(Result::ok)
                .flatten()
                .map(|(p, _)| p.device_id);
            let already_paired = paired_id.is_some()
                && (d.device_id.is_none() || paired_id.as_deref() == d.device_id.as_deref());
            if !already_paired
                && let Err(e) = request_transfer_code(&d.ip, self.discovery_port()).await
            {
                debug!(
                    "auto REQUEST_TRANSFER_CODE to {} failed: {}",
                    d.ip,
                    e.message()
                );
            }
        }
        Ok(self.status())
    }

    /// Ask the Sleevenote to display a fresh 6-digit pairing code on its screen.
    pub async fn request_code(
        &self,
        req: SleevenoteSyncRequest,
    ) -> Result<SleevenoteStatus, SleevenoteError> {
        let _local = self.require_local()?;
        let (disc, _) = self
            .connect_target(req.host.as_deref(), req.ftp_port, None)
            .await?;
        request_transfer_code(&disc.ip, self.discovery_port()).await?;
        {
            let mut rt = self
                .inner
                .state
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            rt.discovered = Some(disc);
            rt.error = None;
        }
        Ok(self.status())
    }

    /// Pair with a Sleevenote using the transfer code shown on its screen.
    pub async fn pair(
        &self,
        req: SleevenotePairRequest,
    ) -> Result<SleevenoteStatus, SleevenoteError> {
        let local = self.require_local()?;
        let code = req.code.trim().to_string();
        if code.is_empty() {
            return Err(SleevenoteError::BadCode(
                "enter the transfer code shown on the Sleevenote".into(),
            ));
        }

        let (info_disc, first_cert) = self
            .connect_target(req.host.as_deref(), req.ftp_port, None)
            .await?;
        let (token, cert_sha256) = pair_with_player(
            &info_disc.ip,
            info_disc.http_port,
            info_disc.use_https,
            first_cert,
            &code,
        )
        .await?;

        let device_id = info_disc
            .device_id
            .clone()
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| info_disc.ip.clone());
        let stored = StoredDevice {
            device_id,
            name: info_disc.name.clone(),
            last_ip: info_disc.ip.clone(),
            http_port: info_disc.http_port,
            ftp_port: info_disc.ftp_port,
            use_https: info_disc.use_https,
            token,
            cert_sha256,
            paired_at: u64::try_from(playlists::now()).unwrap_or(0),
            last_synced_at: None,
        };
        let local_write = local.clone();
        tokio::task::spawn_blocking(move || save_paired(&local_write.library, &stored))
            .await
            .map_err(|e| SleevenoteError::Io(e.to_string()))??;

        {
            let mut rt = self
                .inner
                .state
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            rt.discovered = Some(info_disc);
            rt.error = None;
        }
        Ok(self.status())
    }

    /// Forget the paired Sleevenote and its sync ledger.
    pub async fn unpair(&self) -> Result<SleevenoteStatus, SleevenoteError> {
        let local = self.require_local()?;
        {
            let rt = self
                .inner
                .state
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            if rt.sync_state == SleevenoteSyncState::Syncing {
                return Err(SleevenoteError::Busy);
            }
        }
        let local_del = local.clone();
        tokio::task::spawn_blocking(move || delete_paired(&local_del.library))
            .await
            .map_err(|e| SleevenoteError::Io(e.to_string()))??;
        {
            let mut rt = self
                .inner
                .state
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            rt.last_sync = None;
            rt.error = None;
        }
        Ok(self.status())
    }

    /// Kick off a two-way sync in the background and return immediately.
    pub async fn start_sync(
        &self,
        req: SleevenoteSyncRequest,
    ) -> Result<SleevenoteStatus, SleevenoteError> {
        let local = self.require_local()?;
        let local_check = local.clone();
        let paired = tokio::task::spawn_blocking(move || load_paired(&local_check.library))
            .await
            .map_err(|e| SleevenoteError::Io(e.to_string()))??;
        if paired.is_none() {
            return Err(SleevenoteError::NotPaired);
        }
        {
            let mut rt = self
                .inner
                .state
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            if rt.sync_state == SleevenoteSyncState::Syncing {
                return Err(SleevenoteError::Busy);
            }
            rt.sync_state = SleevenoteSyncState::Syncing;
            rt.error = None;
            rt.progress = Some(SleevenoteProgress {
                phase: "connecting".into(),
                current_item: None,
                pulled: 0,
                pushed: 0,
                verified: 0,
                skipped: 0,
                total_to_pull: 0,
                total_to_push: 0,
                phase_done: 0,
                phase_total: 0,
            });
        }

        let this = self.clone();
        tokio::spawn(async move {
            match this.run_sync_locked(local, req).await {
                Ok(summary) => {
                    let mut rt = this
                        .inner
                        .state
                        .lock()
                        .unwrap_or_else(PoisonError::into_inner);
                    rt.sync_state = SleevenoteSyncState::Idle;
                    rt.progress = None;
                    rt.error = summary.errors.first().cloned();
                    rt.last_sync = Some(summary);
                }
                Err(e) => {
                    warn!("sleevenote sync failed: {}", e.message());
                    let mut rt = this
                        .inner
                        .state
                        .lock()
                        .unwrap_or_else(PoisonError::into_inner);
                    rt.sync_state = SleevenoteSyncState::Idle;
                    rt.progress = None;
                    rt.error = Some(e.message());
                }
            }
        });
        Ok(self.status())
    }

    /// Run a two-way sync to completion (used directly by integration tests).
    pub async fn sync_now(
        &self,
        req: SleevenoteSyncRequest,
    ) -> Result<SleevenoteSummary, SleevenoteError> {
        let local = self.require_local()?;
        {
            let mut rt = self
                .inner
                .state
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            if rt.sync_state == SleevenoteSyncState::Syncing {
                return Err(SleevenoteError::Busy);
            }
            rt.sync_state = SleevenoteSyncState::Syncing;
            rt.error = None;
            rt.progress = Some(SleevenoteProgress {
                phase: "connecting".into(),
                current_item: None,
                pulled: 0,
                pushed: 0,
                verified: 0,
                skipped: 0,
                total_to_pull: 0,
                total_to_push: 0,
                phase_done: 0,
                phase_total: 0,
            });
        }
        let res = self.run_sync_locked(local, req).await;
        let mut rt = self
            .inner
            .state
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        rt.sync_state = SleevenoteSyncState::Idle;
        rt.progress = None;
        match &res {
            Ok(summary) => {
                rt.error = summary.errors.first().cloned();
                rt.last_sync = Some(summary.clone());
            }
            Err(e) => {
                rt.error = Some(e.message());
            }
        }
        res
    }

    fn set_progress(&self, f: impl FnOnce(&mut SleevenoteProgress)) {
        let mut rt = self
            .inner
            .state
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        if let Some(p) = &mut rt.progress {
            f(p);
        }
    }

    /// Resolve and probe a reachable Sleevenote.
    ///
    /// When an explicit host override (`req.host` or `--sleevenote <ip>`) is
    /// given, only that host is probed. Otherwise we try:
    /// 1. Cached `discovered` target (clearing it if unreachable, e.g. DHCP IP change),
    /// 2. Fresh UDP discovery (when `discovery_enabled`),
    /// 3. The paired device's stored `last_ip` (if not already tried).
    ///
    /// Security failures (`CertMismatch`, `WrongDevice`) stop immediately and
    /// never fall through to another candidate.
    async fn connect_target(
        &self,
        explicit_host: Option<&str>,
        ftp_port_override: Option<u16>,
        paired: Option<&StoredDevice>,
    ) -> Result<(SleevenoteDiscovered, Option<String>), SleevenoteError> {
        let pinned_cert = paired.and_then(|p| p.cert_sha256.clone());
        let check_device_id = |disc: &SleevenoteDiscovered| -> Result<(), SleevenoteError> {
            if let Some(p) = paired
                && let Some(found_id) = &disc.device_id
                && !found_id.is_empty()
                && found_id != &p.device_id
            {
                return Err(SleevenoteError::WrongDevice {
                    expected: p.device_id.clone(),
                    found: found_id.clone(),
                });
            }
            Ok(())
        };

        let host_raw = explicit_host
            .map(str::to_string)
            .or_else(|| self.inner.configured_host.clone());
        if let Some(raw) = host_raw {
            let (ip, port, https) = parse_host_override(&raw)?;
            let (port_hint, https_hint) = match (port, https, paired) {
                (None, h, Some(p)) => (Some(p.http_port), h.or(Some(p.use_https))),
                _ => (port, https),
            };
            let ftp_port = ftp_port_override
                .or_else(|| paired.map(|p| p.ftp_port))
                .unwrap_or(DEFAULT_FTP_PORT);
            let (disc, cert) =
                probe_host(&ip, port_hint, https_hint, Some(ftp_port), pinned_cert).await?;
            check_device_id(&disc)?;
            return Ok((disc, cert));
        }

        let mut tried: Vec<(String, u16)> = Vec::new();
        let mut last_err: Option<SleevenoteError> = None;

        // 1. Try cached discovery first; clear it if stale so we fall back cleanly.
        let cached = self
            .inner
            .state
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .discovered
            .clone();
        if let Some(disc) = cached {
            let ftp_port = ftp_port_override.unwrap_or(disc.ftp_port);
            tried.push((disc.ip.clone(), disc.http_port));
            match probe_host(
                &disc.ip,
                Some(disc.http_port),
                Some(disc.use_https),
                Some(ftp_port),
                pinned_cert.clone(),
            )
            .await
            {
                Ok((live, cert)) => {
                    check_device_id(&live)?;
                    return Ok((live, cert));
                }
                Err(e @ SleevenoteError::CertMismatch) => return Err(e),
                Err(e) => {
                    debug!(
                        "cached sleevenote {}:{} unreachable ({}), clearing cache",
                        disc.ip,
                        disc.http_port,
                        e.message()
                    );
                    self.inner
                        .state
                        .lock()
                        .unwrap_or_else(PoisonError::into_inner)
                        .discovered = None;
                    last_err = Some(e);
                }
            }
        }

        // 2. Fresh UDP discovery to pick up IP changes automatically.
        if self.inner.discovery_enabled
            && let Some(disc) = discover_lan_at(DISCOVERY_TIMEOUT, self.discovery_target()).await
        {
            let ftp_port = ftp_port_override.unwrap_or(disc.ftp_port);
            if !tried.contains(&(disc.ip.clone(), disc.http_port)) {
                tried.push((disc.ip.clone(), disc.http_port));
                match probe_host(
                    &disc.ip,
                    Some(disc.http_port),
                    Some(disc.use_https),
                    Some(ftp_port),
                    pinned_cert.clone(),
                )
                .await
                {
                    Ok((live, cert)) => {
                        check_device_id(&live)?;
                        return Ok((live, cert));
                    }
                    Err(e @ SleevenoteError::CertMismatch) => return Err(e),
                    Err(e) => last_err = Some(e),
                }
            }
        }

        // 3. Stored address of the paired player, if not already tried.
        if let Some(p) = paired
            && !tried.contains(&(p.last_ip.clone(), p.http_port))
        {
            let ftp_port = ftp_port_override.unwrap_or(p.ftp_port);
            match probe_host(
                &p.last_ip,
                Some(p.http_port),
                Some(p.use_https),
                Some(ftp_port),
                pinned_cert,
            )
            .await
            {
                Ok((live, cert)) => {
                    check_device_id(&live)?;
                    return Ok((live, cert));
                }
                Err(e @ SleevenoteError::CertMismatch) => return Err(e),
                Err(e) => last_err = Some(e),
            }
        }

        Err(last_err.unwrap_or_else(|| {
            SleevenoteError::NotFound(
                "no Sleevenote found — open Transfer mode on the player or provide its IP".into(),
            )
        }))
    }

    async fn run_sync_locked(
        &self,
        local: Arc<LocalServer>,
        req: SleevenoteSyncRequest,
    ) -> Result<SleevenoteSummary, SleevenoteError> {
        let local_p = local.clone();
        let (paired, _) = tokio::task::spawn_blocking(move || load_paired(&local_p.library))
            .await
            .map_err(|e| SleevenoteError::Io(e.to_string()))??
            .ok_or(SleevenoteError::NotPaired)?;

        let (live_disc, _) = self
            .connect_target(req.host.as_deref(), req.ftp_port, Some(&paired))
            .await?;
        {
            let mut rt = self
                .inner
                .state
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            rt.discovered = Some(live_disc.clone());
        }

        let mut ftp = FtpClient::connect(&live_disc.ip, live_disc.ftp_port, &paired.token).await?;
        let (http_client, _) = build_http_client(
            live_disc.use_https,
            paired.cert_sha256.clone(),
            HTTP_TIMEOUT,
        )?;
        let api_base = base_url(&live_disc.ip, live_disc.http_port, live_disc.use_https);

        // ── Phase 1: scan both sides & classify updates/conflicts ───────────
        self.set_progress(|p| p.phase = "scanning".into());
        let local_scan = local.clone();
        let local_tracks = tokio::task::spawn_blocking(move || {
            collect_local_tracks_with_hashes(&local_scan.library)
        })
        .await
        .map_err(|e| SleevenoteError::Io(e.to_string()))??;
        let (remote_audio, remote_covers) = ftp.walk_music().await?;

        let local_led = local.clone();
        let dev_id_led = paired.device_id.clone();
        let ledger =
            tokio::task::spawn_blocking(move || load_ledger(&local_led.library, &dev_id_led))
                .await
                .map_err(|e| SleevenoteError::Io(e.to_string()))??;

        let local_by_rel: HashMap<String, LocalTrackInfo> = local_tracks
            .iter()
            .cloned()
            .map(|t| (t.rel.clone(), t))
            .collect();
        let mut local_by_content: HashMap<(u64, String), String> = HashMap::new();
        for t in &local_tracks {
            local_by_content
                .entry((t.size, t.xxh3.clone()))
                .or_insert_with(|| t.rel.clone());
        }
        let pre_push_remote_paths: HashSet<String> =
            remote_audio.iter().map(|r| r.remote_path.clone()).collect();

        enum PullAction {
            /// Brand-new remote file (or restoring a locally deleted file).
            New,
            /// Only the remote copy changed since the last sync: replace the
            /// linked local file in place instead of creating a duplicate.
            ReplaceLocal(String),
            /// Both local and remote changed independently: preserve both
            /// copies under non-colliding paths so the next sync converges.
            ConflictKeepBoth,
        }

        #[derive(Debug, Clone)]
        struct PushTarget {
            artist: String,
            album: String,
            filename: String,
        }

        impl PushTarget {
            fn from_remote(r: &RemoteAudio, fallback: &LocalTrackInfo) -> Self {
                Self {
                    artist: r
                        .artist_dir
                        .clone()
                        .unwrap_or_else(|| fallback.artist.clone()),
                    album: r
                        .album_name
                        .clone()
                        .unwrap_or_else(|| fallback.album.clone()),
                    filename: r.filename.clone(),
                }
            }

            fn conflict_filename(r: &RemoteAudio, existing_remote: &HashSet<String>) -> String {
                let s = stem(&r.filename);
                let ext = extension(&r.filename);
                let mut n = 1u32;
                loop {
                    let suffix = if n == 1 {
                        format!(" ({})", crate::NAME)
                    } else {
                        format!(" ({} {n})", crate::NAME)
                    };
                    let candidate = match ext {
                        Some(e) => format!("{s}{suffix}.{e}"),
                        None => format!("{s}{suffix}"),
                    };
                    let full = if r.album_dir.is_empty() {
                        candidate.clone()
                    } else {
                        format!("{}/{candidate}", r.album_dir)
                    };
                    if !existing_remote.contains(&full) {
                        return candidate;
                    }
                    n += 1;
                }
            }
        }

        let mut matched_local: HashSet<String> = HashSet::new();
        let mut to_pull: Vec<(RemoteAudio, PullAction)> = Vec::new();
        let mut push_override: HashMap<String, PushTarget> = HashMap::new();
        let mut reserved_remote_paths = pre_push_remote_paths.clone();
        let mut verified: u64 = 0;

        for r in &remote_audio {
            if let Some(row) = ledger.get(&r.remote_path) {
                let remote_unchanged = r.size == row.size;
                match local_by_rel.get(&row.local_rel) {
                    Some(loc)
                        if remote_unchanged && loc.size == row.size && loc.xxh3 == row.xxh3 =>
                    {
                        // Case 1: neither side changed.
                        matched_local.insert(loc.rel.clone());
                        verified += 1;
                    }
                    Some(loc) if remote_unchanged => {
                        // Case 2: only the local file changed. Do not pull the
                        // stale remote copy as a duplicate; push the updated
                        // local file over `r.remote_path` in Phase 3 instead.
                        push_override.insert(loc.rel.clone(), PushTarget::from_remote(r, loc));
                    }
                    Some(loc) if loc.size == row.size && loc.xxh3 == row.xxh3 => {
                        // Case 3: only the remote file changed; replace local in place.
                        // Mark local as matched immediately so a transient pull
                        // error never pushes the stale local copy over the newer
                        // remote file in Phase 3.
                        matched_local.insert(loc.rel.clone());
                        to_pull.push((r.clone(), PullAction::ReplaceLocal(loc.rel.clone())));
                    }
                    Some(loc) => {
                        // Case 4: both local and remote changed independently.
                        // Pre-assign a non-colliding remote filename so Phase 3
                        // can never overwrite `r.remote_path`, even if pulling
                        // the remote copy fails.
                        let mut target = PushTarget::from_remote(r, loc);
                        let conflict_name =
                            PushTarget::conflict_filename(r, &reserved_remote_paths);
                        let full = if r.album_dir.is_empty() {
                            conflict_name.clone()
                        } else {
                            format!("{}/{conflict_name}", r.album_dir)
                        };
                        reserved_remote_paths.insert(full);
                        target.filename = conflict_name;
                        push_override.insert(loc.rel.clone(), target);
                        to_pull.push((r.clone(), PullAction::ConflictKeepBoth));
                    }
                    None => {
                        // Case 5: local copy was removed; union sync restores it.
                        to_pull.push((r.clone(), PullAction::New));
                    }
                }
            } else {
                to_pull.push((r.clone(), PullAction::New));
            }
        }

        // ── Phase 2: pull unmatched / updated tracks from Sleevenote → nems ─
        let mut pulled: u64 = 0;
        let mut deduplicated: u64 = 0;
        let mut failed: u64 = 0;
        let mut errors: Vec<String> = Vec::new();
        let mut pulled_any = false;

        self.set_progress(|p| {
            p.phase = "pulling".into();
            p.verified = verified;
            p.total_to_pull = to_pull.len() as u64;
            p.phase_done = 0;
            p.phase_total = to_pull.len() as u64;
        });

        let scratch_dir = local.library.incoming().join(format!(
            "sleevenote-sync-{:016x}",
            crate::library::random_u128() as u64
        ));
        tokio::fs::create_dir_all(&scratch_dir)
            .await
            .map_err(|e| SleevenoteError::Io(format!("{}: {e}", scratch_dir.display())))?;

        // Cache downloaded cover images per remote album directory.
        let mut downloaded_covers: HashMap<String, Option<(PathBuf, ImageFormat)>> = HashMap::new();

        for (done, (remote, action)) in to_pull.iter().enumerate() {
            if local.library.stopping() {
                break;
            }
            // Counted here, at the top, because a pull leaves this loop body
            // in many places (failed, mismatched, a duplicate, placed) and
            // each of them is a pull the bar is done with.
            self.set_progress(|p| {
                p.current_item = Some(remote.remote_path.clone());
                p.phase_done = done as u64;
            });
            let safe_remote = ingest::printable(&remote.remote_path);
            if remote.size > local.limits.max_upload {
                failed += 1;
                errors.push(format!(
                    "pull {safe_remote}: size {} exceeds library upload limit ({} bytes)",
                    remote.size, local.limits.max_upload
                ));
                continue;
            }
            // Reserve disk space up front (spent per chunk as bytes hit disk)
            // without holding a web upload slot across a slow FTP download.
            let mut claim = match local
                .library
                .uploads()
                .claim(local.library.dir(), remote.size)
            {
                Ok(c) => c,
                Err(e) => {
                    failed += 1;
                    errors.push(format!("pull {safe_remote}: {}", e.message()));
                    continue;
                }
            };
            let tmp_audio = scratch_dir.join(format!(
                "pull-{:016x}.tmp",
                crate::library::random_u128() as u64
            ));
            let (got_bytes, got_xxh3) = match ftp
                .retr_to_file(
                    &remote.remote_path,
                    &tmp_audio,
                    remote.size,
                    Some((&mut claim, local.library.dir())),
                )
                .await
            {
                Ok(v) => v,
                Err(e) => {
                    drop(claim);
                    let _ = tokio::fs::remove_file(&tmp_audio).await;
                    failed += 1;
                    errors.push(format!("pull {safe_remote}: {}", e.message()));
                    continue;
                }
            };
            drop(claim);
            if got_bytes != remote.size {
                let _ = tokio::fs::remove_file(&tmp_audio).await;
                failed += 1;
                errors.push(format!(
                    "size mismatch pulling {safe_remote}: expected {} bytes, got {} bytes",
                    remote.size, got_bytes
                ));
                continue;
            }

            // Content-based dedup: exact same (byte size, xxhash3-64) already in nems.
            if let Some(existing_rel) = local_by_content
                .get(&(got_bytes, got_xxh3.clone()))
                .cloned()
            {
                let _ = tokio::fs::remove_file(&tmp_audio).await;
                let local_rec = local.clone();
                let dev_id = paired.device_id.clone();
                let rpath = remote.remote_path.clone();
                let lrel = existing_rel.clone();
                let xxh3_c = got_xxh3.clone();
                let _ = tokio::task::spawn_blocking(move || {
                    record_synced_row(
                        &local_rec.library,
                        &dev_id,
                        &rpath,
                        &lrel,
                        got_bytes,
                        &xxh3_c,
                    )
                })
                .await;
                matched_local.insert(existing_rel);
                deduplicated += 1;
                verified += 1;
                self.set_progress(|p| p.verified = verified);
                continue;
            }

            let placed_res: Result<String, SleevenoteError> = match action {
                PullAction::ReplaceLocal(existing_rel) => {
                    let local_place = local.clone();
                    let tmp_move = tmp_audio.clone();
                    let rel_target = existing_rel.clone();
                    tokio::task::spawn_blocking(move || -> Result<String, SleevenoteError> {
                        let slot = local_place
                            .library
                            .uploads()
                            .slot()
                            .map_err(|e| SleevenoteError::Io(e.message()))?;
                        let job = Job::create(&local_place.library, slot, Some(0))
                            .map_err(|e| SleevenoteError::Io(e.message()))?;
                        let res = ingest::replace_synced_track(
                            &local_place.library,
                            &job,
                            &tmp_move,
                            &rel_target,
                        )
                        .map_err(|e| SleevenoteError::Io(e.message()));
                        job.close();
                        res.map(|()| rel_target)
                    })
                    .await
                    .map_err(|e| SleevenoteError::Io(e.to_string()))?
                }
                PullAction::New | PullAction::ConflictKeepBoth => {
                    // Pull cover image for this remote album once if one exists.
                    let cover = if let Some(cached_cover) = downloaded_covers.get(&remote.album_dir)
                    {
                        cached_cover.clone()
                    } else if let Some(rc) = remote_covers.get(&remote.album_dir) {
                        let tmp_cover = scratch_dir.join(format!(
                            "cover-{:016x}.{}",
                            crate::library::random_u128() as u64,
                            rc.format.ext()
                        ));
                        let c = match ftp
                            .retr_to_file(&rc.remote_path, &tmp_cover, MAX_COVER_BYTES, None)
                            .await
                        {
                            Ok(_) => Some((tmp_cover, rc.format)),
                            Err(e) => {
                                debug!(
                                    "sleevenote cover pull {} failed: {}",
                                    ingest::printable(&rc.remote_path),
                                    e.message()
                                );
                                let _ = tokio::fs::remove_file(&tmp_cover).await;
                                None
                            }
                        };
                        downloaded_covers.insert(remote.album_dir.clone(), c.clone());
                        c
                    } else {
                        downloaded_covers.insert(remote.album_dir.clone(), None);
                        None
                    };

                    let local_place = local.clone();
                    let remote_fn = remote.filename.clone();
                    let fb_artist = remote.artist_dir.clone();
                    let fb_album = remote.album_name.clone();
                    let tmp_move = tmp_audio.clone();
                    let cover_move = cover.clone();
                    tokio::task::spawn_blocking(move || -> Result<String, SleevenoteError> {
                        let slot = local_place
                            .library
                            .uploads()
                            .slot()
                            .map_err(|e| SleevenoteError::Io(e.message()))?;
                        let job = Job::create(&local_place.library, slot, Some(0))
                            .map_err(|e| SleevenoteError::Io(e.message()))?;
                        let res = ingest::place_synced_track(
                            &local_place.library,
                            &job,
                            &tmp_move,
                            &remote_fn,
                            fb_artist.as_deref(),
                            fb_album.as_deref(),
                            cover_move.as_ref().map(|(p, f)| (p.as_path(), *f)),
                        )
                        .map_err(|e| SleevenoteError::Io(e.message()));
                        job.close();
                        res
                    })
                    .await
                    .map_err(|e| SleevenoteError::Io(e.to_string()))?
                }
            };

            match placed_res {
                Ok(placed_rel) => {
                    let abs_placed = local.library.path_of(&placed_rel);
                    let placed_meta = tokio::fs::metadata(&abs_placed).await;
                    let ok_size = placed_meta.as_ref().is_ok_and(|m| m.len() == got_bytes);
                    if !ok_size {
                        failed += 1;
                        errors.push(format!(
                            "placed file {} did not match expected size {}",
                            placed_rel, got_bytes
                        ));
                        continue;
                    }
                    let mtime = placed_meta
                        .ok()
                        .and_then(|m| m.modified().ok())
                        .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
                        .map_or(0, |d| d.as_nanos() as u64);
                    let local_rec = local.clone();
                    let dev_id = paired.device_id.clone();
                    let rpath = remote.remote_path.clone();
                    let lrel = placed_rel.clone();
                    let xxh3_c = got_xxh3.clone();
                    let _ = tokio::task::spawn_blocking(move || {
                        let _ =
                            record_local_hash(&local_rec.library, &lrel, got_bytes, mtime, &xxh3_c);
                        record_synced_row(
                            &local_rec.library,
                            &dev_id,
                            &rpath,
                            &lrel,
                            got_bytes,
                            &xxh3_c,
                        )
                    })
                    .await;
                    local_by_content.insert((got_bytes, got_xxh3), placed_rel.clone());
                    matched_local.insert(placed_rel);
                    pulled += 1;
                    pulled_any = true;
                    // Both at once, so nobody is shown more pulled than done.
                    self.set_progress(|p| {
                        p.pulled = pulled;
                        p.phase_done = done as u64 + 1;
                    });
                }
                Err(e) => {
                    let _ = tokio::fs::remove_file(&tmp_audio).await;
                    failed += 1;
                    errors.push(format!("ingest {}: {}", remote.remote_path, e.message()));
                }
            }
        }
        let _ = tokio::fs::remove_dir_all(&scratch_dir).await;
        if !local.library.stopping() {
            // The last pull is dealt with too: the bar is full, and names no
            // track, for as long as the rescan below takes.
            self.set_progress(|p| {
                p.current_item = None;
                p.phase_done = p.phase_total;
            });
        }

        if pulled_any {
            let local_rescan = local.clone();
            let _ = tokio::task::spawn_blocking(move || {
                let report = local_rescan.library.rescan();
                crate::library::log_scan(local_rescan.library.dir(), &report);
            })
            .await;
        }

        // ── Phase 3: push unmatched / updated tracks from nems → Sleevenote ─
        struct PushPlan {
            track: LocalTrackInfo,
            artist: String,
            album: String,
            filename: String,
        }

        let mut skipped: u64 = 0;
        let mut albums_to_push: Vec<(String, String, String, Vec<PushPlan>)> = Vec::new();
        let mut album_idx: HashMap<(String, String), usize> = HashMap::new();

        for t in &local_tracks {
            if matched_local.contains(&t.rel) {
                continue;
            }
            if !sleevenote_accepts(t.format) {
                skipped += 1;
                continue;
            }
            let (artist, album, filename) = match push_override.get(&t.rel) {
                Some(ov) => (ov.artist.clone(), ov.album.clone(), ov.filename.clone()),
                None => (t.artist.clone(), t.album.clone(), t.filename.clone()),
            };
            let plan = PushPlan {
                track: t.clone(),
                artist: artist.clone(),
                album: album.clone(),
                filename,
            };
            let key = (artist.clone(), album.clone());
            if let Some(&i) = album_idx.get(&key) {
                albums_to_push[i].3.push(plan);
            } else {
                let i = albums_to_push.len();
                album_idx.insert(key, i);
                albums_to_push.push((t.album_rel_dir.clone(), artist, album, vec![plan]));
            }
        }

        let total_to_push: u64 = albums_to_push.iter().map(|a| a.3.len() as u64).sum();
        let mut pushed: u64 = 0;
        // Uploads finished, well or badly. `pushed` can't stand in for it:
        // a track counts as pushed only once Phase 4 has verified it, which
        // is after every upload is over.
        let mut uploads_done: u64 = 0;
        self.set_progress(|p| {
            p.phase = "pushing".into();
            // Not the last track pulled: nothing is being pushed yet.
            p.current_item = None;
            p.skipped = skipped;
            p.total_to_push = total_to_push;
            p.phase_done = 0;
            p.phase_total = total_to_push;
        });

        if !albums_to_push.is_empty() && !local.library.stopping() {
            post_batch_signal(
                &http_client,
                &api_base,
                &paired.token,
                "/api/transfer/batch-start",
                None,
            )
            .await;

            let mut pushed_records: Vec<PushPlan> = Vec::new();

            for (_rel_dir, artist, album, tracks) in albums_to_push {
                if local.library.stopping() {
                    break;
                }
                // Upload album cover first if present locally.
                if let Some(cover_path) = tracks.iter().find_map(|p| p.track.cover_abs.as_ref()) {
                    let cover_name = cover_path
                        .file_name()
                        .and_then(|s| s.to_str())
                        .unwrap_or("cover.jpg");
                    let _ = upload_file_http(
                        &http_client,
                        &api_base,
                        &paired.token,
                        &UploadItem {
                            local_path: cover_path,
                            filename: cover_name,
                            artist: &artist,
                            album: &album,
                            is_audio: false,
                            album_complete: false,
                        },
                    )
                    .await;
                }

                let last_idx = tracks.len().saturating_sub(1);
                for (i, plan) in tracks.into_iter().enumerate() {
                    if local.library.stopping() {
                        break;
                    }
                    self.set_progress(|p| p.current_item = Some(plan.track.rel.clone()));
                    let album_complete = i == last_idx;
                    match upload_file_http(
                        &http_client,
                        &api_base,
                        &paired.token,
                        &UploadItem {
                            local_path: &plan.track.abs_path,
                            filename: &plan.filename,
                            artist: &plan.artist,
                            album: &plan.album,
                            is_audio: true,
                            album_complete,
                        },
                    )
                    .await
                    {
                        Ok(sent_bytes) if sent_bytes == plan.track.size => {
                            pushed_records.push(plan);
                        }
                        Ok(sent_bytes) => {
                            failed += 1;
                            errors.push(format!(
                                "upload size mismatch for {}: local {} bytes, sent {} bytes",
                                plan.track.rel, plan.track.size, sent_bytes
                            ));
                        }
                        Err(e) => {
                            failed += 1;
                            errors.push(format!("push {}: {}", plan.track.rel, e.message()));
                        }
                    }
                    uploads_done += 1;
                    self.set_progress(|p| p.phase_done = uploads_done);
                }
            }

            post_batch_signal(
                &http_client,
                &api_base,
                &paired.token,
                "/api/transfer/batch-complete",
                Some(album_idx.len() as u64),
            )
            .await;

            // ── Phase 4: verify every pushed file's exact size + XXH3-64 ────
            if !pushed_records.is_empty() {
                let to_verify = pushed_records.len() as u64;
                self.set_progress(|p| {
                    p.phase = "verifying".into();
                    p.current_item = None;
                    p.phase_done = 0;
                    p.phase_total = to_verify;
                });
                let mut refreshed_remote: Option<Vec<RemoteAudio>> = None;
                let mut claimed_remote_paths: HashSet<String> = HashSet::new();
                for (done, plan) in pushed_records.iter().enumerate() {
                    self.set_progress(|p| p.phase_done = done as u64);
                    let t = &plan.track;
                    let direct_path = format!("{}/{}/{}", plan.artist, plan.album, plan.filename);
                    let mut verified_remote_path: Option<String> = None;

                    if let Ok(Some(remote_sz)) = ftp.size(&direct_path).await {
                        if remote_sz != t.size {
                            failed += 1;
                            errors.push(format!(
                                "remote byte size mismatch after upload for {}: expected {}, player has {}",
                                t.rel, t.size, remote_sz
                            ));
                            continue;
                        }
                        match ftp.hash_remote(&direct_path, t.size).await {
                            Ok((got_sz, got_xxh3)) if got_sz == t.size && got_xxh3 == t.xxh3 => {
                                verified_remote_path = Some(direct_path);
                            }
                            Ok((got_sz, got_xxh3)) => {
                                failed += 1;
                                errors.push(format!(
                                    "remote content mismatch after upload for {}: expected ({} bytes, {}), player has ({} bytes, {})",
                                    t.rel, t.size, t.xxh3, got_sz, got_xxh3
                                ));
                                continue;
                            }
                            Err(e) => {
                                failed += 1;
                                errors.push(format!(
                                    "failed hashing uploaded file {}: {}",
                                    t.rel,
                                    e.message()
                                ));
                                continue;
                            }
                        }
                    } else {
                        // The player may have sanitized or case-adjusted the
                        // artist/album folder name: re-walk once and only
                        // consider files matching filename + exact size in the
                        // same folder (or newly created since before push),
                        // then confirm exact XXH3-64 content match.
                        if refreshed_remote.is_none() {
                            refreshed_remote = ftp.walk_music().await.ok().map(|(a, _)| a);
                        }
                        if let Some(list) = &refreshed_remote {
                            let mut candidates: Vec<&RemoteAudio> = list
                                .iter()
                                .filter(|r| {
                                    !claimed_remote_paths.contains(&r.remote_path)
                                        && r.filename.eq_ignore_ascii_case(&plan.filename)
                                        && r.size == t.size
                                        && (matches_album_folder(r, &plan.artist, &plan.album)
                                            || !pre_push_remote_paths.contains(&r.remote_path))
                                })
                                .collect();
                            candidates.sort_by_key(|r| {
                                !matches_album_folder(r, &plan.artist, &plan.album)
                            });
                            for cand in candidates {
                                if let Ok((got_sz, got_xxh3)) =
                                    ftp.hash_remote(&cand.remote_path, t.size).await
                                    && got_sz == t.size
                                    && got_xxh3 == t.xxh3
                                {
                                    verified_remote_path = Some(cand.remote_path.clone());
                                    break;
                                }
                            }
                        }
                    }

                    if let Some(rpath) = verified_remote_path {
                        claimed_remote_paths.insert(rpath.clone());
                        let local_rec = local.clone();
                        let dev_id = paired.device_id.clone();
                        let lrel = t.rel.clone();
                        let sz = t.size;
                        let xxh3_c = t.xxh3.clone();
                        let _ = tokio::task::spawn_blocking(move || {
                            record_synced_row(
                                &local_rec.library,
                                &dev_id,
                                &rpath,
                                &lrel,
                                sz,
                                &xxh3_c,
                            )
                        })
                        .await;
                        pushed += 1;
                        self.set_progress(|p| {
                            p.pushed = pushed;
                            p.phase_done = done as u64 + 1;
                        });
                    } else {
                        failed += 1;
                        errors.push(format!(
                            "could not verify uploaded file {} ({} bytes) on Sleevenote via FTP",
                            t.rel, t.size
                        ));
                    }
                }
                // The last one too, verified or not.
                self.set_progress(|p| p.phase_done = to_verify);
            }
        }

        ftp.quit().await;

        let finished_at = u64::try_from(playlists::now()).unwrap_or(0);
        let local_upd = local.clone();
        let dev_id = paired.device_id.clone();
        let disc_upd = live_disc.clone();
        let _ = tokio::task::spawn_blocking(move || {
            update_device_seen(&local_upd.library, &dev_id, &disc_upd, Some(finished_at))
        })
        .await;

        info!(
            "sleevenote sync finished: pulled={pulled} pushed={pushed} verified={verified} deduplicated={deduplicated} skipped={skipped} failed={failed}"
        );
        Ok(SleevenoteSummary {
            finished_at,
            pulled,
            pushed,
            verified,
            deduplicated,
            skipped,
            failed,
            errors,
        })
    }
}

fn matches_album_folder(r: &RemoteAudio, artist: &str, album: &str) -> bool {
    let norm = |s: &str| ingest::sanitize(s).to_lowercase();
    let r_artist = r.artist_dir.as_deref().map(norm);
    let r_album = r.album_name.as_deref().map(norm);
    r_artist.as_deref() == Some(norm(artist).as_str())
        && r_album.as_deref() == Some(norm(album).as_str())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ipv6_literals_are_bracketed_once_in_addresses_and_urls() {
        assert_eq!(host_port("192.0.2.7", 21), "192.0.2.7:21");
        assert_eq!(host_port("sleevenote.local", 21), "sleevenote.local:21");
        assert_eq!(host_port("fe80::1", 21), "[fe80::1]:21");
        assert_eq!(host_port("[fe80::1]", 21), "[fe80::1]:21");
        assert_eq!(base_url("192.0.2.7", 80, false), "http://192.0.2.7:80");
        assert_eq!(base_url("fe80::1", 443, true), "https://[fe80::1]:443");
        assert_eq!(base_url("[fe80::1]", 443, true), "https://[fe80::1]:443");
    }

    #[test]
    fn parses_pasv_ports() {
        assert_eq!(
            parse_pasv_port("Entering Passive Mode (10,0,0,80,195,149)."),
            Some(195 * 256 + 149)
        );
        assert_eq!(parse_pasv_port("(127,0,0,1,0,21)"), Some(21));
        assert_eq!(parse_pasv_port("no parens"), None);
        assert_eq!(parse_pasv_port("(127,0,0,1,256,1)"), None);
    }

    #[test]
    fn parses_mlsd_and_unix_list_lines() {
        assert_eq!(
            parse_mlsd_line("type=file;size=18965971;modify=20260703154500; Afsky - 01 Track.mp3"),
            Some(FtpEntry {
                name: "Afsky - 01 Track.mp3".into(),
                kind: FtpEntryKind::File,
                size: 18_965_971,
            })
        );
        assert_eq!(
            parse_mlsd_line("type=dir;modify=20260703154500; Om hundrede år"),
            Some(FtpEntry {
                name: "Om hundrede år".into(),
                kind: FtpEntryKind::Dir,
                size: 0,
            })
        );
        assert_eq!(parse_mlsd_line("type=cdir; ."), None);

        assert_eq!(
            parse_list_line(
                "-rw-rw---- 1 u0_a84 ext_data_rw 18965971 Jul 3 15:45 Afsky - 01 Track.mp3"
            ),
            Some(FtpEntry {
                name: "Afsky - 01 Track.mp3".into(),
                kind: FtpEntryKind::File,
                size: 18_965_971,
            })
        );
        assert_eq!(
            parse_list_line("drwxrws--- 2 u0_a84 ext_data_rw 4096 Jul 3 15:45 My Album"),
            Some(FtpEntry {
                name: "My Album".into(),
                kind: FtpEntryKind::Dir,
                size: 4096,
            })
        );
    }

    #[test]
    fn parses_host_overrides() {
        assert_eq!(
            parse_host_override("10.0.0.80").unwrap(),
            ("10.0.0.80".into(), None, None)
        );
        assert_eq!(
            parse_host_override("10.0.0.80:8443").unwrap(),
            ("10.0.0.80".into(), Some(8443), Some(true))
        );
        assert_eq!(
            parse_host_override("http://127.0.0.1:18080/").unwrap(),
            ("127.0.0.1".into(), Some(18080), Some(false))
        );
        assert!(parse_host_override("not-an-ip").is_err());
    }

    #[test]
    fn hashes_bytes_with_xxh3() {
        let dir =
            std::env::temp_dir().join(format!("nems-xxh3-test-{}", crate::library::random_u128()));
        std::fs::create_dir_all(&dir).unwrap();
        let file = dir.join("sample.bin");
        std::fs::write(&file, b"sleevenote-sync-payload").unwrap();
        let (size, digest) = hash_file_xxh3(&file).unwrap();
        assert_eq!(size, 23);
        assert_eq!(digest.len(), 16);
        assert_eq!(
            digest,
            format!(
                "{:016x}",
                xxhash_rust::xxh3::xxh3_64(b"sleevenote-sync-payload")
            )
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn requests_transfer_code_over_udp() {
        let sock = std::net::UdpSocket::bind("127.0.0.1:0").unwrap();
        let port = sock.local_addr().unwrap().port();
        let server = std::thread::spawn(move || {
            let mut buf = [0u8; 256];
            let (n, peer) = sock.recv_from(&mut buf).unwrap();
            assert_eq!(&buf[..n], REQUEST_TRANSFER_CODE);
            sock.send_to(br#"{"status":"success"}"#, peer).unwrap();
        });
        request_transfer_code("127.0.0.1", port).await.unwrap();
        server.join().unwrap();
    }

    #[test]
    fn probe_candidates_prefer_https_before_http_when_unhinted() {
        assert_eq!(
            probe_candidates(None, None),
            vec![(DEFAULT_HTTPS_PORT, true), (DEFAULT_HTTP_PORT, false)]
        );
        assert_eq!(
            probe_candidates(None, Some(true)),
            vec![(DEFAULT_HTTPS_PORT, true)]
        );
        assert_eq!(
            probe_candidates(None, Some(false)),
            vec![(DEFAULT_HTTP_PORT, false)]
        );
        assert_eq!(
            probe_candidates(Some(DEFAULT_HTTPS_PORT), None),
            vec![(DEFAULT_HTTPS_PORT, true)]
        );
        assert_eq!(probe_candidates(Some(18080), None), vec![(18080, false)]);
        assert_eq!(
            probe_candidates(Some(18080), Some(true)),
            vec![(18080, true)]
        );
    }

    #[tokio::test]
    async fn ftp_reply_reader_bounds_single_and_multiline_replies() {
        // Single line with no newline exceeding limit is rejected.
        let huge_line = vec![b'x'; 256];
        let mut cursor = BufReader::new(std::io::Cursor::new(huge_line));
        let err = read_line_bounded(&mut cursor, 64).await.unwrap_err();
        assert!(
            matches!(err, SleevenoteError::Ftp(ref m) if m.contains("exceeded")),
            "{err:?}"
        );

        // Endless multi-line reply over a real loopback socket is rejected at MAX_FTP_REPLY_BYTES.
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let (mut sock, _) = listener.accept().await.unwrap();
            let line = format!("220-{}\r\n", "a".repeat(1000));
            for _ in 0..100 {
                if sock.write_all(line.as_bytes()).await.is_err() {
                    break;
                }
            }
        });
        let err = FtpClient::connect("127.0.0.1", addr.port(), "pw")
            .await
            .err()
            .expect("oversized multi-line greeting should fail");
        assert!(
            matches!(err, SleevenoteError::Ftp(ref m) if m.contains("exceeded")),
            "{err:?}"
        );
        let _ = server.await;
    }

    #[tokio::test]
    async fn ftp_list_unix_rejects_oversized_listing() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let server = tokio::spawn(async move {
            let (sock, _) = listener.accept().await.unwrap();
            let (r, mut w) = sock.into_split();
            let mut reader = BufReader::new(r);
            w.write_all(b"220 ready\r\n").await.unwrap();
            let mut pending: Option<tokio::net::TcpListener> = None;
            let mut line = String::new();
            loop {
                line.clear();
                if reader.read_line(&mut line).await.unwrap_or(0) == 0 {
                    break;
                }
                let cmd = line.trim();
                if cmd.starts_with("USER") {
                    w.write_all(b"331 ok\r\n").await.unwrap();
                } else if cmd.starts_with("PASS") {
                    w.write_all(b"230 ok\r\n").await.unwrap();
                } else if cmd.starts_with("OPTS") || cmd.starts_with("TYPE") {
                    w.write_all(b"200 ok\r\n").await.unwrap();
                } else if cmd == "PASV" {
                    let dl = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
                    let dp = dl.local_addr().unwrap().port();
                    pending = Some(dl);
                    let reply = format!("227 (127,0,0,1,{},{})\r\n", dp >> 8, dp & 0xff);
                    w.write_all(reply.as_bytes()).await.unwrap();
                } else if cmd.starts_with("MLSD") {
                    pending = None;
                    w.write_all(b"502 not implemented\r\n").await.unwrap();
                } else if cmd.starts_with("LIST") {
                    let dl = pending.take().unwrap();
                    w.write_all(b"150 listing\r\n").await.unwrap();
                    let (mut data, _) = dl.accept().await.unwrap();
                    let chunk = b"-rw-r--r-- 1 u g 100 Jul 3 15:45 Track.flac\r\n";
                    for _ in 0..200 {
                        if data.write_all(chunk).await.is_err() {
                            break;
                        }
                    }
                    drop(data);
                    let _ = w.write_all(b"226 done\r\n").await;
                }
            }
        });

        let mut ftp = FtpClient::connect("127.0.0.1", port, "pw").await.unwrap();
        ftp.max_list_bytes = 256;
        let err = ftp.list_dir("").await.unwrap_err();
        assert!(
            matches!(err, SleevenoteError::Ftp(ref m) if m.contains("exceeded limit")),
            "{err:?}"
        );
        assert!(
            ftp.conn.is_none(),
            "dirty control connection must be dropped after mid-stream abort"
        );
        drop(ftp);
        let _ = server.await;
    }

    #[tokio::test]
    async fn http_response_text_rejects_oversized_bodies() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            // Request 1: oversized Content-Length header.
            let (mut s1, _) = listener.accept().await.unwrap();
            let mut req_buf = [0u8; 512];
            let _ = s1.read(&mut req_buf).await;
            let _ = s1
                .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 9999999\r\n\r\nhello")
                .await;
            drop(s1);

            // Request 2: chunked stream without Content-Length exceeding cap.
            let (mut s2, _) = listener.accept().await.unwrap();
            let _ = s2.read(&mut req_buf).await;
            let _ = s2
                .write_all(b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n")
                .await;
            let chunk = format!("40\r\n{}\r\n", "a".repeat(64));
            for _ in 0..4 {
                if s2.write_all(chunk.as_bytes()).await.is_err() {
                    break;
                }
            }
            let _ = s2.write_all(b"0\r\n\r\n").await;
        });

        let (client, _) = build_http_client(false, None, PROBE_TIMEOUT).unwrap();
        let resp1 = client
            .get(format!("http://{addr}/one"))
            .send()
            .await
            .unwrap();
        let err1 = read_response_text(resp1, 128).await.unwrap_err();
        assert!(
            matches!(err1, SleevenoteError::Http(ref m) if m.contains("exceeded")),
            "{err1:?}"
        );

        let resp2 = client
            .get(format!("http://{addr}/two"))
            .send()
            .await
            .unwrap();
        let err2 = read_response_text(resp2, 128).await.unwrap_err();
        assert!(
            matches!(err2, SleevenoteError::Http(ref m) if m.contains("exceeded")),
            "{err2:?}"
        );

        let _ = server.await;
    }
}
