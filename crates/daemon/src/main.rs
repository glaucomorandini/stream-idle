//! stream-idled: farms Twitch and Kick channel points headless (no video, no audio).
//!
//! Commands:
//!   stream-idled [run]        run the daemon (normally as a systemd user service)
//!   stream-idled status       show what the running daemon is doing
//!   stream-idled reload       make the running daemon re-read config.toml
//!   stream-idled twitch-login | twitch-logout [--account ID]
//!   stream-idled kick-login   | kick-logout   [--account ID]
//!
//! The daemon runs a Twitch and a Kick farm for every account in the config.
//! Config: ~/.config/stream-idle/config.toml. Logins: OS keyring, per account.
//! Points history: ~/.local/state/stream-idle/points.csv. Logs: stdout/stderr (journald).

mod errors;
mod farm_kick;
mod farm_twitch;
mod kick_shared;
mod login;
mod server;
mod shared;

use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use anyhow::{Context, Result, anyhow, bail};
use stream_idle_core::config::{self, Config, MAIN_ACCOUNT, Mode};
use stream_idle_core::ipc::{self, PlatformStatus, Request};
use stream_idle_core::rewards::Bonus;
use stream_idle_core::stats::PointsLog;
use stream_idle_core::{redeem, secrets};
use tokio::sync::watch;
use tokio::task::{AbortHandle, JoinSet};

use crate::kick_shared::KickShared;
use crate::shared::Shared;

const USAGE: &str = "usage:
  stream-idled [run]       run the daemon
  stream-idled status      show what the daemon is doing
  stream-idled reload      re-read config.toml
  stream-idled twitch-login | twitch-logout [--account ID]
  stream-idled kick-login   | kick-logout   [--account ID]
  stream-idled rewards <twitch|kick> CHANNEL [--account ID]                    list the PokeIdle rewards
  stream-idled redeem  <twitch|kick> CHANNEL <xp|capture|shiny> COST [--account ID]
--account picks the account from config.toml (default: main).";

fn main() {
    stream_idle_core::init_tls();
    if let Err(e) = run() {
        eprintln!("error: {e:#}");
        std::process::exit(1);
    }
}

fn run() -> Result<()> {
    let mut args: Vec<String> = std::env::args().skip(1).collect();
    let account = take_account(&mut args)?;
    let cmd = args.first().map(String::as_str);
    if account.is_some() && matches!(cmd, None | Some("run" | "status" | "reload")) {
        bail!("--account is not used by this command\n{USAGE}");
    }
    match cmd {
        None | Some("run") => daemon(),
        Some("status") => print_status(),
        Some("reload") => {
            ipc::send(&Request::Reload)?;
            println!("Config reloaded.");
            Ok(())
        }
        Some("twitch-login") => login::twitch_login(&known_account(account)?),
        Some("twitch-logout") => login::twitch_logout(&known_account(account)?),
        Some("kick-login") => login::kick_login(&known_account(account)?),
        Some("kick-logout") => login::kick_logout(&known_account(account)?),
        Some("rewards") => rewards_cmd(&args[1..], &known_account(account)?),
        Some("redeem") => redeem_cmd(&args[1..], &known_account(account)?),
        _ => {
            eprintln!("{USAGE}");
            std::process::exit(2);
        }
    }
}

/// Removes `--account ID` (or `--account=ID`) from the arguments.
fn take_account(args: &mut Vec<String>) -> Result<Option<String>> {
    let Some(i) = args
        .iter()
        .position(|a| a == "--account" || a.starts_with("--account="))
    else {
        return Ok(None);
    };
    let flag = args.remove(i);
    let id = match flag.strip_prefix("--account=") {
        Some(id) => id.to_owned(),
        None if i < args.len() => args.remove(i),
        None => bail!("--account needs an account id\n{USAGE}"),
    };
    if args
        .iter()
        .any(|a| a == "--account" || a.starts_with("--account="))
    {
        bail!("--account is given twice");
    }
    Ok(Some(id))
}

/// The account to use (default `main`). It must be in config.toml, so no
/// login is saved for an account the daemon would never farm.
fn known_account(arg: Option<String>) -> Result<String> {
    let id = arg.unwrap_or_else(|| MAIN_ACCOUNT.into());
    let path = config::config_path()?;
    let cfg = if path.try_exists()? {
        config::load(&path)?
    } else {
        Config::default()
    };
    if cfg.account(&id).is_none() {
        let ids: Vec<&str> = cfg.accounts.iter().map(|a| a.id.as_str()).collect();
        bail!(
            "no account \"{id}\" in {}: add it there (or in the window) first. Accounts: {}",
            path.display(),
            ids.join(", ")
        );
    }
    Ok(id)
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
        tokio::task::spawn_blocking(migrate_logins).await?;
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

        let mut tasks = JoinSet::new();
        let farms = supervise(shared.clone(), cfg_rx, points);
        tasks.spawn(async move {
            if let Err(e) = farms.await {
                eprintln!("{e:#}");
            }
        });
        tasks.spawn(async move {
            if let Err(e) = server::serve(listener, shared, cfg_tx).await {
                eprintln!("control channel failed: {e:#}");
            }
        });

        tokio::select! {
            result = shutdown_signal() => result?,
            r = tasks.join_next() => eprintln!("a task ended unexpectedly: {r:?}"),
        }
        tasks.abort_all();
        #[cfg(unix)]
        server::cleanup();
        Ok(())
    })
}

/// Runs a Twitch and a Kick farm for every account in the config, starting
/// and stopping them as accounts are added to or removed from it.
async fn supervise(
    shared: Arc<Shared>,
    mut cfg_rx: watch::Receiver<Arc<Config>>,
    points: Arc<Mutex<PointsLog>>,
) -> Result<()> {
    let kick_shared = Arc::new(KickShared::default());
    let mut farms = JoinSet::new();
    let mut running: HashMap<String, [AbortHandle; 2]> = HashMap::new();
    loop {
        let ids: Vec<String> = cfg_rx
            .borrow_and_update()
            .accounts
            .iter()
            .map(|a| a.id.clone())
            .collect();
        running.retain(|id, handles| {
            if ids.contains(id) {
                return true;
            }
            for h in handles.iter() {
                h.abort();
            }
            shared.forget(id);
            println!("account {id}: removed from the config: stopped");
            false
        });
        for id in ids {
            if running.contains_key(&id) {
                continue;
            }
            println!("account {id}: starting");
            let twitch = farms.spawn(farm_twitch::run(
                id.clone(),
                shared.clone(),
                cfg_rx.clone(),
                points.clone(),
            ));
            let kick = farms.spawn(farm_kick::run(
                id.clone(),
                shared.clone(),
                cfg_rx.clone(),
                points.clone(),
                kick_shared.clone(),
            ));
            running.insert(id, [twitch, kick]);
        }
        tokio::select! {
            changed = cfg_rx.changed() => {
                if changed.is_err() {
                    return Ok(());
                }
            }
            Some(done) = farms.join_next() => {
                if let Err(e) = done
                    && e.is_panic()
                {
                    bail!("a farm crashed: {e}");
                }
            }
        }
    }
}

/// Moves the logins of the single-account versions to the account `main`.
/// Blocking (keyring): call outside the async runtime or in `spawn_blocking`.
pub fn migrate_logins() {
    match secrets::migrate_legacy() {
        Ok(moved) => {
            for platform in moved {
                println!("{platform}: login moved to account {MAIN_ACCOUNT}");
            }
        }
        Err(e) => eprintln!("warning: {e:#}"),
    }
}

async fn shutdown_signal() -> Result<()> {
    #[cfg(unix)]
    {
        use tokio::signal::unix::{SignalKind, signal};
        let mut term = signal(SignalKind::terminate())?;
        tokio::select! {
            r = tokio::signal::ctrl_c() => r?,
            _ = term.recv() => {}
        }
    }
    #[cfg(windows)]
    tokio::signal::ctrl_c().await?;
    println!("stopping");
    Ok(())
}

fn site_and_channel(args: &[String]) -> Result<(redeem::Site, String)> {
    let site = args
        .first()
        .and_then(|s| redeem::Site::parse(s))
        .ok_or_else(|| anyhow!("first argument: twitch or kick\n{USAGE}"))?;
    let channel = args
        .get(1)
        .map(|c| config::channel_name(c))
        .filter(|c| !c.is_empty())
        .ok_or_else(|| anyhow!("missing channel\n{USAGE}"))?;
    Ok((site, channel))
}

fn rewards_cmd(args: &[String], account: &str) -> Result<()> {
    let (site, channel) = site_and_channel(args)?;
    migrate_logins();
    let creds = redeem::load_creds(site, account)?;
    let list = runtime()?.block_on(redeem::list(&creds, &channel))?;
    match list.balance {
        Some(b) => println!("{channel}: {b} points (account {account})"),
        None => println!("{channel}: balance unknown (account {account})"),
    }
    if list.rewards.is_empty() {
        println!("  no PokeIdle rewards on this channel");
    }
    for r in &list.rewards {
        let blocked = r
            .blocked
            .as_deref()
            .map(|b| format!("  ({b})"))
            .unwrap_or_default();
        println!(
            "  {:<8} {:>6}  {}{blocked}",
            r.bonus.label(),
            r.cost,
            r.title
        );
    }
    Ok(())
}

fn redeem_cmd(args: &[String], account: &str) -> Result<()> {
    let (site, channel) = site_and_channel(args)?;
    let bonus = args
        .get(2)
        .and_then(|b| Bonus::parse(b))
        .ok_or_else(|| anyhow!("third argument: xp, capture or shiny\n{USAGE}"))?;
    let cost: i64 = args
        .get(3)
        .and_then(|c| c.parse().ok())
        .ok_or_else(|| anyhow!("fourth argument: the cost, as `rewards` lists it\n{USAGE}"))?;
    migrate_logins();
    let creds = redeem::load_creds(site, account)?;
    let rt = runtime()?;
    let list = rt.block_on(redeem::list(&creds, &channel))?;
    let reward = list
        .rewards
        .iter()
        .find(|r| r.bonus == bonus && r.cost == cost)
        .ok_or_else(|| {
            anyhow!(
                "no {} reward costing {cost} on {channel}: see `stream-idled rewards`",
                bonus.label()
            )
        })?;
    let done = rt.block_on(redeem::redeem(&creds, &channel, &reward.id))?;
    println!(
        "Redeemed \"{}\" on {channel} for {} points (account {account}).",
        done.title, done.cost
    );
    Ok(())
}

fn print_status() -> Result<()> {
    let status = ipc::send(&Request::Status)?
        .status
        .ok_or_else(|| anyhow!("the daemon sent no status"))?;
    if let Some(e) = &status.config_error {
        println!("config error (previous config still in use): {e}\n");
    }
    if status.accounts.is_empty() {
        println!("No accounts: nothing is farmed.");
    }
    for (i, a) in status.accounts.iter().enumerate() {
        if i > 0 {
            println!();
        }
        let nick = |p: &PlatformStatus| p.account.clone().unwrap_or_else(|| "—".into());
        println!(
            "[{}] {} — Twitch: {} · Kick: {}",
            a.id,
            a.label,
            nick(&a.twitch),
            nick(&a.kick)
        );
        print_platform("Twitch", &a.twitch);
        print_platform("Kick", &a.kick);
    }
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
    println!("  {name}: {}{account}, mode {mode}", p.state);
    for (i, slot) in p.slots.iter().enumerate() {
        let channel = slot.channel.as_deref().unwrap_or("(empty)");
        let balance = slot
            .channel
            .as_ref()
            .and_then(|c| p.balances.get(c))
            .map(|b| format!("{b} points"))
            .unwrap_or_default();
        let manual = if slot.manual { "  [manual pick]" } else { "" };
        println!("    slot {}  {channel:<20} {balance}{manual}", i + 1);
    }
    if !p.live.is_empty() {
        println!("    live from your list: {}", p.live.join(", "));
    }
    if !p.not_followed.is_empty() {
        println!("    not followed: {}", p.not_followed.join(", "));
    }
    println!("    earned since the daemon started: {}", p.earned);
    if let Some(e) = &p.last_error {
        let when = p.last_error_age_secs.map(ipc::ago).unwrap_or_default();
        println!("    last error ({when}): {e}");
    }
}

#[cfg(test)]
mod tests {
    use super::take_account;

    fn args(v: &[&str]) -> Vec<String> {
        v.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn account_flag_is_taken_out_of_the_arguments() {
        let mut a = args(&["rewards", "twitch", "chan", "--account", "alt1"]);
        assert_eq!(take_account(&mut a).unwrap().as_deref(), Some("alt1"));
        assert_eq!(a, args(&["rewards", "twitch", "chan"]));

        let mut a = args(&["--account=alt2", "kick-login"]);
        assert_eq!(take_account(&mut a).unwrap().as_deref(), Some("alt2"));
        assert_eq!(a, args(&["kick-login"]));

        let mut a = args(&["twitch-login"]);
        assert_eq!(take_account(&mut a).unwrap(), None);

        assert!(take_account(&mut args(&["twitch-login", "--account"])).is_err());
        assert!(take_account(&mut args(&["--account", "a", "--account", "b"])).is_err());
    }
}
