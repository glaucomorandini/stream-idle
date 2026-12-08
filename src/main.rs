//! stream-idle spike: prove that headless watching earns Twitch channel points.
//!
//! Commands:
//!   stream-idle twitch-login                       device-code login, token saved in the OS keyring
//!   stream-idle twitch-logout                      revoke the token and delete it from the keyring
//!   stream-idle twitch-watch [--interval SECS] CHANNEL...
//!
//! twitch-watch prints every balance change and bonus claim, and appends them
//! to $XDG_STATE_HOME/stream-idle/twitch-spike.csv so the gain per channel can
//! be compared afterwards (for example, to check the 2-channel limit).

mod secrets;
mod twitch;

use std::fs::{self, File, OpenOptions};
use std::io::Write as _;
use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result, anyhow, bail};

use crate::twitch::Twitch;

const USAGE: &str = "usage:
  stream-idle twitch-login
  stream-idle twitch-logout
  stream-idle twitch-watch [--interval SECS] CHANNEL...";

fn main() {
    if let Err(e) = run() {
        eprintln!("error: {e:#}");
        std::process::exit(1);
    }
}

fn run() -> Result<()> {
    let args: Vec<String> = std::env::args().skip(1).collect();
    match args.first().map(String::as_str) {
        Some("twitch-login") => twitch_login(),
        Some("twitch-logout") => twitch_logout(),
        Some("twitch-watch") => twitch_watch(&args[1..]),
        _ => {
            eprintln!("{USAGE}");
            std::process::exit(2);
        }
    }
}

fn runtime() -> Result<tokio::runtime::Runtime> {
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .context("cannot start the async runtime")
}

// Keyring calls stay outside the async runtime: the Secret Service client blocks.

fn twitch_login() -> Result<()> {
    let creds = runtime()?.block_on(async {
        let http = twitch::http_client()?;
        let code = twitch::start_device_login(&http).await?;
        println!("Open {} and enter the code: {}", code.verification_uri, code.user_code);
        let _ = Command::new("xdg-open")
            .arg(&code.verification_uri)
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn();
        println!("Waiting for you to approve the login...");
        let creds = twitch::finish_device_login(&http, code).await?;
        let id = twitch::validate(&http, &creds.access_token).await?;
        println!("Logged in as {}.", id.login);
        anyhow::Ok(creds)
    })?;
    secrets::save_twitch(&creds)?;
    println!("Token saved in the OS keyring (service \"stream-idle\").");
    Ok(())
}

fn twitch_logout() -> Result<()> {
    let Some(creds) = secrets::load_twitch()? else {
        println!("Not logged in.");
        return Ok(());
    };
    let revoked = runtime()?.block_on(async {
        twitch::revoke(&twitch::http_client()?, &creds.access_token).await
    });
    if let Err(e) = revoked {
        eprintln!("warning: could not revoke the token at Twitch: {e:#}");
    }
    secrets::delete_twitch()?;
    println!("Token deleted from the keyring.");
    Ok(())
}

fn twitch_watch(args: &[String]) -> Result<()> {
    let mut interval = Duration::from_secs(60);
    let mut logins = Vec::new();
    let mut it = args.iter();
    while let Some(a) = it.next() {
        if a == "--interval" {
            let secs: u64 = it
                .next()
                .ok_or_else(|| anyhow!("--interval needs a value"))?
                .parse()
                .context("--interval must be a number of seconds")?;
            if secs < 10 {
                bail!("--interval must be at least 10 seconds");
            }
            interval = Duration::from_secs(secs);
        } else {
            logins.push(channel_login(a));
        }
    }
    if logins.is_empty() {
        bail!("give at least one channel\n{USAGE}");
    }

    let creds = secrets::load_twitch()?
        .ok_or_else(|| anyhow!("not logged in: run `stream-idle twitch-login` first"))?;
    let mut log = CsvLog::open()?;
    println!("Logging to {}", log.path.display());

    runtime()?.block_on(async {
        let http = twitch::http_client()?;
        let id = twitch::validate(&http, &creds.access_token).await?;
        match id.expires_in {
            0 => println!("Logged in as {} (token does not expire).", id.login),
            s => println!("Logged in as {} (token expires in {}h).", id.login, s / 3600),
        }
        let tw = Twitch::new(http, &creds.access_token, id.user_id).await?;
        watch(tw, logins, interval, &mut log).await
    })
}

/// Accepts "name", "Name" or "https://www.twitch.tv/name".
fn channel_login(arg: &str) -> String {
    arg.trim().trim_end_matches('/').rsplit('/').next().unwrap_or_default().to_lowercase()
}

struct Chan {
    login: String,
    id: String,
    live: bool,
    first_balance: Option<i64>,
    balance: Option<i64>,
    minutes: u32,
    claims: u32,
}

async fn watch(mut tw: Twitch, logins: Vec<String>, interval: Duration, log: &mut CsvLog) -> Result<()> {
    let clock = Instant::now();
    let mut chans = Vec::new();
    for login in logins {
        match tw.channel_id(&login).await? {
            Some(id) => chans.push(Chan {
                login,
                id,
                live: false,
                first_balance: None,
                balance: None,
                minutes: 0,
                claims: 0,
            }),
            None => eprintln!("skipping {login}: channel not found"),
        }
    }
    if chans.is_empty() {
        bail!("no valid channels");
    }
    if chans.len() > 2 {
        println!(
            "Watching {} channels. Twitch reportedly pays points on only 2 at a time: \
             compare the gain per channel at the end.",
            chans.len()
        );
    }
    println!("Every {}s. Press Ctrl-C to stop and see the summary.", interval.as_secs());

    let run = async {
        let mut tick = tokio::time::interval(interval);
        tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        loop {
            tick.tick().await;
            for c in chans.iter_mut() {
                step(&mut tw, c, log, clock).await;
            }
        }
    };
    tokio::select! {
        _ = run => {}
        _ = tokio::signal::ctrl_c() => {}
    }

    println!("\n--- summary after {} ---", hms(clock));
    for c in &chans {
        let gain = match (c.first_balance, c.balance) {
            (Some(a), Some(b)) => (b - a).to_string(),
            _ => "?".into(),
        };
        println!(
            "{:<20} minutes sent {:>4}  bonus claims {:>3}  points gained {:>6}",
            c.login, c.minutes, c.claims, gain
        );
    }
    Ok(())
}

async fn step(tw: &mut Twitch, c: &mut Chan, log: &mut CsvLog, clock: Instant) {
    let say = |msg: String| println!("[{}] {:<16} {msg}", hms(clock), c.login);

    match tw.stream_info(&c.login).await {
        Ok(info) => {
            if info.is_some() != c.live {
                c.live = info.is_some();
                let ev = if c.live { "live" } else { "offline" };
                say(ev.into());
                log.row(clock, &c.login, ev, c.balance, None);
            }
            if let Some(s) = info {
                match tw.watch_minute(&c.login, &c.id, &s).await {
                    Ok(()) => c.minutes += 1,
                    Err(e) => say(format!("watch failed: {e:#}")),
                }
            }
        }
        Err(e) => say(format!("live check failed: {e:#}")),
    }

    match tw.points(&c.login).await {
        Ok(p) => {
            match c.balance {
                None => {
                    c.first_balance = Some(p.balance);
                    say(format!("balance {}", p.balance));
                    log.row(clock, &c.login, "start", Some(p.balance), None);
                }
                Some(prev) if prev != p.balance => {
                    let delta = p.balance - prev;
                    say(format!("balance {} ({delta:+})", p.balance));
                    log.row(clock, &c.login, "balance", Some(p.balance), Some(delta));
                }
                Some(_) => {}
            }
            c.balance = Some(p.balance);
            if let Some(claim) = p.claim_id {
                match tw.claim_bonus(&c.id, &claim).await {
                    Ok(()) => {
                        c.claims += 1;
                        say("bonus chest claimed".into());
                        log.row(clock, &c.login, "claim", c.balance, None);
                    }
                    Err(e) => say(format!("bonus claim failed: {e:#}")),
                }
            }
        }
        Err(e) => say(format!("points check failed: {e:#}")),
    }
}

fn hms(clock: Instant) -> String {
    let s = clock.elapsed().as_secs();
    format!("{:02}:{:02}:{:02}", s / 3600, s / 60 % 60, s % 60)
}

struct CsvLog {
    path: PathBuf,
    file: File,
}

impl CsvLog {
    fn open() -> Result<Self> {
        let dir = std::env::var_os("XDG_STATE_HOME")
            .map(PathBuf::from)
            .or_else(|| std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".local/state")))
            .ok_or_else(|| anyhow!("neither XDG_STATE_HOME nor HOME is set"))?
            .join("stream-idle");
        fs::create_dir_all(&dir).with_context(|| format!("cannot create {}", dir.display()))?;
        let path = dir.join("twitch-spike.csv");
        let new = !path.exists();
        let mut file = OpenOptions::new()
            .create(true)
            .append(true)
            .open(&path)
            .with_context(|| format!("cannot open {}", path.display()))?;
        if new {
            writeln!(file, "unix_time,elapsed,channel,event,balance,delta")?;
        }
        Ok(Self { path, file })
    }

    fn row(&mut self, clock: Instant, channel: &str, event: &str, balance: Option<i64>, delta: Option<i64>) {
        let now = SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |d| d.as_secs());
        let opt = |v: Option<i64>| v.map(|n| n.to_string()).unwrap_or_default();
        let line = format!("{now},{},{channel},{event},{},{}", hms(clock), opt(balance), opt(delta));
        if let Err(e) = writeln!(self.file, "{line}") {
            eprintln!("warning: cannot write the CSV log: {e}");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::channel_login;

    #[test]
    fn channel_login_accepts_names_and_urls() {
        assert_eq!(channel_login("SomeOne"), "someone");
        assert_eq!(channel_login("https://www.twitch.tv/SomeOne/"), "someone");
        assert_eq!(channel_login("  name "), "name");
    }
}
