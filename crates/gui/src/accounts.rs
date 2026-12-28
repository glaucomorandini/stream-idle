//! What the account tabs show about their logins, kept apart from the drawing
//! so it can be tested.

use stream_idle_core::ipc::{AccountStatus, PlatformStatus, Status};
use stream_idle_core::redeem::Site;

/// How a login line is colored.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Tone {
    Good,
    Bad,
    Warn,
    Muted,
}

pub fn site_name(site: Site) -> &'static str {
    match site {
        Site::Twitch => "Twitch",
        Site::Kick => "Kick",
    }
}

pub fn platform(a: &AccountStatus, site: Site) -> &PlatformStatus {
    match site {
        Site::Twitch => &a.twitch,
        Site::Kick => &a.kick,
    }
}

/// The nick the daemon verified for this account and platform.
pub fn nick<'a>(status: Option<&'a Status>, id: &str, site: Site) -> Option<&'a str> {
    status?
        .account(id)
        .and_then(|a| platform(a, site).account.as_deref())
}

/// The tab title: `label (twitch nick / kick nick)`, with `—` for a missing login.
pub fn tab_title(label: &str, twitch: Option<&str>, kick: Option<&str>) -> String {
    format!(
        "{label} ({} / {})",
        twitch.unwrap_or("—"),
        kick.unwrap_or("—")
    )
}

/// The header line saying which account is logged in on a platform.
/// `status` is `None` when the daemon is not running; `saved` is false for an
/// account added in the window but not saved yet.
pub fn login_line(site: Site, status: Option<&Status>, id: &str, saved: bool) -> (String, Tone) {
    let name = site_name(site);
    if !saved {
        return (
            format!("{name}: save this account first, then log in"),
            Tone::Muted,
        );
    }
    let Some(status) = status else {
        return (
            format!("{name}: daemon not running: account not verified"),
            Tone::Muted,
        );
    };
    let Some(p) = status.account(id).map(|a| platform(a, site)) else {
        return (format!("{name}: starting…"), Tone::Muted);
    };
    if let Some(nick) = &p.account {
        return (format!("{name}: logged in as {nick}"), Tone::Good);
    }
    match p.state.as_str() {
        "not logged in" => (format!("{name}: not logged in"), Tone::Muted),
        "login expired" => (format!("{name}: login expired: log in again"), Tone::Bad),
        "disabled" => (
            format!("{name}: farming off (login not checked)"),
            Tone::Muted,
        ),
        "error" => (
            format!("{name}: login not verified (see the error below)"),
            Tone::Warn,
        ),
        _ => (format!("{name}: checking the login…"), Tone::Muted),
    }
}

/// Labels of the other accounts logged in to the same platform account as `id`.
pub fn same_login_elsewhere(status: Option<&Status>, id: &str, site: Site) -> Vec<String> {
    let Some(status) = status else {
        return Vec::new();
    };
    let Some(mine) = nick(Some(status), id, site) else {
        return Vec::new();
    };
    status
        .accounts
        .iter()
        .filter(|a| a.id != id)
        .filter(|a| {
            platform(a, site)
                .account
                .as_deref()
                .is_some_and(|n| n.eq_ignore_ascii_case(mine))
        })
        .map(|a| a.label.clone())
        .collect()
}

/// The first free id of the form `altN`.
pub fn next_alt_id<'a>(taken: impl Iterator<Item = &'a str> + Clone) -> String {
    (1..)
        .map(|n| format!("alt{n}"))
        .find(|id| !taken.clone().any(|t| t == id))
        .unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn platform_status(state: &str, nick: Option<&str>) -> PlatformStatus {
        PlatformStatus {
            state: state.into(),
            account: nick.map(str::to_owned),
            ..PlatformStatus::default()
        }
    }

    fn account(id: &str, twitch: Option<&str>, kick: Option<&str>) -> AccountStatus {
        AccountStatus {
            id: id.into(),
            label: format!("{id} label"),
            twitch: platform_status(
                if twitch.is_some() {
                    "farming"
                } else {
                    "not logged in"
                },
                twitch,
            ),
            kick: platform_status(
                if kick.is_some() {
                    "farming"
                } else {
                    "not logged in"
                },
                kick,
            ),
        }
    }

    fn status(accounts: Vec<AccountStatus>) -> Status {
        Status {
            accounts,
            ..Status::default()
        }
    }

    #[test]
    fn tab_titles_show_both_logins() {
        assert_eq!(
            tab_title("Main", Some("me_tv"), Some("me")),
            "Main (me_tv / me)"
        );
        assert_eq!(tab_title("alt1", None, Some("x")), "alt1 (— / x)");
    }

    #[test]
    fn login_line_names_the_verified_account() {
        let s = status(vec![account("main", Some("me_tv"), None)]);
        assert_eq!(
            login_line(Site::Twitch, Some(&s), "main", true),
            ("Twitch: logged in as me_tv".into(), Tone::Good)
        );
        assert_eq!(
            login_line(Site::Kick, Some(&s), "main", true),
            ("Kick: not logged in".into(), Tone::Muted)
        );
    }

    #[test]
    fn login_line_without_a_verified_account() {
        let mut s = status(vec![account("main", None, None)]);
        s.accounts[0].twitch.state = "login expired".into();
        assert_eq!(
            login_line(Site::Twitch, Some(&s), "main", true).1,
            Tone::Bad
        );
        assert!(
            login_line(Site::Twitch, None, "main", true)
                .0
                .contains("daemon not running")
        );
        assert!(
            login_line(Site::Twitch, Some(&s), "alt9", true)
                .0
                .contains("starting")
        );
        assert!(
            login_line(Site::Kick, Some(&s), "alt9", false)
                .0
                .contains("save this account first")
        );
    }

    #[test]
    fn the_same_login_on_two_tabs_is_found() {
        let s = status(vec![
            account("main", Some("Me_TV"), Some("me")),
            account("alt1", Some("me_tv"), Some("other")),
            account("alt2", None, None),
        ]);
        assert_eq!(
            same_login_elsewhere(Some(&s), "main", Site::Twitch),
            ["alt1 label"]
        );
        assert_eq!(
            same_login_elsewhere(Some(&s), "alt1", Site::Twitch),
            ["main label"]
        );
        assert!(same_login_elsewhere(Some(&s), "main", Site::Kick).is_empty());
        assert!(same_login_elsewhere(Some(&s), "alt2", Site::Twitch).is_empty());
        assert!(same_login_elsewhere(None, "main", Site::Twitch).is_empty());
    }

    #[test]
    fn new_accounts_get_the_first_free_alt_id() {
        assert_eq!(next_alt_id(["main"].into_iter()), "alt1");
        assert_eq!(next_alt_id(["main", "alt1", "alt3"].into_iter()), "alt2");
    }
}
