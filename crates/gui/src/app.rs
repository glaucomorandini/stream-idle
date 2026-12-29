//! The main window: one tab per account. Each tab says which Twitch and Kick
//! accounts are logged in, then has one column per platform with login,
//! channel list, mode, slots and live status. "Save and apply" writes
//! config.toml and tells the daemon to reload it.

use std::collections::{BTreeMap, HashMap};
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::mpsc::Sender;

use anyhow::{Result, anyhow};
use eframe::egui::{self, Color32, RichText};
use stream_idle_core::config::{
    self, Account, Config, MAIN_ACCOUNT, MAX_ACCOUNTS, MAX_SLOTS, Mode, PlatformConfig,
};
use stream_idle_core::ipc::{self, PlatformStatus, Request, Status};
use stream_idle_core::redeem::Site;
use stream_idle_core::rewards::{Bonus, Reward};
use stream_idle_core::usage::{self, Usage};
use zeroize::Zeroizing;

use crate::accounts::{self, Tone};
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

#[derive(Clone, Copy, PartialEq, Eq, Hash)]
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

fn tone_color(t: Tone) -> Color32 {
    match t {
        Tone::Good => GREEN,
        Tone::Bad => RED,
        Tone::Warn => AMBER,
        Tone::Muted => Color32::GRAY,
    }
}

/// Editable copy of one account.
#[derive(Clone, PartialEq)]
struct AccountEdit {
    id: String,
    label: String,
    /// Twitch, Kick.
    edits: [Edit; 2],
}

impl AccountEdit {
    fn from(a: &Account) -> Self {
        Self {
            id: a.id.clone(),
            label: a.label.clone(),
            edits: [Edit::from(&a.twitch), Edit::from(&a.kick)],
        }
    }

    fn to_account(&self) -> Account {
        Account {
            id: self.id.clone(),
            label: self.label.clone(),
            twitch: self.edits[0].to_config(),
            kick: self.edits[1].to_config(),
        }
    }
}

fn account_edits(cfg: &Config) -> Vec<AccountEdit> {
    let mut out: Vec<AccountEdit> = cfg.accounts.iter().map(AccountEdit::from).collect();
    if out.is_empty() {
        out.push(AccountEdit::from(&Account::new(MAIN_ACCOUNT)));
    }
    out
}

pub struct App {
    path: PathBuf,
    saved: Config,
    accounts: Vec<AccountEdit>,
    /// Index of the open tab in `accounts`.
    selected: usize,
    load_error: Option<String>,
    save_msg: Option<Result<String, String>>,
    daemon: Shared<DaemonView>,
    refresh: Sender<()>,
    /// Login and logout jobs per (account id, platform); they outlive tab switches.
    jobs: HashMap<(String, Platform), Shared<Job>>,
    /// Deleting the logins of a removed account.
    removal: Shared<Job>,
    // Per open tab; reset when the tab changes.
    kick_paste: Zeroizing<String>,
    show_paste: bool,
    confirm_logout: [bool; 2],
    confirm_remove: bool,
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
            accounts: account_edits(&cfg),
            selected: 0,
            saved: cfg,
            load_error,
            save_msg: None,
            daemon,
            refresh,
            jobs: HashMap::new(),
            removal: Arc::default(),
            kick_paste: Zeroizing::new(String::new()),
            show_paste: false,
            confirm_logout: [false, false],
            confirm_remove: false,
            redeem: Arc::default(),
        }
    }

    /// The edits, normalized the same way a saved file is read back.
    fn edited_config(&self) -> Config {
        let raw = Config {
            accounts: self.accounts.iter().map(AccountEdit::to_account).collect(),
        };
        Config::parse(&raw.to_toml()).unwrap_or(raw)
    }

    fn current(&self) -> &AccountEdit {
        &self.accounts[self.selected]
    }

    fn is_saved(&self, id: &str) -> bool {
        self.saved.account(id).is_some()
    }

    fn job(&mut self, id: &str, p: Platform) -> Shared<Job> {
        self.jobs.entry((id.to_owned(), p)).or_default().clone()
    }

    fn select(&mut self, i: usize) {
        if i != self.selected {
            self.selected = i;
            self.kick_paste = Zeroizing::new(String::new());
            self.show_paste = false;
            self.confirm_logout = [false, false];
            self.confirm_remove = false;
        }
    }

    /// Shows the account `id` again after the list was rebuilt.
    fn reselect(&mut self, id: &str) {
        self.selected = self
            .accounts
            .iter()
            .position(|a| a.id == id)
            .unwrap_or(0)
            .min(self.accounts.len() - 1);
    }

    fn add_account(&mut self) {
        let id = accounts::next_alt_id(self.accounts.iter().map(|a| a.id.as_str()));
        self.accounts.push(AccountEdit::from(&Account::new(&id)));
        self.select(self.accounts.len() - 1);
    }

    fn save(&mut self) {
        let cfg = self.edited_config();
        let open = self.current().id.clone();
        self.save_msg = Some(match config::save(&self.path, &cfg) {
            Err(e) => Err(format!("Not saved: {e:#}")),
            Ok(()) => {
                // Re-read so the edits show the normalized names.
                let cfg = config::load(&self.path).unwrap_or(cfg);
                self.accounts = account_edits(&cfg);
                self.saved = cfg;
                self.load_error = None;
                self.reselect(&open);
                Ok(reload_daemon("Saved"))
            }
        });
        let _ = self.refresh.send(());
    }

    /// Removes the open account: from config.toml at once (other unsaved
    /// edits stay unsaved), then its logins from the keyring.
    fn remove_account(&mut self) {
        if self.accounts.len() <= 1 {
            return;
        }
        let id = self.current().id.clone();
        let label = self.current().label.clone();
        if self.is_saved(&id) {
            let mut cfg = self.saved.clone();
            cfg.accounts.retain(|a| a.id != id);
            if cfg.accounts.is_empty() {
                self.save_msg = Some(Err(
                    "Not removed: it is the only saved account. Save another account first.".into(),
                ));
                self.confirm_remove = false;
                return;
            }
            if let Err(e) = config::save(&self.path, &cfg) {
                self.save_msg = Some(Err(format!("Not removed: {e:#}")));
                return;
            }
            self.saved = config::load(&self.path).unwrap_or(cfg);
            self.save_msg = Some(Ok(reload_daemon(&format!("Removed {label}"))));
            work::forget_account(&self.removal, id.clone());
        }
        self.accounts.retain(|a| a.id != id);
        self.jobs.retain(|(job_id, _), _| *job_id != id);
        self.confirm_remove = false;
        let next = self.selected.min(self.accounts.len() - 1);
        self.selected = usize::MAX;
        self.select(next);
        let _ = self.refresh.send(());
    }
}

/// Tells the daemon to re-read config.toml; `done` starts the message.
fn reload_daemon(done: &str) -> String {
    match ipc::send(&Request::Reload) {
        Ok(_) => format!("{done} and applied."),
        Err(_) => format!("{done}. The daemon is not running: it uses this when it starts."),
    }
}

impl App {
    /// One tab per account, titled with the logged-in nicks, and "+ Add account".
    fn tabs_ui(&mut self, ui: &mut egui::Ui, status: Option<&Status>) {
        let mut clicked = None;
        let mut add = false;
        ui.horizontal_wrapped(|ui| {
            for (i, a) in self.accounts.iter().enumerate() {
                let title = accounts::tab_title(
                    &a.label,
                    accounts::nick(status, &a.id, Site::Twitch),
                    accounts::nick(status, &a.id, Site::Kick),
                );
                let text = if i == self.selected {
                    RichText::new(title).strong()
                } else {
                    RichText::new(title)
                };
                if ui.selectable_label(i == self.selected, text).clicked() {
                    clicked = Some(i);
                }
            }
            if ui
                .add_enabled(
                    self.accounts.len() < MAX_ACCOUNTS,
                    egui::Button::new("+ Add account"),
                )
                .on_disabled_hover_text(format!("At most {MAX_ACCOUNTS} accounts."))
                .clicked()
            {
                add = true;
            }
        });
        if let Some(i) = clicked {
            self.select(i);
        }
        if add {
            self.add_account();
        }
    }

    /// Top of a tab: the account's name, which Twitch and Kick accounts are
    /// logged in, and removing the account.
    fn header_ui(&mut self, ui: &mut egui::Ui, status: Option<&Status>) {
        let i = self.selected;
        let id = self.accounts[i].id.clone();
        let saved = self.is_saved(&id);
        // A login finishing after the removal would leave its token behind.
        let logging_in = [Platform::Twitch, Platform::Kick].iter().any(|p| {
            self.jobs
                .get(&(id.clone(), *p))
                .is_some_and(|j| lock(j).busy())
        });
        let can_remove = self.accounts.len() > 1 && !logging_in;
        let mut remove = false;
        ui.horizontal(|ui| {
            ui.label("Name:");
            ui.add(
                egui::TextEdit::singleline(&mut self.accounts[i].label)
                    .char_limit(40)
                    .desired_width(180.0),
            );
            ui.weak(format!("id: {id}"))
                .on_hover_text("Fixed: the keyring keeps this account's logins under this id.");
            if !saved {
                ui.colored_label(AMBER, "new: not saved yet");
            }
            if !self.confirm_remove
                && ui
                    .add_enabled(can_remove, egui::Button::new("Remove account"))
                    .on_disabled_hover_text(if logging_in {
                        "Wait for the login or logout to finish."
                    } else {
                        "The last account cannot be removed."
                    })
                    .clicked()
            {
                self.confirm_remove = true;
            }
        });
        if self.confirm_remove {
            let label = self.accounts[i].label.clone();
            ui.horizontal(|ui| {
                ui.colored_label(
                    RED,
                    format!("Remove {label}? Its Twitch and Kick logins are deleted too."),
                );
                if ui
                    .button(RichText::new("Confirm remove").color(RED))
                    .clicked()
                {
                    remove = true;
                }
                if ui.button("Cancel").clicked() {
                    self.confirm_remove = false;
                }
            });
        }
        for site in [Site::Twitch, Site::Kick] {
            let (text, tone) = accounts::login_line(site, status, &id, saved);
            ui.colored_label(tone_color(tone), RichText::new(text).strong().size(15.0));
            let others = accounts::same_login_elsewhere(status, &id, site);
            if !others.is_empty() {
                ui.colored_label(
                    AMBER,
                    format!(
                        "This {} account is also logged in on tab {}: both tabs farm the same account.",
                        accounts::site_name(site),
                        others.join(", ")
                    ),
                );
            }
        }
        if remove {
            self.remove_account();
        }
    }

    fn platform_ui(&mut self, ui: &mut egui::Ui, p: Platform, status: Option<&Status>) {
        let id = self.current().id.clone();
        let status = status
            .and_then(|s| s.account(&id))
            .map(|a| accounts::platform(a, p.site()).clone());
        ui.heading(p.name());
        self.account_ui(ui, p, status.as_ref());
        ui.separator();

        let edit = &mut self.accounts[self.selected].edits[p.idx()];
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
        ui.weak("Order matters: the first live channels of this list are watched. A channel higher up that goes live replaces the lowest one being watched.");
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
            ui.radio_value(&mut edit.mode, Mode::Auto, "Auto (list order)");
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
        let channels = self.current().edits[p.idx()].channel_list();
        let clicked = status_ui(ui, p, status.as_ref(), &channels);
        if let Some(channel) = clicked {
            let nick = status.as_ref().and_then(|s| s.account.clone());
            work::open_redeem(ui.ctx(), &self.redeem, id, nick, p.site(), channel);
        }
    }

    /// The redeem dialog, while one is open.
    fn redeem_window(&mut self, ctx: &egui::Context) {
        let mut close = false;
        let mut confirmed: Option<(String, Site, String, Reward)> = None;
        {
            let mut guard = lock(&self.redeem);
            let Some(d) = guard.as_mut() else { return };
            let site_name = match d.site {
                Site::Twitch => "Twitch",
                Site::Kick => "Kick",
            };
            let who = d.nick.clone().unwrap_or_else(|| d.account.clone());
            egui::Window::new(format!("Redeem on {} ({site_name}) as {who}", d.channel))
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
                                confirmed = Some((d.account.clone(), d.site, d.channel.clone(), r));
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
        if let Some((account, site, channel, reward)) = confirmed {
            work::redeem_reward(
                ctx,
                &self.redeem,
                &self.refresh,
                account,
                site,
                channel,
                reward,
            );
        }
    }

    fn account_ui(&mut self, ui: &mut egui::Ui, p: Platform, status: Option<&PlatformStatus>) {
        let id = self.current().id.clone();
        let saved = self.is_saved(&id);
        let job_ref = &self.job(&id, p);
        let job = lock(job_ref).clone();
        match status {
            Some(s) => {
                let color = match s.state.as_str() {
                    "farming" => GREEN,
                    "login expired" | "not logged in" | "error" => RED,
                    _ => AMBER,
                };
                ui.colored_label(color, &s.state);
            }
            None if !saved => {
                ui.weak("Save this account to log in.");
            }
            None => {
                ui.weak("Login state unknown (daemon not running).");
            }
        }

        // An unsaved account is unknown to the daemon and to the CLI: no logins yet.
        let busy = job.busy() || !saved;
        let ctx = ui.ctx().clone();
        let refresh = &self.refresh;
        ui.horizontal(|ui| {
            if ui.add_enabled(!busy, egui::Button::new("Log in")).clicked() {
                self.confirm_logout[p.idx()] = false;
                match p {
                    Platform::Twitch => work::twitch_login(&ctx, job_ref, refresh, id.clone()),
                    Platform::Kick => work::kick_login_window(&ctx, job_ref, refresh, id.clone()),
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
                        Platform::Twitch => work::twitch_logout(&ctx, job_ref, refresh, id.clone()),
                        Platform::Kick => work::kick_logout(&ctx, job_ref, refresh, id.clone()),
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
                    work::kick_paste(&ctx, job_ref, refresh, id.clone(), raw);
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
                        for c in by_points(channels, &s.balances) {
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

/// The channels with the most points first; channels without a known
/// balance last, in list order.
fn by_points<'a>(channels: &'a [String], balances: &BTreeMap<String, i64>) -> Vec<&'a String> {
    let mut sorted: Vec<&String> = channels.iter().collect();
    // A stable sort keeps the list order among equal balances.
    sorted.sort_by_key(|c| std::cmp::Reverse(balances.get(*c).map_or(i64::MIN, |b| *b)));
    sorted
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

            let status = lock(&self.daemon).status.clone();
            self.tabs_ui(ui, status.as_ref());
            ui.separator();

            egui::ScrollArea::vertical()
                .auto_shrink(false)
                .show(ui, |ui| {
                    self.header_ui(ui, status.as_ref());
                    ui.separator();
                    ui.columns(2, |cols| {
                        self.platform_ui(&mut cols[0], Platform::Twitch, status.as_ref());
                        self.platform_ui(&mut cols[1], Platform::Kick, status.as_ref());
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
                                let open = self.current().id.clone();
                                self.accounts = account_edits(&self.saved);
                                self.reselect(&open);
                            }
                            ui.colored_label(AMBER, "unsaved changes");
                        } else if let Some(msg) = &self.save_msg {
                            match msg {
                                Ok(m) => ui.colored_label(GREEN, m),
                                Err(m) => ui.colored_label(RED, m),
                            };
                        }
                    });
                    match lock(&self.removal).clone() {
                        Job::Running(m) => {
                            ui.horizontal(|ui| {
                                ui.spinner();
                                ui.label(m);
                            });
                        }
                        Job::Done(m) => {
                            ui.colored_label(GREEN, m);
                        }
                        Job::Failed(m) => {
                            ui.colored_label(RED, m);
                        }
                        Job::Idle | Job::Code { .. } => {}
                    }
                });
        });
        self.redeem_window(ui.ctx());
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn channels_with_more_points_come_first() {
        let channels: Vec<String> = ["a", "b", "c", "d", "e"].map(String::from).to_vec();
        let balances: BTreeMap<String, i64> = [("b", 50), ("c", 900), ("d", 50), ("a", 0)]
            .map(|(k, v)| (k.to_string(), v))
            .into();
        let order: Vec<&str> = by_points(&channels, &balances)
            .into_iter()
            .map(String::as_str)
            .collect();
        assert_eq!(order, ["c", "b", "d", "a", "e"]);
    }
}
