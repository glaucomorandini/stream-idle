#![cfg_attr(windows, windows_subsystem = "windows")]

//! stream-idle: the window for the stream-idled daemon. Edit the Twitch and
//! Kick channel lists, mode and slots, see what is being watched, and log in.
//!
//! `stream-idle kick-login-window` is internal: the window runs it as a child
//! process for the Kick login, so the embedded browser lives (and dies) apart.

mod app;
mod kick_window;
mod work;

use anyhow::anyhow;

fn main() {
    stream_idle_core::init_tls();
    let result = match std::env::args().nth(1).as_deref() {
        None => app::run(),
        Some("kick-login-window") => kick_window::run(),
        Some(other) => Err(anyhow!("unknown argument: {other}")),
    };
    if let Err(e) = result {
        eprintln!("error: {e:#}");
        std::process::exit(1);
    }
}
