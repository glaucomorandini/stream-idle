//! stream-idled: farms Twitch and Kick channel points headless (no video, no audio).
//!
//! Commands:
//!   stream-idled [run]        run the daemon (normally as a systemd user service)
//!   stream-idled status       show what the running daemon is doing
//!   stream-idled reload       make the running daemon re-read config.toml
//!   stream-idled twitch-login | twitch-logout
//!   stream-idled kick-login   | kick-logout
//!
//! Config: ~/.config/stream-idle/config.toml. Logins: OS keyring. Points
//! history: ~/.local/state/stream-idle/points.csv. Logs: stdout/stderr (journald).

mod errors;
mod farm_kick;
mod farm_twitch;
mod login;
mod server;
mod shared;

use std::sync::{Arc, Mutex};

use anyhow::{Context, Result, anyhow};
use stream_idle_core::config::{self, Config, Mode};
use stream_idle_core::ipc::{self, PlatformStatus, Request};
use stream_idle_core::stats::PointsLog;
use tokio::signal::unix::{SignalKind, signal};
use tokio::sync::watch;

use crate::shared::Shared;

const USAGE: &str = "usage:
  stream-idled [run]       run the daemon
  stream-idled status      show what the daemon is doing
  stream-idled reload      re-read config.toml
  stream-idled twitch-login | twitch-logout
  stream-idled kick-login   | kick-logout";

fn main() {
    stream_idle_core::init_tls();
    if let Err(e) = run() {
        eprintln!("error: {e:#}");
        std::process::exit(1);
    }
}

fn run() -> Result<()> {
    let args: Vec<String> = std::env::args().skip(1).collect();
    match args.first().map(String::as_str) {
        None | Some("run") => daemon(),
        Some("status") => print_status(),
        Some("reload") => {
            ipc::send(&Request::Reload)?;
            println!("Config reloaded.");
            Ok(())
        }
        Some("twitch-login") => login::twitch_login(),
        Some("twitch-logout") => login::twitch_logout(),
        Some("kick-login") => login::kick_login(),
        Some("kick-logout") => login::kick_logout(),
        _ => {
            eprintln!("{USAGE}");
            std::process::exit(2);
        }
    }
}

/// Single-threaded runtime: the work is a few small requests per minute.
pub fn runtime() -> Result<tokio::runtime::Runtime> {
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .context("cannot start the async runtime")
}

fn daemon() -> Result<()> {
    runtime()?.block_on(async {
        let (cfg, path, created) = config::load_or_create()?;
        println!("config: {}", path.display());
        if created {
            println!("created a config template: add channels, then run `stream-idled reload`");
        }
        let shared = Shared::new(path);
        let cfg = cfg.unwrap_or_else(|e| {
            let msg = format!("{e:#}");
            eprintln!("config error: {msg}; farming nothing until it is fixed and reloaded");
            shared.set_config_error(Some(msg));
            Config::disabled()
        });
        let listener = server::bind()?;
        let points = Arc::new(Mutex::new(PointsLog::open()?));
        let (cfg_tx, cfg_rx) = watch::channel(Arc::new(cfg));

        let mut tasks = tokio::task::JoinSet::new();
        tasks.spawn(farm_twitch::run(
            shared.clone(),
            cfg_rx.clone(),
            points.clone(),
        ));
        tasks.spawn(farm_kick::run(shared.clone(), cfg_rx, points));
        tasks.spawn(server::serve(listener, shared, cfg_tx));

        let mut term = signal(SignalKind::terminate())?;
        tokio::select! {
            _ = tokio::signal::ctrl_c() => println!("stopping (SIGINT)"),
            _ = term.recv() => println!("stopping (SIGTERM)"),
            r = tasks.join_next() => eprintln!("a task ended unexpectedly: {r:?}"),
        }
        tasks.abort_all();
        server::cleanup();
        Ok(())
    })
}

fn print_status() -> Result<()> {
    let status = ipc::send(&Request::Status)?
        .status
        .ok_or_else(|| anyhow!("the daemon sent no status"))?;
    if let Some(e) = &status.config_error {
        println!("config error (previous config still in use): {e}\n");
    }
    print_platform("Twitch", &status.twitch);
    println!();
    print_platform("Kick", &status.kick);
    Ok(())
}

fn print_platform(name: &str, p: &PlatformStatus) {
    let account = p
        .account
        .as_deref()
        .map(|a| format!(" as {a}"))
        .unwrap_or_default();
    let mode = match p.mode {
        Mode::Auto => "auto",
        Mode::Manual => "manual",
    };
    println!("{name}: {}{account}, mode {mode}", p.state);
    for (i, slot) in p.slots.iter().enumerate() {
        let channel = slot.channel.as_deref().unwrap_or("(empty)");
        let balance = slot
            .channel
            .as_ref()
            .and_then(|c| p.balances.get(c))
            .map(|b| format!("{b} points"))
            .unwrap_or_default();
        let manual = if slot.manual { "  [manual pick]" } else { "" };
        println!("  slot {}  {channel:<20} {balance}{manual}", i + 1);
    }
    if !p.live.is_empty() {
        println!("  live from your list: {}", p.live.join(", "));
    }
    if !p.not_followed.is_empty() {
        println!("  not followed: {}", p.not_followed.join(", "));
    }
    println!("  earned since the daemon started: {}", p.earned);
    if let Some(e) = &p.last_error {
        let when = p.last_error_age_secs.map(ipc::ago).unwrap_or_default();
        println!("  last error ({when}): {e}");
    }
}
