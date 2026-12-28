//! Login and logout commands. Tokens go straight to the OS keyring; the
//! running daemon is told to reload them.

use anyhow::{Result, anyhow, bail};
use stream_idle_core::ipc::{self, Request};
use stream_idle_core::login::{self, clean_pasted_token, describe_token};
use stream_idle_core::config::MAIN_ACCOUNT;
use stream_idle_core::{secrets, twitch};
use zeroize::Zeroizing;

use crate::{migrate_logins, runtime};

// Keyring calls stay outside the async runtime: the Secret Service client blocks.

pub fn twitch_login() -> Result<()> {
    migrate_logins();
    let creds = runtime()?.block_on(async {
        let http = twitch::http_client()?;
        let code = twitch::start_device_login(&http).await?;
        println!(
            "Open {} and enter the code: {}",
            code.verification_uri, code.user_code
        );
        login::open_url(&code.verification_uri);
        println!("Waiting for you to approve the login...");
        let creds = twitch::finish_device_login(&http, code).await?;
        let id = twitch::validate(&http, &creds.access_token).await?;
        println!("Logged in to Twitch as {}.", id.login);
        anyhow::Ok(creds)
    })?;
    secrets::save_twitch(MAIN_ACCOUNT, &creds)?;
    println!("Token saved in the OS keyring (service \"stream-idle\").");
    notify_daemon();
    Ok(())
}

pub fn twitch_logout() -> Result<()> {
    migrate_logins();
    let Some(creds) = secrets::load_twitch(MAIN_ACCOUNT)? else {
        println!("Not logged in to Twitch.");
        return Ok(());
    };
    let revoked = runtime()?
        .block_on(async { twitch::revoke(&twitch::http_client()?, &creds.access_token).await });
    if let Err(e) = revoked {
        eprintln!("warning: could not revoke the token at Twitch: {e:#}");
    }
    secrets::delete_twitch(MAIN_ACCOUNT)?;
    println!("Twitch token revoked and deleted from the keyring.");
    notify_daemon();
    Ok(())
}

// Kick's login has a captcha and 2FA: from the terminal, the session_token of
// a browser login is pasted. The GUI (`stream-idle`) has a login window.
pub fn kick_login() -> Result<()> {
    migrate_logins();
    let raw = Zeroizing::new(rpassword::prompt_password(
        "Paste your kick.com session_token cookie (input is hidden): ",
    )?);
    let token = clean_pasted_token(&raw);
    if token.is_empty() {
        bail!("nothing was pasted: nothing saved");
    }
    let accepted = runtime()?.block_on(login::kick_accept(&token))?;
    let Some((token, name)) = accepted else {
        return Err(anyhow!(
            "Kick did not accept this token: nothing saved.\n  What was read: {}",
            describe_token(&token)
        ));
    };
    secrets::save_kick(MAIN_ACCOUNT, &token)?;
    println!(
        "Logged in to Kick as {name}. Token saved in the OS keyring (service \"stream-idle\")."
    );
    notify_daemon();
    Ok(())
}

pub fn kick_logout() -> Result<()> {
    migrate_logins();
    secrets::delete_kick(MAIN_ACCOUNT)?;
    println!(
        "Kick token deleted from the keyring. Kick may keep that session valid on its side until it expires."
    );
    notify_daemon();
    Ok(())
}

fn notify_daemon() {
    let changed = Request::CredentialsChanged {
        account: Some(MAIN_ACCOUNT.into()),
    };
    if ipc::send(&changed).is_ok() {
        println!("The running daemon picked up the change.");
    }
}
