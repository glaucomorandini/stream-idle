#![cfg_attr(windows, windows_subsystem = "windows")]

//! stream-idle: the window for the stream-idled daemon. One tab per account:
//! see which Twitch and Kick accounts are logged in, log in, edit the channel
//! lists, mode and slots, and see what is being watched.
//!
//! `stream-idle kick-login-window --account ID` is internal: the window runs
//! it as a child process for the Kick login, so the embedded browser lives
//! (and dies) apart.

mod accounts;
mod app;
#[cfg(windows)]
mod fatal;
mod kick_window;
mod work;

use anyhow::anyhow;
use stream_idle_core::config;

fn main() {
    stream_idle_core::init_tls();
    let result = match std::env::args().nth(1).as_deref() {
        None => {
            // The Kick login child is left out: the window shows its errors.
            #[cfg(windows)]
            fatal::install_panic_hook();
            let result = app::run();
            #[cfg(windows)]
            if let Err(e) = &result {
                fatal::report(&format!("{e:#}"));
            }
            result
        }
        Some("kick-login-window") => {
            let args: Vec<String> = std::env::args().skip(2).collect();
            match args.as_slice() {
                [flag, id] if flag == "--account" && config::valid_account_id(id) => {
                    kick_window::run(id)
                }
                _ => Err(anyhow!("usage: stream-idle kick-login-window --account ID")),
            }
        }
        Some(other) => Err(anyhow!("unknown argument: {other}")),
    };
    if let Err(e) = result {
        eprintln!("error: {e:#}");
        std::process::exit(1);
    }
}
