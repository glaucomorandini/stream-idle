//! Login helpers shared by the daemon CLI and the GUI.

use anyhow::Result;
use zeroize::Zeroizing;

use crate::kick::Kick;

/// Accepts the bare value, `session_token=value`, quotes and stray whitespace.
pub fn clean_pasted_token(raw: &str) -> Zeroizing<String> {
    let t = raw.trim();
    let t = t.strip_prefix("session_token=").unwrap_or(t);
    Zeroizing::new(
        t.trim_matches(|c: char| c == '"' || c == '\'' || c.is_whitespace())
            .to_owned(),
    )
}

/// Shape of a token for troubleshooting, without revealing it.
pub fn describe_token(t: &str) -> String {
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

/// Checks a Kick session token with Kick. The cookie is URL-encoded
/// ("123%7Cabc"); both that and the decoded form ("123|abc") are tried.
/// Returns the form Kick accepted and the account name, or `None`.
pub async fn kick_accept(token: &str) -> Result<Option<(Zeroizing<String>, String)>> {
    let mut candidates = vec![Zeroizing::new(token.to_owned())];
    if token.contains("%7C") || token.contains("%7c") {
        candidates.push(Zeroizing::new(
            token.replace("%7C", "|").replace("%7c", "|"),
        ));
    }
    for c in candidates {
        if let Some(name) = Kick::new(&c)?.me().await? {
            return Ok(Some((c, name)));
        }
    }
    Ok(None)
}

/// Open a login or channel URL in the user's browser.
pub fn open_url(url: &str) {
    #[cfg(unix)]
    {
        use std::process::{Command, Stdio};
        let _ = Command::new("xdg-open")
            .arg(url)
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn();
    }
    #[cfg(windows)]
    let _ = webbrowser::open(url);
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
