//! LinkPlay / WiiM HTTP API client (`/httpapi.asp?command=...`).
//!
//! The API is loose: numbers arrive as strings, text fields are sometimes
//! hex-encoded UTF-8, keys sometimes carry trailing spaces, and an
//! unsupported command answers `200 unknown command` (or `Failed`) rather
//! than an HTTP error. This module is the boundary: everything it returns is
//! typed, and nothing past it sees a raw `"vol":"30"`.

use std::collections::HashMap;
use std::sync::Mutex;
use std::time::Duration;

use serde_json::Value;

use crate::model::{DeviceInfo, Host, ObjectId, Preset, Quality, Source, Transport, Volume};

/// Per-request budget: the default for a short LAN call. The device is on
/// the LAN, so anything slower than this is effectively down, and a long
/// timeout would stall the 1 s poll loop.
pub const TIMEOUT: Duration = crate::DEFAULT_TIMEOUT;
/// After `getMetaInfo` answers `Failed` (idle devices do), skip it for this
/// many polls before asking again.
const META_REST_POLLS: u8 = 5;
/// Ceiling on one `httpapi.asp` reply: status, metadata and preset lists are
/// a few kilobytes, so anything past this is a broken or hostile peer.
const MAX_BODY_BYTES: usize = 1024 * 1024;

#[derive(Debug, thiserror::Error)]
pub enum WiimError {
    /// The device said `unknown command`: a definite answer, never retry it.
    #[error("device does not support `{command}`")]
    Unsupported { command: String },
    /// The device answered a plain `Failed`.
    #[error("device answered `Failed` to `{command}`")]
    DeviceFailed { command: String },
    #[error("`{command}` timed out")]
    Timeout { command: String },
    #[error("`{command}`: {message}")]
    Http { command: String, message: String },
    #[error("`{command}`: unparseable response: {snippet}")]
    Parse { command: String, snippet: String },
}

pub type Result<T> = std::result::Result<T, WiimError>;

/// Everything we send that changes the device. The one place a command
/// becomes its wire form.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DeviceCmd {
    Pause,
    Resume,
    /// Pause if playing, else resume (`onepause`).
    Toggle,
    Stop,
    Next,
    Prev,
    /// Seconds.
    Seek(u64),
    Volume(Volume),
    Mute(bool),
    /// Play a URL directly. No metadata reaches the device this way; prefer
    /// AVTransport when the device has it.
    PlayUrl(String),
    Preset(u32),
}

impl DeviceCmd {
    /// Whether sending it twice leaves the device as sending it once would.
    /// A request that failed on the way can't tell whether it landed, so
    /// only these are ever retried.
    pub fn idempotent(&self) -> bool {
        match self {
            Self::Pause
            | Self::Resume
            | Self::Stop
            | Self::Seek(_)
            | Self::Volume(_)
            | Self::Mute(_)
            // The same URL or preset again lands where the first one did.
            | Self::PlayUrl(_)
            | Self::Preset(_) => true,
            // Twice is a different place than once.
            Self::Toggle | Self::Next | Self::Prev => false,
        }
    }

    pub fn wire(&self) -> String {
        match self {
            Self::Pause => "setPlayerCmd:pause".into(),
            Self::Resume => "setPlayerCmd:resume".into(),
            Self::Toggle => "setPlayerCmd:onepause".into(),
            Self::Stop => "setPlayerCmd:stop".into(),
            Self::Next => "setPlayerCmd:next".into(),
            Self::Prev => "setPlayerCmd:prev".into(),
            Self::Seek(secs) => format!("setPlayerCmd:seek:{secs}"),
            Self::Volume(v) => format!("setPlayerCmd:vol:{v}"),
            Self::Mute(m) => format!("setPlayerCmd:mute:{}", u8::from(*m)),
            Self::PlayUrl(url) => format!("setPlayerCmd:play:{}", urlencode(url)),
            Self::Preset(n) => format!("MCUKeyShortClick:{n}"),
        }
    }
}

/// Which status command a device answers, learned on first poll.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum StatusEndpoint {
    PlayerStatusEx,
    PlayerStatus,
}

impl StatusEndpoint {
    fn command(self) -> &'static str {
        match self {
            Self::PlayerStatusEx => "getPlayerStatusEx",
            Self::PlayerStatus => "getPlayerStatus",
        }
    }
}

/// What we know of `getMetaInfo` on this device.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum MetaSupport {
    Unknown,
    Supported,
    /// It said `unknown command` before ever working: this firmware lacks it.
    Unsupported,
    /// It answered `Failed` (an idle device has nothing to say); skip this
    /// many more polls, then ask again.
    Resting(u8),
}

/// What this device has told us it can do, so we don't re-probe each poll.
#[derive(Debug)]
struct Caps {
    status: Option<StatusEndpoint>,
    meta: MetaSupport,
}

/// Whether a failed request may be sent again.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Retry {
    /// Read-only or idempotent.
    Allowed,
    Never,
}

/// One WiiM, addressed by a base URL (`https://192.168.1.20`).
pub struct WiimClient {
    http: reqwest::Client,
    base: String,
    caps: Mutex<Caps>,
}

impl WiimClient {
    /// A client for a fixed base URL, e.g. `http://127.0.0.1:8080` in tests.
    /// No probing: use [`WiimClient::connect`] to find the scheme.
    pub fn with_base(base: impl Into<String>) -> Self {
        Self::with_timeout(base, TIMEOUT)
    }

    /// Like [`Self::with_base`], with a custom per-request timeout.
    pub fn with_timeout(base: impl Into<String>, timeout: Duration) -> Self {
        let http = crate::http_client_builder()
            // WiiMs serve a self-signed cert. This client only ever talks to
            // the device, so skipping verification is confined to it.
            .danger_accept_invalid_certs(true)
            // The WiiM drops kept-alive connections between calls, and a
            // request sent on one it already dropped fails without saying
            // whether it landed. A fresh connection per request is cheap on
            // the LAN and removes that ambiguity for every write.
            .pool_max_idle_per_host(0)
            // Nothing on the device should send us elsewhere.
            .redirect(reqwest::redirect::Policy::none())
            .timeout(timeout)
            .connect_timeout(timeout.min(Duration::from_secs(2)))
            .build()
            .expect("reqwest client");
        Self {
            http,
            base: base.into().trim_end_matches('/').to_string(),
            caps: Mutex::new(Caps {
                status: None,
                meta: MetaSupport::Unknown,
            }),
        }
    }

    /// Reach `host` over https, falling back to plain http for older
    /// LinkPlay firmware, and identify it with (read-only) `getStatusEx`. A
    /// device that doesn't answer with LinkPlay's JSON is not a WiiM.
    pub async fn connect(host: &Host) -> Result<(Self, StatusEx)> {
        Self::connect_with_timeout(host, TIMEOUT).await
    }

    /// Like [`Self::connect`], with a custom per-request timeout.
    pub async fn connect_with_timeout(host: &Host, timeout: Duration) -> Result<(Self, StatusEx)> {
        let h = host.authority();
        let mut last = None;
        for scheme in ["https", "http"] {
            let client = Self::with_timeout(format!("{scheme}://{h}"), timeout);
            match client.status_ex().await {
                Ok(status) => return Ok((client, status)),
                Err(e) => last = Some(e),
            }
        }
        Err(last.expect("at least one scheme tried"))
    }

    pub fn base(&self) -> &str {
        &self.base
    }

    /// The device-scoped HTTP client (tolerates the WiiM's self-signed
    /// cert), for the device's own UPnP endpoints.
    pub fn http(&self) -> &reqwest::Client {
        &self.http
    }

    /// Send `command` and hand back the body, with LinkPlay's in-band
    /// refusals turned into errors.
    async fn raw(&self, command: &str, retry: Retry) -> Result<String> {
        let url = format!("{}/httpapi.asp?command={command}", self.base);
        let name = cmd_name(command);
        // A request that died on the way (not a timeout, not a refused
        // connection: those mean the device is away, and retrying just
        // stalls the caller) may or may not have landed. Only a command that
        // is safe to land twice is sent again.
        let mut attempt = 0;
        let resp = loop {
            match self.http.get(&url).send().await {
                Ok(resp) => break resp,
                Err(e)
                    if retry == Retry::Allowed
                        && attempt < 2
                        && e.is_request()
                        && !e.is_timeout()
                        && !e.is_connect() =>
                {
                    attempt += 1;
                    tokio::time::sleep(Duration::from_millis(100)).await;
                }
                Err(e) => return Err(http_error(name, &e)),
            }
        };
        let status = resp.status();
        if !status.is_success() {
            return Err(WiimError::Http {
                command: name,
                message: format!("HTTP {}", status.as_u16()),
            });
        }
        let body = read_text(resp, &name, MAX_BODY_BYTES).await?;
        match body.trim().to_ascii_lowercase().as_str() {
            "unknown command" => Err(WiimError::Unsupported { command: name }),
            "failed" | "fail" => Err(WiimError::DeviceFailed { command: name }),
            _ => Ok(body),
        }
    }

    /// A read-only query.
    async fn json(&self, command: &str) -> Result<Fields> {
        let body = self.raw(command, Retry::Allowed).await?;
        Fields::parse(&body).ok_or_else(|| WiimError::Parse {
            command: cmd_name(command),
            snippet: snippet(&body),
        })
    }

    /// Send a command that changes the device (it answers `OK`).
    pub async fn send(&self, cmd: &DeviceCmd) -> Result<()> {
        let retry = if cmd.idempotent() {
            Retry::Allowed
        } else {
            Retry::Never
        };
        self.raw(&cmd.wire(), retry).await.map(drop)
    }

    pub async fn status_ex(&self) -> Result<StatusEx> {
        let f = self.json("getStatusEx").await?;
        StatusEx::from_fields(&f).ok_or_else(|| WiimError::Parse {
            command: "getStatusEx".into(),
            snippet: "not a LinkPlay status".into(),
        })
    }

    /// `getPlayerStatusEx`, or `getPlayerStatus` on firmware without it.
    pub async fn player_status(&self) -> Result<PlayerStatus> {
        let known = self.caps.lock().unwrap().status;
        if let Some(endpoint) = known {
            return Ok(PlayerStatus::from_fields(
                &self.json(endpoint.command()).await?,
            ));
        }
        let mut last = None;
        for endpoint in [StatusEndpoint::PlayerStatusEx, StatusEndpoint::PlayerStatus] {
            match self.json(endpoint.command()).await {
                Ok(f) => {
                    self.caps.lock().unwrap().status = Some(endpoint);
                    return Ok(PlayerStatus::from_fields(&f));
                }
                // Only a definite "no" moves on to the fallback; a network
                // error would fail the fallback the same way.
                Err(
                    e @ (WiimError::Unsupported { .. }
                    | WiimError::DeviceFailed { .. }
                    | WiimError::Parse { .. }),
                ) => last = Some(e),
                Err(e @ (WiimError::Timeout { .. } | WiimError::Http { .. })) => return Err(e),
            }
        }
        Err(last.expect("at least one status command tried"))
    }

    /// `getMetaInfo`, or `None` when there is none to be had: firmware
    /// without it (`unknown command`, asked once per connection), or a
    /// device with nothing to say right now (`Failed`, which LinkPlay 4.6
    /// and an idle WiiM Sound answer; asked again after a short rest).
    pub async fn meta_info(&self) -> Result<Option<MetaInfo>> {
        {
            let mut caps = self.caps.lock().unwrap();
            match caps.meta {
                MetaSupport::Unsupported => return Ok(None),
                // Rested: ask now (still not `Unknown`, so a refusal after a
                // `Failed` is another rest, not a verdict).
                MetaSupport::Resting(0) => {}
                MetaSupport::Resting(n) => {
                    caps.meta = MetaSupport::Resting(n - 1);
                    return Ok(None);
                }
                MetaSupport::Unknown | MetaSupport::Supported => {}
            }
        }
        let result = self.json("getMetaInfo").await;
        let mut caps = self.caps.lock().unwrap();
        match result {
            Ok(f) => {
                caps.meta = MetaSupport::Supported;
                Ok(Some(MetaInfo::from_fields(&f)))
            }
            // A definite "no such command" before it ever worked is a
            // verdict on the firmware. (Once it has worked, it's a hiccup.)
            Err(WiimError::Unsupported { .. }) if caps.meta == MetaSupport::Unknown => {
                caps.meta = MetaSupport::Unsupported;
                Ok(None)
            }
            // Nothing to report this time; don't ask every second.
            Err(
                WiimError::Unsupported { .. }
                | WiimError::DeviceFailed { .. }
                | WiimError::Parse { .. },
            ) => {
                caps.meta = MetaSupport::Resting(META_REST_POLLS);
                Ok(None)
            }
            Err(e @ (WiimError::Timeout { .. } | WiimError::Http { .. })) => Err(e),
        }
    }

    pub async fn presets(&self) -> Result<Vec<Preset>> {
        Ok(parse_presets(&self.json("getPresetInfo").await?))
    }
}

/// `getStatusEx`: who the device is.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct StatusEx {
    pub name: Option<String>,
    pub uuid: Option<String>,
    pub firmware: Option<String>,
    pub project: Option<String>,
}

impl StatusEx {
    fn from_fields(f: &Fields) -> Option<Self> {
        let s = Self {
            name: f.text("DeviceName").or_else(|| f.text("GroupName")),
            uuid: f.text("uuid"),
            firmware: f.text("firmware"),
            project: f.text("project"),
        };
        // Any JSON object would parse; insist on something LinkPlay-shaped so
        // an unrelated HTTP server is never mistaken for a WiiM.
        let linkplay = s.name.is_some() || s.uuid.is_some() || s.project.is_some();
        linkplay.then_some(s)
    }

    pub fn device_info(&self, host: &Host) -> DeviceInfo {
        DeviceInfo {
            name: self.name.clone().unwrap_or_else(|| host.to_string()),
            host: host.clone(),
            // `project` is the model id ("WiiM_Amp_Pro").
            model: self.project.as_ref().map(|p| p.replace('_', " ")),
            firmware: self.firmware.clone(),
            uuid: self.uuid.clone(),
        }
    }
}

/// `getPlayerStatus[Ex]`, typed.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct PlayerStatus {
    pub transport: Transport,
    pub position_ms: u64,
    pub duration_ms: u64,
    pub volume: Volume,
    pub muted: bool,
    pub source: Source,
    pub title: Option<String>,
    pub artist: Option<String>,
    pub album: Option<String>,
}

impl PlayerStatus {
    fn from_fields(f: &Fields) -> Self {
        let transport = transport_from(&f.text("status").unwrap_or_default());
        // An idle player reports "Unknown" (hex-encoded) for all three.
        let idle = !matches!(transport, Transport::Playing | Transport::Paused);
        let text = |k: &str| {
            f.text(k)
                .map(|t| decode_hex_text(&t))
                .filter(|t| !(idle && t.eq_ignore_ascii_case("unknown")))
        };
        Self {
            transport,
            position_ms: f.int("curpos").unwrap_or(0).max(0) as u64,
            duration_ms: f.int("totlen").unwrap_or(0).max(0) as u64,
            volume: Volume::new(f.int("vol").unwrap_or(0)),
            muted: f.int("mute") == Some(1),
            source: source_from(
                f.int("mode").map_or(-1, |m| m as i32),
                f.text("vendor").as_deref().unwrap_or(""),
            ),
            title: text("Title"),
            artist: text("Artist"),
            album: text("Album"),
        }
    }
}

/// `getMetaInfo` (WiiM firmware): plain-text metadata plus art and quality.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct MetaInfo {
    pub title: Option<String>,
    pub artist: Option<String>,
    pub album: Option<String>,
    pub art_url: Option<String>,
    pub quality: Option<Quality>,
    /// For the device's own USB library: the track's object id in its
    /// ContentDirectory (`1$7$1B$6`).
    pub track_id: Option<ObjectId>,
}

impl MetaInfo {
    fn from_fields(f: &Fields) -> Self {
        let meta = f.object("metaData").unwrap_or_default();
        let positive = |k: &str| meta.int(k).filter(|n| *n > 0);
        Self {
            title: meta.text("title"),
            artist: meta.text("artist"),
            album: meta.text("album"),
            art_url: meta.text("albumArtURI").filter(|u| u.contains("://")),
            quality: positive("sampleRate").map(|rate| Quality {
                sample_rate_hz: rate as u32,
                bit_depth: positive("bitDepth").map(|b| b as u8),
                bitrate_kbps: positive("bitRate").map(|b| b as u32),
            }),
            // "0" when the device is playing something it has no id for.
            track_id: meta.text("trackId").filter(|t| t != "0").map(ObjectId),
        }
    }
}

fn parse_presets(f: &Fields) -> Vec<Preset> {
    let Some(Value::Array(list)) = f.get("preset_list") else {
        return Vec::new();
    };
    let mut out: Vec<Preset> = list
        .iter()
        .filter_map(|v| {
            let p = Fields::from_value(v)?;
            Some(Preset {
                number: p.int("number").filter(|n| *n > 0)? as u32,
                name: p.text("name")?,
                source: p.text("source"),
                art_url: p.text("picurl").filter(|u| u.contains("://")),
            })
        })
        .collect();
    out.sort_by_key(|p| p.number);
    out
}

/// Map a LinkPlay `status` string to our transport state.
pub fn transport_from(status: &str) -> Transport {
    match status.trim().to_ascii_lowercase().as_str() {
        "play" | "playing" => Transport::Playing,
        "pause" | "paused" => Transport::Paused,
        "stop" | "stopped" => Transport::Stopped,
        "load" | "loading" | "buffering" => Transport::Loading,
        "none" | "" => Transport::Idle,
        _ => Transport::Unknown,
    }
}

/// LinkPlay's `mode` (plus `vendor`, which distinguishes a local USB disk
/// from a network stream on some firmware). Table after rustywiim's
/// captures and python-linkplay.
pub fn source_from(mode: i32, vendor: &str) -> Source {
    match mode {
        -1 | 0 => Source::Idle,
        1 => Source::Airplay,
        2 => Source::Dlna,
        5 => Source::Other("chromecast".into()),
        10 if vendor == "UDiskLocal" => Source::Usb,
        10 | 20 => Source::Network,
        11 | 42 => Source::Usb,
        31 => Source::Spotify,
        32 => Source::Tidal,
        34 => Source::Other("lyrion".into()),
        36 => Source::Qobuz,
        40 | 47 | 60 => Source::LineIn,
        41 => Source::Bluetooth,
        43 | 56 => Source::Optical,
        44 => Source::Other("rca".into()),
        45 => Source::Coaxial,
        49 => Source::Hdmi,
        51 => Source::UsbDac,
        54 => Source::Other("phono".into()),
        99 => Source::Other("follower".into()),
        n => Source::Other(format!("mode {n}")),
    }
}

/// LinkPlay hex-encodes `Title`/`Artist`/`Album` as UTF-8 bytes. Decode only
/// when the result is plausibly text, so a real title like "2020" or "ABBA"
/// survives as-is.
pub fn decode_hex_text(s: &str) -> String {
    let t = s.trim();
    if t.is_empty() || !t.len().is_multiple_of(2) || !t.bytes().all(|b| b.is_ascii_hexdigit()) {
        return s.to_string();
    }
    let bytes: Vec<u8> = (0..t.len())
        .step_by(2)
        .map(|i| u8::from_str_radix(&t[i..i + 2], 16).expect("checked hex"))
        .collect();
    match String::from_utf8(bytes) {
        Ok(text) if !text.chars().any(char::is_control) && !text.trim().is_empty() => text,
        _ => s.to_string(),
    }
}

/// Percent-encode everything but RFC 3986 unreserved characters, for
/// embedding a URL as a command argument.
pub fn urlencode(s: &str) -> String {
    let mut out = String::with_capacity(s.len() * 3);
    for b in s.bytes() {
        match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                out.push(b as char)
            }
            _ => out.push_str(&format!("%{b:02X}")),
        }
    }
    out
}

/// Undo [`urlencode`]: a `%` and two hex digits are one byte, and anything
/// else (a lone `%`, `%zz`, a `+`) is kept as written. Bytes that don't make
/// UTF-8 come out as U+FFFD, so no input can make this fail. Public so the
/// fake WiiM in `tests/common` decodes a pushed URL exactly as the
/// controller does when it compares URIs.
pub fn percent_decode(s: &str) -> String {
    let bytes = s.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%'
            && i + 2 < bytes.len()
            && bytes[i + 1].is_ascii_hexdigit()
            && bytes[i + 2].is_ascii_hexdigit()
        {
            let hex = std::str::from_utf8(&bytes[i + 1..i + 3]).expect("ascii");
            out.push(u8::from_str_radix(hex, 16).expect("checked hex"));
            i += 3;
            continue;
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// The command name without arguments, for errors (`setPlayerCmd:vol`).
fn cmd_name(command: &str) -> String {
    let mut parts = command.splitn(3, ':');
    match (parts.next(), parts.next()) {
        (Some(a @ "setPlayerCmd"), Some(b)) => format!("{a}:{b}"),
        (Some(a), _) => a.to_string(),
        (None, _) => command.to_string(),
    }
}

fn snippet(body: &str) -> String {
    let t = body.trim();
    match t.char_indices().nth(80) {
        Some((i, _)) => format!("{}…", &t[..i]),
        None => t.to_string(),
    }
}

fn http_error(command: String, e: &reqwest::Error) -> WiimError {
    if e.is_timeout() {
        WiimError::Timeout { command }
    } else {
        WiimError::Http {
            command,
            message: describe(e),
        }
    }
}

/// Read an HTTP reply into text without letting a peer stream unbounded bytes
/// into memory.
async fn read_text(mut resp: reqwest::Response, command: &str, limit: usize) -> Result<String> {
    if resp.content_length().is_some_and(|n| n > limit as u64) {
        return Err(WiimError::Http {
            command: command.to_string(),
            message: format!("response larger than {limit} bytes"),
        });
    }
    let mut bytes = Vec::new();
    while let Some(chunk) = resp
        .chunk()
        .await
        .map_err(|e| http_error(command.to_string(), &e))?
    {
        if bytes.len().saturating_add(chunk.len()) > limit {
            return Err(WiimError::Http {
                command: command.to_string(),
                message: format!("response larger than {limit} bytes"),
            });
        }
        bytes.extend_from_slice(&chunk);
    }
    Ok(String::from_utf8_lossy(&bytes).into_owned())
}

/// The innermost cause of a reqwest error — the outer layers only say
/// "error sending request".
pub(crate) fn describe(e: &reqwest::Error) -> String {
    if e.is_timeout() {
        return "timed out".into();
    }
    let mut cause: &dyn std::error::Error = e;
    while let Some(next) = cause.source() {
        cause = next;
    }
    let root = cause.to_string();
    if e.is_connect() {
        format!("connect failed ({root})")
    } else {
        root
    }
}

/// A LinkPlay JSON object with keys trimmed (firmware sends `"albumArtURI "`)
/// and lenient scalar access (numbers arrive as strings, or not).
#[derive(Debug, Default)]
struct Fields(HashMap<String, Value>);

impl Fields {
    fn parse(body: &str) -> Option<Self> {
        Self::from_value(&serde_json::from_str::<Value>(body.trim()).ok()?)
    }

    fn from_value(v: &Value) -> Option<Self> {
        let obj = v.as_object()?;
        Some(Self(
            obj.iter()
                .map(|(k, v)| (k.trim().to_string(), v.clone()))
                .collect(),
        ))
    }

    fn get(&self, key: &str) -> Option<&Value> {
        self.0.get(key)
    }

    fn object(&self, key: &str) -> Option<Fields> {
        Self::from_value(self.get(key)?)
    }

    /// A text value, with LinkPlay's "nothing here" spellings as `None`.
    fn text(&self, key: &str) -> Option<String> {
        let s = match self.get(key)? {
            Value::String(s) => s.trim().to_string(),
            Value::Number(n) => n.to_string(),
            _ => return None,
        };
        let absent =
            s.is_empty() || s.eq_ignore_ascii_case("unknow") || s.eq_ignore_ascii_case("un_known");
        (!absent).then_some(s)
    }

    fn int(&self, key: &str) -> Option<i64> {
        match self.get(key)? {
            Value::Number(n) => n.as_i64().or_else(|| n.as_f64().map(|f| f as i64)),
            Value::String(s) => {
                let s = s.trim();
                s.parse::<i64>()
                    .ok()
                    .or_else(|| s.parse::<f64>().ok().map(|f| f as i64))
            }
            Value::Bool(b) => Some(i64::from(*b)),
            _ => None,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn status(json: &str) -> PlayerStatus {
        PlayerStatus::from_fields(&Fields::parse(json).unwrap())
    }

    #[test]
    fn hex_titles_decode() {
        assert_eq!(decode_hex_text("446F72616C696365"), "Doralice");
        assert_eq!(
            decode_hex_text("5374616E204765747A2F4A6FC3A36F2047696C626572746F"),
            "Stan Getz/João Gilberto"
        );
        // Plausible real titles that happen to be valid hex stay as they are.
        for raw in ["ABBA", "2020", "1999", "CAFE", "", "Hello", "ABC"] {
            assert_eq!(decode_hex_text(raw), raw);
        }
    }

    #[test]
    fn percent_decoding_undoes_urlencode() {
        for raw in [
            "http://nas/a b.flac?x=1&y=2",
            "http://nas/João Gilberto/Doralice.flac",
            "100% pure",
            "",
        ] {
            assert_eq!(percent_decode(&urlencode(raw)), raw);
        }
        assert_eq!(percent_decode("a%20b%2fc%2Fd"), "a b/c/d");
    }

    #[test]
    fn percent_decoding_leaves_malformed_escapes_as_written() {
        // A sign is no hex digit, so `%+1` isn't a byte (it is to
        // `u8::from_str_radix`, which reads the sign).
        assert_eq!(percent_decode("%+1"), "%+1");
        assert_eq!(percent_decode("%-1"), "%-1");
        // A multibyte character right after the `%` is not split.
        assert_eq!(percent_decode("%é1"), "%é1");
        assert_eq!(percent_decode("%1é"), "%1é");
        assert_eq!(percent_decode("a%é"), "a%é");
        for raw in ["%", "100%", "%4", "%zz", "%4g", "a+b"] {
            assert_eq!(percent_decode(raw), raw);
        }
        // An escape that ends the string is still an escape.
        assert_eq!(percent_decode("a%41"), "aA");
    }

    #[test]
    fn percent_decoding_undoes_one_layer_and_replaces_bad_utf8() {
        assert_eq!(percent_decode("%2541"), "%41");
        assert_eq!(percent_decode("%C3%A9"), "é");
        assert_eq!(percent_decode("a%FFb"), "a\u{FFFD}b");
    }

    #[test]
    fn player_status_from_real_capture() {
        // getPlayerStatusEx from a WiiM Ultra on firmware 5.2 (rustywiim capture).
        let st = status(
            r#"{"Album": "4765747A2F47696C626572746F", "Artist": "5374616E204765747A",
            "Title": "446F72616C696365", "curpos": "97103", "loop": "4", "mode": "2", "mute": "0",
            "status": "play", "totlen": "0", "vendor": "", "vol": "17"}"#,
        );
        assert_eq!(st.transport, Transport::Playing);
        assert_eq!(st.title.as_deref(), Some("Doralice"));
        assert_eq!(st.album.as_deref(), Some("Getz/Gilberto"));
        assert_eq!(st.position_ms, 97103);
        assert_eq!(st.volume, Volume::new(17));
        assert!(!st.muted);
        assert_eq!(st.source, Source::Dlna);
    }

    #[test]
    fn idle_unknown_is_absent_and_usb_mode() {
        // Real devices: an idle WiiM Sound, and a WiiM playing from its USB disk.
        let st = status(
            r#"{"status":"none","mode":"-1","Title":"556E6B6E6F776E","Artist":"556E6B6E6F776E","vol":"12"}"#,
        );
        assert_eq!(
            (st.transport, st.title, st.artist),
            (Transport::Idle, None, None)
        );
        assert_eq!(st.source, Source::Idle);
        let st = status(
            r#"{"mode":"10","vendor":"UDiskLocal","status":"stop","Title":"4D7920457665204D79204461776E","totlen":"415320","vol":"30"}"#,
        );
        assert_eq!(st.title.as_deref(), Some("My Eve My Dawn"));
        assert_eq!((st.source, st.duration_ms), (Source::Usb, 415_320));
        assert_eq!(
            status(r#"{"mode":"31","vendor":"spotify:x"}"#).source,
            Source::Spotify
        );
        assert_eq!(status(r#"{"mode":"43"}"#).source, Source::Optical);
        assert_eq!(
            status(r#"{"mode":"77"}"#).source,
            Source::Other("mode 77".into())
        );
        assert_eq!(status(r#"{"vol":"250"}"#).volume, Volume::MAX);
    }

    #[test]
    fn meta_info_trailing_space_and_sentinels() {
        let body = r#"{"metaData": {"album": "Burning Song", "albumArtURI ": "https://10.0.0.41/data/c.jpeg",
            "artist": "unknow", "bitDepth": "16", "bitRate": "320", "sampleRate": "44100",
            "title": "My Eve My Dawn", "trackId": "1$7$1B$6", "subtitle": "un_known"}}"#;
        let m = MetaInfo::from_fields(&Fields::parse(body).unwrap());
        assert_eq!(m.title.as_deref(), Some("My Eve My Dawn"));
        assert_eq!(m.artist, None);
        assert_eq!(m.art_url.as_deref(), Some("https://10.0.0.41/data/c.jpeg"));
        assert_eq!(m.track_id, Some(ObjectId("1$7$1B$6".into())));
        assert_eq!(
            m.quality,
            Some(Quality {
                sample_rate_hz: 44_100,
                bit_depth: Some(16),
                bitrate_kbps: Some(320)
            })
        );
        let none = MetaInfo::from_fields(
            &Fields::parse(r#"{"metaData":{"sampleRate":"unknow","albumArtURI":"unknow"}}"#)
                .unwrap(),
        );
        assert_eq!((none.quality, none.art_url), (None, None));
    }

    #[test]
    fn presets_parse() {
        let body = r#"{"preset_list": [
            {"name": "Radio National", "number": 2, "picurl": "http://x/2.png", "source": "newTuneIn", "url": "unknow"},
            {"name": "ABC Jazz", "number": "1", "picurl": "", "source": "newTuneIn", "url": "unknow"},
            {"name": "", "number": 3}], "preset_num": 3}"#;
        let p = parse_presets(&Fields::parse(body).unwrap());
        assert_eq!(p.len(), 2);
        assert_eq!(p[0].number, 1);
        assert_eq!(p[0].art_url, None);
        assert_eq!(p[1].art_url.as_deref(), Some("http://x/2.png"));
    }

    #[test]
    fn wire_forms() {
        assert_eq!(
            DeviceCmd::Volume(Volume::new(40)).wire(),
            "setPlayerCmd:vol:40"
        );
        assert_eq!(DeviceCmd::Mute(true).wire(), "setPlayerCmd:mute:1");
        assert_eq!(
            DeviceCmd::PlayUrl("http://a/b c?x=1&y".into()).wire(),
            "setPlayerCmd:play:http%3A%2F%2Fa%2Fb%20c%3Fx%3D1%26y"
        );
        assert_eq!(DeviceCmd::Preset(3).wire(), "MCUKeyShortClick:3");
        assert!(!DeviceCmd::Toggle.idempotent() && !DeviceCmd::Next.idempotent());
        assert!(DeviceCmd::Volume(Volume::new(3)).idempotent());
        assert_eq!(cmd_name("setPlayerCmd:vol:40"), "setPlayerCmd:vol");
        assert_eq!(transport_from("loading"), Transport::Loading);
        assert_eq!(transport_from("none"), Transport::Idle);
    }

    #[tokio::test]
    async fn oversized_wiim_reply_is_refused() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        use tokio::net::TcpListener;

        async fn serve_once(response: &'static [u8]) -> reqwest::Response {
            let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
            let addr = listener.local_addr().unwrap();
            tokio::spawn(async move {
                let (mut sock, _) = listener.accept().await.unwrap();
                let mut req = [0u8; 512];
                let _ = sock.read(&mut req).await;
                let _ = sock.write_all(response).await;
                let _ = sock.shutdown().await;
            });
            crate::http_client_builder()
                .build()
                .unwrap()
                .get(format!("http://{addr}/httpapi.asp?command=getStatusEx"))
                .send()
                .await
                .unwrap()
        }

        // Declared Content-Length past the cap is refused before reading chunks.
        let resp = serve_once(
            b"HTTP/1.1 200 OK\r\nContent-Length: 9999999\r\nConnection: close\r\n\r\nhi",
        )
        .await;
        let err = read_text(resp, "getStatusEx", 64).await.unwrap_err();
        assert!(matches!(err, WiimError::Http { .. }), "{err:?}");

        // Streaming body without Content-Length is stopped as soon as it passes the cap.
        let resp = serve_once(
            b"HTTP/1.1 200 OK\r\nConnection: close\r\n\r\n0123456789abcdefghijklmnopqrstuvwxyz0123456789abcdefghijklmnopqrstuvwxyz",
        )
        .await;
        let err = read_text(resp, "getStatusEx", 32).await.unwrap_err();
        assert!(matches!(err, WiimError::Http { .. }), "{err:?}");

        // A reply within the cap succeeds.
        let resp = serve_once(b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\nOK").await;
        assert_eq!(read_text(resp, "getStatusEx", 32).await.unwrap(), "OK");
    }
}
