//! One JSON request and reply over the per-user daemon control channel.

use std::collections::BTreeMap;
#[cfg(unix)]
use std::path::PathBuf;

use anyhow::{Context, Result, anyhow};
use serde::{Deserialize, Serialize};

use crate::config::Mode;

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "cmd", rename_all = "kebab-case")]
pub enum Request {
    Status,
    /// Re-read config.toml.
    Reload,
    /// A login changed in the keyring: reload the tokens of `account`, or of
    /// every account when it is `None`.
    CredentialsChanged {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        account: Option<String>,
    },
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct Response {
    pub ok: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub status: Option<Status>,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct Status {
    /// In config order.
    #[serde(default)]
    pub accounts: Vec<AccountStatus>,
    /// Set while config.toml is broken (the daemon then farms nothing).
    pub config_error: Option<String>,
    /// The daemon's own RAM and CPU time.
    #[serde(default)]
    pub usage: Option<crate::usage::Usage>,
}

impl Status {
    pub fn account(&self, id: &str) -> Option<&AccountStatus> {
        self.accounts.iter().find(|a| a.id == id)
    }
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct AccountStatus {
    pub id: String,
    pub label: String,
    pub twitch: PlatformStatus,
    pub kick: PlatformStatus,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct PlatformStatus {
    pub enabled: bool,
    /// Logged-in account name.
    pub account: Option<String>,
    /// "starting", "disabled", "not logged in", "login expired", "farming", "error".
    pub state: String,
    pub mode: Mode,
    pub slots: Vec<SlotStatus>,
    /// Channels from the list that are live now.
    pub live: Vec<String>,
    /// Last known balance per channel.
    pub balances: BTreeMap<String, i64>,
    /// Points earned since the daemon started (spending is not subtracted).
    pub earned: i64,
    pub last_error: Option<String>,
    /// Seconds since `last_error` happened.
    #[serde(default)]
    pub last_error_age_secs: Option<u64>,
    /// Listed channels the account does not follow (Kick pays only followers).
    #[serde(default)]
    pub not_followed: Vec<String>,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct SlotStatus {
    pub channel: Option<String>,
    /// The slot holds its manual pick (false = auto or manual fallback).
    pub manual: bool,
}

/// "just now", "5 min ago", "2 h ago".
pub fn ago(secs: u64) -> String {
    match secs {
        0..60 => "just now".into(),
        60..3600 => format!("{} min ago", secs / 60),
        _ => format!("{} h ago", secs / 3600),
    }
}

#[cfg(unix)]
pub fn socket_path() -> Result<PathBuf> {
    match std::env::var_os("XDG_RUNTIME_DIR") {
        Some(dir) if !dir.is_empty() => {
            Ok(PathBuf::from(dir).join("stream-idle").join("daemon.sock"))
        }
        _ => anyhow::bail!("XDG_RUNTIME_DIR is not set"),
    }
}

#[cfg(unix)]
fn exchange(line: &str) -> Result<String> {
    use std::io::{BufRead, BufReader, Write};
    use std::os::unix::net::UnixStream;
    use std::time::Duration;

    let path = socket_path()?;
    let mut stream = UnixStream::connect(&path).with_context(|| {
        format!(
            "the daemon is not running (no socket at {})",
            path.display()
        )
    })?;
    stream.set_read_timeout(Some(Duration::from_secs(10)))?;
    stream.set_write_timeout(Some(Duration::from_secs(10)))?;
    stream.write_all(line.as_bytes())?;
    let mut reply = String::new();
    BufReader::new(stream)
        .read_line(&mut reply)
        .context("no reply from the daemon")?;
    Ok(reply)
}

#[cfg(windows)]
mod windows;
#[cfg(windows)]
use windows::exchange;
#[cfg(windows)]
pub use windows::user_sid;

#[cfg(windows)]
pub fn pipe_name(sid: &str) -> String {
    format!(r"\\.\pipe\stream-idle-{sid}")
}

/// Sends one request to the running daemon (blocking; for CLI and GUI use).
pub fn send(req: &Request) -> Result<Response> {
    let mut line = serde_json::to_string(req)?;
    line.push('\n');
    let reply = exchange(&line)?;
    let resp: Response = serde_json::from_str(&reply).context("bad reply from the daemon")?;
    if !resp.ok {
        return Err(anyhow!(
            resp.error
                .unwrap_or_else(|| "the daemon refused the request".into())
        ));
    }
    Ok(resp)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn requests_use_kebab_case_tags() {
        assert_eq!(
            serde_json::to_string(&Request::Status).unwrap(),
            r#"{"cmd":"status"}"#
        );
        assert_eq!(
            serde_json::from_str::<Request>(r#"{"cmd":"credentials-changed"}"#).unwrap(),
            Request::CredentialsChanged { account: None }
        );
        let one = Request::CredentialsChanged {
            account: Some("alt1".into()),
        };
        let json = serde_json::to_string(&one).unwrap();
        assert_eq!(json, r#"{"cmd":"credentials-changed","account":"alt1"}"#);
        assert_eq!(serde_json::from_str::<Request>(&json).unwrap(), one);
    }
}
