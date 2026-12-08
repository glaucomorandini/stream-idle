//! Credential storage in the OS keyring (Secret Service / gnome-keyring on Linux).
//!
//! Tokens never touch the repository or a plain file: they live only in the
//! keyring and in memory, and the in-memory copies are wiped on drop.

use std::fmt;

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use zeroize::{Zeroize, Zeroizing};

const SERVICE: &str = "stream-idle";
const TWITCH_ACCOUNT: &str = "twitch";
const KICK_ACCOUNT: &str = "kick";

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

fn entry(account: &str) -> Result<keyring::Entry> {
    keyring::Entry::new(SERVICE, account)
        .context("cannot open the OS keyring (is gnome-keyring running and unlocked?)")
}

fn save(account: &str, secret: &str) -> Result<()> {
    entry(account)?
        .set_password(secret)
        .with_context(|| format!("cannot save the {account} token to the keyring"))
}

fn load(account: &str) -> Result<Option<Zeroizing<String>>> {
    match entry(account)?.get_password() {
        Ok(secret) => Ok(Some(Zeroizing::new(secret))),
        Err(keyring::Error::NoEntry) => Ok(None),
        Err(e) => {
            Err(e).with_context(|| format!("cannot read the {account} token from the keyring"))
        }
    }
}

fn delete(account: &str) -> Result<()> {
    match entry(account)?.delete_credential() {
        Ok(()) | Err(keyring::Error::NoEntry) => Ok(()),
        Err(e) => {
            Err(e).with_context(|| format!("cannot delete the {account} token from the keyring"))
        }
    }
}

pub fn save_twitch(creds: &TwitchCreds) -> Result<()> {
    save(
        TWITCH_ACCOUNT,
        &Zeroizing::new(serde_json::to_string(creds)?),
    )
}

pub fn load_twitch() -> Result<Option<TwitchCreds>> {
    let Some(json) = load(TWITCH_ACCOUNT)? else {
        return Ok(None);
    };
    let creds =
        serde_json::from_str(&json).context("the Twitch entry in the keyring is not valid JSON")?;
    Ok(Some(creds))
}

pub fn delete_twitch() -> Result<()> {
    delete(TWITCH_ACCOUNT)
}

/// Kick's credential is the `session_token` cookie of a logged-in kick.com session.
pub fn save_kick(session_token: &str) -> Result<()> {
    save(KICK_ACCOUNT, session_token)
}

pub fn load_kick() -> Result<Option<Zeroizing<String>>> {
    load(KICK_ACCOUNT)
}

pub fn delete_kick() -> Result<()> {
    delete(KICK_ACCOUNT)
}
