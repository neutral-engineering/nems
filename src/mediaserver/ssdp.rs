//! The SSDP half of our MediaServer: answer M-SEARCH and announce ourselves
//! with NOTIFY, in UDA 1.0 as MiniDLNA speaks it, so control points (a
//! WiiM, BubbleUPnP, our own `upnp::ssdp_search`) find [`DESCRIPTION_PATH`].
//!
//! One socket on `0.0.0.0:1900`, shared (SO_REUSEADDR + SO_REUSEPORT) with
//! whatever other SSDP stack is on the box and joined to the group on every
//! running IPv4 interface. Answers go unicast from it, saying the address
//! the asker reaches us on. NOTIFYs go out of each interface from a socket
//! bound to its address, each with a LOCATION on that interface.

use std::collections::BTreeMap;
use std::hash::BuildHasher;
use std::io;
use std::net::{Ipv4Addr, SocketAddr, SocketAddrV4};
use std::pin::pin;
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use socket2::{Domain, Protocol, SockRef, Socket, Type};
use tokio::net::UdpSocket;
use tokio::task::JoinSet;
use tokio::time::{Instant, MissedTickBehavior};

/// Where the device description is served, relative to the HTTP port.
pub const DESCRIPTION_PATH: &str = "/upnp/device.xml";
/// The device type we advertise is the one `upnp::ssdp_search` looks for.
pub use crate::upnp::MEDIA_SERVER;
/// The exact service type we implement, version included. It is not
/// [`crate::upnp::CONTENT_DIRECTORY`], the version-less prefix a client
/// matches on.
pub const CONTENT_DIRECTORY: &str = "urn:schemas-upnp-org:service:ContentDirectory:1";
pub const CONNECTION_MANAGER: &str = "urn:schemas-upnp-org:service:ConnectionManager:1";

const ROOT_DEVICE: &str = "upnp:rootdevice";
const SSDP_ALL: &str = "ssdp:all";
/// Where every NOTIFY goes, whatever port we listen on.
const GROUP: SocketAddrV4 = SocketAddrV4::new(Ipv4Addr::new(239, 255, 255, 250), 1900);
/// Look for interfaces that came or went this often.
const RESCAN: Duration = Duration::from_secs(30);
/// The second alive round of a burst, after the first: it's UDP.
const RESEND: Duration = Duration::from_millis(200);
/// Search replies waiting out their delay at once: a bound on memory and
/// tasks, not on the reply rate (an MX of 1 empties the queue within a
/// second); [`Bucket`] bounds that.
const MAX_PENDING: usize = 64;
/// Reply datagrams per second, sustained, and in a burst: a few control
/// points' `ssdp:all` (5 each) every second is far below it, a flood of
/// searches isn't.
const REPLY_RATE: u32 = 50;
const REPLY_BURST: u32 = 50;
/// The reply delay is random in `0..window`: UDA has the window MX, which
/// we hold to 1..=2 s — at least 1 s so an `MX: 0` flood can't make us
/// answer at once, at most 2 s as our own discovery waits only 3.
const MIN_DELAY_SECS: u8 = 1;
const MAX_DELAY_SECS: u8 = 2;

/// What we advertise.
#[derive(Debug, Clone)]
pub struct Advert {
    /// `uuid:…` — the device UDN.
    pub udn: String,
    /// The HTTP port serving DESCRIPTION_PATH.
    pub http_port: u16,
    /// `Some(ip)` when the web server is bound to one address: advertise only that,
    /// on its interface. `None` (bound to 0.0.0.0): every IPv4 interface.
    /// Loopback never gets a NOTIFY, so `Some(127.0.0.1)` only answers
    /// searches (which is also what keeps the tests off the LAN).
    pub bind_ip: Option<Ipv4Addr>,
    /// CACHE-CONTROL max-age, seconds (1800 in production).
    pub max_age: u32,
    /// UDP port to listen on: 1900 in production; tests use another.
    pub ssdp_port: u16,
}

#[derive(Debug, thiserror::Error)]
pub enum SsdpError {
    /// The listening socket: someone holds the port without SO_REUSEADDR,
    /// or we may not bind it.
    #[error("SSDP: can't listen on UDP port {port}: {source}")]
    Bind { port: u16, source: io::Error },
}

/// Run until `stop` resolves: answer M-SEARCH, NOTIFY alive, then NOTIFY byebye on
/// every interface before returning. Errors binding the socket are returned (the
/// caller logs and carries on without advertising); per-interface errors are logged
/// at debug and skipped. Dropping the future instead of resolving `stop`
/// skips the byebye.
pub async fn run(advert: Advert, stop: impl Future<Output = ()>) -> Result<(), SsdpError> {
    let sock = bind(advert.ssdp_port).inspect_err(|e| tracing::warn!("{e}"))?;
    serve(sock, advert, stop).await;
    Ok(())
}

// ── Messages ─────────────────────────────────────────────────────────────────

/// Something we announce and answer for: the root device, its UDN, its
/// type, and each service.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Target {
    RootDevice,
    Uuid,
    Device,
    ContentDirectory,
    ConnectionManager,
}

impl Target {
    /// In the order `ssdp:all` is answered.
    const ALL: [Self; 5] = [
        Self::RootDevice,
        Self::Uuid,
        Self::Device,
        Self::ContentDirectory,
        Self::ConnectionManager,
    ];

    /// A NOTIFY's `NT`, and the `ST` that searches for it.
    fn nt(self, udn: &str) -> &str {
        match self {
            Self::RootDevice => ROOT_DEVICE,
            Self::Uuid => udn,
            Self::Device => MEDIA_SERVER,
            Self::ContentDirectory => CONTENT_DIRECTORY,
            Self::ConnectionManager => CONNECTION_MANAGER,
        }
    }

    /// `uuid:X` for the UDN itself, `uuid:X::<nt>` for everything else.
    fn usn(self, udn: &str) -> String {
        match self {
            Self::Uuid => udn.to_string(),
            Self::RootDevice | Self::Device | Self::ContentDirectory | Self::ConnectionManager => {
                format!("{udn}::{}", self.nt(udn))
            }
        }
    }
}

/// A NOTIFY's kind.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Nts {
    Alive,
    ByeBye,
}

impl Nts {
    fn as_str(self) -> &'static str {
        match self {
            Self::Alive => "ssdp:alive",
            Self::ByeBye => "ssdp:byebye",
        }
    }
}

/// What every message says about us.
#[derive(Debug, Clone)]
struct Identity {
    udn: String,
    http_port: u16,
    max_age: u32,
    /// `SERVER:`, e.g. `linux/6.12.1 UPnP/1.0 nems/<version>`.
    server: String,
}

impl Identity {
    fn new(advert: &Advert) -> Self {
        Self {
            udn: advert.udn.clone(),
            http_port: advert.http_port,
            max_age: advert.max_age,
            server: server_string().to_string(),
        }
    }

    fn location(&self, ip: Ipv4Addr) -> String {
        format!("http://{ip}:{}{DESCRIPTION_PATH}", self.http_port)
    }

    /// The answer to a search for `target`, pointing at `ip`.
    fn response(&self, target: Target, ip: Ipv4Addr, date: &str) -> String {
        format!(
            "HTTP/1.1 200 OK\r\n\
             CACHE-CONTROL: max-age={}\r\n\
             DATE: {date}\r\n\
             EXT:\r\n\
             LOCATION: {}\r\n\
             SERVER: {}\r\n\
             ST: {}\r\n\
             USN: {}\r\n\
             Content-Length: 0\r\n\r\n",
            self.max_age,
            self.location(ip),
            self.server,
            target.nt(&self.udn),
            target.usn(&self.udn),
        )
    }

    /// A NOTIFY for `target` out of the interface at `ip`. A byebye says
    /// only who is leaving, so it has no use for `ip`.
    fn notify(&self, nts: Nts, target: Target, ip: Ipv4Addr) -> String {
        let nt = target.nt(&self.udn);
        let usn = target.usn(&self.udn);
        let kind = nts.as_str();
        match nts {
            Nts::Alive => format!(
                "NOTIFY * HTTP/1.1\r\n\
                 HOST: {GROUP}\r\n\
                 CACHE-CONTROL: max-age={}\r\n\
                 LOCATION: {}\r\n\
                 NT: {nt}\r\n\
                 NTS: {kind}\r\n\
                 SERVER: {}\r\n\
                 USN: {usn}\r\n\r\n",
                self.max_age,
                self.location(ip),
                self.server,
            ),
            Nts::ByeBye => format!(
                "NOTIFY * HTTP/1.1\r\n\
                 HOST: {GROUP}\r\n\
                 NT: {nt}\r\n\
                 NTS: {kind}\r\n\
                 USN: {usn}\r\n\r\n"
            ),
        }
    }
}

/// `<os>/<release> UPnP/1.0 nems/<version>`; the release is the kernel's
/// where there is a `/proc` to ask. Read once: it's in every answer.
pub(crate) fn server_string() -> &'static str {
    static SERVER: std::sync::OnceLock<String> = std::sync::OnceLock::new();
    SERVER.get_or_init(|| {
        let release = std::fs::read_to_string("/proc/sys/kernel/osrelease")
            .ok()
            .map(|r| r.trim().to_string())
            .filter(|r| !r.is_empty())
            .unwrap_or_else(|| "1.0".into());
        format!(
            "{}/{release} UPnP/1.0 {}/{}",
            std::env::consts::OS,
            crate::NAME,
            crate::VERSION
        )
    })
}

// ── M-SEARCH ─────────────────────────────────────────────────────────────────

/// What an M-SEARCH's `ST` asks for, as far as we're concerned.
#[derive(Debug, Clone, PartialEq, Eq)]
enum SearchTarget {
    /// `ssdp:all`.
    All,
    /// One of ours.
    One(Target),
    /// Someone else's type or UDN.
    Other(String),
}

impl SearchTarget {
    /// Read an `ST` against our UDN, ignoring case. We implement every type
    /// at version 1, the lowest there is, so a search for that version or
    /// an older one is only ever a search for `:1`.
    fn parse(st: &str, udn: &str) -> Self {
        if st.eq_ignore_ascii_case(SSDP_ALL) {
            return Self::All;
        }
        Target::ALL
            .into_iter()
            .find(|t| st.eq_ignore_ascii_case(t.nt(udn)))
            .map_or_else(|| Self::Other(st.to_string()), Self::One)
    }

    /// What to answer with, in order.
    fn targets(&self) -> &[Target] {
        match self {
            Self::All => &Target::ALL,
            Self::One(t) => std::slice::from_ref(t),
            Self::Other(_) => &[],
        }
    }
}

/// An M-SEARCH.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Search {
    st: SearchTarget,
    /// Seconds the asker waits for answers, clamped to UDA 1.1's 5.
    mx: u8,
}

/// Why a datagram on the SSDP port is no search to answer.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Reject {
    /// Not an M-SEARCH at all: a NOTIFY (our own come back too), a
    /// response, junk.
    NotSearch,
    /// `MAN` missing, or not `"ssdp:discover"` quotes and all.
    Man,
    /// No `ST`.
    NoSt,
}

impl Reject {
    fn describe(self) -> &'static str {
        match self {
            Self::NotSearch => "not an M-SEARCH",
            Self::Man => "MAN isn't \"ssdp:discover\"",
            Self::NoSt => "no ST",
        }
    }
}

impl Search {
    /// Header names ignore case; the request line doesn't.
    fn parse(pkt: &str, udn: &str) -> Result<Self, Reject> {
        let mut lines = pkt.lines();
        let mut request = lines.next().unwrap_or_default().split_whitespace();
        match (
            request.next(),
            request.next(),
            request.next(),
            request.next(),
        ) {
            (Some("M-SEARCH"), Some("*"), Some(version), None)
                if version.starts_with("HTTP/1.") => {}
            _ => return Err(Reject::NotSearch),
        }
        let (mut man, mut st, mut mx) = (None, None, None);
        let headers = lines
            .take_while(|l| !l.is_empty())
            .filter_map(|l| l.split_once(':'));
        for (name, value) in headers {
            let name = name.trim();
            let slot = if name.eq_ignore_ascii_case("MAN") {
                &mut man
            } else if name.eq_ignore_ascii_case("ST") {
                &mut st
            } else if name.eq_ignore_ascii_case("MX") {
                &mut mx
            } else {
                continue;
            };
            slot.get_or_insert(value.trim());
        }
        if !man.is_some_and(|m| m.eq_ignore_ascii_case("\"ssdp:discover\"")) {
            return Err(Reject::Man);
        }
        let st = st.filter(|s| !s.is_empty()).ok_or(Reject::NoSt)?;
        // Lenient: UDA 1.1's unicast M-SEARCH has no MX, and a garbled one
        // is no reason to stay quiet.
        let mx = mx
            .and_then(|m| m.parse::<u32>().ok())
            .map_or(1, |m| m.min(5) as u8);
        Ok(Self {
            st: SearchTarget::parse(st, udn),
            mx,
        })
    }
}

// ── Sockets ──────────────────────────────────────────────────────────────────

/// The shared listening socket: reuse flags before bind, or MiniDLNA (or
/// another nems) holding the port locks us out.
fn bind(port: u16) -> Result<UdpSocket, SsdpError> {
    let open = || -> io::Result<UdpSocket> {
        let sock = Socket::new(Domain::IPV4, Type::DGRAM, Some(Protocol::UDP))?;
        sock.set_reuse_address(true)?;
        #[cfg(unix)]
        sock.set_reuse_port(true)?;
        sock.bind(&SocketAddrV4::new(Ipv4Addr::UNSPECIFIED, port).into())?;
        sock.set_multicast_loop_v4(true)?;
        sock.set_nonblocking(true)?;
        UdpSocket::from_std(sock.into())
    };
    open().map_err(|source| SsdpError::Bind { port, source })
}

/// Join the group on `ip`'s interface. Already a member (EADDRINUSE: still
/// joined from last time, or a second address on the same interface) is
/// fine.
fn join(sock: &UdpSocket, ip: Ipv4Addr) -> io::Result<()> {
    match SockRef::from(sock).join_multicast_v4(GROUP.ip(), &ip) {
        Err(e) if e.kind() == io::ErrorKind::AddrInUse => Ok(()),
        joined => joined,
    }
}

/// One interface address we serve on.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Iface {
    name: String,
    net: Subnet,
}

/// An interface's IPv4 network: its address and netmask.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Subnet {
    ip: Ipv4Addr,
    mask: Ipv4Addr,
}

impl Subnet {
    /// Whether `host` is a host on this network: inside it, and neither
    /// its network nor its broadcast address (a reply "to" either would
    /// reach every host on it). A /0 contains nothing: it would let the
    /// whole internet in.
    fn has_host(self, host: Ipv4Addr) -> bool {
        let (mask, ip, host) = (u32::from(self.mask), u32::from(self.ip), u32::from(host));
        if mask == 0 || host & mask != ip & mask {
            return false;
        }
        let point_to_point = mask == u32::MAX || mask == u32::MAX << 1;
        point_to_point || (host & !mask != 0 && host & !mask != !mask)
    }
}

/// Whether to answer a search from `from` at all: only the networks we
/// serve on (and this box) may ask. Anything else would make us a
/// reflector for whoever forges the source address.
fn may_answer(from: Ipv4Addr, ifaces: &BTreeMap<Ipv4Addr, Iface>) -> bool {
    from.is_loopback() || ifaces.values().any(|i| i.net.has_host(from))
}

/// The running IPv4 interface addresses to serve on: only `bind_ip`'s when
/// set, else all but loopback. Running is IFF_RUNNING, so a docker bridge
/// with no containers isn't one until it gets some.
fn interfaces(bind_ip: Option<Ipv4Addr>) -> BTreeMap<Ipv4Addr, Iface> {
    let all = match if_addrs::get_if_addrs() {
        Ok(all) => all,
        Err(e) => {
            tracing::debug!("SSDP: can't list interfaces: {e}");
            return BTreeMap::new();
        }
    };
    all.into_iter()
        .filter(|i| i.is_oper_up())
        .filter_map(|i| match i.addr {
            if_addrs::IfAddr::V4(v4) => Some((
                v4.ip,
                Iface {
                    name: i.name,
                    net: Subnet {
                        ip: v4.ip,
                        mask: v4.netmask,
                    },
                },
            )),
            if_addrs::IfAddr::V6(_) => None,
        })
        .filter(|(ip, _)| match bind_ip {
            Some(only) => *ip == only,
            None => !ip.is_loopback(),
        })
        .collect()
}

/// A token bucket of reply datagrams: [`REPLY_BURST`] at most, refilled at
/// [`REPLY_RATE`] a second.
#[derive(Debug, Clone, Copy)]
struct Bucket {
    tokens: u32,
    /// When the tokens were last topped up to here.
    at: Instant,
}

impl Bucket {
    fn full(now: Instant) -> Self {
        Self {
            tokens: REPLY_BURST,
            at: now,
        }
    }

    /// Take `n` tokens at `now`, if there are that many; else take none.
    fn take(&mut self, n: u32, now: Instant) -> bool {
        let per_token = Duration::from_secs(1) / REPLY_RATE;
        let elapsed = now.saturating_duration_since(self.at);
        let earned = u32::try_from(elapsed.as_nanos() / per_token.as_nanos()).unwrap_or(u32::MAX);
        if earned > 0 {
            self.tokens = self.tokens.saturating_add(earned).min(REPLY_BURST);
            // Keep the fraction of a token already earned, unless full.
            self.at = if self.tokens == REPLY_BURST {
                now
            } else {
                self.at + per_token * earned
            };
        }
        match self.tokens.checked_sub(n) {
            Some(left) => {
                self.tokens = left;
                true
            }
            None => false,
        }
    }
}

/// How long a reply may wait: random in `0..` this, from the search's MX.
fn reply_window(mx: u8) -> Duration {
    Duration::from_secs(u64::from(mx.clamp(MIN_DELAY_SECS, MAX_DELAY_SECS)))
}

/// Our address that `to` is reached from: connecting a UDP socket picks
/// the route, and sends nothing.
fn local_ip_for(to: SocketAddrV4) -> io::Result<Ipv4Addr> {
    let probe = std::net::UdpSocket::bind((Ipv4Addr::UNSPECIFIED, 0))?;
    probe.connect(to)?;
    match probe.local_addr()? {
        SocketAddr::V4(local) if !local.ip().is_unspecified() => Ok(*local.ip()),
        SocketAddr::V4(_) | SocketAddr::V6(_) => Err(io::Error::other("no IPv4 route")),
    }
}

/// A round of `nts` for every target, out of each interface in `ips`.
/// Never out of loopback: nobody off the box hears it, and a loopback-only
/// server (a test) should stay quiet.
async fn announce(me: &Identity, nts: Nts, ips: impl IntoIterator<Item = Ipv4Addr>) {
    for ip in ips.into_iter().filter(|ip| !ip.is_loopback()) {
        if let Err(e) = announce_on(me, nts, ip).await {
            tracing::debug!("SSDP: {} on {ip}: {e}", nts.as_str());
        }
    }
}

async fn announce_on(me: &Identity, nts: Nts, ip: Ipv4Addr) -> io::Result<()> {
    let sock = UdpSocket::bind((ip, 0)).await?;
    SockRef::from(&sock).set_multicast_if_v4(&ip)?;
    sock.set_multicast_ttl_v4(2)?;
    sock.set_multicast_loop_v4(true)?;
    for target in Target::ALL {
        sock.send_to(me.notify(nts, target, ip).as_bytes(), GROUP)
            .await?;
    }
    Ok(())
}

// ── The loop ─────────────────────────────────────────────────────────────────

/// The running advertiser.
struct Advertiser {
    sock: Arc<UdpSocket>,
    me: Arc<Identity>,
    bind_ip: Option<Ipv4Addr>,
    /// Interfaces by address, as last seen.
    ifaces: BTreeMap<Ipv4Addr, Iface>,
    /// Search replies waiting out their delay; aborted when we stop.
    replies: JoinSet<()>,
    bucket: Bucket,
    rng: Rng,
}

/// The answer to one search: who, from which of our addresses, what, and
/// after how long.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Reply {
    to: SocketAddrV4,
    local: Ipv4Addr,
    targets: Vec<Target>,
    delay: Duration,
}

/// Why a datagram on the SSDP port gets no answer.
#[derive(Debug, thiserror::Error)]
enum Unanswered {
    /// IPv6, or a source no host can have (`0.0.0.0`, multicast, port 0).
    #[error("not from an address a host can have")]
    Unusable,
    /// Not an M-SEARCH, or not a well-formed one.
    #[error("{}", .0.describe())]
    Malformed(Reject),
    /// A search for something that isn't us.
    #[error("a search for {0}: not ours")]
    NotOurs(String),
    /// From outside the networks we serve on.
    #[error("from outside the networks served")]
    Foreign,
    #[error("{MAX_PENDING} replies already pending")]
    Pending,
    #[error("over {REPLY_RATE} replies a second")]
    RateLimited,
    /// No address of ours routes to the asker.
    #[error("no address to answer from: {0}")]
    NoRoute(#[source] io::Error),
}

/// Interfaces owed the second alive round of a burst, and when.
struct Again {
    at: Instant,
    ifaces: Vec<Ipv4Addr>,
}

async fn serve(sock: UdpSocket, advert: Advert, stop: impl Future<Output = ()>) {
    let mut adv = Advertiser {
        sock: Arc::new(sock),
        me: Arc::new(Identity::new(&advert)),
        bind_ip: advert.bind_ip,
        ifaces: BTreeMap::new(),
        replies: JoinSet::new(),
        bucket: Bucket::full(Instant::now()),
        rng: Rng::seeded(),
    };
    let fresh = adv.rescan();
    tracing::info!(
        "SSDP: advertising {} as http://<ip>:{}{DESCRIPTION_PATH} on {}",
        adv.me.udn,
        adv.me.http_port,
        describe(&adv.ifaces),
    );
    // Flush whatever a previous run left in caches, then hello.
    announce(&adv.me, Nts::ByeBye, fresh.iter().copied()).await;
    announce(&adv.me, Nts::Alive, fresh.iter().copied()).await;
    let mut again = Some(Again {
        at: Instant::now() + RESEND,
        ifaces: fresh,
    });

    let mut stop = pin!(stop);
    let mut renew = pin!(tokio::time::sleep(renew_after(
        adv.me.max_age,
        &mut adv.rng
    )));
    let mut rescan = tokio::time::interval_at(Instant::now() + RESCAN, RESCAN);
    rescan.set_missed_tick_behavior(MissedTickBehavior::Delay);
    let mut buf = [0u8; 2048];
    loop {
        tokio::select! {
            () = &mut stop => break,
            got = adv.sock.recv_from(&mut buf) => match got {
                Ok((len, from)) => adv.answer(&buf[..len], from),
                Err(e) => {
                    tracing::debug!("SSDP: receive: {e}");
                    // Not a spin, should it keep failing.
                    tokio::time::sleep(Duration::from_millis(100)).await;
                }
            },
            _ = adv.replies.join_next(), if !adv.replies.is_empty() => {}
            _ = rescan.tick() => {
                let fresh = adv.rescan();
                if !fresh.is_empty() {
                    announce(&adv.me, Nts::Alive, fresh.iter().copied()).await;
                    match &mut again {
                        Some(a) => a.ifaces.extend(fresh),
                        None => again = Some(Again { at: Instant::now() + RESEND, ifaces: fresh }),
                    }
                }
            }
            () = &mut renew => {
                announce(&adv.me, Nts::Alive, adv.ifaces.keys().copied()).await;
                renew
                    .as_mut()
                    .reset(Instant::now() + renew_after(adv.me.max_age, &mut adv.rng));
            }
            () = tokio::time::sleep_until(again.as_ref().map_or_else(Instant::now, |a| a.at)),
                if again.is_some() =>
            {
                if let Some(a) = again.take() {
                    announce(&adv.me, Nts::Alive, a.ifaces).await;
                }
            }
        }
    }
    // No answer may follow the goodbye.
    adv.replies.shutdown().await;
    announce(&adv.me, Nts::ByeBye, adv.ifaces.keys().copied()).await;
    tracing::debug!("SSDP: stopped advertising {}", adv.me.udn);
}

impl Advertiser {
    /// Re-read the interfaces and join the group on each (again is
    /// harmless, and rejoins one that went away and came back). Returns
    /// those not seen last time.
    fn rescan(&mut self) -> Vec<Ipv4Addr> {
        let now = interfaces(self.bind_ip);
        let mut fresh = Vec::new();
        for (&ip, Iface { name, .. }) in &now {
            let new = !self.ifaces.contains_key(&ip);
            // A failure is said once, not every rescan: an interface that
            // can't do multicast fails every time.
            if let Err(e) = join(&self.sock, ip)
                && new
            {
                tracing::debug!("SSDP: can't join {GROUP} on {name} {ip}: {e}");
            }
            if new {
                tracing::debug!("SSDP: interface {name} {ip}");
                fresh.push(ip);
            }
        }
        for (ip, Iface { name, .. }) in &self.ifaces {
            if !now.contains_key(ip) {
                tracing::debug!("SSDP: interface {name} {ip} gone");
            }
        }
        self.ifaces = now;
        fresh
    }

    /// Queue the answers to `pkt`, if it's a search for us, behind a random
    /// delay.
    fn answer(&mut self, pkt: &[u8], from: SocketAddr) {
        let reply = match self.plan(pkt, from, Instant::now()) {
            Ok(reply) => reply,
            // Junk, our own NOTIFYs coming back, other answers: not worth a line.
            Err(Unanswered::Unusable | Unanswered::Malformed(Reject::NotSearch)) => return,
            Err(
                why @ (Unanswered::Malformed(Reject::Man | Reject::NoSt)
                | Unanswered::NotOurs(_)
                | Unanswered::Foreign
                | Unanswered::Pending
                | Unanswered::RateLimited
                | Unanswered::NoRoute(_)),
            ) => {
                tracing::debug!("SSDP: datagram from {from} unanswered: {why}");
                return;
            }
        };
        tracing::debug!(
            "SSDP: M-SEARCH from {from}: {} answers as {} in {:?}",
            reply.targets.len(),
            reply.local,
            reply.delay
        );
        let (sock, me) = (Arc::clone(&self.sock), Arc::clone(&self.me));
        self.replies.spawn(async move {
            tokio::time::sleep(reply.delay).await;
            let date = http_date(unix_now());
            for target in reply.targets {
                let msg = me.response(target, reply.local, &date);
                if let Err(e) = sock.send_to(msg.as_bytes(), reply.to).await {
                    tracing::debug!("SSDP: answer to {}: {e}", reply.to);
                    return;
                }
            }
        });
    }

    /// What to answer `pkt` from `from` with, received at `now`, if
    /// anything. Takes the reply's tokens from the bucket.
    fn plan(&mut self, pkt: &[u8], from: SocketAddr, now: Instant) -> Result<Reply, Unanswered> {
        let from = match from {
            SocketAddr::V4(v4) => v4,
            SocketAddr::V6(_) => return Err(Unanswered::Unusable),
        };
        let ip = *from.ip();
        if ip.is_unspecified() || ip.is_multicast() || ip.is_broadcast() || from.port() == 0 {
            return Err(Unanswered::Unusable);
        }
        let search = Search::parse(&String::from_utf8_lossy(pkt), &self.me.udn)
            .map_err(Unanswered::Malformed)?;
        let targets = match &search.st {
            SearchTarget::Other(st) => return Err(Unanswered::NotOurs(st.clone())),
            SearchTarget::All | SearchTarget::One(_) => search.st.targets().to_vec(),
        };
        if !may_answer(ip, &self.ifaces) {
            return Err(Unanswered::Foreign);
        }
        if self.replies.len() >= MAX_PENDING {
            return Err(Unanswered::Pending);
        }
        let cost = u32::try_from(targets.len()).unwrap_or(u32::MAX);
        if !self.bucket.take(cost, now) {
            return Err(Unanswered::RateLimited);
        }
        let local = match self.bind_ip {
            Some(only) => only,
            None => local_ip_for(from).map_err(Unanswered::NoRoute)?,
        };
        let window = u64::try_from(reply_window(search.mx).as_millis()).unwrap_or(u64::MAX);
        Ok(Reply {
            to: from,
            local,
            targets,
            delay: Duration::from_millis(self.rng.below(window)),
        })
    }
}

/// Until the next full alive round: half of max-age, less up to a tenth of
/// it at random, and never under a second.
fn renew_after(max_age: u32, rng: &mut Rng) -> Duration {
    let max_age_ms = u64::from(max_age) * 1000;
    let jitter = rng.below(max_age_ms / 10);
    Duration::from_millis((max_age_ms / 2).saturating_sub(jitter).max(1000))
}

/// `wlan0 10.0.0.5, docker0 172.17.0.1`, for the log.
fn describe(ifaces: &BTreeMap<Ipv4Addr, Iface>) -> String {
    if ifaces.is_empty() {
        return "no interface yet (answering unicast searches only)".into();
    }
    ifaces
        .iter()
        .map(|(ip, Iface { name, .. })| format!("{name} {ip}"))
        .collect::<Vec<_>>()
        .join(", ")
}

// ── Odds and ends ────────────────────────────────────────────────────────────

/// splitmix64, seeded from the process's hash keys and the clock: plenty
/// for spreading replies out, and no rand crate.
struct Rng(u64);

impl Rng {
    fn seeded() -> Self {
        Self(std::collections::hash_map::RandomState::new().hash_one(SystemTime::now()))
    }

    fn next_u64(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9E37_79B9_7F4A_7C15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        z ^ (z >> 31)
    }

    /// In `0..n` (modulo bias and all); 0 when `n` is.
    fn below(&mut self, n: u64) -> u64 {
        if n == 0 { 0 } else { self.next_u64() % n }
    }
}

fn unix_now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_secs())
}

/// RFC 1123 in GMT, `Sun, 06 Nov 1994 08:49:37 GMT`, from Unix seconds.
fn http_date(secs: u64) -> String {
    // 1970-01-01 was a Thursday.
    const WEEKDAYS: [&str; 7] = ["Thu", "Fri", "Sat", "Sun", "Mon", "Tue", "Wed"];
    const MONTHS: [&str; 12] = [
        "Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec",
    ];
    let (days, time) = (secs / 86_400, secs % 86_400);
    let (year, month, day) = civil_from_days(days);
    format!(
        "{}, {day:02} {} {year} {:02}:{:02}:{:02} GMT",
        WEEKDAYS[(days % 7) as usize],
        MONTHS[(month - 1) as usize],
        time / 3600,
        time / 60 % 60,
        time % 60,
    )
}

/// Days since 1970-01-01 to (year, month 1-12, day 1-31): Howard Hinnant's
/// `civil_from_days`, in eras of 400 years that start on 1 March.
fn civil_from_days(days: u64) -> (u64, u64, u64) {
    let z = days + 719_468;
    let era = z / 146_097;
    let doe = z % 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = yoe + era * 400 + u64::from(month <= 2);
    (year, month, day)
}

#[cfg(test)]
mod tests {
    use super::*;

    const UDN: &str = "uuid:4d696e69-444c-164e-9d41-b827eb000001";

    fn me() -> Identity {
        Identity {
            udn: UDN.into(),
            http_port: 8080,
            max_age: 1800,
            server: "linux/6.12.1 UPnP/1.0 nems/test".into(),
        }
    }

    fn search(pkt: &str) -> Result<Search, Reject> {
        Search::parse(pkt, UDN)
    }

    fn header<'a>(pkt: &'a str, name: &str) -> Option<&'a str> {
        pkt.lines()
            .filter_map(|l| l.split_once(':'))
            .find(|(k, _)| k.trim().eq_ignore_ascii_case(name))
            .map(|(_, v)| v.trim())
    }

    #[test]
    fn parses_searches() {
        let pkt = "M-SEARCH * HTTP/1.1\r\nHOST: 239.255.255.250:1900\r\nMAN: \"ssdp:discover\"\r\nMX: 3\r\nST: urn:schemas-upnp-org:device:MediaServer:1\r\n\r\n";
        assert_eq!(
            search(pkt),
            Ok(Search {
                st: SearchTarget::One(Target::Device),
                mx: 3
            })
        );
        // Lowercase names, bare LFs, odd spacing, a header we don't know.
        let pkt = "M-SEARCH * HTTP/1.1\nhost:239.255.255.250:1900\nman:  \"ssdp:discover\"\nst:ssdp:all\nmx: 2\nuser-agent: foo/1\n\n";
        assert_eq!(
            search(pkt),
            Ok(Search {
                st: SearchTarget::All,
                mx: 2
            })
        );
    }

    #[test]
    fn rejects_bad_man() {
        let missing =
            "M-SEARCH * HTTP/1.1\r\nHOST: 239.255.255.250:1900\r\nMX: 1\r\nST: ssdp:all\r\n\r\n";
        assert_eq!(search(missing), Err(Reject::Man));
        let unquoted = "M-SEARCH * HTTP/1.1\r\nMAN: ssdp:discover\r\nMX: 1\r\nST: ssdp:all\r\n\r\n";
        assert_eq!(search(unquoted), Err(Reject::Man));
        let other = "M-SEARCH * HTTP/1.1\r\nMAN: \"ssdp:other\"\r\nST: ssdp:all\r\n\r\n";
        assert_eq!(search(other), Err(Reject::Man));
        let no_st = "M-SEARCH * HTTP/1.1\r\nMAN: \"ssdp:discover\"\r\nMX: 1\r\n\r\n";
        assert_eq!(search(no_st), Err(Reject::NoSt));
        let empty_st = "M-SEARCH * HTTP/1.1\r\nMAN: \"ssdp:discover\"\r\nST:\r\n\r\n";
        assert_eq!(search(empty_st), Err(Reject::NoSt));
    }

    #[test]
    fn mx_defaults_and_clamps() {
        let mx = |line: &str| {
            search(&format!(
                "M-SEARCH * HTTP/1.1\r\nMAN: \"ssdp:discover\"\r\n{line}ST: ssdp:all\r\n\r\n"
            ))
            .map(|s| s.mx)
        };
        assert_eq!(mx(""), Ok(1), "unicast M-SEARCH has no MX");
        assert_eq!(mx("MX: 0\r\n"), Ok(0));
        assert_eq!(mx("MX: 5\r\n"), Ok(5));
        assert_eq!(mx("MX: 120\r\n"), Ok(5));
        assert_eq!(mx("MX: 99999999999\r\n"), Ok(1), "not a u32");
        assert_eq!(mx("MX: soon\r\n"), Ok(1));
        assert_eq!(mx("MX: -1\r\n"), Ok(1));
    }

    #[test]
    fn junk_is_not_a_search() {
        let alive = me().notify(Nts::Alive, Target::RootDevice, Ipv4Addr::new(10, 0, 0, 5));
        let answer = me().response(Target::Device, Ipv4Addr::new(10, 0, 0, 5), "x");
        for pkt in [
            "",
            "\r\n\r\n",
            "garbage",
            &String::from_utf8_lossy(&[0xff, 0x00, 0x13, 0x37]),
            &alive,
            &answer,
            "M-SEARCH /x HTTP/1.1\r\nMAN: \"ssdp:discover\"\r\nST: ssdp:all\r\n\r\n",
            "m-search * HTTP/1.1\r\nMAN: \"ssdp:discover\"\r\nST: ssdp:all\r\n\r\n",
            "M-SEARCH * HTTP/1.1 extra\r\nMAN: \"ssdp:discover\"\r\nST: ssdp:all\r\n\r\n",
            "M-SEARCH * SIP/2.0\r\nMAN: \"ssdp:discover\"\r\nST: ssdp:all\r\n\r\n",
        ] {
            assert_eq!(search(pkt), Err(Reject::NotSearch), "{pkt:?}");
        }
        // Headers end at the blank line.
        let body = "M-SEARCH * HTTP/1.1\r\nMAN: \"ssdp:discover\"\r\n\r\nST: ssdp:all\r\n";
        assert_eq!(search(body), Err(Reject::NoSt));
    }

    #[test]
    fn search_targets() {
        let targets = |st: &str| SearchTarget::parse(st, UDN).targets().to_vec();
        assert_eq!(targets("ssdp:all"), Target::ALL);
        assert_eq!(targets("SSDP:ALL"), Target::ALL);
        for t in Target::ALL {
            assert_eq!(targets(t.nt(UDN)), [t]);
        }
        assert_eq!(targets("upnp:rootdevice"), [Target::RootDevice]);
        assert_eq!(targets(&UDN.to_ascii_uppercase()), [Target::Uuid]);
        assert_eq!(
            targets("urn:schemas-upnp-org:device:MediaServer:1"),
            [Target::Device]
        );
        assert_eq!(
            targets("urn:schemas-upnp-org:service:ContentDirectory:1"),
            [Target::ContentDirectory]
        );
        assert_eq!(
            targets("urn:schemas-upnp-org:service:ConnectionManager:1"),
            [Target::ConnectionManager]
        );
        for st in [
            "uuid:4d696e69-444c-164e-9d41-b827eb000002",
            "uuid:",
            "urn:schemas-upnp-org:device:MediaRenderer:1",
            "urn:schemas-upnp-org:device:MediaServer:2",
            "urn:schemas-upnp-org:service:AVTransport:1",
            "urn:schemas-upnp-org:device:MediaServer",
        ] {
            assert_eq!(targets(st), [], "{st}");
            assert_eq!(SearchTarget::parse(st, UDN), SearchTarget::Other(st.into()));
        }
    }

    #[test]
    fn usns() {
        let usns: Vec<String> = Target::ALL.iter().map(|t| t.usn(UDN)).collect();
        assert_eq!(
            usns,
            [
                format!("{UDN}::upnp:rootdevice"),
                UDN.to_string(),
                format!("{UDN}::urn:schemas-upnp-org:device:MediaServer:1"),
                format!("{UDN}::urn:schemas-upnp-org:service:ContentDirectory:1"),
                format!("{UDN}::urn:schemas-upnp-org:service:ConnectionManager:1"),
            ]
        );
    }

    #[test]
    fn search_response_bytes() {
        let ip = Ipv4Addr::new(10, 0, 0, 5);
        let date = "Sun, 06 Nov 1994 08:49:37 GMT";
        assert_eq!(
            me().response(Target::Device, ip, date),
            "HTTP/1.1 200 OK\r\n\
             CACHE-CONTROL: max-age=1800\r\n\
             DATE: Sun, 06 Nov 1994 08:49:37 GMT\r\n\
             EXT:\r\n\
             LOCATION: http://10.0.0.5:8080/upnp/device.xml\r\n\
             SERVER: linux/6.12.1 UPnP/1.0 nems/test\r\n\
             ST: urn:schemas-upnp-org:device:MediaServer:1\r\n\
             USN: uuid:4d696e69-444c-164e-9d41-b827eb000001::urn:schemas-upnp-org:device:MediaServer:1\r\n\
             Content-Length: 0\r\n\r\n"
        );
        assert_eq!(
            me().response(Target::Uuid, ip, date),
            "HTTP/1.1 200 OK\r\n\
             CACHE-CONTROL: max-age=1800\r\n\
             DATE: Sun, 06 Nov 1994 08:49:37 GMT\r\n\
             EXT:\r\n\
             LOCATION: http://10.0.0.5:8080/upnp/device.xml\r\n\
             SERVER: linux/6.12.1 UPnP/1.0 nems/test\r\n\
             ST: uuid:4d696e69-444c-164e-9d41-b827eb000001\r\n\
             USN: uuid:4d696e69-444c-164e-9d41-b827eb000001\r\n\
             Content-Length: 0\r\n\r\n"
        );
    }

    #[test]
    fn notify_bytes() {
        let ip = Ipv4Addr::new(172, 17, 0, 1);
        assert_eq!(
            me().notify(Nts::Alive, Target::ContentDirectory, ip),
            "NOTIFY * HTTP/1.1\r\n\
             HOST: 239.255.255.250:1900\r\n\
             CACHE-CONTROL: max-age=1800\r\n\
             LOCATION: http://172.17.0.1:8080/upnp/device.xml\r\n\
             NT: urn:schemas-upnp-org:service:ContentDirectory:1\r\n\
             NTS: ssdp:alive\r\n\
             SERVER: linux/6.12.1 UPnP/1.0 nems/test\r\n\
             USN: uuid:4d696e69-444c-164e-9d41-b827eb000001::urn:schemas-upnp-org:service:ContentDirectory:1\r\n\r\n"
        );
        assert_eq!(
            me().notify(Nts::ByeBye, Target::RootDevice, ip),
            "NOTIFY * HTTP/1.1\r\n\
             HOST: 239.255.255.250:1900\r\n\
             NT: upnp:rootdevice\r\n\
             NTS: ssdp:byebye\r\n\
             USN: uuid:4d696e69-444c-164e-9d41-b827eb000001::upnp:rootdevice\r\n\r\n"
        );
    }

    #[test]
    fn http_dates() {
        assert_eq!(http_date(0), "Thu, 01 Jan 1970 00:00:00 GMT");
        // RFC 9110's example.
        assert_eq!(http_date(784_111_777), "Sun, 06 Nov 1994 08:49:37 GMT");
        assert_eq!(http_date(951_782_400), "Tue, 29 Feb 2000 00:00:00 GMT");
        assert_eq!(http_date(1_795_392_000), "Mon, 23 Nov 2026 00:00:00 GMT");
        assert_eq!(http_date(4_102_444_799), "Thu, 31 Dec 2099 23:59:59 GMT");
    }

    #[test]
    fn server_string_names_os_and_us() {
        let s = server_string();
        assert!(s.starts_with(&format!("{}/", std::env::consts::OS)), "{s}");
        assert!(
            s.ends_with(&format!(" UPnP/1.0 nems/{}", crate::VERSION)),
            "{s}"
        );
        assert!(!s.contains('\n'), "{s:?}");
    }

    #[test]
    fn rng_and_renewal_stay_in_range() {
        let mut rng = Rng::seeded();
        assert_eq!(rng.below(0), 0);
        assert!((0..1000).all(|_| rng.below(2000) < 2000));

        let mut ms = |max_age: u32| renew_after(max_age, &mut rng).as_millis();
        assert!((0..100).all(|_| (720_001..=900_000).contains(&ms(1800))));
        assert_eq!(ms(0), 1000);
        assert_eq!(ms(1), 1000);
    }

    fn v4(s: &str) -> Ipv4Addr {
        s.parse().unwrap()
    }

    fn iface(ip: &str, mask: &str) -> (Ipv4Addr, Iface) {
        (
            v4(ip),
            Iface {
                name: "test0".into(),
                net: Subnet {
                    ip: v4(ip),
                    mask: v4(mask),
                },
            },
        )
    }

    #[test]
    fn subnets_hold_their_hosts_only() {
        let net = iface("192.168.77.5", "255.255.255.0").1.net;
        assert!(net.has_host(v4("192.168.77.9")));
        assert!(net.has_host(v4("192.168.77.5")), "ourselves");
        assert!(!net.has_host(v4("192.168.78.9")));
        assert!(!net.has_host(v4("192.168.77.0")), "the network address");
        assert!(
            !net.has_host(v4("192.168.77.255")),
            "the broadcast address: a reply would reach every host"
        );
        let p2p = iface("100.64.0.7", "255.255.255.255").1.net;
        assert!(p2p.has_host(v4("100.64.0.7")) && !p2p.has_host(v4("100.64.0.8")));
        let pair = iface("192.0.2.0", "255.255.255.254").1.net;
        assert!(pair.has_host(v4("192.0.2.0")) && pair.has_host(v4("192.0.2.1")));
        let everything = iface("10.1.2.3", "0.0.0.0").1.net;
        assert!(!everything.has_host(v4("8.8.8.8")), "a /0 lets nobody in");
    }

    #[test]
    fn only_our_networks_and_this_box_are_answered() {
        let ifaces = BTreeMap::from([
            iface("192.168.77.5", "255.255.255.0"),
            iface("172.17.0.1", "255.255.0.0"),
        ]);
        for ok in ["127.0.0.1", "127.4.5.6", "192.168.77.20", "172.17.3.4"] {
            assert!(may_answer(v4(ok), &ifaces), "{ok}");
        }
        for no in ["198.51.100.7", "8.8.8.8", "192.168.78.1", "192.168.77.255"] {
            assert!(!may_answer(v4(no), &ifaces), "{no}");
        }
        assert!(may_answer(v4("127.0.0.1"), &BTreeMap::new()));
        assert!(!may_answer(v4("192.168.77.20"), &BTreeMap::new()));
    }

    #[test]
    fn the_bucket_bounds_replies_per_second() {
        let t0 = Instant::now();
        let ms = |n: u64| t0 + Duration::from_millis(n);
        let mut b = Bucket::full(t0);
        // A burst of ten `ssdp:all` answers (5 datagrams each), then nothing.
        for i in 0..REPLY_BURST / 5 {
            assert!(b.take(5, t0), "{i}");
        }
        assert!(!b.take(5, t0) && !b.take(1, t0));
        // Refilled at REPLY_RATE: 20 ms a datagram, fractions kept.
        assert!(!b.take(5, ms(80)), "4 earned");
        assert!(b.take(5, ms(100)));
        assert!(!b.take(1, ms(100)));

        // A flood for 10 s gets the burst and REPLY_RATE a second, no more.
        let mut b = Bucket::full(t0);
        let sent: u32 = (0..10_000).filter(|&n| b.take(5, ms(n))).count() as u32 * 5;
        assert!(sent <= REPLY_BURST + 10 * REPLY_RATE, "{sent}");
        assert!(sent >= 10 * REPLY_RATE - 5, "{sent}");

        // Quiet time doesn't bank more than a burst.
        let mut b = Bucket::full(t0);
        assert!(b.take(REPLY_BURST, t0));
        let later = t0 + Duration::from_secs(3600);
        assert!(b.take(REPLY_BURST, later));
        assert!(!b.take(1, later));
    }

    #[test]
    fn replies_wait_one_to_two_seconds_whatever_mx_says() {
        assert_eq!(reply_window(0), Duration::from_secs(1), "MX: 0 is no rush");
        assert_eq!(reply_window(1), Duration::from_secs(1));
        assert_eq!(reply_window(2), Duration::from_secs(2));
        assert_eq!(reply_window(5), Duration::from_secs(2));
    }

    /// What `answer` would send, without sending: nothing to a source off
    /// our networks, and nothing past the rate.
    #[tokio::test]
    async fn searches_from_elsewhere_or_past_the_rate_go_unanswered() {
        let t0 = Instant::now();
        let mut adv = Advertiser {
            sock: Arc::new(bind(0).unwrap()),
            me: Arc::new(me()),
            bind_ip: Some(v4("192.168.77.5")),
            ifaces: BTreeMap::from([iface("192.168.77.5", "255.255.255.0")]),
            replies: JoinSet::new(),
            bucket: Bucket::full(t0),
            rng: Rng::seeded(),
        };
        let all = "M-SEARCH * HTTP/1.1\r\nHOST: 239.255.255.250:1900\r\nMAN: \"ssdp:discover\"\r\nMX: 0\r\nST: ssdp:all\r\n\r\n";
        let at = |ip: &str, port: u16| SocketAddr::from((v4(ip), port));

        let r = adv
            .plan(all.as_bytes(), at("192.168.77.9", 50_000), t0)
            .unwrap();
        assert_eq!(r.to, SocketAddrV4::new(v4("192.168.77.9"), 50_000));
        assert_eq!(r.local, v4("192.168.77.5"));
        assert_eq!(r.targets, Target::ALL);
        assert!(r.delay < Duration::from_secs(1));

        for forged in [at("198.51.100.7", 1900), at("192.168.77.255", 1900)] {
            assert!(
                matches!(
                    adv.plan(all.as_bytes(), forged, t0),
                    Err(Unanswered::Foreign)
                ),
                "{forged}"
            );
        }
        // A flood from the LAN: the rest of the burst, then silence.
        let answered = (0..100)
            .take_while(|_| {
                adv.plan(all.as_bytes(), at("192.168.77.9", 50_000), t0)
                    .is_ok()
            })
            .count();
        assert_eq!(answered as u32, REPLY_BURST / 5 - 1);
        assert!(matches!(
            adv.plan(all.as_bytes(), at("192.168.77.9", 50_000), t0),
            Err(Unanswered::RateLimited)
        ));
        assert!(
            adv.plan(
                all.as_bytes(),
                at("192.168.77.9", 50_000),
                t0 + Duration::from_secs(1)
            )
            .is_ok()
        );
    }

    /// The responder end to end, hermetically: loopback only, so no group
    /// is joined but lo's and no NOTIFY is sent at all; the one search and
    /// its answers are unicast over 127.0.0.1.
    #[tokio::test]
    async fn answers_a_unicast_search_on_loopback() {
        let sock = bind(0).unwrap();
        let port = sock.local_addr().unwrap().port();
        let advert = Advert {
            udn: UDN.into(),
            http_port: 8123,
            bind_ip: Some(Ipv4Addr::LOCALHOST),
            max_age: 1800,
            ssdp_port: port,
        };
        let (tx, rx) = tokio::sync::oneshot::channel::<()>();
        let server = tokio::spawn(serve(sock, advert, async {
            let _ = rx.await;
        }));

        let client = UdpSocket::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
        let ask = |st: &str| {
            format!(
                "M-SEARCH * HTTP/1.1\r\nHOST: 239.255.255.250:1900\r\nMAN: \"ssdp:discover\"\r\nMX: 1\r\nST: {st}\r\n\r\n"
            )
        };
        let mut buf = [0u8; 2048];
        let mut recv = async |n: usize| {
            let mut got = Vec::new();
            while got.len() < n {
                let (len, from) =
                    tokio::time::timeout(Duration::from_secs(3), client.recv_from(&mut buf))
                        .await
                        .expect("an answer within MX")
                        .unwrap();
                assert_eq!(from, SocketAddr::from((Ipv4Addr::LOCALHOST, port)));
                got.push(String::from_utf8_lossy(&buf[..len]).into_owned());
            }
            got
        };

        client
            .send_to(ask(MEDIA_SERVER).as_bytes(), (Ipv4Addr::LOCALHOST, port))
            .await
            .unwrap();
        let got = recv(1).await;
        let answer = &got[0];
        assert!(answer.starts_with("HTTP/1.1 200 OK\r\n"), "{answer}");
        assert_eq!(
            header(answer, "LOCATION"),
            Some("http://127.0.0.1:8123/upnp/device.xml")
        );
        assert_eq!(header(answer, "ST"), Some(MEDIA_SERVER));
        assert_eq!(
            header(answer, "USN"),
            Some(format!("{UDN}::{MEDIA_SERVER}").as_str())
        );

        client
            .send_to(ask("ssdp:all").as_bytes(), (Ipv4Addr::LOCALHOST, port))
            .await
            .unwrap();
        let got = recv(5).await;
        let mut said: Vec<(String, String)> = got
            .iter()
            .map(|a| {
                assert_eq!(
                    header(a, "LOCATION"),
                    Some("http://127.0.0.1:8123/upnp/device.xml")
                );
                (
                    header(a, "ST").unwrap().to_string(),
                    header(a, "USN").unwrap().to_string(),
                )
            })
            .collect();
        said.sort();
        let mut want: Vec<(String, String)> = Target::ALL
            .iter()
            .map(|t| (t.nt(UDN).to_string(), t.usn(UDN)))
            .collect();
        want.sort();
        assert_eq!(said, want);

        tx.send(()).unwrap();
        tokio::time::timeout(Duration::from_secs(2), server)
            .await
            .expect("stops when told")
            .unwrap();
    }
}
