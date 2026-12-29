//! Per-user accounts, channel lists and slot settings.
//! It holds no secrets: logins live in the OS keyring.

use std::fs;
use std::io::Write as _;
#[cfg(unix)]
use std::os::unix::fs::PermissionsExt;
use std::path::PathBuf;

use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};

/// More slots than this is almost certainly a typo.
pub const MAX_SLOTS: usize = 10;
/// Accounts farming at once.
pub const MAX_ACCOUNTS: usize = 8;
/// The account an old single-account config and its logins become.
pub const MAIN_ACCOUNT: &str = "main";
const MAX_ID: usize = 32;
const MAX_LABEL: usize = 40;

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
            slots: 4,
            manual: Vec::new(),
            auto_follow: false,
        }
    }
}

impl PlatformConfig {
    /// Farms nothing: what a farm uses when its account is not in the config.
    pub fn off() -> Self {
        Self {
            enabled: false,
            ..Self::default()
        }
    }
}

/// One farming account: its own Twitch and Kick logins and settings.
#[derive(Clone, Debug, PartialEq, Eq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Account {
    /// Fixed name; the keyring keeps this account's logins under it.
    pub id: String,
    /// Name shown in the window (the id when left empty).
    #[serde(default)]
    pub label: String,
    #[serde(default)]
    pub twitch: PlatformConfig,
    #[serde(default)]
    pub kick: PlatformConfig,
}

impl Account {
    pub fn new(id: &str) -> Self {
        Self {
            id: id.to_owned(),
            label: id.to_owned(),
            twitch: PlatformConfig::default(),
            kick: PlatformConfig::default(),
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Config {
    pub accounts: Vec<Account>,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            accounts: vec![Account::new(MAIN_ACCOUNT)],
        }
    }
}

/// The file as written: the `[[accounts]]` layout, or the old single-account
/// `[twitch]` / `[kick]` tables.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RawConfig {
    twitch: Option<PlatformConfig>,
    kick: Option<PlatformConfig>,
    #[serde(default)]
    accounts: Vec<Account>,
}

const HEADER: &str = r#"# stream-idle configuration. No secrets here: logins live in the OS keyring.
# After editing, run `stream-idled reload`.
#
# One block per account, up to 8. Each account has its own Twitch and Kick
# logins, channel lists, mode and slots.
#   id     fixed name of the account (a-z, 0-9 and -). Its logins are saved in
#          the keyring under this name: changing it logs the account out.
#          Log in from the window, or with
#          `stream-idled twitch-login --account ID` / `kick-login --account ID`.
#   label  the name the window shows.
#
# Per platform:
#   channels     channels to farm, by name or URL, in order of preference,
#                e.g. ["channel1", "https://www.twitch.tv/channel2"].
#   mode         "auto": watch the first live channels of the list, in list
#                order. A channel higher in the list that goes live replaces
#                the lowest one being watched.
#                "manual": slot N watches manual[N]; while that channel is
#                offline the slot runs as auto, and it switches back as soon as
#                the channel is live again. Use "" for a slot without a pick,
#                e.g. manual = ["", "channel2"].
#   slots        channels watched at once (1 to 10).
#   auto_follow  Twitch only: follow the listed channels you do not follow yet,
#                one per minute, with go-live notifications off; it never
#                unfollows. Kick blocks automated follows: the window shows a
#                Follow button there instead.
"#;

/// What a new config.toml holds: one account with the defaults.
pub fn template() -> String {
    Config::default().to_toml()
}

impl Config {
    pub fn parse(text: &str) -> Result<Self> {
        let raw: RawConfig = toml::from_str(text).context("config.toml is not valid")?;
        let old_layout = raw.twitch.is_some() || raw.kick.is_some();
        let mut accounts = match (old_layout, raw.accounts.is_empty()) {
            (true, false) => bail!(
                "config.toml has both the old [twitch]/[kick] tables and [[accounts]]: keep only [[accounts]]"
            ),
            (true, true) => vec![Account {
                id: MAIN_ACCOUNT.into(),
                label: String::new(),
                twitch: raw.twitch.unwrap_or_default(),
                kick: raw.kick.unwrap_or_default(),
            }],
            (false, true) => vec![Account::new(MAIN_ACCOUNT)],
            (false, false) => raw.accounts,
        };
        if accounts.len() > MAX_ACCOUNTS {
            bail!("at most {MAX_ACCOUNTS} accounts");
        }
        let mut seen: Vec<String> = Vec::new();
        for a in &mut accounts {
            a.normalize()?;
            if seen.contains(&a.id) {
                bail!("account id \"{}\" is used twice", a.id);
            }
            seen.push(a.id.clone());
        }
        Ok(Self { accounts })
    }

    /// No accounts, used while config.toml is broken: nothing is farmed.
    pub fn disabled() -> Self {
        Self {
            accounts: Vec::new(),
        }
    }

    pub fn account(&self, id: &str) -> Option<&Account> {
        self.accounts.iter().find(|a| a.id == id)
    }
}

/// 1 to 32 characters of a-z, 0-9 and -.
pub fn valid_account_id(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= MAX_ID
        && id
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
}

impl Account {
    fn normalize(&mut self) -> Result<()> {
        if !valid_account_id(&self.id) {
            bail!(
                "account id \"{}\" must be 1 to {MAX_ID} characters of a-z, 0-9 and -",
                self.id
            );
        }
        self.label = self.label.trim().to_owned();
        if self.label.is_empty() {
            self.label = self.id.clone();
        }
        if self.label.chars().count() > MAX_LABEL {
            bail!(
                "account \"{}\": the label is longer than {MAX_LABEL} characters",
                self.id
            );
        }
        self.twitch.normalize(&format!("{} twitch", self.id))?;
        self.kick.normalize(&format!("{} kick", self.id))?;
        Ok(())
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

#[cfg(unix)]
fn home() -> Result<PathBuf> {
    std::env::var_os("HOME")
        .map(PathBuf::from)
        .ok_or_else(|| anyhow::anyhow!("HOME is not set"))
}

#[cfg(unix)]
fn xdg(var: &str, fallback: &str) -> Result<PathBuf> {
    match std::env::var_os(var) {
        Some(p) if !p.is_empty() => Ok(PathBuf::from(p)),
        _ => Ok(home()?.join(fallback)),
    }
}

pub fn config_path() -> Result<PathBuf> {
    #[cfg(unix)]
    let base = xdg("XDG_CONFIG_HOME", ".config")?;
    #[cfg(windows)]
    let base = app_data("APPDATA")?;
    Ok(base.join("stream-idle").join("config.toml"))
}

#[cfg(windows)]
fn app_data(var: &str) -> Result<PathBuf> {
    std::env::var_os(var)
        .filter(|p| !p.is_empty())
        .map(PathBuf::from)
        .with_context(|| format!("{var} is not set"))
}

/// Per-user directory for points history.
pub fn state_dir() -> Result<PathBuf> {
    #[cfg(unix)]
    let base = xdg("XDG_STATE_HOME", ".local/state")?;
    #[cfg(windows)]
    let base = app_data("LOCALAPPDATA")?;
    let dir = base.join("stream-idle");
    private_dir(&dir)?;
    Ok(dir)
}

fn private_dir(dir: &std::path::Path) -> Result<()> {
    fs::create_dir_all(dir).with_context(|| format!("cannot create {}", dir.display()))?;
    #[cfg(unix)]
    fs::set_permissions(dir, fs::Permissions::from_mode(0o700))
        .with_context(|| format!("cannot set permissions on {}", dir.display()))?;
    Ok(())
}

/// Reads config.toml, writing the commented template first if it does not exist.
/// Returns the config, its path and whether the template was just created.
pub fn load_or_create() -> Result<(Result<Config>, PathBuf, bool)> {
    let path = config_path()?;
    let created = if path.try_exists()? {
        false
    } else {
        let template = config_temp(&path, &template())?;
        match template.persist_noclobber(&path) {
            Ok(_) => true,
            Err(e) if e.error.kind() == std::io::ErrorKind::AlreadyExists => false,
            Err(e) => return Err(e).with_context(|| format!("cannot create {}", path.display())),
        }
    };
    Ok((load(&path), path, created))
}

pub fn load(path: &std::path::Path) -> Result<Config> {
    let text =
        fs::read_to_string(path).with_context(|| format!("cannot read {}", path.display()))?;
    Config::parse(&text)
}

impl Config {
    /// The config as TOML, after the explanatory header.
    pub fn to_toml(&self) -> String {
        let accounts: Vec<String> = self.accounts.iter().map(Account::to_toml).collect();
        format!("{HEADER}\n{}", accounts.join("\n"))
    }
}

fn toml_string(s: &str) -> String {
    toml::Value::String(s.to_owned()).to_string()
}

impl Account {
    fn to_toml(&self) -> String {
        format!(
            "[[accounts]]\nid = {}\nlabel = {}\n\n{}\n{}",
            toml_string(&self.id),
            toml_string(&self.label),
            self.twitch.to_toml("accounts.twitch"),
            self.kick.to_toml("accounts.kick")
        )
    }
}

impl PlatformConfig {
    fn to_toml(&self, name: &str) -> String {
        let list = |v: &[String]| {
            let items: Vec<String> = v.iter().map(|s| toml_string(s)).collect();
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

fn config_temp(path: &std::path::Path, text: &str) -> Result<tempfile::NamedTempFile> {
    let dir = path.parent().context("config path has no parent")?;
    private_dir(dir)?;
    let mut file = tempfile::NamedTempFile::new_in(dir)
        .with_context(|| format!("cannot create a temporary config in {}", dir.display()))?;
    file.write_all(text.as_bytes())?;
    file.as_file().sync_all()?;
    Ok(file)
}

/// Validates and atomically replaces the config, including on Windows.
pub fn save(path: &std::path::Path, cfg: &Config) -> Result<()> {
    if cfg.accounts.is_empty() {
        bail!("the config needs at least one account");
    }
    let text = cfg.to_toml();
    Config::parse(&text)?;
    config_temp(path, &text)?
        .persist(path)
        .with_context(|| format!("cannot replace {}", path.display()))?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn main_of(cfg: &Config) -> &Account {
        cfg.account(MAIN_ACCOUNT).unwrap()
    }

    #[test]
    fn save_replaces_an_existing_config() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        fs::write(&path, template()).unwrap();
        let mut cfg = Config::default();
        cfg.accounts.push(Account::new("alt1"));
        cfg.accounts[0].kick.enabled = false;
        save(&path, &cfg).unwrap();
        assert_eq!(load(&path).unwrap(), cfg);
    }

    #[test]
    fn a_config_without_accounts_is_not_saved() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        assert!(save(&path, &Config::disabled()).is_err());
        assert!(!path.exists());
    }

    #[test]
    fn template_parses_to_defaults() {
        let cfg = Config::parse(&template()).unwrap();
        assert_eq!(cfg, Config::default());
        assert_eq!(cfg.accounts.len(), 1);
        assert_eq!(main_of(&cfg).twitch.slots, 4);
        assert_eq!(Config::parse("").unwrap(), Config::default());
    }

    #[test]
    fn old_single_account_file_becomes_main() {
        let old = r#"[twitch]
            enabled = true
            channels = ["Kennzy", "https://www.twitch.tv/kennzy/", " daniels "]
            mode = "manual"
            slots = 2
            manual = ["https://kick.com/Daniels"]
            auto_follow = true

            [kick]
            enabled = false
            channels = ["a"]
            mode = "auto"
            slots = 3
            manual = []
            auto_follow = false"#;
        let cfg = Config::parse(old).unwrap();
        assert_eq!(cfg.accounts.len(), 1);
        let main = main_of(&cfg);
        assert_eq!(main.label, "main");
        assert_eq!(main.twitch.channels, ["kennzy", "daniels"]);
        assert_eq!(main.twitch.mode, Mode::Manual);
        assert_eq!(main.twitch.slots, 2);
        assert_eq!(main.twitch.manual, ["daniels"]);
        assert!(main.twitch.auto_follow);
        assert!(!main.kick.enabled);
        assert_eq!(main.kick.channels, ["a"]);
        assert_eq!(main.kick.slots, 3);
        // Saving writes the new layout, which reads back the same.
        let text = cfg.to_toml();
        assert!(text.contains("[[accounts]]") && !text.contains("\n[twitch]"));
        assert_eq!(Config::parse(&text).unwrap(), cfg);
    }

    #[test]
    fn old_file_with_only_one_platform_keeps_the_other_default() {
        let cfg = Config::parse("[kick]\nenabled = false").unwrap();
        let main = main_of(&cfg);
        assert!(!main.kick.enabled);
        assert_eq!(main.twitch, PlatformConfig::default());
    }

    #[test]
    fn old_and_new_layouts_together_are_rejected() {
        let text = "[twitch]\nslots = 2\n\n[[accounts]]\nid = \"main\"";
        assert!(Config::parse(text).is_err());
    }

    #[test]
    fn accounts_keep_their_own_settings() {
        let cfg = Config::parse(
            r#"[[accounts]]
            id = "main"
            label = "  Main account  "

            [accounts.twitch]
            channels = ["A"]

            [[accounts]]
            id = "alt-1"

            [accounts.kick]
            channels = ["https://kick.com/B"]
            slots = 2"#,
        )
        .unwrap();
        let ids: Vec<&str> = cfg.accounts.iter().map(|a| a.id.as_str()).collect();
        assert_eq!(ids, ["main", "alt-1"]);
        let (main, alt) = (&cfg.accounts[0], &cfg.accounts[1]);
        assert_eq!(main.label, "Main account");
        assert_eq!(main.twitch.channels, ["a"]);
        assert!(main.kick.channels.is_empty());
        assert_eq!(alt.label, "alt-1");
        assert!(alt.twitch.channels.is_empty());
        assert_eq!(alt.kick.channels, ["b"]);
        assert_eq!(alt.kick.slots, 2);
        assert_eq!(alt.twitch.slots, 4);
        assert_eq!(cfg.account("alt-1"), Some(alt));
        assert_eq!(cfg.account("alt2"), None);
    }

    #[test]
    fn bad_account_ids_are_rejected() {
        let one = |id: &str| Config::parse(&format!("[[accounts]]\nid = {}", toml_string(id)));
        assert!(one("main").is_ok());
        assert!(one("alt-2").is_ok());
        assert!(one("").is_err());
        assert!(one("Main").is_err());
        assert!(one("alt 1").is_err());
        assert!(one("alt:1").is_err());
        assert!(one(&"a".repeat(33)).is_err());
        assert!(Config::parse("[[accounts]]\nlabel = \"no id\"").is_err());
        let twice = "[[accounts]]\nid = \"a\"\n[[accounts]]\nid = \"a\"";
        assert!(Config::parse(twice).is_err());
        let long_label = format!("[[accounts]]\nid = \"a\"\nlabel = \"{}\"", "x".repeat(41));
        assert!(Config::parse(&long_label).is_err());
    }

    #[test]
    fn at_most_eight_accounts() {
        let accounts = |n: usize| -> String {
            (0..n)
                .map(|i| format!("[[accounts]]\nid = \"a{i}\"\n"))
                .collect()
        };
        assert_eq!(Config::parse(&accounts(8)).unwrap().accounts.len(), 8);
        assert!(Config::parse(&accounts(9)).is_err());
    }

    #[test]
    fn bad_values_are_rejected() {
        assert!(Config::parse("[twitch]\nslots = 0").is_err());
        assert!(Config::parse("[twitch]\nslots = 11").is_err());
        assert!(Config::parse("[twitch]\nmode = \"random\"").is_err());
        assert!(Config::parse("[twitch]\nchanels = []").is_err());
        assert!(Config::parse("[[accounts]]\nid = \"a\"\n[accounts.kick]\nslots = 0").is_err());
        assert!(Config::parse("[[accounts]]\nid = \"a\"\nnick = \"x\"").is_err());
        assert!(Config::parse("acounts = []").is_err());
    }

    #[test]
    fn manual_picks_keep_their_slot() {
        let cfg = Config::parse(
            "[twitch]\nmode = \"manual\"\nmanual = [\"\", \"B\", \"b\", \"c\", \"\"]",
        )
        .unwrap();
        assert_eq!(main_of(&cfg).twitch.manual, ["", "b", "", "c"]);
    }

    #[test]
    fn to_toml_round_trips() {
        let mut cfg = Config::default();
        let main = &mut cfg.accounts[0];
        main.label = "Main \"quoted\" label".into();
        main.twitch.channels = vec!["kennzy".into(), "we\"ird".into()];
        main.twitch.mode = Mode::Manual;
        main.twitch.manual = vec!["kennzy".into()];
        main.twitch.auto_follow = true;
        main.kick.enabled = false;
        main.kick.slots = 3;
        let mut alt = Account::new("alt1");
        alt.kick.channels = vec!["x".into()];
        cfg.accounts.push(alt);
        assert_eq!(Config::parse(&cfg.to_toml()).unwrap(), cfg);
        assert!(cfg.to_toml().starts_with("# stream-idle configuration"));
    }
}
