//! Shared pieces of stream-idle: platform clients, credentials, config, the
//! slot scheduler and the daemon's IPC types.

pub mod config;
pub mod ipc;
pub mod kick;
pub mod login;
pub mod scheduler;
pub mod secrets;
pub mod stats;
pub mod twitch;
pub mod twitch_pubsub;

use std::fmt;

/// The platform rejected the saved login. Find it with [`is_unauthorized`].
#[derive(Debug)]
pub struct Unauthorized(pub &'static str);

impl fmt::Display for Unauthorized {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{} rejected the saved login: log in again", self.0)
    }
}

impl std::error::Error for Unauthorized {}

pub fn is_unauthorized(e: &anyhow::Error) -> bool {
    e.chain().any(|c| c.is::<Unauthorized>())
}

/// One TLS backend (rustls + aws-lc-rs, with post-quantum key exchange) for
/// HTTP and websockets. Call once at startup, before any client is built.
pub fn init_tls() {
    // An error only means a provider is already installed.
    let _ = rustls::crypto::aws_lc_rs::default_provider().install_default();
}
