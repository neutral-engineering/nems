//! nems: control a WiiM (LinkPlay) streamer and browse DLNA libraries from
//! a terminal UI and an embedded web UI, both thin clients of one
//! [`controller::Controller`].

pub mod controller;
pub mod imports;
pub mod ingest;
pub mod library;
pub mod mediaserver;
pub mod model;
pub mod playlists;
pub mod process;
pub mod server;
pub mod sleevenote;
pub mod tui;
pub mod upnp;
pub mod wiim;

pub use controller::{
    ArtError, Config, ControlError, Controller, DevicePorts, Discovery, SleevenoteConfig,
};

/// What this program is called, from `Cargo.toml`: the one place the name is
/// written, so that a rename is one line there. Everything that assembles
/// the name into a value (the user agent, the SSDP `SERVER:` header, the
/// default library name, the state and data directories, the metadata
/// database) goes through this or `env!("CARGO_PKG_NAME")`, which is the
/// same thing for the places that need a literal (`concat!`).
pub const NAME: &str = env!("CARGO_PKG_NAME");

/// The build, as stamped by `build.rs` (`YYYY-MM-DD-sha7[-dirty]`).
pub const VERSION: &str = env!("NEMS_VERSION");

use std::time::Duration;

/// Default connect and request timeout for short LAN calls. Callers with
/// longer transfers override `.timeout(...)` while keeping the 3 s connect
/// bound unless they explicitly clamp it lower.
pub(crate) const DEFAULT_TIMEOUT: Duration = Duration::from_secs(3);

/// The one place nems names its TLS crypto provider: ring, as `Cargo.toml`
/// says and why (vendored, no cmake).
///
/// rustls 0.23.48 deprecates this constructor because ring has no
/// post-quantum key exchange, steering callers to aws-lc-rs. That is a
/// choice of dependency, not a slip to fix here, so the lint is allowed in
/// this one spot and every caller goes through it.
#[allow(deprecated)]
pub(crate) fn crypto_provider() -> rustls::crypto::CryptoProvider {
    rustls::crypto::ring::default_provider()
}

/// Every HTTP client starts here: reqwest is built without a bundled crypto
/// provider (see [`crypto_provider`]), so install it once before the first
/// client is made. Public so that a test which starts no nems code of its
/// own still gets its client, and the provider, from here.
pub fn http_client_builder() -> reqwest::ClientBuilder {
    static PROVIDER: std::sync::Once = std::sync::Once::new();
    PROVIDER.call_once(|| {
        // Err only means someone installed one already, which is fine.
        let _ = crypto_provider().install_default();
    });
    reqwest::Client::builder()
        .user_agent(concat!(
            env!("CARGO_PKG_NAME"),
            "/",
            env!("CARGO_PKG_VERSION")
        ))
        .connect_timeout(DEFAULT_TIMEOUT)
        .timeout(DEFAULT_TIMEOUT)
}
