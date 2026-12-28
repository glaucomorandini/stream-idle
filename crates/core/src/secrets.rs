//! Credential storage in the OS keyring (Secret Service on Linux, Credential Manager on Windows).
//!
//! Tokens never touch the repository or a plain file: they live only in the
//! keyring and in memory, and the in-memory copies are wiped on drop.
//! Each account's logins are saved under `twitch:<id>` and `kick:<id>`.

use std::fmt;

use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};
use zeroize::{Zeroize, Zeroizing};

use crate::config::MAIN_ACCOUNT;

const SERVICE: &str = "stream-idle";
/// Also the keyring names of the logins before accounts existed.
const TWITCH: &str = "twitch";
const KICK: &str = "kick";

#[derive(Serialize, Deserialize)]
pub struct TwitchCreds {
    pub access_token: String,
    pub refresh_token: Option<String>,
}

impl Drop for TwitchCreds {
    fn drop(&mut self) {
        self.access_token.zeroize();
        if let Some(t) = self.refresh_token.as_mut() {
            t.zeroize();
        }
    }
}

// Never print a token, even by accident in a debug log.
impl fmt::Debug for TwitchCreds {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("TwitchCreds { <redacted> }")
    }
}

fn entry(name: &str) -> Result<keyring::Entry> {
    keyring::Entry::new(SERVICE, name).context("cannot open the OS keyring")
}

fn save(name: &str, secret: &str) -> Result<()> {
    entry(name)?
        .set_password(secret)
        .with_context(|| format!("cannot save the {name} token to the keyring"))
}

fn load(name: &str) -> Result<Option<Zeroizing<String>>> {
    match entry(name)?.get_password() {
        Ok(secret) => Ok(Some(Zeroizing::new(secret))),
        Err(keyring::Error::NoEntry) => Ok(None),
        Err(e) => {
            Err(e).with_context(|| format!("cannot read the {name} token from the keyring"))
        }
    }
}

fn delete(name: &str) -> Result<()> {
    match entry(name)?.delete_credential() {
        Ok(()) | Err(keyring::Error::NoEntry) => Ok(()),
        Err(e) => {
            Err(e).with_context(|| format!("cannot delete the {name} token from the keyring"))
        }
    }
}

/// Keyring name of one account's login: `twitch:main`, `kick:alt1`.
fn key(platform: &str, account: &str) -> String {
    format!("{platform}:{account}")
}

pub fn save_twitch(account: &str, creds: &TwitchCreds) -> Result<()> {
    save(
        &key(TWITCH, account),
        &Zeroizing::new(serde_json::to_string(creds)?),
    )
}

pub fn load_twitch(account: &str) -> Result<Option<TwitchCreds>> {
    let Some(json) = load(&key(TWITCH, account))? else {
        return Ok(None);
    };
    let creds =
        serde_json::from_str(&json).context("the Twitch entry in the keyring is not valid JSON")?;
    Ok(Some(creds))
}

pub fn delete_twitch(account: &str) -> Result<()> {
    delete(&key(TWITCH, account))
}

/// Kick's credential is the `session_token` cookie of a logged-in kick.com session.
pub fn save_kick(account: &str, session_token: &str) -> Result<()> {
    save(&key(KICK, account), session_token)
}

pub fn load_kick(account: &str) -> Result<Option<Zeroizing<String>>> {
    load(&key(KICK, account))
}

pub fn delete_kick(account: &str) -> Result<()> {
    delete(&key(KICK, account))
}

/// Moves the logins of the single-account versions (`twitch`, `kick`) to the
/// account `main`. The old entry is deleted only after the copy reads back
/// the same; when `main` already has a login, the old one is just deleted.
/// Returns the platforms whose login was moved.
pub fn migrate_legacy() -> Result<Vec<&'static str>> {
    let mut moved = Vec::new();
    for platform in [TWITCH, KICK] {
        let Some(old) = load(platform)? else { continue };
        let new = key(platform, MAIN_ACCOUNT);
        if load(&new)?.is_none() {
            save(&new, &old)?;
            if load(&new)?.as_deref().map(String::as_str) != Some(old.as_str()) {
                bail!(
                    "the {platform} login could not be copied to account {MAIN_ACCOUNT}: the old entry was kept"
                );
            }
            moved.push(platform);
        }
        delete(platform)?;
    }
    Ok(moved)
}

#[cfg(test)]
mod tests {
    use super::key;

    #[test]
    fn keys_name_the_platform_and_the_account() {
        assert_eq!(key("twitch", "main"), "twitch:main");
        assert_eq!(key("kick", "alt-1"), "kick:alt-1");
    }
}
