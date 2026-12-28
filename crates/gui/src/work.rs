//! Background jobs for the window: status polling, logins and logouts. Each
//! runs on its own thread, so the window never waits on the network or the keyring.

use std::process::{Command, Stdio};
use std::sync::mpsc::{self, Sender};
use std::sync::{Arc, Mutex, MutexGuard};
use std::thread;
use std::time::{Duration, Instant};

use anyhow::{Result, anyhow, bail};
use eframe::egui;
use stream_idle_core::ipc::{self, Request, Status};
use stream_idle_core::redeem::{self, ChannelRewards, Site};
use stream_idle_core::rewards::Reward;
use stream_idle_core::usage::{self, Usage};
use stream_idle_core::{login, secrets, twitch};
use zeroize::Zeroizing;

pub type Shared<T> = Arc<Mutex<T>>;

pub fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|p| p.into_inner())
}

/// State of a login or logout job, shown under the platform's buttons.
#[derive(Clone, Default)]
pub enum Job {
    #[default]
    Idle,
    Running(String),
    /// Twitch device login: the user enters `code` at `uri`.
    Code {
        code: String,
        uri: String,
    },
    Done(String),
    Failed(String),
}

impl Job {
    pub fn busy(&self) -> bool {
        matches!(self, Job::Running(_) | Job::Code { .. })
    }
}

/// What the daemon last reported, or why it could not be asked.
#[derive(Default)]
pub struct DaemonView {
    pub status: Option<Status>,
    pub error: Option<String>,
    /// RAM and CPU % of the daemon and of this window, from the last two polls.
    pub daemon_usage: Option<(Usage, f64)>,
    pub window_usage: Option<(Usage, f64)>,
}

/// Turns successive usage samples into (latest sample, CPU % since the previous one).
#[derive(Default)]
struct CpuMeter {
    last: Option<(Usage, Instant)>,
}

impl CpuMeter {
    fn sample(&mut self, now: Option<Usage>) -> Option<(Usage, f64)> {
        let Some(now) = now else {
            self.last = None;
            return None;
        };
        let at = Instant::now();
        let pct = self.last.map_or(0.0, |(prev, t)| {
            usage::cpu_percent(prev, now, (at - t).as_secs_f64())
        });
        self.last = Some((now, at));
        Some((now, pct))
    }
}

/// Polls the daemon every 5 s; send `()` on the returned channel to poll now.
pub fn poll_status(ctx: egui::Context, out: Shared<DaemonView>) -> Sender<()> {
    let (tx, rx) = mpsc::channel::<()>();
    thread::spawn(move || {
        let (mut daemon_cpu, mut window_cpu) = (CpuMeter::default(), CpuMeter::default());
        loop {
            let mut view = match ipc::send(&Request::Status) {
                Ok(r) => DaemonView {
                    status: r.status,
                    ..DaemonView::default()
                },
                Err(e) => DaemonView {
                    error: Some(format!("{e:#}")),
                    ..DaemonView::default()
                },
            };
            view.daemon_usage = daemon_cpu.sample(view.status.as_ref().and_then(|s| s.usage));
            view.window_usage = window_cpu.sample(usage::of_self());
            *lock(&out) = view;
            ctx.request_repaint();
            match rx.recv_timeout(Duration::from_secs(5)) {
                Ok(()) | Err(mpsc::RecvTimeoutError::Timeout) => {}
                Err(mpsc::RecvTimeoutError::Disconnected) => return,
            }
        }
    });
    tx
}

/// Runs `f` on a thread, showing `running` until it ends with a message.
fn spawn_job(
    ctx: &egui::Context,
    job: &Shared<Job>,
    refresh: &Sender<()>,
    running: &str,
    f: impl FnOnce(&dyn Fn(Job)) -> Result<String> + Send + 'static,
) {
    *lock(job) = Job::Running(running.into());
    let (ctx, job, refresh) = (ctx.clone(), job.clone(), refresh.clone());
    thread::spawn(move || {
        let set = |j: Job| {
            *lock(&job) = j;
            ctx.request_repaint();
        };
        let result = f(&set);
        set(match result {
            Ok(msg) => Job::Done(msg),
            Err(e) => Job::Failed(format!("{e:#}")),
        });
        let _ = refresh.send(());
    });
}

fn runtime() -> Result<tokio::runtime::Runtime> {
    Ok(tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?)
}

/// Tells the running daemon to reload the logins; quiet if it is not running.
fn notify_daemon(account: &str) {
    let _ = ipc::send(&Request::CredentialsChanged {
        account: Some(account.into()),
    });
}

/// Moves the logins of the single-account versions to the account `main`,
/// in the background (the keyring can block).
pub fn migrate_logins() {
    thread::spawn(|| {
        if let Err(e) = secrets::migrate_legacy() {
            eprintln!("warning: {e:#}");
        }
    });
}

pub use login::open_url;

pub fn twitch_login(ctx: &egui::Context, job: &Shared<Job>, refresh: &Sender<()>, account: String) {
    spawn_job(
        ctx,
        job,
        refresh,
        "Asking Twitch for a code…",
        move |set| {
            let (creds, nick) = runtime()?.block_on(async {
                let http = twitch::http_client()?;
                let code = twitch::start_device_login(&http).await?;
                set(Job::Code {
                    code: code.user_code.clone(),
                    uri: code.verification_uri.clone(),
                });
                open_url(&code.verification_uri);
                let creds = twitch::finish_device_login(&http, code).await?;
                let id = twitch::validate(&http, &creds.access_token).await?;
                anyhow::Ok((creds, id.login))
            })?;
            secrets::save_twitch(&account, &creds)?;
            notify_daemon(&account);
            Ok(format!("Logged in to Twitch as {nick}."))
        },
    );
}

pub fn twitch_logout(
    ctx: &egui::Context,
    job: &Shared<Job>,
    refresh: &Sender<()>,
    account: String,
) {
    spawn_job(ctx, job, refresh, "Logging out of Twitch…", move |_| {
        let msg = delete_twitch(&account)?;
        notify_daemon(&account);
        Ok(msg)
    });
}

/// Revokes and deletes an account's Twitch login (blocking).
fn delete_twitch(account: &str) -> Result<String> {
    let Some(creds) = secrets::load_twitch(account)? else {
        return Ok("Not logged in to Twitch.".into());
    };
    let revoked = runtime()?
        .block_on(async { twitch::revoke(&twitch::http_client()?, &creds.access_token).await });
    secrets::delete_twitch(account)?;
    Ok(match revoked {
        Ok(()) => "Logged out of Twitch: token revoked and deleted.".into(),
        Err(_) => "Logged out of Twitch: token deleted (Twitch did not confirm the revoke).".into(),
    })
}

/// Deletes the logins of an account removed from the config. The daemon has
/// already stopped its farms, so it is not told.
pub fn forget_account(job: &Shared<Job>, account: String) {
    *lock(job) = Job::Running(format!("Deleting the logins of {account}…"));
    let job = job.clone();
    thread::spawn(move || {
        let result = delete_twitch(&account).and_then(|_| secrets::delete_kick(&account));
        *lock(&job) = match result {
            Ok(()) => Job::Done(format!("Logins of {account} deleted.")),
            Err(e) => Job::Failed(format!("Logins of {account} not deleted: {e:#}")),
        };
    });
}

/// Opens the Kick login window in a child process. The child saves the token
/// and notifies the daemon itself; only its final message comes back.
pub fn kick_login_window(
    ctx: &egui::Context,
    job: &Shared<Job>,
    refresh: &Sender<()>,
    account: String,
) {
    spawn_job(
        ctx,
        job,
        refresh,
        "Log in to Kick in the window that opened…",
        move |_| {
            let mut child = Command::new(std::env::current_exe()?);
            #[cfg(target_os = "linux")]
            child
                .env("WEBKIT_DISABLE_DMABUF_RENDERER", "1")
                .env("WEBKIT_DISABLE_COMPOSITING_MODE", "1");
            #[cfg(windows)]
            child.env(
                "WEBVIEW2_USER_DATA_FOLDER",
                stream_idle_core::config::state_dir()?.join("WebView2"),
            );
            let out = child
                .args(["kick-login-window", "--account", &account])
                .stdin(Stdio::null())
                .output()?;
            let last = |b: &[u8]| {
                String::from_utf8_lossy(b)
                    .lines()
                    .last()
                    .unwrap_or_default()
                    .trim()
                    .to_owned()
            };
            if out.status.success() {
                Ok(last(&out.stdout))
            } else {
                let err = last(&out.stderr);
                bail!(
                    "{}",
                    if err.is_empty() {
                        "The login window closed without logging in.".into()
                    } else {
                        err
                    }
                )
            }
        },
    );
}

pub fn kick_paste(
    ctx: &egui::Context,
    job: &Shared<Job>,
    refresh: &Sender<()>,
    account: String,
    raw: Zeroizing<String>,
) {
    spawn_job(
        ctx,
        job,
        refresh,
        "Checking the token with Kick…",
        move |_| {
            let token = login::clean_pasted_token(&raw);
            if token.is_empty() {
                bail!("Nothing was pasted.");
            }
            let Some((token, nick)) = runtime()?.block_on(login::kick_accept(&token))? else {
                return Err(anyhow!(
                    "Kick did not accept this token ({}).",
                    login::describe_token(&token)
                ));
            };
            secrets::save_kick(&account, &token)?;
            notify_daemon(&account);
            Ok(format!("Logged in to Kick as {nick}."))
        },
    );
}

pub fn kick_logout(ctx: &egui::Context, job: &Shared<Job>, refresh: &Sender<()>, account: String) {
    spawn_job(ctx, job, refresh, "Logging out of Kick…", move |_| {
        secrets::delete_kick(&account)?;
        notify_daemon(&account);
        Ok("Logged out of Kick: token deleted.".into())
    });
}

/// Where the redeem dialog is.
#[derive(Clone)]
pub enum RedeemStep {
    Loading,
    Ready,
    Working,
    Failed(String),
    Done(String),
}

/// The redeem dialog for one channel (one open at a time).
pub struct RedeemDialog {
    /// Whose points are spent.
    pub account: String,
    /// That account's nick on the platform, when known.
    pub nick: Option<String>,
    pub site: Site,
    pub channel: String,
    pub list: Option<ChannelRewards>,
    pub step: RedeemStep,
    /// A reward waiting for the user's confirmation.
    pub confirm: Option<Reward>,
}

/// Updates the dialog if it still shows `channel` (the user may have closed it).
fn update_dialog(
    slot: &Shared<Option<RedeemDialog>>,
    account: &str,
    site: Site,
    channel: &str,
    f: impl FnOnce(&mut RedeemDialog),
) {
    if let Some(d) = lock(slot).as_mut()
        && d.account == account
        && d.site == site
        && d.channel == channel
    {
        f(d);
    }
}

fn read_rewards(account: &str, site: Site, channel: &str) -> Result<ChannelRewards> {
    let creds = redeem::load_creds(site, account)?;
    runtime()?.block_on(redeem::list(&creds, channel))
}

/// Opens the dialog and reads the channel's PokeIdle rewards and balance.
pub fn open_redeem(
    ctx: &egui::Context,
    slot: &Shared<Option<RedeemDialog>>,
    account: String,
    nick: Option<String>,
    site: Site,
    channel: String,
) {
    *lock(slot) = Some(RedeemDialog {
        account: account.clone(),
        nick,
        site,
        channel: channel.clone(),
        list: None,
        step: RedeemStep::Loading,
        confirm: None,
    });
    let (ctx, slot) = (ctx.clone(), slot.clone());
    thread::spawn(move || {
        let result = read_rewards(&account, site, &channel);
        update_dialog(&slot, &account, site, &channel, |d| match result {
            Ok(list) => {
                d.list = Some(list);
                d.step = RedeemStep::Ready;
            }
            Err(e) => d.step = RedeemStep::Failed(format!("{e:#}")),
        });
        ctx.request_repaint();
    });
}

/// Redeems a confirmed reward, then re-reads the balance.
pub fn redeem_reward(
    ctx: &egui::Context,
    slot: &Shared<Option<RedeemDialog>>,
    refresh: &Sender<()>,
    account: String,
    site: Site,
    channel: String,
    reward: Reward,
) {
    update_dialog(slot, &account, site, &channel, |d| {
        d.step = RedeemStep::Working;
    });
    let (ctx, slot, refresh) = (ctx.clone(), slot.clone(), refresh.clone());
    thread::spawn(move || {
        let result = redeem::load_creds(site, &account)
            .and_then(|creds| runtime()?.block_on(redeem::redeem(&creds, &channel, &reward.id)));
        let fresh = read_rewards(&account, site, &channel).ok();
        update_dialog(&slot, &account, site, &channel, |d| {
            if fresh.is_some() {
                d.list = fresh;
            }
            d.step = match result {
                Ok(r) => {
                    RedeemStep::Done(format!("Redeemed \"{}\" for {} points.", r.title, r.cost))
                }
                Err(e) => RedeemStep::Failed(format!("{e:#}")),
            };
        });
        let _ = refresh.send(());
        ctx.request_repaint();
    });
}
