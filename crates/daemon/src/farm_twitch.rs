//! Twitch farming loop: keeps the slots filled with live channels, reports
//! watch time every minute, claims bonus chests and joins raids.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use anyhow::Result;
use stream_idle_core::config::{Config, Mode, PlatformConfig};
use stream_idle_core::ipc::{PlatformStatus, SlotStatus};
use stream_idle_core::redeem::Site;
use stream_idle_core::scheduler::{self, Rng};
use stream_idle_core::stats::PointsLog;
use stream_idle_core::twitch::{self, StreamInfo, Twitch};
use stream_idle_core::twitch_pubsub::{self, Raid};
use stream_idle_core::{is_unauthorized, secrets};
use tokio::sync::{mpsc, watch};
use tokio::task::JoinHandle;
use tokio::time::Instant;

use crate::errors::LastError;
use crate::shared::Shared;

const TICK: Duration = Duration::from_secs(60);
/// How often channels outside the slots are checked for live state and balance.
const FULL_REFRESH: Duration = Duration::from_secs(180);

struct Session {
    tw: Twitch,
    account: String,
}

struct Farm {
    /// Account id: whose logins and settings this farm uses.
    account: String,
    /// Log prefix: `twitch[<account>]`.
    tag: String,
    shared: Arc<Shared>,
    points: Arc<Mutex<PointsLog>>,
    session: Option<Session>,
    /// The saved login was rejected: wait for a new one instead of retrying.
    blocked: bool,
    state: &'static str,
    errors: LastError,
    /// login -> channel id; `None` for channels that do not exist.
    ids: HashMap<String, Option<String>>,
    live: HashMap<String, StreamInfo>,
    balances: BTreeMap<String, i64>,
    earned: i64,
    slots: Vec<Option<String>>,
    last_full: Option<Instant>,
    rng: Rng,
    raid_topics: watch::Sender<Vec<String>>,
    /// The raid listener, stopped with the farm.
    pubsub: JoinHandle<()>,
    joined_raids: HashSet<String>,
    /// Last error printed per channel, so repeats are not logged every minute.
    warned: HashMap<String, String>,
    /// login -> followed, known only while auto follow is on.
    follows: HashMap<String, bool>,
    /// Channels whose follow failed, and when to try again.
    follow_retry: HashMap<String, Instant>,
}

pub async fn run(
    account: String,
    shared: Arc<Shared>,
    mut cfg_rx: watch::Receiver<Arc<Config>>,
    points: Arc<Mutex<PointsLog>>,
) {
    let tag = format!("twitch[{account}]");
    let (topics_tx, topics_rx) = watch::channel(Vec::new());
    let (raid_tx, mut raid_rx) = mpsc::channel(8);
    let pubsub = tokio::spawn(twitch_pubsub::run(tag.clone(), topics_rx, raid_tx));
    let creds = shared.creds_notify(&account, Site::Twitch);

    let mut farm = Farm {
        account,
        tag,
        shared,
        points,
        session: None,
        blocked: false,
        state: "starting",
        errors: LastError::default(),
        ids: HashMap::new(),
        live: HashMap::new(),
        balances: BTreeMap::new(),
        earned: 0,
        slots: Vec::new(),
        last_full: None,
        rng: Rng::from_entropy(),
        raid_topics: topics_tx,
        pubsub,
        joined_raids: HashSet::new(),
        warned: HashMap::new(),
        follows: HashMap::new(),
        follow_retry: HashMap::new(),
    };
    loop {
        let cfg = cfg_rx
            .borrow_and_update()
            .account(&farm.account)
            .map_or_else(PlatformConfig::off, |a| a.twitch.clone());
        farm.round(&cfg).await;
        farm.publish(&cfg);

        let deadline = Instant::now() + TICK;
        loop {
            tokio::select! {
                () = tokio::time::sleep_until(deadline) => break,
                changed = cfg_rx.changed() => {
                    if changed.is_err() {
                        return;
                    }
                    farm.last_full = None;
                    break;
                }
                () = creds.notified() => {
                    farm.session = None;
                    farm.blocked = false;
                    break;
                }
                Some(raid) = raid_rx.recv() => farm.on_raid(raid).await,
            }
        }
    }
}

impl Drop for Farm {
    // Aborting the farm task does not stop the tasks it spawned.
    fn drop(&mut self) {
        self.pubsub.abort();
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
        let Some(mut s) = self.session.take() else {
            return;
        };
        match self.farm(&mut s, cfg).await {
            Ok(()) => {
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
        self.raid_topics
            .send_if_modified(|t| !std::mem::take(t).is_empty());
    }

    fn fail(&mut self, e: anyhow::Error) {
        if is_unauthorized(&e) {
            eprintln!(
                "{}: {e:#}: run `stream-idled twitch-login --account {}`",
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

    async fn farm(&mut self, s: &mut Session, cfg: &PlatformConfig) -> Result<()> {
        let candidates = scheduler::candidates(cfg);
        let full = self.last_full.is_none_or(|t| t.elapsed() >= FULL_REFRESH);
        self.errors.begin_round(full);
        let to_check: Vec<String> = if full {
            candidates.clone()
        } else {
            self.slots.iter().flatten().cloned().collect()
        };

        for login in &to_check {
            let Some(id) = self.channel_id(s, login).await? else {
                self.live.remove(login);
                continue;
            };
            match s.tw.stream_info(login).await {
                Ok(Some(info)) => {
                    self.live.insert(login.clone(), info);
                }
                Ok(None) => {
                    self.live.remove(login);
                }
                Err(e) if is_unauthorized(&e) => return Err(e),
                Err(e) => self.warn(login, &e),
            }
            if full {
                self.check_points(s, login, &id).await?;
            }
        }
        if full {
            self.live.retain(|login, _| candidates.contains(login));
            self.last_full = Some(Instant::now());
            if cfg.auto_follow {
                match s.tw.follow_status(&candidates).await {
                    Ok(follows) => self.follows = follows,
                    Err(e) if is_unauthorized(&e) => return Err(e),
                    Err(e) => self.warn("follow check", &e),
                }
            }
        }
        if !cfg.auto_follow {
            self.follows.clear();
        }

        let new = scheduler::assign(
            cfg,
            |c| self.live.contains_key(c),
            &self.slots,
            &mut self.rng,
        );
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
        let topics: Vec<String> = self
            .slots
            .iter()
            .flatten()
            .filter_map(|l| self.ids.get(l).cloned().flatten())
            .collect();
        self.raid_topics.send_if_modified(|t| {
            let changed = *t != topics;
            *t = topics;
            changed
        });

        for login in self.slots.clone().into_iter().flatten() {
            let (Some(Some(id)), Some(info)) = (
                self.ids.get(&login).cloned(),
                self.live.get(&login).cloned(),
            ) else {
                continue;
            };
            match s.tw.watch_minute(&login, &id, &info).await {
                Ok(()) => {}
                Err(e) if is_unauthorized(&e) => return Err(e),
                Err(e) => self.warn(&login, &e.context("watch")),
            }
            if !full {
                self.check_points(s, &login, &id).await?;
            }
        }
        if cfg.auto_follow {
            self.follow_one(s, &candidates).await?;
        }
        self.errors.end_round(full);
        Ok(())
    }

    /// Follows at most one listed channel per round (one per minute), watched
    /// channels first. A failed follow is retried an hour later.
    async fn follow_one(&mut self, s: &Session, candidates: &[String]) -> Result<()> {
        let now = Instant::now();
        let watched = self.slots.iter().flatten();
        let next = watched
            .chain(candidates.iter())
            .find(|l| {
                self.follows.get(*l) == Some(&false)
                    && self.follow_retry.get(*l).is_none_or(|t| now >= *t)
            })
            .cloned();
        let Some(login) = next else { return Ok(()) };
        let Some(Some(id)) = self.ids.get(&login).cloned() else {
            return Ok(());
        };
        match s.tw.follow(&id).await {
            Ok(()) => {
                println!(
                    "{}: followed {login} (auto follow, notifications off)",
                    self.tag
                );
                self.follows.insert(login.clone(), true);
                self.log_row(&login, "follow", None, None);
            }
            Err(e) if is_unauthorized(&e) => return Err(e),
            Err(e) => {
                self.follow_retry
                    .insert(login.clone(), now + Duration::from_secs(3600));
                self.warn(&login, &e.context("auto follow"));
            }
        }
        Ok(())
    }

    async fn channel_id(&mut self, s: &Session, login: &str) -> Result<Option<String>> {
        if let Some(id) = self.ids.get(login) {
            return Ok(id.clone());
        }
        match s.tw.channel_id(login).await {
            Ok(id) => {
                if id.is_none() {
                    eprintln!("{}: channel {login} does not exist: skipped", self.tag);
                }
                self.ids.insert(login.to_owned(), id.clone());
                Ok(id)
            }
            Err(e) if is_unauthorized(&e) => Err(e),
            Err(e) => {
                self.warn(login, &e);
                Ok(None)
            }
        }
    }

    /// Reads the balance, logs changes and claims an available bonus chest.
    async fn check_points(&mut self, s: &Session, login: &str, id: &str) -> Result<()> {
        let p = match s.tw.points(login).await {
            Ok(p) => p,
            Err(e) if is_unauthorized(&e) => return Err(e),
            Err(e) => {
                self.warn(login, &e);
                return Ok(());
            }
        };
        self.record_balance(login, p.balance);
        if let Some(claim) = p.claim_id {
            match s.tw.claim_bonus(id, &claim).await {
                Ok(()) => {
                    println!("{}: {login}: bonus chest claimed", self.tag);
                    self.log_row(login, "claim", None, None);
                }
                Err(e) if is_unauthorized(&e) => return Err(e),
                Err(e) => self.warn(login, &e.context("bonus claim")),
            }
        }
        Ok(())
    }

    fn record_balance(&mut self, login: &str, balance: i64) {
        match self.balances.insert(login.to_owned(), balance) {
            None => self.log_row(login, "balance", Some(balance), None),
            Some(prev) if prev != balance => {
                let delta = balance - prev;
                if delta > 0 {
                    self.earned += delta;
                }
                println!("{}: {login}: {delta:+} ({balance})", self.tag);
                self.log_row(login, "balance", Some(balance), Some(delta));
            }
            Some(_) => {}
        }
    }

    async fn on_raid(&mut self, raid: Raid) {
        if !self.joined_raids.insert(raid.id.clone()) {
            return; // Twitch repeats raid updates during the countdown.
        }
        if self.joined_raids.len() > 200 {
            self.joined_raids.clear();
            self.joined_raids.insert(raid.id.clone());
        }
        let from = self
            .ids
            .iter()
            .find(|(_, id)| id.as_deref() == Some(raid.from_channel_id.as_str()))
            .map_or_else(|| raid.from_channel_id.clone(), |(login, _)| login.clone());
        let Some(s) = self.session.as_ref() else {
            return;
        };
        match s.tw.join_raid(&raid.id).await {
            Ok(()) => {
                println!(
                    "{}: joined the raid from {from} to {}",
                    self.tag, raid.target_login
                );
                self.log_row(&from, "raid", None, None);
            }
            Err(e) => eprintln!("{}: joining the raid from {from} failed: {e:#}", self.tag),
        }
    }

    /// Prints a channel's error only when it differs from the last one.
    fn warn(&mut self, login: &str, e: &anyhow::Error) {
        let msg = format!("{e:#}");
        if self.warned.get(login) != Some(&msg) {
            eprintln!("{}: {login}: {msg}", self.tag);
            self.warned.insert(login.to_owned(), msg.clone());
        }
        self.errors.set(format!("{login}: {msg}"));
    }

    fn log_row(&self, login: &str, event: &str, balance: Option<i64>, delta: Option<i64>) {
        if let Ok(mut log) = self.points.lock() {
            log.row("twitch", &self.account, login, event, balance, delta);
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
                .filter(|c| self.follows.get(*c) == Some(&false))
                .cloned()
                .collect(),
        };
        self.shared
            .set_platform(&self.account, Site::Twitch, status);
    }
}

/// `None` when no Twitch login is saved.
async fn login(account: &str) -> Result<Option<Session>> {
    let creds = {
        let account = account.to_owned();
        tokio::task::spawn_blocking(move || secrets::load_twitch(&account)).await??
    };
    let Some(creds) = creds else { return Ok(None) };
    let http = twitch::http_client()?;
    let id = twitch::validate(&http, &creds.access_token).await?;
    let tw = Twitch::new(http, &creds.access_token, id.user_id).await?;
    Ok(Some(Session {
        tw,
        account: id.login,
    }))
}
