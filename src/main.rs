use std::ffi::OsString;
use std::fmt::Write as _;
use std::io::Write as _;
use std::net::{IpAddr, Ipv4Addr, SocketAddr, UdpSocket};
use std::path::{Path, PathBuf};
use std::str::FromStr;
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use anyhow::Context;
use tokio::net::TcpListener;
use tokio::sync::watch;
use tracing::level_filters::LevelFilter;
use tracing::{Level, debug, info, warn};

use nems::ingest::{self, ByteSize};
use nems::mediaserver::{LocalConfig, LocalServer, gena, ssdp};
use nems::model::{DeviceSelector, ServerId};
use nems::{Config, Controller, SleevenoteConfig, library, playlists, server, tui};

/// Parsed command-line options and `NEMS_*` environment variables.
#[derive(Debug)]
struct Cli {
    cmd: Option<Cmd>,
    host: Option<DeviceSelector>,
    bind: SocketAddr,
    media_servers: Vec<String>,
    allow_hosts: Vec<String>,
    library: Option<PathBuf>,
    no_upnp: bool,
    name: Option<String>,
    max_upload: ByteSize,
    sleevenote: SleevenoteConfig,
    no_web: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Cmd {
    /// Headless: run only the web server.
    Serve,
}

#[derive(Debug)]
enum CliAction {
    Run(Cli),
    Help(String),
    Version(String),
}

impl Cli {
    fn parse() -> Self {
        match Self::parse_from(std::env::args_os(), |k| std::env::var_os(k)) {
            Ok(CliAction::Run(cli)) => cli,
            Ok(CliAction::Help(text) | CliAction::Version(text)) => {
                print!("{text}");
                std::process::exit(0);
            }
            Err(e) => {
                eprintln!("error: {e}\n\nFor more information, try '--help'.");
                std::process::exit(2);
            }
        }
    }

    fn parse_from<I, S>(
        args: I,
        env: impl Fn(&str) -> Option<OsString>,
    ) -> Result<CliAction, String>
    where
        I: IntoIterator<Item = S>,
        S: Into<OsString>,
    {
        let mut iter = args.into_iter().map(Into::into).skip(1).peekable();

        let mut cmd: Option<Cmd> = None;
        let mut host: Option<String> = None;
        let mut bind: Option<String> = None;
        let mut media_servers: Vec<String> = Vec::new();
        let mut saw_media_server = false;
        let mut allow_hosts: Vec<String> = Vec::new();
        let mut saw_allow_host = false;
        let mut library: Option<PathBuf> = None;
        let mut no_upnp_flag = false;
        let mut name: Option<String> = None;
        let mut max_upload: Option<String> = None;
        let mut sleevenote: Option<String> = None;
        let mut no_web = false;

        while let Some(raw) = iter.next() {
            // `--flag=value` (UTF-8) or plain `--flag` / positional.
            let (flag_str, inline_val): (Option<String>, Option<OsString>) = match raw.to_str() {
                Some(s) if s.starts_with("--") => match s.split_once('=') {
                    Some((k, v)) => (Some(k.to_string()), Some(OsString::from(v))),
                    None => (Some(s.to_string()), None),
                },
                Some(s) => (Some(s.to_string()), None),
                None => (None, None),
            };

            let next_os = |flag: &str,
                           inline: Option<OsString>,
                           iter: &mut std::iter::Peekable<_>|
             -> Result<OsString, String> {
                match inline {
                    Some(v) => Ok(v),
                    None => {
                        if iter.peek().is_some_and(|next: &OsString| {
                            next.to_str().is_some_and(looks_like_flag)
                        }) {
                            return Err(format!(
                                "a value is required for '{flag}' but none was supplied"
                            ));
                        }
                        iter.next().ok_or_else(|| {
                            format!("a value is required for '{flag}' but none was supplied")
                        })
                    }
                }
            };
            let next_str = |flag: &str,
                            inline: Option<OsString>,
                            iter: &mut std::iter::Peekable<_>|
             -> Result<String, String> {
                let v = next_os(flag, inline, iter)?;
                v.into_string()
                    .map_err(|_| format!("invalid UTF-8 value for '{flag}'"))
            };
            let no_value = |flag: &str, inline: Option<OsString>| -> Result<(), String> {
                if inline.is_some() {
                    return Err(format!("unexpected value for '{flag}'"));
                }
                Ok(())
            };
            let set_once =
                |slot: &mut Option<String>, flag: &str, val: String| -> Result<(), String> {
                    if slot.is_some() {
                        return Err(format!(
                            "the argument '{flag}' cannot be used multiple times"
                        ));
                    }
                    *slot = Some(val);
                    Ok(())
                };

            match flag_str.as_deref() {
                Some("-h" | "--help") => {
                    no_value("--help", inline_val)?;
                    return Ok(CliAction::Help(help_text(cmd)));
                }
                Some("-V" | "--version") => {
                    no_value("--version", inline_val)?;
                    return Ok(CliAction::Version(format!(
                        "{} {}\n",
                        nems::NAME,
                        nems::VERSION
                    )));
                }
                Some("help") if cmd.is_none() => {
                    match iter.next().and_then(|a| a.into_string().ok()) {
                        None => return Ok(CliAction::Help(help_text(None))),
                        Some(sub) if sub == "serve" => {
                            return Ok(CliAction::Help(help_text(Some(Cmd::Serve))));
                        }
                        Some(other) => {
                            return Err(format!("unrecognized subcommand '{other}'"));
                        }
                    }
                }
                Some("serve") => {
                    if cmd.is_some() {
                        return Err("unexpected argument 'serve'".into());
                    }
                    cmd = Some(Cmd::Serve);
                }
                Some("--host") => {
                    let v = next_str("--host", inline_val, &mut iter)?;
                    set_once(&mut host, "--host", v)?;
                }
                Some("--bind") => {
                    let v = next_str("--bind", inline_val, &mut iter)?;
                    set_once(&mut bind, "--bind", v)?;
                }
                Some("--media-server") => {
                    saw_media_server = true;
                    push_csv(
                        &mut media_servers,
                        &next_str("--media-server", inline_val, &mut iter)?,
                    );
                }
                Some("--allow-host") => {
                    saw_allow_host = true;
                    push_csv(
                        &mut allow_hosts,
                        &next_str("--allow-host", inline_val, &mut iter)?,
                    );
                }
                Some("--library") => {
                    if library.is_some() {
                        return Err("the argument '--library' cannot be used multiple times".into());
                    }
                    library = Some(PathBuf::from(next_os("--library", inline_val, &mut iter)?));
                }
                Some("--no-upnp") => {
                    no_value("--no-upnp", inline_val)?;
                    no_upnp_flag = true;
                }
                Some("--name") => {
                    let v = next_str("--name", inline_val, &mut iter)?;
                    set_once(&mut name, "--name", v)?;
                }
                Some("--max-upload") => {
                    let v = next_str("--max-upload", inline_val, &mut iter)?;
                    set_once(&mut max_upload, "--max-upload", v)?;
                }
                Some("--sleevenote") => {
                    let v = if let Some(v) = inline_val {
                        v.into_string()
                            .map_err(|_| "invalid UTF-8 value for '--sleevenote'".to_string())?
                    } else if iter.peek().is_some_and(|next| {
                        next.to_str()
                            .is_some_and(|s| !looks_like_flag(s) && s != "serve")
                    }) {
                        iter.next()
                            .expect("peeked")
                            .into_string()
                            .map_err(|_| "invalid UTF-8 value for '--sleevenote'".to_string())?
                    } else {
                        "true".into()
                    };
                    set_once(&mut sleevenote, "--sleevenote", v)?;
                }
                Some("--no-web") => {
                    no_value("--no-web", inline_val)?;
                    no_web = true;
                }
                Some(other) => {
                    return Err(format!("unexpected argument '{other}'"));
                }
                None => {
                    return Err(format!("unexpected argument '{}'", raw.to_string_lossy()));
                }
            }
        }

        if no_web && cmd == Some(Cmd::Serve) {
            return Err("'--no-web' cannot be used with 'serve'".into());
        }

        let env_str = |key: &str| -> Result<Option<String>, String> {
            match env(key) {
                None => Ok(None),
                Some(v) if v.is_empty() => Ok(None),
                Some(v) => v
                    .into_string()
                    .map(Some)
                    .map_err(|_| format!("invalid UTF-8 in environment variable '{key}'")),
            }
        };

        let host_raw = match host {
            Some(v) => Some(v),
            None => env_str("NEMS_HOST")?,
        };
        let host = match host_raw {
            Some(v) => Some(
                DeviceSelector::from_str(&v)
                    .map_err(|e| format!("invalid value '{v}' for '--host': {e}"))?,
            ),
            None => None,
        };

        let bind_raw = match bind {
            Some(v) => v,
            None => env_str("NEMS_BIND")?.unwrap_or_else(|| "0.0.0.0:7373".into()),
        };
        let bind = SocketAddr::from_str(&bind_raw)
            .map_err(|e| format!("invalid value '{bind_raw}' for '--bind': {e}"))?;

        if !saw_media_server && let Some(v) = env_str("NEMS_MEDIA_SERVERS")? {
            push_csv(&mut media_servers, &v);
        }
        if !saw_allow_host && let Some(v) = env_str("NEMS_ALLOW_HOSTS")? {
            push_csv(&mut allow_hosts, &v);
        }

        let library = library.or_else(|| {
            env("NEMS_LIBRARY")
                .filter(|v| !v.is_empty())
                .map(PathBuf::from)
        });

        let no_upnp = if no_upnp_flag {
            true
        } else if let Some(v) = env_str("NEMS_NO_UPNP")? {
            parse_boolish(&v).ok_or_else(|| {
                format!(
                    "invalid value '{v}' for 'NEMS_NO_UPNP': expected true/false/1/0/yes/no/on/off"
                )
            })?
        } else {
            false
        };

        let name = match name {
            Some(v) => Some(v),
            None => env_str("NEMS_NAME")?,
        };

        let max_upload_raw = match max_upload {
            Some(v) => v,
            None => env_str("NEMS_MAX_UPLOAD")?.unwrap_or_else(|| "4GiB".into()),
        };
        let max_upload = ByteSize::from_str(&max_upload_raw)
            .map_err(|e| format!("invalid value '{max_upload_raw}' for '--max-upload': {e}"))?;

        let sleevenote_raw = match sleevenote {
            Some(v) => Some(v),
            None => env_str("NEMS_SLEEVENOTE")?,
        };
        let sleevenote = match sleevenote_raw {
            Some(v) => SleevenoteConfig::from_str(&v)
                .map_err(|e| format!("invalid value '{v}' for '--sleevenote': {e}"))?,
            None => SleevenoteConfig::Off,
        };

        Ok(CliAction::Run(Cli {
            cmd,
            host,
            bind,
            media_servers,
            allow_hosts,
            library,
            no_upnp,
            name,
            max_upload,
            sleevenote,
            no_web,
        }))
    }
}

fn looks_like_flag(s: &str) -> bool {
    s.starts_with('-') && s.len() > 1
}

fn push_csv(out: &mut Vec<String>, raw: &str) {
    for part in raw.split(',') {
        if !part.is_empty() {
            out.push(part.to_string());
        }
    }
}

/// Parse the common on/off env spellings (`1`/`true`/`yes`/`on`,
/// `0`/`false`/`no`/`off`, in any case).
fn parse_boolish(s: &str) -> Option<bool> {
    match s.trim().to_ascii_lowercase().as_str() {
        "1" | "true" | "t" | "yes" | "y" | "on" => Some(true),
        "0" | "false" | "f" | "no" | "n" | "off" => Some(false),
        _ => None,
    }
}

fn help_text(cmd: Option<Cmd>) -> String {
    let name = nems::NAME;
    match cmd {
        Some(Cmd::Serve) => format!(
            concat!(
                "Headless: run only the web server.\n\n",
                "Usage: {name} serve [OPTIONS]\n\n",
                "Options:\n",
                "  --host <HOST>             WiiM address (ip, ip:port) or device name [env: NEMS_HOST]\n",
                "  --bind <BIND>             Web UI and API address [env: NEMS_BIND] [default: 0.0.0.0:7373]\n",
                "  --media-server <URL>      Extra DLNA description URL (repeatable) [env: NEMS_MEDIA_SERVERS]\n",
                "  --allow-host <HOST>       Extra allowed Host header (repeatable) [env: NEMS_ALLOW_HOSTS]\n",
                "  --library <PATH>          Music library directory [env: NEMS_LIBRARY]\n",
                "  --no-upnp                 Don't advertise the library by SSDP [env: NEMS_NO_UPNP]\n",
                "  --name <NAME>             Library name on the LAN [env: NEMS_NAME]\n",
                "  --max-upload <SIZE>       Largest upload accepted [env: NEMS_MAX_UPLOAD] [default: 4GiB]\n",
                "  --sleevenote [VALUE]      Enable Sleevenote sync: true or ip[:port] [env: NEMS_SLEEVENOTE]\n",
                "  -h, --help                Print help\n",
            ),
            name = name
        ),
        None => format!(
            concat!(
                "Control a WiiM streamer and browse DLNA libraries, from the terminal and the browser.\n\n",
                "Usage: {name} [OPTIONS] [COMMAND]\n\n",
                "Commands:\n",
                "  serve                     Headless: run only the web server\n\n",
                "Options:\n",
                "  --host <HOST>             WiiM address (ip, ip:port) or device name [env: NEMS_HOST]\n",
                "  --bind <BIND>             Web UI and API address [env: NEMS_BIND] [default: 0.0.0.0:7373]\n",
                "  --media-server <URL>      Extra DLNA description URL (repeatable) [env: NEMS_MEDIA_SERVERS]\n",
                "  --allow-host <HOST>       Extra allowed Host header (repeatable) [env: NEMS_ALLOW_HOSTS]\n",
                "  --library <PATH>          Music library directory [env: NEMS_LIBRARY]\n",
                "  --no-upnp                 Don't advertise the library by SSDP [env: NEMS_NO_UPNP]\n",
                "  --name <NAME>             Library name on the LAN [env: NEMS_NAME]\n",
                "  --max-upload <SIZE>       Largest upload accepted [env: NEMS_MAX_UPLOAD] [default: 4GiB]\n",
                "  --sleevenote [VALUE]      Enable Sleevenote sync: true or ip[:port] [env: NEMS_SLEEVENOTE]\n",
                "  --no-web                  Terminal UI only: don't start the web server or library\n",
                "  -h, --help                Print help\n",
                "  -V, --version             Print version\n",
            ),
            name = name
        ),
    }
}

/// How long exit waits for blocking work still running (a rescan or an
/// upload being unpacked, both asked to stop) before leaving it behind.
/// An album is never left half placed: placing is a few renames, and
/// whatever a cut-off upload displaced is put back at the next start.
const BLOCKING_GRACE: Duration = Duration::from_secs(2);

fn main() -> anyhow::Result<()> {
    let cli = Cli::parse();
    // By hand rather than #[tokio::main], for the shutdown timeout:
    // dropping a runtime waits for every spawn_blocking task, however long.
    let rt = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .context("can't start the async runtime")?;
    let result = rt.block_on(run(cli));
    rt.shutdown_timeout(BLOCKING_GRACE);
    result
}

async fn run(cli: Cli) -> anyhow::Result<()> {
    let headless = match cli.cmd {
        Some(Cmd::Serve) => true,
        None => false,
    };

    if headless {
        init_logging_stderr();
    } else {
        // The TUI owns the terminal: anything printed would tear it.
        init_logging_file();
    }

    let listener = if headless || !cli.no_web {
        let l = TcpListener::bind(cli.bind)
            .await
            .with_context(|| format!("can't listen on {}", cli.bind))?;
        Some(l)
    } else {
        None
    };
    let web_url = listener
        .as_ref()
        .and_then(|l| l.local_addr().ok())
        .map(web_url);

    let hosts = server::AllowedHosts::new(cli.allow_hosts);
    // The library lives on the web port: no web server, no library.
    let local = match (&listener, library_dir(cli.library)) {
        (Some(l), Some(dir)) => {
            let port = l.local_addr()?.port();
            let bind_ip = Some(cli.bind.ip()).filter(|ip| !ip.is_unspecified());
            let name = cli.name.unwrap_or_else(|| {
                let host = server::machine_hostname().unwrap_or_else(|| "this box".into());
                format!("{} on {host}", nems::NAME)
            });
            let udn = local_udn(state_dir().as_deref(), &dir);
            Some(start_library(LocalConfig {
                dir,
                udn,
                name,
                http_port: port,
                bind_ip,
                max_upload: cli.max_upload.0,
            }))
        }
        (Some(_), None) => {
            warn!(
                "no library: set --library or NEMS_LIBRARY (no $XDG_DATA_HOME or $HOME to default to)"
            );
            None
        }
        (None, Some(_) | None) => None,
    };
    let ctrl = Controller::start(Config {
        host: cli.host,
        media_servers: cli.media_servers,
        web_url: web_url.clone(),
        state_file: state_dir().map(|d| d.join("state.json")),
        local: local.clone(),
        sleevenote: cli.sleevenote,
        ..Config::default()
    });

    // One stop for everyone: the web server, and SSDP's byebye.
    let (stop_tx, stop_rx) = watch::channel(false);
    let advertiser = match &local {
        Some(l) if !cli.no_upnp => advertise(l, cli.bind.ip(), stopped(stop_rx.clone())),
        Some(_) | None => None,
    };

    let result = match listener {
        Some(listener) if headless => {
            info!(
                "{} {} serving on {}",
                nems::NAME,
                nems::VERSION,
                web_url.as_deref().unwrap_or("?")
            );
            let stopping = local.clone();
            tokio::spawn(async move {
                shutdown_signal().await;
                let _ = stop_tx.send(true);
                stop_library(stopping.as_deref());
            });
            let rx = stop_rx.clone();
            // Graceful, but not forever: an open event stream or a renderer
            // mid-track would hold the shutdown until it was done.
            tokio::select! {
                r = server::serve(listener, ctrl, hosts, stopped(stop_rx)) => r.map_err(Into::into),
                () = async { stopped(rx).await; tokio::time::sleep(Duration::from_secs(3)).await } => Ok(()),
            }
        }
        listener => {
            if let Some(listener) = listener {
                let ctrl = ctrl.clone();
                let stop = stopped(stop_rx);
                tokio::spawn(async move {
                    if let Err(e) = server::serve(listener, ctrl, hosts, stop).await {
                        tracing::error!("web server stopped: {e:#}");
                    }
                });
            }
            let r = tui::run(ctrl).await;
            let _ = stop_tx.send(true);
            stop_library(local.as_deref());
            r
        }
    };
    if let Some(handle) = advertiser {
        // Let the byebye go out.
        let _ = tokio::time::timeout(Duration::from_secs(2), handle).await;
    }
    result
}

/// Ask a rescan or upload still running to stop where it safely can.
fn stop_library(local: Option<&LocalServer>) {
    if let Some(local) = local {
        local.library.stop();
    }
}

/// Resolves once `rx` says stop.
async fn stopped(mut rx: watch::Receiver<bool>) {
    let _ = rx.wait_for(|stop| *stop).await;
}

/// `--library`, else `<data dir>/library`.
fn library_dir(flag: Option<PathBuf>) -> Option<PathBuf> {
    flag.filter(|d| !d.as_os_str().is_empty())
        .or_else(|| data_dir().map(|d| d.join("library")))
}

/// `$XDG_DATA_HOME/nems` (or `~/.local/share/nems`): what the library
/// defaults to living in.
fn data_dir() -> Option<PathBuf> {
    std::env::var_os("XDG_DATA_HOME")
        .filter(|d| !d.is_empty())
        .map(PathBuf::from)
        .or_else(|| {
            std::env::var_os("HOME")
                .filter(|h| !h.is_empty())
                .map(|h| PathBuf::from(h).join(".local/share"))
        })
        .map(|d| d.join(nems::NAME))
}

/// The library's UDN: made once and kept in the state dir, so control
/// points know it's the same server across restarts. Without a writable
/// state dir, one derived from this host and library (stable, if less
/// certainly unique).
fn local_udn(state: Option<&Path>, library: &Path) -> ServerId {
    let derived = || {
        let seed = format!(
            "{}\0{}",
            server::machine_hostname().unwrap_or_default(),
            library.display()
        );
        let mut h: u128 = 0x6c62_272e_07bb_0142_62b8_2175_6295_c58d;
        for b in seed.bytes() {
            h ^= u128::from(b);
            h = h.wrapping_mul(0x0000_0000_0100_0000_0000_0000_0000_013B);
        }
        h
    };
    let Some(dir) = state else {
        return ServerId(format!("uuid:{}", library::uuid_string(derived())));
    };
    let path = dir.join("udn");
    if let Some(udn) = std::fs::read_to_string(&path)
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| s.starts_with("uuid:") && s.len() > 5)
    {
        return ServerId(udn);
    }
    let udn = format!("uuid:{}", library::uuid_string(library::random_u128()));
    let saved =
        std::fs::create_dir_all(dir).and_then(|()| std::fs::write(&path, format!("{udn}\n")));
    match saved {
        Ok(()) => ServerId(udn),
        Err(e) => {
            warn!(
                "can't keep the library's UDN in {}: {e}; using one derived from this host",
                path.display()
            );
            ServerId(format!("uuid:{}", library::uuid_string(derived())))
        }
    }
}

/// Open the library: check it can be written (else say how to fix that,
/// and serve it read-only), clear what crashed uploads left, load its
/// playlists and scan it off the runtime, and event its changes.
fn start_library(cfg: LocalConfig) -> Arc<LocalServer> {
    let local = Arc::new(LocalServer::new(cfg));
    let lib = &local.library;
    match lib.check_writable() {
        Ok(()) => ingest::clean_incoming(lib),
        Err(e) => warn!("{}", ingest::read_only_message(lib.dir(), &e)),
    }
    info!(
        "library {} served as {:?} ({})",
        lib.dir().display(),
        local.name,
        local.udn
    );
    let scan = local.clone();
    tokio::task::spawn_blocking(move || {
        // Playlists first, so they list while a big library scans (their
        // entries resolve as the index arrives). A read-only library has
        // none, and has said so above.
        let db = scan.library.dir().join(library::METADATA_DB);
        match playlists::load(&scan.library) {
            Ok(playlists::Load::Loaded { playlists }) => {
                info!("playlists {}: {playlists}", db.display());
            }
            Ok(playlists::Load::ReadOnly | playlists::Load::NoDatabase) => {}
            // Said why at warn already.
            Err(playlists::PlaylistError::Unavailable(_)) => {}
            Err(e) => warn!("playlists {}: {}", db.display(), e.message()),
        }
        let report = scan.library.rescan();
        library::log_scan(scan.library.dir(), &report);
    });
    tokio::spawn(gena::run(local.clone()));
    local
}

/// Start the SSDP advertiser, unless `--bind` names an address no one else
/// can reach.
fn advertise(
    local: &Arc<LocalServer>,
    bind: IpAddr,
    stop: impl Future<Output = ()> + Send + 'static,
) -> Option<tokio::task::JoinHandle<()>> {
    let bind_ip = match bind {
        IpAddr::V4(v4) if v4.is_unspecified() => None,
        IpAddr::V4(v4) if v4.is_loopback() => {
            info!("bound to {v4}: not advertising the library on the LAN");
            return None;
        }
        IpAddr::V4(v4) => Some(v4),
        // `[::]` serves IPv4 too on a dual-stack box.
        IpAddr::V6(v6) if v6.is_unspecified() => None,
        IpAddr::V6(v6) => {
            info!("bound to {v6}: SSDP here is IPv4 only, so not advertising");
            return None;
        }
    };
    let advert = ssdp::Advert {
        udn: local.udn.0.clone(),
        http_port: local.http_port,
        bind_ip,
        max_age: 1800,
        ssdp_port: 1900,
    };
    Some(tokio::spawn(async move {
        // run() has said why at warn already.
        if let Err(e) = ssdp::run(advert, stop).await {
            debug!("not advertising: {e}");
        }
    }))
}

/// Target/level filter parsed from `RUST_LOG` (same directive syntax as
/// `env_logger`/`tracing-subscriber` for target prefixes, without regexes).
#[derive(Debug, Clone)]
struct LogFilter {
    default: LevelFilter,
    /// Sorted longest target prefix first so the most specific rule wins.
    rules: Vec<(String, LevelFilter)>,
    max: LevelFilter,
}

impl LogFilter {
    fn from_env() -> Self {
        match std::env::var("RUST_LOG") {
            Ok(spec) if !spec.trim().is_empty() => Self::parse(&spec),
            _ => Self::parse(&format!("warn,{}=info", nems::NAME.replace('-', "_"))),
        }
    }

    fn parse(spec: &str) -> Self {
        let mut default = LevelFilter::OFF;
        let mut rules: Vec<(String, LevelFilter)> = Vec::new();
        for part in spec.split(',') {
            let part = part.trim();
            if part.is_empty() {
                continue;
            }
            if let Some((target, lvl)) = part.split_once('=') {
                let target = target.trim();
                if let Some(level) = parse_level_filter(lvl.trim()) {
                    if target.is_empty() {
                        default = level;
                    } else if let Some(existing) = rules.iter_mut().find(|(t, _)| t == target) {
                        existing.1 = level;
                    } else {
                        rules.push((target.to_string(), level));
                    }
                }
            } else if let Some(level) = parse_level_filter(part) {
                default = level;
            } else if let Some(existing) = rules.iter_mut().find(|(t, _)| t == part) {
                existing.1 = LevelFilter::TRACE;
            } else {
                rules.push((part.to_string(), LevelFilter::TRACE));
            }
        }
        rules.sort_by_key(|a| std::cmp::Reverse(a.0.len()));
        let max = rules
            .iter()
            .map(|(_, l)| *l)
            .fold(default, LevelFilter::max);
        Self {
            default,
            rules,
            max,
        }
    }

    fn allows(&self, target: &str, level: Level) -> bool {
        let limit = self
            .rules
            .iter()
            .find(|(prefix, _)| {
                target == prefix
                    || target
                        .strip_prefix(prefix.as_str())
                        .is_some_and(|rest| rest.starts_with("::"))
            })
            .map_or(self.default, |(_, l)| *l);
        level <= limit
    }
}

fn parse_level_filter(s: &str) -> Option<LevelFilter> {
    match s.to_ascii_lowercase().as_str() {
        "off" => Some(LevelFilter::OFF),
        "error" => Some(LevelFilter::ERROR),
        "warn" => Some(LevelFilter::WARN),
        "info" => Some(LevelFilter::INFO),
        "debug" => Some(LevelFilter::DEBUG),
        "trace" => Some(LevelFilter::TRACE),
        _ => None,
    }
}

enum LogSink {
    Stderr,
    File(Mutex<std::fs::File>),
}

/// Minimal `tracing::Subscriber` and `log::Log` sink for flat events
/// (nems uses no spans).
struct LogSubscriber {
    filter: LogFilter,
    sink: LogSink,
    ansi: bool,
}

impl LogSubscriber {
    fn install(sink: LogSink, ansi: bool) {
        let filter = LogFilter::from_env();
        let max_log = match filter.max {
            LevelFilter::OFF => log::LevelFilter::Off,
            LevelFilter::ERROR => log::LevelFilter::Error,
            LevelFilter::WARN => log::LevelFilter::Warn,
            LevelFilter::INFO => log::LevelFilter::Info,
            LevelFilter::DEBUG => log::LevelFilter::Debug,
            LevelFilter::TRACE => log::LevelFilter::Trace,
        };
        let sub = Arc::new(Self { filter, sink, ansi });
        let _ = tracing::subscriber::set_global_default(sub.clone());
        if log::set_logger(Box::leak(Box::new(LogBridge(sub)))).is_ok() {
            log::set_max_level(max_log);
        }
    }

    fn write_record(&self, level: Level, target: &str, message: &str, extra: &str) {
        let ts = utc_timestamp(SystemTime::now());
        let mut line = String::with_capacity(128);
        if self.ansi {
            let color = match level {
                Level::ERROR => "\x1b[31m",
                Level::WARN => "\x1b[33m",
                Level::INFO => "\x1b[32m",
                Level::DEBUG => "\x1b[34m",
                Level::TRACE => "\x1b[35m",
            };
            let _ = write!(
                line,
                "\x1b[2m{ts}\x1b[0m {color}{level:>5}\x1b[0m \x1b[2m{target}:\x1b[0m"
            );
        } else {
            let _ = write!(line, "{ts} {level:>5} {target}:");
        }
        if !message.is_empty() {
            line.push(' ');
            line.push_str(message);
        }
        if !extra.is_empty() {
            line.push_str(extra);
        }
        line.push('\n');

        match &self.sink {
            LogSink::Stderr => {
                let mut err = std::io::stderr().lock();
                let _ = err.write_all(line.as_bytes());
            }
            LogSink::File(file) => {
                if let Ok(mut f) = file.lock() {
                    let _ = f.write_all(line.as_bytes());
                }
            }
        }
    }
}

struct LogBridge(Arc<LogSubscriber>);

fn log_to_tracing_level(level: log::Level) -> Level {
    match level {
        log::Level::Error => Level::ERROR,
        log::Level::Warn => Level::WARN,
        log::Level::Info => Level::INFO,
        log::Level::Debug => Level::DEBUG,
        log::Level::Trace => Level::TRACE,
    }
}

impl log::Log for LogBridge {
    fn enabled(&self, metadata: &log::Metadata<'_>) -> bool {
        self.0
            .filter
            .allows(metadata.target(), log_to_tracing_level(metadata.level()))
    }

    fn log(&self, record: &log::Record<'_>) {
        let level = log_to_tracing_level(record.level());
        if !self.0.filter.allows(record.target(), level) {
            return;
        }
        let msg = record.args().to_string();
        self.0.write_record(level, record.target(), &msg, "");
    }

    fn flush(&self) {
        match &self.0.sink {
            LogSink::Stderr => {
                let _ = std::io::stderr().flush();
            }
            LogSink::File(file) => {
                if let Ok(mut f) = file.lock() {
                    let _ = f.flush();
                }
            }
        }
    }
}

impl tracing::Subscriber for LogSubscriber {
    fn enabled(&self, metadata: &tracing::Metadata<'_>) -> bool {
        self.filter.allows(metadata.target(), *metadata.level())
    }

    fn max_level_hint(&self) -> Option<LevelFilter> {
        Some(self.filter.max)
    }

    fn new_span(&self, _span: &tracing::span::Attributes<'_>) -> tracing::span::Id {
        tracing::span::Id::from_u64(1)
    }

    fn record(&self, _span: &tracing::span::Id, _values: &tracing::span::Record<'_>) {}

    fn record_follows_from(&self, _span: &tracing::span::Id, _follows: &tracing::span::Id) {}

    fn event(&self, event: &tracing::Event<'_>) {
        let meta = event.metadata();
        if !self.filter.allows(meta.target(), *meta.level()) {
            return;
        }
        let mut fields = FieldFormatter::default();
        event.record(&mut fields);
        self.write_record(*meta.level(), meta.target(), &fields.message, &fields.extra);
    }

    fn enter(&self, _span: &tracing::span::Id) {}

    fn exit(&self, _span: &tracing::span::Id) {}
}

#[derive(Default)]
struct FieldFormatter {
    message: String,
    extra: String,
}

impl tracing::field::Visit for FieldFormatter {
    fn record_debug(&mut self, field: &tracing::field::Field, value: &dyn std::fmt::Debug) {
        if field.name() == "message" {
            let _ = write!(self.message, "{value:?}");
        } else {
            let _ = write!(self.extra, " {}={value:?}", field.name());
        }
    }

    fn record_str(&mut self, field: &tracing::field::Field, value: &str) {
        if field.name() == "message" {
            self.message.push_str(value);
        } else {
            // Quote and escape structured string fields so device-supplied
            // newlines or control characters cannot forge log lines.
            let _ = write!(self.extra, " {}={value:?}", field.name());
        }
    }

    fn record_error(
        &mut self,
        field: &tracing::field::Field,
        value: &(dyn std::error::Error + 'static),
    ) {
        if field.name() == "message" {
            let _ = write!(self.message, "{value}");
        } else {
            let _ = write!(self.extra, " {}={value}", field.name());
        }
    }
}

/// Format `now` as `YYYY-MM-DDTHH:MM:SS.mmmZ` without pulling in a date crate.
fn utc_timestamp(now: SystemTime) -> String {
    let dur = now.duration_since(UNIX_EPOCH).unwrap_or_default();
    let secs = dur.as_secs();
    let millis = dur.subsec_millis();
    let days = (secs / 86_400) as i64;
    let sod = secs % 86_400;
    let (year, month, day) = civil_from_days(days);
    format!(
        "{year:04}-{month:02}-{day:02}T{:02}:{:02}:{:02}.{millis:03}Z",
        sod / 3600,
        (sod % 3600) / 60,
        sod % 60
    )
}

/// Howard Hinnant's civil-from-days algorithm (days since 1970-01-01 → Y-M-D).
fn civil_from_days(days: i64) -> (i64, u32, u32) {
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097) as u64;
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146_096) / 365;
    let y = yoe as i64 + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = if m <= 2 { y + 1 } else { y };
    (y, m as u32, d as u32)
}

fn init_logging_stderr() {
    use std::io::IsTerminal;
    // Colour only for a person watching: under systemd/journald or `2> file`
    // the escape codes end up as literal noise in the log.
    LogSubscriber::install(LogSink::Stderr, std::io::stderr().is_terminal());
}

/// `$XDG_STATE_HOME/nems` (or `~/.local/state/nems`): the log in TUI
/// mode, and the last-selected device.
fn state_dir() -> Option<PathBuf> {
    std::env::var_os("XDG_STATE_HOME")
        .filter(|d| !d.is_empty())
        .map(PathBuf::from)
        .or_else(|| std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".local/state")))
        .map(|d| d.join(nems::NAME))
}

/// Log to `<state dir>/<name>.log`. If it can't be opened, log nowhere rather
/// than onto the TUI.
fn init_logging_file() {
    let Some(dir) = state_dir() else {
        return;
    };
    let file = std::fs::create_dir_all(&dir).and_then(|_| {
        std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(dir.join(format!("{}.log", nems::NAME)))
    });
    if let Ok(file) = file {
        LogSubscriber::install(LogSink::File(Mutex::new(file)), false);
    }
}

/// The URL a phone on the LAN would use. For a wildcard bind, that's this
/// host's LAN address: the source address the kernel would pick for the
/// SSDP multicast group (a UDP `connect` sends nothing).
fn web_url(addr: SocketAddr) -> String {
    let ip = if addr.ip().is_unspecified() {
        UdpSocket::bind((Ipv4Addr::UNSPECIFIED, 0))
            .and_then(|s| {
                s.connect((Ipv4Addr::new(239, 255, 255, 250), 1900))?;
                s.local_addr()
            })
            .map(|a| a.ip())
            .unwrap_or(IpAddr::V4(Ipv4Addr::LOCALHOST))
    } else {
        addr.ip()
    };
    format!("http://{}", SocketAddr::new(ip, addr.port()))
}

async fn shutdown_signal() {
    let ctrl_c = async {
        let _ = tokio::signal::ctrl_c().await;
    };
    #[cfg(unix)]
    let term = async {
        match tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate()) {
            Ok(mut s) => {
                s.recv().await;
            }
            Err(_) => std::future::pending().await,
        }
    };
    #[cfg(not(unix))]
    let term = std::future::pending::<()>();
    tokio::select! {
        _ = ctrl_c => {}
        _ = term => {}
    }
    info!("shutting down");
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Set in the child [`bool_env_vars_take_1_and_0`] runs.
    const CHILD: &str = "NEMS_TEST_PARSE_CHILD";

    /// `NEMS_NO_UPNP=1` used to stop nems from starting at all (clap's
    /// plain bool parser wants `true`): a restart loop under systemd. Each
    /// spelling is tried in a child process, since setting an env var in
    /// the threaded test harness is unsound.
    #[test]
    fn bool_env_vars_take_1_and_0() {
        let me = std::env::current_exe().expect("the test binary");
        for (v, want) in [
            ("1", true),
            ("true", true),
            ("yes", true),
            ("on", true),
            ("0", false),
            ("false", false),
            ("no", false),
            ("off", false),
        ] {
            let out = std::process::Command::new(&me)
                .args(["--exact", "tests::parse_in_child", "--nocapture"])
                .env_clear()
                .env(CHILD, "1")
                .env("NEMS_NO_UPNP", v)
                .output()
                .expect("run the child");
            let stdout = String::from_utf8_lossy(&out.stdout);
            assert!(
                out.status.success(),
                "NEMS_NO_UPNP={v}: {stdout}{}",
                String::from_utf8_lossy(&out.stderr)
            );
            assert!(
                stdout.contains(&format!("no_upnp={want}")),
                "NEMS_NO_UPNP={v}: {stdout}"
            );
        }
    }

    /// A scratch directory under the system temp dir, removed on drop.
    struct Scratch(PathBuf);

    impl Scratch {
        fn new(tag: &str) -> Self {
            let dir = std::env::temp_dir().join(format!(
                "nems-main-{tag}-{}-{:x}",
                std::process::id(),
                library::random_u128() as u64
            ));
            std::fs::create_dir_all(&dir).unwrap();
            Self(dir)
        }
    }

    impl Drop for Scratch {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn the_udn_is_made_once_and_kept_in_the_state_dir() {
        let tmp = Scratch::new("udn-kept");
        let state = tmp.0.join("state");
        let lib = tmp.0.join("library");
        let first = local_udn(Some(&state), &lib);
        assert!(
            first.0.starts_with("uuid:") && first.0.len() > 5,
            "{first:?}"
        );
        assert_eq!(local_udn(Some(&state), &lib), first);
        assert_eq!(
            std::fs::read_to_string(state.join("udn")).unwrap(),
            format!("{}\n", first.0)
        );
    }

    #[test]
    fn a_damaged_udn_file_is_replaced_and_the_replacement_is_kept() {
        for (tag, junk) in [("garbage", "not a udn at all"), ("bare", "uuid:\n")] {
            let tmp = Scratch::new(tag);
            let lib = tmp.0.join("library");
            std::fs::write(tmp.0.join("udn"), junk).unwrap();
            let made = local_udn(Some(&tmp.0), &lib);
            assert!(
                made.0.starts_with("uuid:") && made.0.len() > 5,
                "{tag}: {made:?}"
            );
            assert_eq!(
                std::fs::read_to_string(tmp.0.join("udn")).unwrap(),
                format!("{}\n", made.0),
                "{tag}"
            );
            assert_eq!(local_udn(Some(&tmp.0), &lib), made, "{tag}");
        }
    }

    #[test]
    fn an_unwritable_state_dir_falls_back_to_a_stable_derived_udn() {
        let tmp = Scratch::new("udn-unwritable");
        // A regular file where a directory is needed fails for root too.
        let file = tmp.0.join("file");
        std::fs::write(&file, "x").unwrap();
        let state = file.join("state");
        let lib = tmp.0.join("library");
        let derived = local_udn(None, &lib);
        let a = local_udn(Some(&state), &lib);
        assert_eq!(a, local_udn(Some(&state), &lib));
        assert_eq!(a, derived);
        assert!(!state.exists());
    }

    #[test]
    fn without_a_state_dir_the_udn_is_derived_from_the_library_path() {
        let a = local_udn(None, Path::new("/music/a"));
        assert!(a.0.starts_with("uuid:"), "{a:?}");
        assert_eq!(a, local_udn(None, Path::new("/music/a")));
        assert_ne!(a, local_udn(None, Path::new("/music/b")));
    }

    #[test]
    fn the_web_url_brackets_an_ipv6_host_and_not_an_ipv4_one() {
        let url = |a: &str| web_url(a.parse().unwrap());
        assert_eq!(url("192.168.1.5:7373"), "http://192.168.1.5:7373");
        assert_eq!(url("[fe80::1]:7373"), "http://[fe80::1]:7373");
        assert_eq!(url("[2001:db8::7]:80"), "http://[2001:db8::7]:80");
        // A scope names an interface on this host, not an address a phone
        // can use, so it is left out.
        assert_eq!(url("[fe80::1%2]:7373"), "http://[fe80::1]:7373");
    }

    /// The child's half: parse a command line as nems would, and say what
    /// came of the env.
    #[test]
    fn parse_in_child() {
        if std::env::var_os(CHILD).is_none() {
            return;
        }
        let CliAction::Run(cli) = Cli::parse_from(["nems", "serve"], |k| std::env::var_os(k))
            .unwrap_or_else(|e| panic!("{e}"))
        else {
            panic!("expected CliAction::Run");
        };
        println!("no_upnp={}", cli.no_upnp);
    }

    fn parse_cli(args: &[&str], env: &[(&str, &str)]) -> Result<CliAction, String> {
        Cli::parse_from(args.iter().copied(), |k| {
            env.iter()
                .find(|(ek, _)| *ek == k)
                .map(|(_, v)| OsString::from(v))
        })
    }

    #[test]
    fn cli_parses_flags_env_and_subcommand_in_either_order() {
        let CliAction::Run(cli) = parse_cli(
            &[
                "nems",
                "--host",
                "bedroom",
                "serve",
                "--bind=127.0.0.1:8080",
                "--media-server",
                "http://a/1,http://a/2",
                "--allow-host",
                "music.lan",
                "--allow-host=box.lan",
                "--library",
                "/srv/music",
                "--no-upnp",
                "--name",
                "house",
                "--max-upload",
                "500M",
                "--sleevenote",
                "10.0.0.42:8080",
            ],
            &[
                ("NEMS_HOST", "ignored"),
                ("NEMS_ALLOW_HOSTS", "ignored.lan"),
            ],
        )
        .unwrap() else {
            panic!("expected Run");
        };
        assert_eq!(cli.cmd, Some(Cmd::Serve));
        assert_eq!(cli.host, Some(DeviceSelector::from_str("bedroom").unwrap()));
        assert_eq!(cli.bind, "127.0.0.1:8080".parse::<SocketAddr>().unwrap());
        assert_eq!(cli.media_servers, vec!["http://a/1", "http://a/2"]);
        assert_eq!(cli.allow_hosts, vec!["music.lan", "box.lan"]);
        assert_eq!(cli.library, Some(PathBuf::from("/srv/music")));
        assert!(cli.no_upnp);
        assert_eq!(cli.name.as_deref(), Some("house"));
        assert_eq!(cli.max_upload, ByteSize::from_str("500M").unwrap());
        assert_eq!(
            cli.sleevenote,
            SleevenoteConfig::from_str("10.0.0.42:8080").unwrap()
        );
        assert!(!cli.no_web);
    }

    #[test]
    fn cli_sleevenote_optional_value_and_env_fallbacks() {
        // Bare `--sleevenote` before `serve` does not swallow the subcommand.
        let CliAction::Run(cli) = parse_cli(&["nems", "--sleevenote", "serve"], &[]).unwrap()
        else {
            panic!("expected Run");
        };
        assert_eq!(cli.cmd, Some(Cmd::Serve));
        assert_eq!(cli.sleevenote, SleevenoteConfig::from_str("true").unwrap());

        // Env vars populate defaults when flags are omitted.
        let CliAction::Run(cli) = parse_cli(
            &["nems"],
            &[
                ("NEMS_ALLOW_HOSTS", "a.lan,b.lan"),
                ("NEMS_SLEEVENOTE", "1"),
                ("NEMS_NO_UPNP", "yes"),
            ],
        )
        .unwrap() else {
            panic!("expected Run");
        };
        assert_eq!(cli.allow_hosts, vec!["a.lan", "b.lan"]);
        assert_eq!(cli.sleevenote, SleevenoteConfig::from_str("true").unwrap());
        assert!(cli.no_upnp);

        // `--no-web` is rejected on `serve`.
        assert!(parse_cli(&["nems", "serve", "--no-web"], &[]).is_err());
        assert!(parse_cli(&["nems", "--no-web", "serve"], &[]).is_err());
        assert!(parse_cli(&["nems", "--bogus"], &[]).is_err());
        assert!(parse_cli(&["nems"], &[("NEMS_NO_UPNP", "maybe")]).is_err());

        assert!(matches!(
            parse_cli(&["nems", "--help"], &[]).unwrap(),
            CliAction::Help(_)
        ));
        assert!(matches!(
            parse_cli(&["nems", "-V"], &[]).unwrap(),
            CliAction::Version(v) if v.starts_with(nems::NAME)
        ));
    }

    #[test]
    fn cli_rejects_missing_values_before_flags_and_repeated_scalars() {
        for flag in [
            "--host",
            "--bind",
            "--media-server",
            "--allow-host",
            "--library",
            "--name",
            "--max-upload",
        ] {
            let err = parse_cli(&["nems", flag, "--no-web"], &[]).unwrap_err();
            assert!(
                err.contains("a value is required"),
                "{flag} before --no-web: {err}"
            );
            let err = parse_cli(&["nems", flag, "-h"], &[]).unwrap_err();
            assert!(
                err.contains("a value is required"),
                "{flag} before -h: {err}"
            );
        }

        // Inline `--flag=--val` remains the explicit escape hatch for values starting with `-`.
        let CliAction::Run(cli) = parse_cli(&["nems", "--library=--weird"], &[]).unwrap() else {
            panic!("expected Run");
        };
        assert_eq!(cli.library, Some(PathBuf::from("--weird")));

        // Repeated scalar options are rejected instead of silently overwriting.
        for args in [
            &["nems", "--host", "a", "--host", "b"][..],
            &["nems", "--bind", "127.0.0.1:1", "--bind", "127.0.0.1:2"][..],
            &["nems", "--library", "/a", "--library", "/b"][..],
            &["nems", "--name", "a", "--name", "b"][..],
            &["nems", "--max-upload", "1M", "--max-upload", "2M"][..],
            &["nems", "--sleevenote", "true", "--sleevenote", "false"][..],
        ] {
            let err = parse_cli(args, &[]).unwrap_err();
            assert!(
                err.contains("cannot be used multiple times"),
                "{args:?}: {err}"
            );
        }

        // Help routing: `--help serve` and `help` show root help; `serve --help` and `help serve` show serve help.
        let CliAction::Help(root) = parse_cli(&["nems", "--help", "serve"], &[]).unwrap() else {
            panic!("expected Help");
        };
        assert!(root.contains("Commands:"));
        let CliAction::Help(root2) = parse_cli(&["nems", "help"], &[]).unwrap() else {
            panic!("expected Help");
        };
        assert_eq!(root, root2);
        let CliAction::Help(serve_h) = parse_cli(&["nems", "serve", "--help"], &[]).unwrap() else {
            panic!("expected Help");
        };
        assert!(serve_h.contains("Usage: nems serve"));
        let CliAction::Help(serve_h2) = parse_cli(&["nems", "help", "serve"], &[]).unwrap() else {
            panic!("expected Help");
        };
        assert_eq!(serve_h, serve_h2);
    }

    #[test]
    fn log_filter_applies_most_specific_target_prefix() {
        let f = LogFilter::parse("warn,nems=info,nems::upnp=debug,nems::upnp::ssdp=off");
        assert!(f.allows("hyper", Level::WARN));
        assert!(!f.allows("hyper", Level::INFO));
        assert!(f.allows("nems", Level::INFO));
        assert!(f.allows("nems::server", Level::INFO));
        assert!(!f.allows("nems::server", Level::DEBUG));
        // `nems_other` is not a module under `nems`.
        assert!(!f.allows("nems_other", Level::INFO));
        assert!(f.allows("nems::upnp", Level::DEBUG));
        assert!(f.allows("nems::upnp::soap", Level::DEBUG));
        assert!(!f.allows("nems::upnp::ssdp", Level::ERROR));
        assert_eq!(f.max, LevelFilter::DEBUG);

        // Target-only directives leave unmatched targets off (matching EnvFilter).
        let targeted = LogFilter::parse("nems=debug");
        assert!(targeted.allows("nems::server", Level::DEBUG));
        assert!(!targeted.allows("hyper", Level::ERROR));
    }

    #[test]
    fn utc_timestamp_formats_known_epochs() {
        assert_eq!(utc_timestamp(UNIX_EPOCH), "1970-01-01T00:00:00.000Z");
        // 2026-12-18T18:40:42.123Z = 1_797_619_242.123 s
        let t = UNIX_EPOCH + Duration::new(1_797_619_242, 123_000_000);
        assert_eq!(utc_timestamp(t), "2026-12-18T18:40:42.123Z");
    }
}
