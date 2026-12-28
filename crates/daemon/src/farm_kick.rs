//! Kick farming loop: keeps the slots filled with live channels, holds one
//! viewer socket per watched stream and tracks balances.

use std::collections::{BTreeMap, HashMap};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use anyhow::Result;
use stream_idle_core::config::{Config, Mode, PlatformConfig};
use stream_idle_core::ipc::{PlatformStatus, SlotStatus};
use stream_idle_core::kick::{Kick, Live};
use stream_idle_core::redeem::Site;
use stream_idle_core::scheduler::{self, Rng};
use stream_idle_core::stats::PointsLog;
use stream_idle_core::{Unauthorized, is_unauthorized, rate_limited, secrets};
use tokio::sync::watch;
use tokio::task::JoinHandle;
use tokio::time::Instant;

use crate::errors::LastError;
use crate::kick_shared::KickShared;
use crate::shared::Shared;

const TICK: Duration = Duration::from_secs(60);
/// How often channels outside the slots are checked for live state and balance.
const FULL_REFRESH: Duration = Duration::from_secs(180);
/// How long a "followed" answer is trusted.
const FOLLOW_TTL: Duration = Duration::from_secs(3600);
/// Pause after a 429 when Kick sends no Retry-After (clamped to 30 s..15 min).
const RATE_LIMIT_PAUSE: Duration = Duration::from_secs(120);
/// How long a channel's points settings are trusted.
const SETTINGS_TTL: Duration = Duration::from_secs(3600);

struct Session {
    kick: Kick,
    account: String,
}

struct Watcher {
    livestream_id: u64,
    task: JoinHandle<()>,
}

struct Settings {
    points_enabled: bool,
    interval: Duration,
    fetched: Instant,
}

struct Farm {
    /// Account id: whose logins and settings this farm uses.
    account: String,
    /// Log prefix: `kick[<account>]`.
    tag: String,
    shared: Arc<Shared>,
    /// Live cache, pacing and rate-limit pause shared by all accounts.
    kick_shared: Arc<KickShared>,
    points: Arc<Mutex<PointsLog>>,
    session: Option<Session>,
    blocked: bool,
    state: &'static str,
    errors: LastError,
    /// Channels Kick does not know.
    missing: Vec<String>,
    live: HashMap<String, Live>,
    settings: HashMap<String, Settings>,
    balances: BTreeMap<String, i64>,
    earned: i64,
    slots: Vec<Option<String>>,
    watchers: HashMap<String, Watcher>,
    last_full: Option<Instant>,
    rng: Rng,
    warned: HashMap<String, String>,
    /// slug -> (followed, when checked). Kick pays points only to followers.
    follows: HashMap<String, (bool, Instant)>,
}

pub async fn run(
    account: String,
    shared: Arc<Shared>,
    mut cfg_rx: watch::Receiver<Arc<Config>>,
    points: Arc<Mutex<PointsLog>>,
    kick_shared: Arc<KickShared>,
) {
    let creds = shared.creds_notify(&account, Site::Kick);
    let mut farm = Farm {
        tag: format!("kick[{account}]"),
        account,
        shared,
        kick_shared,
        points,
        session: None,
        blocked: false,
        state: "starting",
        errors: LastError::default(),
        missing: Vec::new(),
        live: HashMap::new(),
        settings: HashMap::new(),
        balances: BTreeMap::new(),
        earned: 0,
        slots: Vec::new(),
        watchers: HashMap::new(),
        last_full: None,
        rng: Rng::from_entropy(),
        warned: HashMap::new(),
        follows: HashMap::new(),
    };
    loop {
        let cfg = cfg_rx
            .borrow_and_update()
            .account(&farm.account)
            .map_or_else(PlatformConfig::off, |a| a.kick.clone());
        farm.round(&cfg).await;
        farm.publish(&cfg);

        let deadline = Instant::now() + TICK;
        tokio::select! {
            () = tokio::time::sleep_until(deadline) => {}
            changed = cfg_rx.changed() => {
                if changed.is_err() {
                    farm.stop("stopped");
                    return;
                }
                farm.last_full = None;
                farm.missing.clear();
            }
            () = creds.notified() => {
                farm.stop("starting");
                farm.session = None;
                farm.blocked = false;
            }
        }
    }
}

impl Drop for Farm {
    // Aborting the farm task does not stop the viewer sockets it spawned.
    fn drop(&mut self) {
        for (_, w) in self.watchers.drain() {
            w.task.abort();
        }
    }
}

impl Farm {
    async fn round(&mut self, cfg: &PlatformConfig) {
        if !cfg.enabled {
            self.stop("disabled");
            return;
        }
        if self.session.is_none() {
            if self.blocked {
                self.stop("login expired");
                return;
            }
            match login(&self.account).await {
                Ok(Some(s)) => {
                    println!("{}: logged in as {}", self.tag, s.account);
                    self.session = Some(s);
                    self.last_full = None;
                }
                Ok(None) => return self.stop("not logged in"),
                Err(e) => return self.fail(e),
            }
        }
        let Some(s) = self.session.take() else { return };
        match self.farm(&s, cfg).await {
            Ok(()) => {
                self.session = Some(s);
                self.state = "farming";
            }
            Err(e) if rate_limited(&e).is_some() => {
                let wait = rate_limited(&e)
                    .and_then(|r| r.retry_after)
                    .unwrap_or(RATE_LIMIT_PAUSE)
                    .clamp(Duration::from_secs(30), Duration::from_secs(900));
                let msg = format!(
                    "{e:#}: checks of every account paused for {}s",
                    wait.as_secs()
                );
                eprintln!("{}: {msg}", self.tag);
                self.errors.set(msg);
                self.kick_shared.pause(wait);
                self.session = Some(s);
                self.state = "farming";
            }
            Err(e) => self.fail(e),
        }
    }

    fn stop(&mut self, state: &'static str) {
        if self.state != state {
            println!("{}: {state}", self.tag);
        }
        self.state = state;
        self.slots.clear();
        for (_, w) in self.watchers.drain() {
            w.task.abort();
        }
    }

    fn fail(&mut self, e: anyhow::Error) {
        if is_unauthorized(&e) {
            eprintln!(
                "{}: {e:#}: run `stream-idled kick-login --account {}`",
                self.tag, self.account
            );
            self.session = None;
            self.blocked = true;
            self.stop("login expired");
        } else {
            eprintln!("{}: {e:#}", self.tag);
            self.state = "error";
        }
        self.errors.set(format!("{e:#}"));
    }

    async fn farm(&mut self, s: &Session, cfg: &PlatformConfig) -> Result<()> {
        if self.kick_shared.paused() {
            return Ok(());
        }
        let candidates = scheduler::candidates(cfg);
        let full = self.last_full.is_none_or(|t| t.elapsed() >= FULL_REFRESH);
        self.errors.begin_round(full);
        let to_check: Vec<String> = if full {
            candidates
                .iter()
                .filter(|c| !self.missing.contains(c))
                .cloned()
                .collect()
        } else {
            self.slots.iter().flatten().cloned().collect()
        };

        for slug in &to_check {
            self.kick_shared.pace().await;
            if self.kick_shared.paused() {
                // Another account hit the rate limit: stop here, keep the slots.
                return Ok(());
            }
            match self.kick_shared.channel(&s.kick, slug).await {
                Ok(Some(info)) => match info.live {
                    Some(live) => {
                        self.live.insert(slug.clone(), live);
                    }
                    None => {
                        self.live.remove(slug);
                    }
                },
                Ok(None) => {
                    eprintln!("{}: channel {slug} does not exist: skipped", self.tag);
                    self.missing.push(slug.clone());
                    self.live.remove(slug);
                    continue;
                }
                Err(e) => self.soft(slug, e)?,
            }
            if self.live.contains_key(slug)
                && self
                    .settings
                    .get(slug)
                    .is_none_or(|x| x.fetched.elapsed() > SETTINGS_TTL)
            {
                let (points_enabled, interval) = s.kick.points_settings(slug).await;
                if !points_enabled {
                    eprintln!("{}: {slug} has channel points disabled: skipped", self.tag);
                }
                self.settings.insert(
                    slug.clone(),
                    Settings {
                        points_enabled,
                        interval,
                        fetched: Instant::now(),
                    },
                );
            }
            if full || self.slots.iter().flatten().any(|c| c == slug) {
                self.check_points(s, slug).await?;
            }
            if full {
                self.check_follow(s, slug).await?;
            }
        }
        if full {
            self.live.retain(|slug, _| candidates.contains(slug));
            self.last_full = Some(Instant::now());
        }

        // Unfollowed channels earn nothing on Kick: leave them out (unknown = try).
        let eligible = |c: &str| {
            self.live.contains_key(c)
                && self.settings.get(c).is_none_or(|x| x.points_enabled)
                && self.follows.get(c).is_none_or(|(followed, _)| *followed)
        };
        let new = scheduler::assign(cfg, eligible, &self.slots, &mut self.rng);
        for (i, ch) in new.iter().enumerate() {
            if self.slots.get(i) != Some(ch) {
                let why = match (
                    ch,
                    scheduler::holds_manual_pick(cfg, i, ch.as_deref()),
                    cfg.mode,
                ) {
                    (None, _, _) => "nothing live",
                    (_, true, _) => "manual pick",
                    (_, false, Mode::Manual) => "auto, manual pick offline",
                    (_, false, Mode::Auto) => "auto",
                };
                println!(
                    "{}: slot {} -> {} ({why})",
                    self.tag,
                    i + 1,
                    ch.as_deref().unwrap_or("empty")
                );
            }
        }
        self.slots = new;
        self.sync_watchers(s);
        self.errors.end_round(full);
        Ok(())
    }

    /// One viewer socket per watched stream: stop the ones no longer needed,
    /// restart on a new stream, start the missing ones.
    fn sync_watchers(&mut self, s: &Session) {
        let wanted: HashMap<String, Live> = self
            .slots
            .iter()
            .flatten()
            .filter_map(|slug| self.live.get(slug).map(|l| (slug.clone(), l.clone())))
            .collect();
        self.watchers.retain(|slug, w| {
            let keep = wanted
                .get(slug)
                .is_some_and(|l| l.livestream_id == w.livestream_id);
            if !keep {
                w.task.abort();
            }
            keep
        });
        for (slug, live) in wanted {
            if self.watchers.contains_key(&slug) {
                continue;
            }
            let interval = self
                .settings
                .get(&slug)
                .map_or(Duration::from_secs(120), |x| x.interval);
            let task = tokio::spawn(watch_loop(
                self.tag.clone(),
                s.kick.clone(),
                slug.clone(),
                live.clone(),
                interval,
            ));
            self.watchers.insert(
                slug,
                Watcher {
                    livestream_id: live.livestream_id,
                    task,
                },
            );
        }
    }

    /// Re-checks unfollowed channels every full refresh (the user may follow
    /// them from the window), followed ones hourly.
    async fn check_follow(&mut self, s: &Session, slug: &str) -> Result<()> {
        if let Some((true, at)) = self.follows.get(slug)
            && at.elapsed() < FOLLOW_TTL
        {
            return Ok(());
        }
        match s.kick.is_following(slug).await {
            Ok(Some(followed)) => {
                let was = self
                    .follows
                    .insert(slug.to_owned(), (followed, Instant::now()));
                if !followed && was.is_none_or(|(f, _)| f) {
                    println!(
                        "{}: {slug} is not followed: it earns no points until you follow it",
                        self.tag
                    );
                }
            }
            Ok(None) => {}
            Err(e) => self.soft(slug, e.context("follow check"))?,
        }
        Ok(())
    }

    async fn check_points(&mut self, s: &Session, slug: &str) -> Result<()> {
        match s.kick.points(slug).await {
            Ok(balance) => self.record_balance(slug, balance),
            Err(e) => self.soft(slug, e)?,
        }
        Ok(())
    }

    fn record_balance(&mut self, slug: &str, balance: i64) {
        match self.balances.insert(slug.to_owned(), balance) {
            None => self.log_row(slug, "balance", Some(balance), None),
            Some(prev) if prev != balance => {
                let delta = balance - prev;
                if delta > 0 {
                    self.earned += delta;
                }
                println!("{}: {slug}: {delta:+} ({balance})", self.tag);
                self.log_row(slug, "balance", Some(balance), Some(delta));
            }
            Some(_) => {}
        }
    }

    fn warn(&mut self, slug: &str, e: &anyhow::Error) {
        let msg = format!("{e:#}");
        if self.warned.get(slug) != Some(&msg) {
            eprintln!("{}: {slug}: {msg}", self.tag);
            self.warned.insert(slug.to_owned(), msg.clone());
        }
        self.errors.set(format!("{slug}: {msg}"));
    }

    /// A rejected login or a rate limit ends the round; other errors are logged.
    fn soft(&mut self, slug: &str, e: anyhow::Error) -> Result<()> {
        if is_unauthorized(&e) || rate_limited(&e).is_some() {
            return Err(e);
        }
        self.warn(slug, &e);
        Ok(())
    }

    fn log_row(&self, slug: &str, event: &str, balance: Option<i64>, delta: Option<i64>) {
        if let Ok(mut log) = self.points.lock() {
            log.row("kick", &self.account, slug, event, balance, delta);
        }
    }

    fn publish(&self, cfg: &PlatformConfig) {
        let candidates = scheduler::candidates(cfg);
        let status = PlatformStatus {
            enabled: cfg.enabled,
            account: self.session.as_ref().map(|s| s.account.clone()),
            state: self.state.into(),
            mode: cfg.mode,
            slots: self
                .slots
                .iter()
                .enumerate()
                .map(|(i, c)| SlotStatus {
                    channel: c.clone(),
                    manual: scheduler::holds_manual_pick(cfg, i, c.as_deref()),
                })
                .collect(),
            live: candidates
                .iter()
                .filter(|c| self.live.contains_key(*c))
                .cloned()
                .collect(),
            balances: self
                .balances
                .iter()
                .filter(|(c, _)| candidates.contains(c))
                .map(|(c, b)| (c.clone(), *b))
                .collect(),
            earned: self.earned,
            last_error: self.errors.message(),
            last_error_age_secs: self.errors.age_secs(),
            not_followed: candidates
                .iter()
                .filter(|c| matches!(self.follows.get(*c), Some((false, _))))
                .cloned()
                .collect(),
        };
        self.shared.set_platform(&self.account, Site::Kick, status);
    }
}

/// Keeps reporting watch time for one stream, reconnecting with backoff.
async fn watch_loop(tag: String, kick: Kick, slug: String, live: Live, interval: Duration) {
    let mut backoff = Duration::from_secs(5);
    loop {
        let started = Instant::now();
        let Err(e) = kick.watch(&live, interval).await else {
            return;
        };
        if is_unauthorized(&e) {
            eprintln!("{}: {slug}: viewer socket refused the login: stopped", tag);
            return;
        }
        if started.elapsed() > Duration::from_secs(120) {
            backoff = Duration::from_secs(5);
        }
        eprintln!(
            "{}: {slug}: {e:#}; reconnecting in {}s",
            tag,
            backoff.as_secs()
        );
        tokio::time::sleep(backoff).await;
        backoff = (backoff * 2).min(Duration::from_secs(120));
    }
}

/// `None` when no Kick login is saved.
async fn login(account: &str) -> Result<Option<Session>> {
    let token = {
        let account = account.to_owned();
        tokio::task::spawn_blocking(move || secrets::load_kick(&account)).await??
    };
    let Some(token) = token else { return Ok(None) };
    let kick = Kick::new(&token)?;
    // Kick answers a dead session with 200 {} instead of 401.
    let account = kick.me().await?.ok_or(Unauthorized("Kick"))?;
    Ok(Some(Session { kick, account }))
}
