//! nems's HTTP server in this process, on a loopback port, with a local
//! library served from a directory of the test's choosing: the harness the
//! library, playlist, Sleevenote and media server tests share.
//!
//! A test file keeps its own UDN and the helpers only it needs: `impl
//! Served` may be written again in any module of the test crate.

use std::net::{IpAddr, Ipv4Addr};
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use nems::ingest::Limits;
use nems::library::ScanEnd;
use nems::mediaserver::{LocalConfig, LocalServer};
use nems::model::ServerId;
use nems::playlists;
use nems::server::{self, AllowedHosts};
use nems::wiim::urlencode;
use nems::{Config, Controller, DevicePorts, Discovery};
use reqwest::header::{CONTENT_TYPE, ORIGIN};
use reqwest::{Method, StatusCode};
use serde_json::Value;

/// How a test wants its server set up. `Config`'s discovery, ports and
/// local server are always the harness's own (nothing is searched for, every
/// probe stays on one port, and the library is served), whatever `config`
/// says.
pub struct Options {
    pub udn: &'static str,
    pub name: &'static str,
    /// As `--bind` would set it: `None` for a wildcard bind, where the URLs
    /// in a SOAP answer follow the `Host` the asker used.
    pub bind_ip: Option<IpAddr>,
    pub config: Config,
    /// Applied to the upload limits before anything is scanned.
    pub limits: fn(&mut Limits),
}

impl Default for Options {
    fn default() -> Self {
        Self {
            // Each test file serves under a UDN of its own.
            udn: "uuid:00000000-0000-4000-8000-000000000000",
            name: "nems on test",
            // URLs in SOAP answers and queues say 127.0.0.1, where we are.
            bind_ip: Some(Ipv4Addr::LOCALHOST.into()),
            config: Config::default(),
            limits: |_| {},
        }
    }
}

impl Options {
    /// The local server, before anything is read.
    pub fn unloaded(&self, dir: &Path, port: u16) -> LocalServer {
        let mut local = LocalServer::new(LocalConfig {
            dir: dir.to_path_buf(),
            udn: ServerId(self.udn.into()),
            name: self.name.into(),
            http_port: port,
            bind_ip: self.bind_ip,
            max_upload: 64 << 20,
        });
        (self.limits)(&mut local.limits);
        local
    }

    /// The local server as `nems serve` starts it (`main.rs`): the
    /// playlists are loaded, then the library is scanned, and the scan must
    /// run to its end. Blocks for the scan, which a test library makes
    /// short.
    pub fn local_server(&self, dir: &Path, port: u16) -> Arc<LocalServer> {
        let local = self.unloaded(dir, port);
        playlists::load(&local.library).unwrap();
        assert_eq!(local.library.rescan().end, ScanEnd::Complete);
        Arc::new(local)
    }
}

/// A nems server running in this process, and the ways to reach it.
pub struct Served {
    pub base: String,
    pub port: u16,
    /// What the library is served under, for the calls that name a server.
    pub udn: &'static str,
    pub local: Arc<LocalServer>,
    pub ctrl: Controller,
    pub http: reqwest::Client,
}

/// Serve the library at `dir` on a free 127.0.0.1 port.
pub async fn serve(dir: &Path, options: Options) -> Served {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let local = options.local_server(dir, addr.port());
    let ctrl = Controller::new(Config {
        discovery: Discovery::Off,
        ports: DevicePorts::Single,
        local: Some(local.clone()),
        ..options.config
    });
    tokio::spawn(server::serve(
        listener,
        ctrl.clone(),
        AllowedHosts::only([]),
        std::future::pending(),
    ));
    Served {
        base: format!("http://{addr}"),
        port: addr.port(),
        udn: options.udn,
        local,
        ctrl,
        // Generous, so that a slow machine's upload finishes, and short
        // enough that a hung request fails its test rather than the run.
        http: nems::http_client_builder()
            .timeout(Duration::from_secs(20))
            .build()
            .unwrap(),
    }
}

impl Served {
    /// `method path` with a JSON body (when given) and an `Origin` (when
    /// given): the status and the JSON that came back (`null` for none).
    pub async fn call(
        &self,
        method: Method,
        path: &str,
        body: Option<Value>,
        origin: Option<&str>,
    ) -> (StatusCode, Value) {
        let mut r = self.http.request(method, format!("{}{path}", self.base));
        if let Some(b) = body {
            r = r.json(&b);
        }
        if let Some(o) = origin {
            r = r.header(ORIGIN, o);
        }
        let resp = r.send().await.unwrap();
        let status = resp.status();
        let text = resp.text().await.unwrap();
        (status, serde_json::from_str(&text).unwrap_or(Value::Null))
    }

    /// A ContentDirectory action, with `args` as the XML inside it.
    pub async fn soap(&self, action: &str, args: &str) -> (StatusCode, String) {
        let body = format!(
            r#"<?xml version="1.0"?><s:Envelope xmlns:s="http://schemas.xmlsoap.org/soap/envelope/" s:encodingStyle="http://schemas.xmlsoap.org/soap/encoding/"><s:Body><u:{action} xmlns:u="urn:schemas-upnp-org:service:ContentDirectory:1">{args}</u:{action}></s:Body></s:Envelope>"#
        );
        let r = self
            .http
            .post(format!("{}/upnp/control/cd", self.base))
            .header(CONTENT_TYPE, "text/xml; charset=\"utf-8\"")
            .header(
                "SOAPACTION",
                format!("\"urn:schemas-upnp-org:service:ContentDirectory:1#{action}\""),
            )
            .body(body)
            .send()
            .await
            .unwrap();
        (r.status(), r.text().await.unwrap())
    }

    pub async fn system_update_id(&self) -> u32 {
        let (status, body) = self.soap("GetSystemUpdateID", "").await;
        assert_eq!(status, StatusCode::OK);
        between(&body, "<Id>", "</Id>").parse().unwrap()
    }

    /// `GET /api/browse` of `id` on this library.
    pub async fn browse(&self, id: &str) -> Vec<Value> {
        let (status, v) = self
            .call(
                Method::GET,
                &format!(
                    "/api/browse?server={}&id={}",
                    urlencode(self.udn),
                    urlencode(id)
                ),
                None,
                None,
            )
            .await;
        assert_eq!(status, StatusCode::OK, "browse {id}: {v}");
        v.as_array().unwrap().clone()
    }
}

/// The text between the first `open` and the next `close` in `s`.
pub fn between<'a>(s: &'a str, open: &str, close: &str) -> &'a str {
    s.split_once(open)
        .and_then(|(_, rest)| rest.split_once(close))
        .map(|(v, _)| v)
        .unwrap_or_else(|| panic!("no {open} in {s}"))
}
