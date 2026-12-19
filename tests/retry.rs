//! Which requests the device clients send again after a connection died under
//! them. A request that failed on the way can't tell whether it landed, so
//! only a command that is safe to land twice may be resent; toggle, next and
//! prev must reach the device at most once, or one tap skips two tracks.
//!
//! The server here is a raw TCP listener that reads a whole request and then
//! drops the socket, which is the failure the retry loops exist for. It
//! counts accepted connections: the client keeps no idle connections, so one
//! connection is exactly one send.

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use nems::model::Volume;
use nems::upnp::{self, Action, Service, UpnpError};
use nems::wiim::{DeviceCmd, WiimClient, WiimError};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};

/// What the listener does with each connection, by its position (0-based).
#[derive(Clone, Copy)]
enum Behaviour {
    /// Read the request, then close without answering.
    Drop,
    /// Accept and never answer.
    Hang,
    /// Drop the first connection, answer `OK` on every later one.
    DropFirstThenOk,
    /// Drop the first connection, answer a SOAP `PlayResponse` on every
    /// later one.
    DropFirstThenSoap,
}

struct Listener {
    addr: std::net::SocketAddr,
    accepted: Arc<AtomicUsize>,
    /// Every request read in full, in order of arrival.
    requests: Arc<Mutex<Vec<String>>>,
    accept_loop: tokio::task::JoinHandle<()>,
}

/// A test that ends must not leave its listener accepting for the rest of
/// the binary's run.
impl Drop for Listener {
    fn drop(&mut self) {
        self.accept_loop.abort();
    }
}

impl Listener {
    async fn start(behaviour: Behaviour) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let accepted = Arc::new(AtomicUsize::new(0));
        let count = accepted.clone();
        let requests = Arc::new(Mutex::new(Vec::new()));
        let seen = requests.clone();
        let accept_loop = tokio::spawn(async move {
            loop {
                let Ok((sock, _)) = listener.accept().await else {
                    return;
                };
                let nth = count.fetch_add(1, Ordering::SeqCst);
                tokio::spawn(serve(sock, behaviour, nth, seen.clone()));
            }
        });
        Self {
            addr,
            accepted,
            requests,
            accept_loop,
        }
    }

    fn base(&self) -> String {
        format!("http://{}", self.addr)
    }

    fn accepted(&self) -> usize {
        self.accepted.load(Ordering::SeqCst)
    }
}

async fn serve(
    mut sock: TcpStream,
    behaviour: Behaviour,
    nth: usize,
    requests: Arc<Mutex<Vec<String>>>,
) {
    match behaviour {
        Behaviour::Hang => {
            // Hold the socket open until the client gives up and closes it.
            let mut buf = [0u8; 1024];
            while matches!(sock.read(&mut buf).await, Ok(n) if n > 0) {}
        }
        Behaviour::Drop => {
            read_request(&mut sock).await;
        }
        Behaviour::DropFirstThenOk => {
            read_request(&mut sock).await;
            if nth > 0 {
                answer(&mut sock, "OK").await;
            }
        }
        Behaviour::DropFirstThenSoap => {
            let request = read_request(&mut sock).await;
            requests.lock().unwrap().push(request);
            if nth > 0 {
                answer(
                    &mut sock,
                    "<s:Envelope xmlns:s=\"http://schemas.xmlsoap.org/soap/envelope/\"><s:Body>\
                     <u:PlayResponse xmlns:u=\"urn:schemas-upnp-org:service:AVTransport:1\"/>\
                     </s:Body></s:Envelope>",
                )
                .await;
            }
        }
    }
}

async fn answer(sock: &mut TcpStream, body: &str) {
    let head = format!(
        "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
        body.len()
    );
    let _ = sock.write_all(head.as_bytes()).await;
    let _ = sock.write_all(body.as_bytes()).await;
    let _ = sock.shutdown().await;
}

/// Read through the header terminator and any `Content-Length` body, so the
/// close that follows is a clean one after a complete request. What it read
/// (all of it, or what arrived before the peer gave up).
async fn read_request(sock: &mut TcpStream) -> String {
    let mut buf = Vec::new();
    let mut chunk = [0u8; 1024];
    let head_end = loop {
        if let Some(i) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
            break i + 4;
        }
        match sock.read(&mut chunk).await {
            Ok(n) if n > 0 => buf.extend_from_slice(&chunk[..n]),
            _ => return String::from_utf8_lossy(&buf).into_owned(),
        }
    };
    let head = String::from_utf8_lossy(&buf[..head_end]).to_ascii_lowercase();
    let want: usize = head
        .lines()
        .find_map(|l| l.strip_prefix("content-length:"))
        .and_then(|v| v.trim().parse().ok())
        .unwrap_or(0);
    while buf.len() < head_end + want {
        match sock.read(&mut chunk).await {
            Ok(n) if n > 0 => buf.extend_from_slice(&chunk[..n]),
            _ => break,
        }
    }
    String::from_utf8_lossy(&buf).into_owned()
}

/// The clients retry inline, so by the time a call returns every attempt it
/// will make has been counted. This wait is for the other kind of failure:
/// a resend that was moved to the background, which would arrive after the
/// clients' 100ms gap between attempts. A slow machine only makes it wait
/// longer than needed.
async fn past_the_retry_gap() {
    tokio::time::sleep(Duration::from_millis(400)).await;
}

async fn assert_sent_once(cmd: DeviceCmd) {
    let l = Listener::start(Behaviour::Drop).await;
    let client = WiimClient::with_base(l.base());
    assert!(client.send(&cmd).await.is_err());
    past_the_retry_gap().await;
    assert_eq!(l.accepted(), 1, "{cmd:?} was sent again");
}

#[tokio::test]
async fn toggle_is_never_sent_again_after_the_connection_dies() {
    assert_sent_once(DeviceCmd::Toggle).await;
}

#[tokio::test]
async fn next_is_never_sent_again_after_the_connection_dies() {
    assert_sent_once(DeviceCmd::Next).await;
}

#[tokio::test]
async fn prev_is_never_sent_again_after_the_connection_dies() {
    assert_sent_once(DeviceCmd::Prev).await;
}

#[tokio::test]
async fn an_idempotent_command_is_sent_three_times_before_giving_up() {
    let l = Listener::start(Behaviour::Drop).await;
    let client = WiimClient::with_base(l.base());
    assert!(
        client
            .send(&DeviceCmd::Volume(Volume::new(30)))
            .await
            .is_err()
    );
    assert_eq!(l.accepted(), 3);
    past_the_retry_gap().await;
    assert_eq!(l.accepted(), 3, "a fourth attempt was made");
}

#[tokio::test]
async fn a_read_is_sent_three_times_before_giving_up() {
    let l = Listener::start(Behaviour::Drop).await;
    let client = WiimClient::with_base(l.base());
    assert!(client.status_ex().await.is_err());
    assert_eq!(l.accepted(), 3);
    past_the_retry_gap().await;
    assert_eq!(l.accepted(), 3, "a fourth attempt was made");
}

#[tokio::test]
async fn a_timeout_is_never_retried_even_for_an_idempotent_command() {
    let l = Listener::start(Behaviour::Hang).await;
    let client = WiimClient::with_timeout(l.base(), Duration::from_millis(150));
    let err = client
        .send(&DeviceCmd::Volume(Volume::new(30)))
        .await
        .unwrap_err();
    assert!(matches!(err, WiimError::Timeout { .. }), "{err:?}");
    past_the_retry_gap().await;
    assert_eq!(l.accepted(), 1);
}

#[tokio::test]
async fn an_idempotent_command_succeeds_when_the_second_attempt_is_answered() {
    let l = Listener::start(Behaviour::DropFirstThenOk).await;
    let client = WiimClient::with_base(l.base());
    client
        .send(&DeviceCmd::Volume(Volume::new(30)))
        .await
        .expect("the retry should have reached the answering connection");
    assert_eq!(l.accepted(), 2);
}

#[tokio::test]
async fn an_upnp_action_is_sent_three_times_before_giving_up() {
    let l = Listener::start(Behaviour::Drop).await;
    let client = WiimClient::with_base(l.base());
    let service = Service {
        service_type: "urn:schemas-upnp-org:service:AVTransport:1".into(),
        control_url: format!("{}/control", l.base()),
    };
    let out = upnp::soap(
        client.http(),
        &service,
        Action::Play,
        &[("InstanceID", "0")],
    )
    .await;
    assert!(out.is_err());
    assert_eq!(l.accepted(), 3);
    past_the_retry_gap().await;
    assert_eq!(l.accepted(), 3, "a fourth attempt was made");
}

fn av_transport(l: &Listener) -> Service {
    Service {
        service_type: "urn:schemas-upnp-org:service:AVTransport:1".into(),
        control_url: format!("{}/control", l.base()),
    }
}

#[tokio::test]
async fn an_upnp_action_succeeds_when_the_second_attempt_is_answered_and_sends_the_same_request() {
    let l = Listener::start(Behaviour::DropFirstThenSoap).await;
    let client = WiimClient::with_base(l.base());
    upnp::soap(
        client.http(),
        &av_transport(&l),
        Action::Play,
        &[("InstanceID", "0")],
    )
    .await
    .expect("the retry should have reached the answering connection");
    assert_eq!(l.accepted(), 2);
    let requests = l.requests.lock().unwrap();
    assert_eq!(requests.len(), 2);
    assert_eq!(requests[0], requests[1], "the resend differs from the send");
    assert!(requests[1].contains("<InstanceID>0</InstanceID>"));
    assert!(
        requests[1]
            .to_ascii_lowercase()
            .contains("soapaction: \"urn:schemas-upnp-org:service:avtransport:1#play\"")
    );
}

#[tokio::test]
async fn an_upnp_action_that_times_out_is_never_retried() {
    let l = Listener::start(Behaviour::Hang).await;
    let client = WiimClient::with_timeout(l.base(), Duration::from_millis(150));
    let err = upnp::soap(
        client.http(),
        &av_transport(&l),
        Action::Play,
        &[("InstanceID", "0")],
    )
    .await
    .unwrap_err();
    assert!(matches!(err, UpnpError::Timeout { .. }), "{err:?}");
    past_the_retry_gap().await;
    assert_eq!(l.accepted(), 1);
}
