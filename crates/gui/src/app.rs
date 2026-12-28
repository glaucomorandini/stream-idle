//! The main window: one column per platform with login, channel list, mode,
//! slots and live status. "Save and apply" writes config.toml and tells the
//! daemon to reload it.

use std::path::PathBuf;
use std::sync::mpsc::Sender;
use std::sync::{Arc, Mutex};

use anyhow::{Result, anyhow};
use eframe::egui::{self, Color32, RichText};
use stream_idle_core::config::{
    self, Account, Config, MAIN_ACCOUNT, MAX_SLOTS, Mode, PlatformConfig,
};
use stream_idle_core::ipc::{self, PlatformStatus, Request};
use stream_idle_core::redeem::Site;
use stream_idle_core::rewards::{Bonus, Reward};
use stream_idle_core::usage::{self, Usage};
use zeroize::Zeroizing;

use crate::work::{self, DaemonView, Job, RedeemStep, Shared, lock};

const GREEN: Color32 = Color32::from_rgb(110, 200, 120);
const RED: Color32 = Color32::from_rgb(230, 110, 100);
const AMBER: Color32 = Color32::from_rgb(230, 180, 90);
/// Height of the channel box and the channel status list before they scroll.
const LIST_HEIGHT: f32 = 180.0;

pub fn run() -> Result<()> {
    let options = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default()
            .with_title("stream-idle")
            .with_app_id("stream-idle")
            .with_inner_size([940.0, 720.0])
            .with_min_inner_size([700.0, 480.0]),
        ..Default::default()
    };
    eframe::run_native(
        "stream-idle",
        options,
        Box::new(|cc| Ok(Box::new(App::new(cc.egui_ctx.clone())))),
    )
    .map_err(|e| anyhow!("cannot open the window: {e}"))
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Platform {
    Twitch,
    Kick,
}

impl Platform {
    fn name(self) -> &'static str {
        match self {
            Platform::Twitch => "Twitch",
            Platform::Kick => "Kick",
        }
    }

    fn idx(self) -> usize {
        self as usize
    }

    fn site(self) -> Site {
        match self {
            Platform::Twitch => Site::Twitch,
            Platform::Kick => Site::Kick,
        }
    }

    fn channel_url(self, channel: &str) -> String {
        match self {
            Platform::Twitch => format!("https://www.twitch.tv/{channel}"),
            Platform::Kick => format!("https://kick.com/{channel}"),
        }
    }
}

/// Editable copy of one platform's config.
#[derive(Clone, PartialEq)]
struct Edit {
    enabled: bool,
    /// One channel per line (commas and spaces also separate).
    channels: String,
    mode: Mode,
    slots: usize,
    /// One entry per slot; "" = no pick.
    manual: Vec<String>,
    auto_follow: bool,
}

impl Edit {
    fn from(p: &PlatformConfig) -> Self {
        Self {
            enabled: p.enabled,
            channels: p.channels.join("\n"),
            mode: p.mode,
            slots: p.slots,
            manual: p.manual.clone(),
            auto_follow: p.auto_follow,
        }
    }

    fn channel_list(&self) -> Vec<String> {
        let mut out: Vec<String> = Vec::new();
        for name in self
            .channels
            .split(|c: char| c.is_whitespace() || c == ',')
            .map(config::channel_name)
        {
            if !name.is_empty() && !out.contains(&name) {
                out.push(name);
            }
        }
        out
    }

    fn to_config(&self) -> PlatformConfig {
        let mut manual = self.manual.clone();
        manual.truncate(self.slots);
        PlatformConfig {
            enabled: self.enabled,
            channels: self.channel_list(),
            mode: self.mode,
            slots: self.slots,
            manual,
            auto_follow: self.auto_follow,
        }
    }
}

/// The window edits the account `main` (the first account when there is none).
fn main_edits(cfg: &Config) -> [Edit; 2] {
    let main = cfg
        .account(MAIN_ACCOUNT)
        .or(cfg.accounts.first())
        .cloned()
        .unwrap_or_else(|| Account::new(MAIN_ACCOUNT));
    [Edit::from(&main.twitch), Edit::from(&main.kick)]
}

pub struct App {
    path: PathBuf,
    saved: Config,
    edits: [Edit; 2],
    load_error: Option<String>,
    save_msg: Option<Result<String, String>>,
    daemon: Shared<DaemonView>,
    refresh: Sender<()>,
    jobs: [Shared<Job>; 2],
    kick_paste: Zeroizing<String>,
    show_paste: bool,
    confirm_logout: [bool; 2],
    redeem: Shared<Option<work::RedeemDialog>>,
}

impl App {
    fn new(ctx: egui::Context) -> Self {
        let (cfg, path, load_error) = match config::load_or_create() {
            Ok((Ok(cfg), path, _)) => (cfg, path, None),
            Ok((Err(e), path, _)) => (Config::default(), path, Some(format!("{e:#}"))),
            Err(e) => (
                Config::default(),
                config::config_path().unwrap_or_default(),
                Some(format!("{e:#}")),
            ),
        };
        let daemon: Shared<DaemonView> = Arc::default();
        work::migrate_logins();
        let refresh = work::poll_status(ctx, daemon.clone());
        Self {
            path,
            edits: main_edits(&cfg),
            saved: cfg,
            load_error,
            save_msg: None,
            daemon,
            refresh,
            jobs: [
                Arc::new(Mutex::new(Job::Idle)),
                Arc::new(Mutex::new(Job::Idle)),
            ],
            kick_paste: Zeroizing::new(String::new()),
            show_paste: false,
            confirm_logout: [false, false],
            redeem: Arc::default(),
        }
    }

    /// The edits, normalized the same way a saved file is read back.
    fn edited_config(&self) -> Config {
        let mut raw = self.saved.clone();
        if raw.accounts.is_empty() {
            raw.accounts.push(Account::new(MAIN_ACCOUNT));
        }
        let main = raw
            .accounts
            .iter()
            .position(|a| a.id == MAIN_ACCOUNT)
            .unwrap_or(0);
        raw.accounts[main].twitch = self.edits[0].to_config();
        raw.accounts[main].kick = self.edits[1].to_config();
        Config::parse(&raw.to_toml()).unwrap_or(raw)
    }

    fn save(&mut self) {
        let cfg = self.edited_config();
        self.save_msg = Some(match config::save(&self.path, &cfg) {
            Err(e) => Err(format!("Not saved: {e:#}")),
            Ok(()) => {
                // Re-read so the edits show the normalized names.
                let cfg = config::load(&self.path).unwrap_or(cfg);
                self.edits = main_edits(&cfg);
                self.saved = cfg;
                self.load_error = None;
                match ipc::send(&Request::Reload) {
                    Ok(_) => Ok("Saved and applied.".into()),
                    Err(_) => {
                        Ok("Saved. The daemon is not running: it uses this when it starts.".into())
                    }
                }
            }
        });
        let _ = self.refresh.send(());
    }

    fn platform_ui(&mut self, ui: &mut egui::Ui, p: Platform) {
        let status = lock(&self.daemon)
            .status
            .as_ref()
            .and_then(|s| s.account(MAIN_ACCOUNT))
            .map(|a| match p {
                Platform::Twitch => a.twitch.clone(),
                Platform::Kick => a.kick.clone(),
            });
        ui.heading(p.name());
        self.account_ui(ui, p, status.as_ref());
        ui.separator();

        let edit = &mut self.edits[p.idx()];
        ui.checkbox(&mut edit.enabled, format!("Farm {} points", p.name()));
        match p {
            Platform::Twitch => {
                ui.checkbox(&mut edit.auto_follow, "Auto follow")
                    .on_hover_text(
                        "Follow the channels in this list that you don't follow yet, one per \
                     minute, with go-live notifications off. It never unfollows.",
                    );
            }
            Platform::Kick => {
                ui.weak("Kick pays points only on channels you follow, and blocks automated follows: use the Follow buttons below.");
            }
        }
        ui.label("Channels, one per line (names or links):");
        // Long lists scroll inside the box instead of growing past the screen.
        egui::ScrollArea::vertical()
            .id_salt(("channels-edit", p.idx()))
            .max_height(LIST_HEIGHT)
            .show(ui, |ui| {
                ui.add(
                    egui::TextEdit::multiline(&mut edit.channels)
                        .desired_rows(6)
                        .desired_width(f32::INFINITY)
                        .hint_text("channel1\nchannel2"),
                );
            });
        ui.horizontal(|ui| {
            ui.label("Mode:");
            ui.radio_value(&mut edit.mode, Mode::Auto, "Auto (random live)");
            ui.radio_value(&mut edit.mode, Mode::Manual, "Manual");
        });
        ui.horizontal(|ui| {
            ui.label("Slots:");
            ui.add(egui::DragValue::new(&mut edit.slots).range(1..=MAX_SLOTS));
        });
        if edit.mode == Mode::Manual {
            let channels = edit.channel_list();
            edit.manual
                .resize(edit.slots.max(edit.manual.len()), String::new());
            for i in 0..edit.slots {
                ui.horizontal(|ui| {
                    ui.label(format!("Slot {}:", i + 1));
                    let pick = &mut edit.manual[i];
                    let shown = if pick.is_empty() {
                        "(auto)".to_owned()
                    } else {
                        pick.clone()
                    };
                    egui::ComboBox::from_id_salt(("manual", p.idx(), i))
                        .selected_text(shown)
                        .show_ui(ui, |ui| {
                            ui.selectable_value(pick, String::new(), "(auto)");
                            for c in &channels {
                                ui.selectable_value(pick, c.clone(), c.as_str());
                            }
                        });
                });
            }
            ui.weak("A slot runs as auto while its pick is offline, and switches back when it goes live.");
        }
        ui.separator();
        let clicked = status_ui(ui, p, status.as_ref(), &self.edits[p.idx()].channel_list());
        if let Some(channel) = clicked {
            work::open_redeem(ui.ctx(), &self.redeem, p.site(), channel);
        }
    }

    /// The redeem dialog, while one is open.
    fn redeem_window(&mut self, ctx: &egui::Context) {
        let mut close = false;
        let mut confirmed: Option<(Site, String, Reward)> = None;
        {
            let mut guard = lock(&self.redeem);
            let Some(d) = guard.as_mut() else { return };
            let site_name = match d.site {
                Site::Twitch => "Twitch",
                Site::Kick => "Kick",
            };
            egui::Window::new(format!("Redeem on {} ({site_name})", d.channel))
                .id(egui::Id::unique("redeem-dialog"))
                .collapsible(false)
                .resizable(false)
                .anchor(egui::Align2::CENTER_CENTER, [0.0, 0.0])
                .show(ctx, |ui| {
                    let busy = matches!(d.step, RedeemStep::Loading | RedeemStep::Working);
                    match &d.step {
                        RedeemStep::Loading | RedeemStep::Working => {
                            ui.horizontal(|ui| {
                                ui.spinner();
                                ui.label(if matches!(d.step, RedeemStep::Loading) {
                                    "Reading the rewards…"
                                } else {
                                    "Redeeming…"
                                });
                            });
                        }
                        RedeemStep::Failed(m) => {
                            ui.colored_label(RED, m);
                        }
                        RedeemStep::Done(m) => {
                            ui.colored_label(GREEN, m);
                        }
                        RedeemStep::Ready => {}
                    }
                    if let Some(list) = &d.list {
                        ui.label(match list.balance {
                            Some(b) => format!("Your points here: {b}"),
                            None => "Your points here: unknown".into(),
                        });
                        if list.rewards.is_empty() {
                            ui.weak("No PokeIdle rewards on this channel.");
                        }
                        egui::Grid::new("redeem-grid").show(ui, |ui| {
                            for bonus in Bonus::ALL {
                                let items: Vec<&Reward> =
                                    list.rewards.iter().filter(|r| r.bonus == bonus).collect();
                                if items.is_empty() {
                                    continue;
                                }
                                ui.label(bonus.label());
                                ui.horizontal(|ui| {
                                    for r in items {
                                        let affordable = list.balance.is_none_or(|b| b >= r.cost);
                                        let hover = match (&r.blocked, affordable) {
                                            (Some(why), _) => format!("{} ({why})", r.title),
                                            (None, false) => {
                                                format!("{} (not enough points)", r.title)
                                            }
                                            (None, true) => r.title.clone(),
                                        };
                                        let button = egui::Button::new(format!("{} pts", r.cost));
                                        if ui
                                            .add_enabled(
                                                affordable && r.blocked.is_none() && !busy,
                                                button,
                                            )
                                            .on_hover_text(hover.clone())
                                            .on_disabled_hover_text(hover)
                                            .clicked()
                                        {
                                            d.confirm = Some(r.clone());
                                        }
                                    }
                                });
                                ui.end_row();
                            }
                        });
                    }
                    if let Some(r) = d.confirm.clone() {
                        ui.separator();
                        ui.label(format!("Redeem \"{}\" for {} points?", r.title, r.cost));
                        ui.horizontal(|ui| {
                            if ui.add_enabled(!busy, egui::Button::new("Redeem")).clicked() {
                                confirmed = Some((d.site, d.channel.clone(), r));
                                d.confirm = None;
                            }
                            if ui.button("Cancel").clicked() {
                                d.confirm = None;
                            }
                        });
                    }
                    ui.separator();
                    if ui.button("Close").clicked() {
                        close = true;
                    }
                });
        }
        if close {
            *lock(&self.redeem) = None;
        }
        if let Some((site, channel, reward)) = confirmed {
            work::redeem_reward(ctx, &self.redeem, &self.refresh, site, channel, reward);
        }
    }

    fn account_ui(&mut self, ui: &mut egui::Ui, p: Platform, status: Option<&PlatformStatus>) {
        let job = lock(&self.jobs[p.idx()]).clone();
        match status {
            Some(s) => {
                let color = match s.state.as_str() {
                    "farming" => GREEN,
                    "login expired" | "not logged in" | "error" => RED,
                    _ => AMBER,
                };
                let who = s
                    .account
                    .as_deref()
                    .map(|a| format!(" as {a}"))
                    .unwrap_or_default();
                ui.colored_label(color, format!("{}{who}", s.state));
            }
            None => {
                ui.weak("Login state unknown (daemon not running).");
            }
        }

        let busy = job.busy();
        let ctx = ui.ctx().clone();
        let (job_ref, refresh) = (&self.jobs[p.idx()], &self.refresh);
        ui.horizontal(|ui| {
            if ui.add_enabled(!busy, egui::Button::new("Log in")).clicked() {
                self.confirm_logout[p.idx()] = false;
                match p {
                    Platform::Twitch => work::twitch_login(&ctx, job_ref, refresh),
                    Platform::Kick => work::kick_login_window(&ctx, job_ref, refresh),
                }
            }
            if p == Platform::Kick
                && ui
                    .add_enabled(!busy, egui::Button::new("Paste token"))
                    .clicked()
            {
                self.show_paste = !self.show_paste;
            }
            if self.confirm_logout[p.idx()] {
                if ui
                    .button(RichText::new("Confirm log out").color(RED))
                    .clicked()
                {
                    self.confirm_logout[p.idx()] = false;
                    match p {
                        Platform::Twitch => work::twitch_logout(&ctx, job_ref, refresh),
                        Platform::Kick => work::kick_logout(&ctx, job_ref, refresh),
                    }
                }
                if ui.button("Cancel").clicked() {
                    self.confirm_logout[p.idx()] = false;
                }
            } else if ui
                .add_enabled(!busy, egui::Button::new("Log out"))
                .clicked()
            {
                self.confirm_logout[p.idx()] = true;
            }
        });

        if p == Platform::Kick && self.show_paste {
            ui.label("kick.com → F12 → Application → Cookies → session_token → copy the Value:");
            ui.horizontal(|ui| {
                ui.add(
                    egui::TextEdit::singleline(&mut *self.kick_paste)
                        .password(true)
                        .desired_width(220.0)
                        .hint_text("session_token"),
                );
                if ui
                    .add_enabled(!busy, egui::Button::new("Save token"))
                    .clicked()
                {
                    let raw = Zeroizing::new(std::mem::take(&mut *self.kick_paste));
                    self.show_paste = false;
                    work::kick_paste(&ctx, job_ref, refresh, raw);
                }
            });
        }

        match job {
            Job::Idle => {}
            Job::Running(msg) => {
                ui.horizontal(|ui| {
                    ui.spinner();
                    ui.label(msg);
                });
            }
            Job::Code { code, uri } => {
                ui.label(format!("Enter this code at {uri}:"));
                ui.horizontal(|ui| {
                    ui.label(RichText::new(&code).monospace().size(26.0).strong());
                    if ui.button("Copy").clicked() {
                        ui.ctx().copy_text(code.clone());
                    }
                    if ui.button("Open page").clicked() {
                        work::open_url(&uri);
                    }
                });
                ui.horizontal(|ui| {
                    ui.spinner();
                    ui.weak("Waiting for you to approve…");
                });
            }
            Job::Done(msg) => {
                ui.colored_label(GREEN, msg);
            }
            Job::Failed(msg) => {
                ui.colored_label(RED, msg);
            }
        }
    }
}

/// Returns the channel whose Redeem button was clicked.
fn status_ui(
    ui: &mut egui::Ui,
    p: Platform,
    status: Option<&PlatformStatus>,
    channels: &[String],
) -> Option<String> {
    let id = p.name();
    let mut clicked = None;
    let s = status?;
    ui.label(RichText::new("Watching now").strong());
    if s.slots.is_empty() {
        ui.weak("nothing");
    }
    for (i, slot) in s.slots.iter().enumerate() {
        let name = slot.channel.as_deref().unwrap_or("(empty: nothing live)");
        let balance = slot
            .channel
            .as_ref()
            .and_then(|c| s.balances.get(c))
            .map(|b| format!("  {b} pts"))
            .unwrap_or_default();
        let manual = if slot.manual { "  [manual]" } else { "" };
        ui.label(format!("{}. {name}{balance}{manual}", i + 1));
    }
    ui.label(format!("Earned since the daemon started: {}", s.earned));
    if let Some(e) = &s.last_error {
        let when = s.last_error_age_secs.map(ipc::ago).unwrap_or_default();
        ui.colored_label(AMBER, format!("Last error ({when}): {e}"));
    }
    if !channels.is_empty() {
        ui.add_space(4.0);
        ui.label(RichText::new("Your channels").strong());
        egui::ScrollArea::vertical()
            .id_salt(("channels-status", id))
            .max_height(LIST_HEIGHT)
            .show(ui, |ui| {
                egui::Grid::new(("channels", id))
                    .striped(true)
                    .show(ui, |ui| {
                        for c in channels {
                            ui.label(c);
                            if s.live.contains(c) {
                                ui.colored_label(GREEN, "● live");
                            } else {
                                ui.weak("offline");
                            }
                            ui.label(
                                s.balances
                                    .get(c)
                                    .map(|b| format!("{b} pts"))
                                    .unwrap_or_default(),
                            );
                            ui.horizontal(|ui| {
                                if s.account.is_some()
                                    && ui
                                        .small_button("Redeem")
                                        .on_hover_text("Spend points on a PokeIdle bonus (asks to confirm).")
                                        .clicked()
                                {
                                    clicked = Some(c.clone());
                                }
                                if s.not_followed.contains(c) {
                                    ui.colored_label(AMBER, "not followed");
                                    if ui
                                        .small_button("Follow")
                                        .on_hover_text("Opens the channel in your browser: click Follow there.")
                                        .clicked()
                                    {
                                        work::open_url(&p.channel_url(c));
                                    }
                                }
                            });
                            ui.end_row();
                        }
                    });
            });
    }
    clicked
}

/// "13.7 MB · 0.1% CPU", or a dash when unknown.
fn usage_text(u: Option<(Usage, f64)>) -> String {
    u.map_or_else(
        || "—".into(),
        |(u, cpu)| format!("{} · {cpu:.1}% CPU", usage::megabytes(u.rss_bytes)),
    )
}

impl eframe::App for App {
    fn ui(&mut self, ui: &mut egui::Ui, _frame: &mut eframe::Frame) {
        egui::Panel::bottom("usage").show(ui, |ui| {
            let (daemon, window) = {
                let v = lock(&self.daemon);
                (v.daemon_usage, v.window_usage)
            };
            ui.horizontal(|ui| {
                ui.weak(format!("daemon {}", usage_text(daemon)));
                ui.add_space(16.0);
                ui.weak(format!("window {}", usage_text(window)));
            })
            .response
            .on_hover_text(
                "RAM in use and CPU (% of one core) over the last few seconds. The daemon does the farming; closing the window frees its share.",
            );
        });
        egui::CentralPanel::default().show(ui, |ui| {
            let daemon_error = lock(&self.daemon).error.clone();
            ui.horizontal(|ui| {
                match &daemon_error {
                    None => ui.colored_label(GREEN, "● daemon running"),
                    Some(_) => ui.colored_label(RED, "● daemon not running"),
                };
                ui.weak(format!("config: {}", self.path.display()));
            });
            if daemon_error.is_some() {
                #[cfg(windows)]
                ui.weak("Run stream-idled.exe run to start the daemon.");
                #[cfg(unix)]
                ui.weak("Start it with: systemctl --user start stream-idled");
            }
            if let Some(e) = &self.load_error {
                ui.colored_label(
                    RED,
                    format!("config.toml has an error (saving replaces it): {e}"),
                );
            }
            ui.separator();

            egui::ScrollArea::vertical()
                .auto_shrink(false)
                .show(ui, |ui| {
                    ui.columns(2, |cols| {
                        self.platform_ui(&mut cols[0], Platform::Twitch);
                        self.platform_ui(&mut cols[1], Platform::Kick);
                    });
                    ui.separator();
                    let dirty = self.edited_config() != self.saved;
                    ui.horizontal(|ui| {
                        if ui
                            .add_enabled(dirty, egui::Button::new("Save and apply"))
                            .clicked()
                        {
                            self.save();
                        }
                        if dirty {
                            if ui.button("Discard changes").clicked() {
                                self.edits = main_edits(&self.saved);
                            }
                            ui.colored_label(AMBER, "unsaved changes");
                        } else if let Some(msg) = &self.save_msg {
                            match msg {
                                Ok(m) => ui.colored_label(GREEN, m),
                                Err(m) => ui.colored_label(RED, m),
                            };
                        }
                    });
                });
        });
        self.redeem_window(ui.ctx());
    }
}
