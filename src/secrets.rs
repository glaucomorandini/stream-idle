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

pub fn save_twitch(creds: &TwitchCreds) -> Result<()> {
    let json = Zeroizing::new(serde_json::to_string(creds)?);
    entry(TWITCH_ACCOUNT)?
        .set_password(&json)
        .context("cannot save the Twitch token to the keyring")
}

pub fn load_twitch() -> Result<Option<TwitchCreds>> {
    match entry(TWITCH_ACCOUNT)?.get_password() {
        Ok(json) => {
            let json = Zeroizing::new(json);
            let creds = serde_json::from_str(&json)
                .context("the Twitch entry in the keyring is not valid JSON")?;
            Ok(Some(creds))
        }
        Err(keyring::Error::NoEntry) => Ok(None),
        Err(e) => Err(e).context("cannot read the Twitch token from the keyring"),
    }
}

pub fn delete_twitch() -> Result<()> {
    match entry(TWITCH_ACCOUNT)?.delete_credential() {
        Ok(()) | Err(keyring::Error::NoEntry) => Ok(()),
        Err(e) => Err(e).context("cannot delete the Twitch token from the keyring"),
    }
}
