//! stream-idle spike: prove that headless watching earns Twitch and Kick channel points.
//!
//! Commands:
//!   stream-idle twitch-login                       device-code login, token saved in the OS keyring
//!   stream-idle twitch-logout                      revoke the token and delete it from the keyring
//!   stream-idle twitch-watch [--interval SECS] CHANNEL...
//!   stream-idle kick-login                         paste the kick.com session_token, saved in the keyring
//!   stream-idle kick-logout                        delete the Kick token from the keyring
//!   stream-idle kick-watch CHANNEL...
//!
//! The watch commands print every balance change (and Twitch bonus claim), and
//! append them to $XDG_STATE_HOME/stream-idle/<platform>-spike.csv so the gain
//! per channel can be compared afterwards (for example, to check the 2-channel limit).

mod kick;
mod secrets;
mod twitch;

use std::fs::{self, File, OpenOptions};
use std::io::Write as _;
use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::sync::Arc;
use std::sync::atomic::{AtomicU32, Ordering};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result, anyhow, bail};
use zeroize::Zeroizing;

use crate::kick::{ChannelInfo, Kick};
use crate::twitch::Twitch;

const USAGE: &str = "usage:
  stream-idle twitch-login
  stream-idle twitch-logout
  stream-idle twitch-watch [--interval SECS] CHANNEL...
  stream-idle kick-login
  stream-idle kick-logout
  stream-idle kick-watch CHANNEL...";

fn main() {
    if let Err(e) = run() {
        eprintln!("error: {e:#}");
        std::process::exit(1);
    }
}

fn run() -> Result<()> {
    // One TLS backend (aws-lc-rs, with post-quantum key exchange) for HTTP and websockets; an error only means it is already set.
    let _ = rustls::crypto::aws_lc_rs::default_provider().install_default();
    let args: Vec<String> = std::env::args().skip(1).collect();
    match args.first().map(String::as_str) {
        Some("twitch-login") => twitch_login(),
        Some("twitch-logout") => twitch_logout(),
        Some("twitch-watch") => twitch_watch(&args[1..]),
        Some("kick-login") => kick_login(),
        Some("kick-logout") => kick_logout(),
        Some("kick-watch") => kick_watch(&args[1..]),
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
    let mut log = CsvLog::open("twitch-spike.csv")?;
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

/// Accepts "name", "Name", "https://www.twitch.tv/name" or "https://kick.com/name".
fn channel_login(arg: &str) -> String {
    arg.trim().trim_end_matches('/').rsplit('/').next().unwrap_or_default().to_lowercase()
}

// The embedded login window (WebKitGTK) was removed from the spike: on kick.com
// its web process grew to ~19 GB. It returns in the GUI phase with a memory cap,
// autoplay off and GPU off. Until then the session_token is pasted.
fn kick_login() -> Result<()> {
    let raw = Zeroizing::new(rpassword::prompt_password(
        "Paste your kick.com session_token cookie (input is hidden): ",
    )?);
    let token = clean_pasted_token(&raw);
    if token.is_empty() {
        bail!("nothing was pasted: nothing saved");
    }
    // The cookie is URL-encoded ("123%7Cabc"); try it as-is, then decoded ("123|abc").
    let mut candidates = vec![token.clone()];
    if token.contains("%7C") || token.contains("%7c") {
        candidates.push(Zeroizing::new(token.replace("%7C", "|").replace("%7c", "|")));
    }
    let accepted = runtime()?.block_on(async {
        for c in candidates {
            if let Some(name) = Kick::new(&c)?.me().await? {
                return anyhow::Ok(Some((c, name)));
            }
        }
        anyhow::Ok(None)
    })?;
    let Some((token, name)) = accepted else {
        bail!(
            "Kick did not accept this token: nothing saved.\n  What was read: {}",
            describe_token(&token)
        );
    };
    secrets::save_kick(&token)?;
    println!("Logged in to Kick as {name}. Token saved in the OS keyring (service \"stream-idle\").");
    Ok(())
}

/// Accepts the bare value, `session_token=value`, quotes and stray whitespace.
fn clean_pasted_token(raw: &str) -> Zeroizing<String> {
    let t = raw.trim();
    let t = t.strip_prefix("session_token=").unwrap_or(t);
    Zeroizing::new(t.trim_matches(|c: char| c == '"' || c == '\'' || c.is_whitespace()).to_owned())
}

/// Shape of a token for troubleshooting, without revealing it.
fn describe_token(t: &str) -> String {
    let digits = t.chars().take_while(char::is_ascii_digit).count();
    let shape = if t.starts_with("kat_") {
        "starts with kat_ (expected shape)"
    } else if digits > 0 && (t[digits..].starts_with("%7C") || t[digits..].starts_with('|')) {
        "number then %7C (expected shape)"
    } else {
        "unexpected shape: copy the whole Value of the session_token cookie"
    };
    format!("{} characters, {shape}", t.chars().count())
}

fn kick_logout() -> Result<()> {
    secrets::delete_kick()?;
    println!(
        "Kick token deleted from the keyring. Kick may keep that session valid on its side until it expires."
    );
    Ok(())
}

fn kick_watch(args: &[String]) -> Result<()> {
    let slugs: Vec<String> = args.iter().map(|a| channel_login(a)).filter(|s| !s.is_empty()).collect();
    if slugs.is_empty() {
        bail!("give at least one channel\n{USAGE}");
    }
    let token = secrets::load_kick()?
        .ok_or_else(|| anyhow!("not logged in: run `stream-idle kick-login` first"))?;
    let mut log = CsvLog::open("kick-spike.csv")?;
    println!("Logging to {}", log.path.display());

    runtime()?.block_on(async {
        let kick = Kick::new(&token)?;
        let name = kick
            .me()
            .await?
            .ok_or_else(|| anyhow!("the saved Kick session is invalid or expired: run `stream-idle kick-login`"))?;
        println!("Logged in to Kick as {name}.");
        kick_watch_loop(kick, slugs, &mut log).await
    })
}

struct KickChan {
    slug: String,
    events: Arc<AtomicU32>,
    first_balance: Option<i64>,
    balance: Option<i64>,
}

async fn kick_watch_loop(kick: Kick, slugs: Vec<String>, log: &mut CsvLog) -> Result<()> {
    let clock = Instant::now();
    let mut chans = Vec::new();
    for slug in slugs {
        match kick.channel(&slug).await? {
            Some(_) => chans.push(KickChan {
                slug,
                events: Arc::default(),
                first_balance: None,
                balance: None,
            }),
            None => eprintln!("skipping {slug}: channel not found"),
        }
    }
    if chans.is_empty() {
        bail!("no valid channels");
    }
    if chans.len() > 2 {
        println!(
            "Watching {} channels. Kick reportedly pays points on only 2 at a time: \
             compare the gain per channel at the end.",
            chans.len()
        );
    }
    println!("Balances checked every 60s. Press Ctrl-C to stop and see the summary.");

    let mut tasks = tokio::task::JoinSet::new();
    for c in &chans {
        tasks.spawn(kick_channel_task(kick.clone(), c.slug.clone(), c.events.clone(), clock));
    }

    let poll = async {
        let mut tick = tokio::time::interval(Duration::from_secs(60));
        loop {
            tick.tick().await;
            for c in chans.iter_mut() {
                let say = |msg: String| println!("[{}] {:<16} {msg}", hms(clock), c.slug);
                match kick.points(&c.slug).await {
                    Ok(p) => {
                        match c.balance {
                            None => {
                                c.first_balance = Some(p);
                                say(format!("balance {p}"));
                                log.row(clock, &c.slug, "start", Some(p), None);
                            }
                            Some(prev) if prev != p => {
                                say(format!("balance {p} ({:+})", p - prev));
                                log.row(clock, &c.slug, "balance", Some(p), Some(p - prev));
                            }
                            Some(_) => {}
                        }
                        c.balance = Some(p);
                    }
                    Err(e) => say(format!("points check failed: {e:#}")),
                }
            }
        }
    };
    tokio::select! {
        _ = poll => {}
        _ = tokio::signal::ctrl_c() => {}
    }
    tasks.abort_all();

    println!("\n--- summary after {} ---", hms(clock));
    for c in &chans {
        let gain = match (c.first_balance, c.balance) {
            (Some(a), Some(b)) => (b - a).to_string(),
            _ => "?".into(),
        };
        println!(
            "{:<20} watch events sent {:>4}  points gained {:>6}",
            c.slug,
            c.events.load(Ordering::Relaxed),
            gain
        );
    }
    Ok(())
}

/// Watches one Kick channel whenever it is live, reconnecting as needed.
async fn kick_channel_task(kick: Kick, slug: String, events: Arc<AtomicU32>, clock: Instant) {
    let say = |msg: &str| println!("[{}] {:<16} {msg}", hms(clock), slug);
    let mut announced_offline = false;
    let mut backoff = Duration::from_secs(5);
    loop {
        match kick.channel(&slug).await {
            Ok(Some(ChannelInfo { live: Some(live) })) => {
                announced_offline = false;
                let (enabled, interval) = kick.points_settings(&slug).await;
                if !enabled {
                    say("live, but this channel has points disabled: not watching");
                    tokio::time::sleep(Duration::from_secs(600)).await;
                    continue;
                }
                say(&format!("live: watching (watch event every {}s)", interval.as_secs()));
                let started = Instant::now();
                tokio::select! {
                    r = kick.watch(&live, interval, &events) => {
                        if started.elapsed() > Duration::from_secs(120) {
                            backoff = Duration::from_secs(5);
                        }
                        if let Err(e) = r {
                            say(&format!("{e:#}; reconnecting in {}s", backoff.as_secs()));
                        }
                        tokio::time::sleep(backoff).await;
                        backoff = (backoff * 2).min(Duration::from_secs(120));
                    }
                    () = until_stream_changes(&kick, &slug, live.livestream_id) => {
                        say("stream ended or restarted");
                    }
                }
            }
            Ok(Some(_)) => {
                if !announced_offline {
                    say("offline: checking again every 2 min");
                    announced_offline = true;
                }
                tokio::time::sleep(Duration::from_secs(120)).await;
            }
            Ok(None) => {
                say("channel not found: stopped");
                return;
            }
            Err(e) => {
                say(&format!("live check failed: {e:#}"));
                tokio::time::sleep(Duration::from_secs(30)).await;
            }
        }
    }
}

/// Returns when the channel goes offline or starts a different stream.
async fn until_stream_changes(kick: &Kick, slug: &str, livestream_id: u64) {
    loop {
        tokio::time::sleep(Duration::from_secs(120)).await;
        match kick.channel(slug).await {
            Ok(Some(ChannelInfo { live: Some(l) })) if l.livestream_id == livestream_id => {}
            Ok(_) => return,
            Err(_) => {} // transient: check again later
        }
    }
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
    fn open(name: &str) -> Result<Self> {
        let dir = std::env::var_os("XDG_STATE_HOME")
            .map(PathBuf::from)
            .or_else(|| std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".local/state")))
            .ok_or_else(|| anyhow!("neither XDG_STATE_HOME nor HOME is set"))?
            .join("stream-idle");
        fs::create_dir_all(&dir).with_context(|| format!("cannot create {}", dir.display()))?;
        let path = dir.join(name);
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

#[cfg(test)]
mod kick_token_tests {
    use super::{clean_pasted_token, describe_token};

    #[test]
    fn pasted_token_is_cleaned() {
        assert_eq!(clean_pasted_token("  session_token=123%7Cabc \n").as_str(), "123%7Cabc");
        assert_eq!(clean_pasted_token("\"kat_xyz\"").as_str(), "kat_xyz");
    }

    #[test]
    fn token_shape_is_described_without_the_value() {
        assert!(describe_token("123%7Cabc").contains("number then %7C"));
        assert!(describe_token("kat_secret").contains("kat_"));
        assert!(!describe_token("kat_secret").contains("secret"));
        assert!(describe_token("hello").contains("unexpected"));
    }
}
