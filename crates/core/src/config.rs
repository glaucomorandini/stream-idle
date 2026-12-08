//! `~/.config/stream-idle/config.toml`: channel lists and slot settings.
//! It holds no secrets: logins live in the OS keyring.

use std::fs;
use std::io::Write as _;
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::path::PathBuf;

use anyhow::{Context, Result, anyhow, bail};
use serde::{Deserialize, Serialize};

/// More slots than this is almost certainly a typo.
pub const MAX_SLOTS: usize = 10;
/// Twitch and Kick pay points on at most this many channels at once per account (measured).
pub const PAYING_SLOTS: usize = 2;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Mode {
    #[default]
    Auto,
    Manual,
}

#[derive(Clone, Debug, PartialEq, Eq, Deserialize, Serialize)]
#[serde(default, deny_unknown_fields)]
pub struct PlatformConfig {
    pub enabled: bool,
    /// Channels to farm (names, normalized to lowercase).
    pub channels: Vec<String>,
    pub mode: Mode,
    pub slots: usize,
    /// Manual mode: slot N watches `manual[N]` whenever it is live.
    pub manual: Vec<String>,
    /// Follow the listed channels not followed yet (Twitch only: Kick blocks
    /// automated follows).
    pub auto_follow: bool,
}

impl Default for PlatformConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            channels: Vec::new(),
            mode: Mode::Auto,
            slots: PAYING_SLOTS,
            manual: Vec::new(),
            auto_follow: false,
        }
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Deserialize, Serialize)]
#[serde(default, deny_unknown_fields)]
pub struct Config {
    pub twitch: PlatformConfig,
    pub kick: PlatformConfig,
}

pub const TEMPLATE: &str = r#"# stream-idle configuration. No secrets here: logins live in the OS keyring.
# After editing, run `stream-idled reload`.
#
# Twitch and Kick pay points on only 2 channels at once per account, and a
# browser tab watching on the same account takes one of those 2.
#
# auto_follow (Twitch only): follow the listed channels you do not follow yet,
# one per minute, with go-live notifications off; it never unfollows. Kick
# blocks automated follows: the window shows a Follow button there instead.

[twitch]
enabled = true
# Channels to farm, by name or URL, e.g. ["channel1", "https://www.twitch.tv/channel2"].
channels = []
# "auto": watch random live channels from the list, each until it goes offline.
# "manual": slot N watches manual[N]; while that channel is offline the slot
# runs as auto, and it switches back as soon as the channel is live again.
# Use "" for a slot without a pick, e.g. manual = ["", "channel2"].
mode = "auto"
slots = 2
manual = []
auto_follow = false

[kick]
enabled = true
channels = []
mode = "auto"
slots = 2
manual = []
auto_follow = false
"#;

impl Config {
    pub fn parse(text: &str) -> Result<Self> {
        let mut cfg: Config = toml::from_str(text).context("config.toml is not valid")?;
        cfg.twitch.normalize("twitch")?;
        cfg.kick.normalize("kick")?;
        Ok(cfg)
    }

    /// An all-disabled config, used while config.toml is broken.
    pub fn disabled() -> Self {
        let off = PlatformConfig {
            enabled: false,
            ..PlatformConfig::default()
        };
        Self {
            twitch: off.clone(),
            kick: off,
        }
    }
}

impl PlatformConfig {
    fn normalize(&mut self, name: &str) -> Result<()> {
        if self.slots == 0 || self.slots > MAX_SLOTS {
            bail!("[{name}] slots must be between 1 and {MAX_SLOTS}");
        }
        self.channels = dedup(self.channels.iter().map(|c| channel_name(c)));
        self.manual = manual_picks(&self.manual);
        Ok(())
    }
}

/// Keeps positions ("" = no pick for that slot), blanks repeated picks and
/// drops trailing blanks.
fn manual_picks(raw: &[String]) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    for name in raw.iter().map(|c| channel_name(c)) {
        let repeated = !name.is_empty() && out.contains(&name);
        out.push(if repeated { String::new() } else { name });
    }
    while out.last().is_some_and(String::is_empty) {
        out.pop();
    }
    out
}

fn dedup(names: impl Iterator<Item = String>) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    for n in names {
        if !n.is_empty() && !out.contains(&n) {
            out.push(n);
        }
    }
    out
}

/// Accepts "name", "Name", "https://www.twitch.tv/name" or "https://kick.com/name".
pub fn channel_name(arg: &str) -> String {
    arg.trim()
        .trim_end_matches('/')
        .rsplit('/')
        .next()
        .unwrap_or_default()
        .to_lowercase()
}

fn home() -> Result<PathBuf> {
    std::env::var_os("HOME")
        .map(PathBuf::from)
        .ok_or_else(|| anyhow!("HOME is not set"))
}

fn xdg(var: &str, fallback: &str) -> Result<PathBuf> {
    match std::env::var_os(var) {
        Some(p) if !p.is_empty() => Ok(PathBuf::from(p)),
        _ => Ok(home()?.join(fallback)),
    }
}

pub fn config_path() -> Result<PathBuf> {
    Ok(xdg("XDG_CONFIG_HOME", ".config")?
        .join("stream-idle")
        .join("config.toml"))
}

/// `~/.local/state/stream-idle`, created with mode 0700.
pub fn state_dir() -> Result<PathBuf> {
    let dir = xdg("XDG_STATE_HOME", ".local/state")?.join("stream-idle");
    private_dir(&dir)?;
    Ok(dir)
}

fn private_dir(dir: &std::path::Path) -> Result<()> {
    fs::create_dir_all(dir).with_context(|| format!("cannot create {}", dir.display()))?;
    fs::set_permissions(dir, fs::Permissions::from_mode(0o700))
        .with_context(|| format!("cannot set permissions on {}", dir.display()))
}

/// Reads config.toml, writing the commented template first if it does not exist.
/// Returns the config, its path and whether the template was just created.
pub fn load_or_create() -> Result<(Result<Config>, PathBuf, bool)> {
    let path = config_path()?;
    let mut created = false;
    if !path.exists() {
        if let Some(dir) = path.parent() {
            private_dir(dir)?;
        }
        let mut f = fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&path)
            .with_context(|| format!("cannot create {}", path.display()))?;
        f.write_all(TEMPLATE.as_bytes())?;
        created = true;
    }
    Ok((load(&path), path, created))
}

pub fn load(path: &std::path::Path) -> Result<Config> {
    let text =
        fs::read_to_string(path).with_context(|| format!("cannot read {}", path.display()))?;
    Config::parse(&text)
}

impl Config {
    /// The config as TOML, in the same commented layout as [`TEMPLATE`].
    pub fn to_toml(&self) -> String {
        let header = TEMPLATE.split("[twitch]").next().unwrap_or_default();
        format!(
            "{header}{}\n{}",
            self.twitch.to_toml("twitch"),
            self.kick.to_toml("kick")
        )
    }
}

impl PlatformConfig {
    fn to_toml(&self, name: &str) -> String {
        let list = |v: &[String]| {
            let items: Vec<String> = v
                .iter()
                .map(|s| toml::Value::String(s.clone()).to_string())
                .collect();
            format!("[{}]", items.join(", "))
        };
        let mode = match self.mode {
            Mode::Auto => "auto",
            Mode::Manual => "manual",
        };
        format!(
            "[{name}]\nenabled = {}\nchannels = {}\nmode = \"{mode}\"\nslots = {}\nmanual = {}\nauto_follow = {}\n",
            self.enabled,
            list(&self.channels),
            self.slots,
            list(&self.manual),
            self.auto_follow
        )
    }
}

/// Validates and writes the config atomically (temp file + rename, mode 0600).
pub fn save(path: &std::path::Path, cfg: &Config) -> Result<()> {
    let text = cfg.to_toml();
    Config::parse(&text)?;
    if let Some(dir) = path.parent() {
        private_dir(dir)?;
    }
    let tmp = path.with_extension("toml.tmp");
    {
        let mut f = fs::OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(true)
            .mode(0o600)
            .open(&tmp)
            .with_context(|| format!("cannot write {}", tmp.display()))?;
        f.write_all(text.as_bytes())?;
        f.sync_all()?;
    }
    fs::rename(&tmp, path).with_context(|| format!("cannot replace {}", path.display()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn template_parses_to_defaults() {
        let cfg = Config::parse(TEMPLATE).unwrap();
        assert_eq!(cfg, Config::default());
    }

    #[test]
    fn names_are_normalized_and_deduplicated() {
        let cfg = Config::parse(
            r#"[twitch]
            channels = ["Kennzy", "https://www.twitch.tv/kennzy/", " daniels "]
            mode = "manual"
            manual = ["https://kick.com/Daniels"]"#,
        )
        .unwrap();
        assert_eq!(cfg.twitch.channels, ["kennzy", "daniels"]);
        assert_eq!(cfg.twitch.mode, Mode::Manual);
        assert_eq!(cfg.twitch.manual, ["daniels"]);
        assert!(cfg.kick.enabled);
    }

    #[test]
    fn bad_values_are_rejected() {
        assert!(Config::parse("[twitch]\nslots = 0").is_err());
        assert!(Config::parse("[twitch]\nslots = 11").is_err());
        assert!(Config::parse("[twitch]\nmode = \"random\"").is_err());
        assert!(Config::parse("[twitch]\nchanels = []").is_err());
    }

    #[test]
    fn manual_picks_keep_their_slot() {
        let cfg = Config::parse(
            "[twitch]\nmode = \"manual\"\nmanual = [\"\", \"B\", \"b\", \"c\", \"\"]",
        )
        .unwrap();
        assert_eq!(cfg.twitch.manual, ["", "b", "", "c"]);
    }

    #[test]
    fn to_toml_round_trips() {
        let mut cfg = Config::default();
        cfg.twitch.channels = vec!["kennzy".into(), "we\"ird".into()];
        cfg.twitch.mode = Mode::Manual;
        cfg.twitch.manual = vec!["kennzy".into()];
        cfg.kick.enabled = false;
        cfg.kick.slots = 3;
        cfg.twitch.auto_follow = true;
        assert_eq!(Config::parse(&cfg.to_toml()).unwrap(), cfg);
        assert!(cfg.to_toml().starts_with("# stream-idle configuration"));
    }
}
