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
fn notify_daemon() {
    let _ = ipc::send(&Request::CredentialsChanged);
}

pub fn open_url(url: &str) {
    let _ = Command::new("xdg-open")
        .arg(url)
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn();
}

pub fn twitch_login(ctx: &egui::Context, job: &Shared<Job>, refresh: &Sender<()>) {
    spawn_job(ctx, job, refresh, "Asking Twitch for a code…", |set| {
        let (creds, account) = runtime()?.block_on(async {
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
        secrets::save_twitch(&creds)?;
        notify_daemon();
        Ok(format!("Logged in to Twitch as {account}."))
    });
}

pub fn twitch_logout(ctx: &egui::Context, job: &Shared<Job>, refresh: &Sender<()>) {
    spawn_job(ctx, job, refresh, "Logging out of Twitch…", |_| {
        let Some(creds) = secrets::load_twitch()? else {
            return Ok("Not logged in to Twitch.".into());
        };
        let revoked = runtime()?
            .block_on(async { twitch::revoke(&twitch::http_client()?, &creds.access_token).await });
        secrets::delete_twitch()?;
        notify_daemon();
        Ok(match revoked {
            Ok(()) => "Logged out of Twitch: token revoked and deleted.".into(),
            Err(_) => {
                "Logged out of Twitch: token deleted (Twitch did not confirm the revoke).".into()
            }
        })
    });
}

/// Opens the Kick login window in a child process. The child saves the token
/// and notifies the daemon itself; only its final message comes back.
pub fn kick_login_window(ctx: &egui::Context, job: &Shared<Job>, refresh: &Sender<()>) {
    spawn_job(
        ctx,
        job,
        refresh,
        "Log in to Kick in the window that opened…",
        |_| {
            let out = Command::new(std::env::current_exe()?)
                .arg("kick-login-window")
                // Software rendering: the GPU paths are where WebKitGTK misbehaves most.
                .env("WEBKIT_DISABLE_DMABUF_RENDERER", "1")
                .env("WEBKIT_DISABLE_COMPOSITING_MODE", "1")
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
            let Some((token, account)) = runtime()?.block_on(login::kick_accept(&token))? else {
                return Err(anyhow!(
                    "Kick did not accept this token ({}).",
                    login::describe_token(&token)
                ));
            };
            secrets::save_kick(&token)?;
            notify_daemon();
            Ok(format!("Logged in to Kick as {account}."))
        },
    );
}

pub fn kick_logout(ctx: &egui::Context, job: &Shared<Job>, refresh: &Sender<()>) {
    spawn_job(ctx, job, refresh, "Logging out of Kick…", |_| {
        secrets::delete_kick()?;
        notify_daemon();
        Ok("Logged out of Kick: token deleted.".into())
    });
}
