//! Login and logout commands. Tokens go straight to the OS keyring; the
//! running daemon is told to reload them.

use std::process::{Command, Stdio};

use anyhow::{Result, anyhow, bail};
use stream_idle_core::ipc::{self, Request};
use stream_idle_core::kick::Kick;
use stream_idle_core::{secrets, twitch};
use zeroize::Zeroizing;

use crate::runtime;

// Keyring calls stay outside the async runtime: the Secret Service client blocks.

pub fn twitch_login() -> Result<()> {
    let creds = runtime()?.block_on(async {
        let http = twitch::http_client()?;
        let code = twitch::start_device_login(&http).await?;
        println!(
            "Open {} and enter the code: {}",
            code.verification_uri, code.user_code
        );
        let _ = Command::new("xdg-open")
            .arg(&code.verification_uri)
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn();
        println!("Waiting for you to approve the login...");
        let creds = twitch::finish_device_login(&http, code).await?;
        let id = twitch::validate(&http, &creds.access_token).await?;
        println!("Logged in to Twitch as {}.", id.login);
        anyhow::Ok(creds)
    })?;
    secrets::save_twitch(&creds)?;
    println!("Token saved in the OS keyring (service \"stream-idle\").");
    notify_daemon();
    Ok(())
}

pub fn twitch_logout() -> Result<()> {
    let Some(creds) = secrets::load_twitch()? else {
        println!("Not logged in to Twitch.");
        return Ok(());
    };
    let revoked = runtime()?
        .block_on(async { twitch::revoke(&twitch::http_client()?, &creds.access_token).await });
    if let Err(e) = revoked {
        eprintln!("warning: could not revoke the token at Twitch: {e:#}");
    }
    secrets::delete_twitch()?;
    println!("Twitch token revoked and deleted from the keyring.");
    notify_daemon();
    Ok(())
}

// Kick's login has a captcha and 2FA, so the session_token of a browser login
// is pasted. A login window returns in the GUI (it needs a memory cap: the
// embedded WebKit grew to ~19 GB on kick.com in the spike).
pub fn kick_login() -> Result<()> {
    let raw = Zeroizing::new(rpassword::prompt_password(
        "Paste your kick.com session_token cookie (input is hidden): ",
    )?);
    let token = clean_pasted_token(&raw);
    if token.is_empty() {
        bail!("nothing was pasted: nothing saved");
    }
    // The cookie is URL-encoded ("123%7Cabc"); try it as-is, then decoded ("123|abc").
    let mut candidates = vec![token.clone()];
    if token.contains("%7C") || token.contains("%7c") {
        candidates.push(Zeroizing::new(
            token.replace("%7C", "|").replace("%7c", "|"),
        ));
    }
    let accepted = runtime()?.block_on(async {
        for c in candidates {
            if let Some(name) = Kick::new(&c)?.me().await? {
                return anyhow::Ok(Some((c, name)));
            }
        }
        anyhow::Ok(None)
    })?;
    let Some((token, name)) = accepted else {
        return Err(anyhow!(
            "Kick did not accept this token: nothing saved.\n  What was read: {}",
            describe_token(&token)
        ));
    };
    secrets::save_kick(&token)?;
    println!(
        "Logged in to Kick as {name}. Token saved in the OS keyring (service \"stream-idle\")."
    );
    notify_daemon();
    Ok(())
}

pub fn kick_logout() -> Result<()> {
    secrets::delete_kick()?;
    println!(
        "Kick token deleted from the keyring. Kick may keep that session valid on its side until it expires."
    );
    notify_daemon();
    Ok(())
}

fn notify_daemon() {
    if ipc::send(&Request::CredentialsChanged).is_ok() {
        println!("The running daemon picked up the change.");
    }
}

/// Accepts the bare value, `session_token=value`, quotes and stray whitespace.
fn clean_pasted_token(raw: &str) -> Zeroizing<String> {
    let t = raw.trim();
    let t = t.strip_prefix("session_token=").unwrap_or(t);
    Zeroizing::new(
        t.trim_matches(|c: char| c == '"' || c == '\'' || c.is_whitespace())
            .to_owned(),
    )
}

/// Shape of a token for troubleshooting, without revealing it.
fn describe_token(t: &str) -> String {
    let digits = t.chars().take_while(char::is_ascii_digit).count();
    let shape = if t.starts_with("kat_") {
        "starts with kat_ (expected shape)"
    } else if digits > 0 && (t[digits..].starts_with("%7C") || t[digits..].starts_with('|')) {
        "number then %7C (expected shape)"
    } else {
        "unexpected shape: copy the whole Value of the session_token cookie"
    };
    format!("{} characters, {shape}", t.chars().count())
}

#[cfg(test)]
mod tests {
    use super::{clean_pasted_token, describe_token};

    #[test]
    fn pasted_token_is_cleaned() {
        assert_eq!(
            clean_pasted_token("  session_token=123%7Cabc \n").as_str(),
            "123%7Cabc"
        );
        assert_eq!(clean_pasted_token("\"kat_xyz\"").as_str(), "kat_xyz");
    }

    #[test]
    fn token_shape_is_described_without_the_value() {
        assert!(describe_token("123%7Cabc").contains("number then %7C"));
        assert!(describe_token("kat_secret").contains("kat_"));
        assert!(!describe_token("kat_secret").contains("secret"));
        assert!(describe_token("hello").contains("unexpected"));
    }
}
