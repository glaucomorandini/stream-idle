//! Channel-point rewards, filtered to the PokeIdle bonuses (for now the only
//! ones offered). PokeIdle's official streamers sell three bonuses, each in
//! packages of different length and cost; a reward belongs to PokeIdle when
//! "pokeidle" appears in its title or description.

use serde::{Deserialize, Serialize};

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub enum Bonus {
    Xp,
    Capture,
    Shiny,
}

impl Bonus {
    pub const ALL: [Bonus; 3] = [Bonus::Xp, Bonus::Capture, Bonus::Shiny];

    pub fn label(self) -> &'static str {
        match self {
            Bonus::Xp => "XP",
            Bonus::Capture => "Capture",
            Bonus::Shiny => "Shiny",
        }
    }

    pub fn parse(s: &str) -> Option<Bonus> {
        match s.to_ascii_lowercase().as_str() {
            "xp" => Some(Bonus::Xp),
            "capture" => Some(Bonus::Capture),
            "shiny" | "lure" => Some(Bonus::Shiny),
            _ => None,
        }
    }

    /// Which bonus a reward title sells: "xp" as a word, "captur…", "lure" or "shiny".
    fn of_title(title: &str) -> Option<Bonus> {
        let t = title.to_lowercase();
        if t.split(|c: char| !c.is_alphanumeric()).any(|w| w == "xp") {
            Some(Bonus::Xp)
        } else if t.contains("captur") {
            Some(Bonus::Capture)
        } else if t.contains("lure") || t.contains("shiny") {
            Some(Bonus::Shiny)
        } else {
            None
        }
    }
}

/// A reward as the platform lists it.
#[derive(Clone, Debug, Default)]
pub struct RawReward {
    pub id: String,
    pub title: String,
    /// Twitch "prompt" or Kick "description".
    pub about: String,
    pub cost: i64,
    pub enabled: bool,
    /// Why it cannot be redeemed now (paused, out of stock, cooling down).
    pub blocked: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Reward {
    pub id: String,
    pub bonus: Bonus,
    pub title: String,
    /// Twitch sends the prompt back when redeeming.
    pub prompt: String,
    pub cost: i64,
    pub blocked: Option<String>,
}

/// The enabled PokeIdle rewards, by bonus and then by cost.
pub fn pokeidle(raw: Vec<RawReward>) -> Vec<Reward> {
    let mut out: Vec<Reward> = raw
        .into_iter()
        .filter(|r| r.enabled)
        .filter(|r| {
            format!("{} {}", r.title, r.about)
                .to_lowercase()
                .contains("pokeidle")
        })
        .filter_map(|r| {
            Some(Reward {
                bonus: Bonus::of_title(&r.title)?,
                id: r.id,
                title: r.title,
                prompt: r.about,
                cost: r.cost,
                blocked: r.blocked,
            })
        })
        .collect();
    out.sort_by_key(|r| (r.bonus, r.cost));
    out
}

/// A transaction id like the web players send: 10 time characters then 16
/// random ones, in Crockford base32 (a ULID).
pub fn transaction_id() -> String {
    use std::io::Read;
    const ABC: &[u8; 32] = b"0123456789ABCDEFGHJKMNPQRSTVWXYZ";
    let mut t = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_millis());
    let mut time = [0u8; 10];
    for c in time.iter_mut().rev() {
        *c = ABC[(t % 32) as usize];
        t /= 32;
    }
    let mut rnd = [0u8; 16];
    let _ = std::fs::File::open("/dev/urandom").and_then(|mut f| f.read_exact(&mut rnd));
    let mut id: String = time.iter().map(|&b| b as char).collect();
    id.extend(rnd.iter().map(|b| ABC[(b % 32) as usize] as char));
    id
}

#[cfg(test)]
mod tests {
    use super::*;

    fn raw(title: &str, about: &str, cost: i64) -> RawReward {
        RawReward {
            id: title.into(),
            title: title.into(),
            about: about.into(),
            cost,
            enabled: true,
            blocked: None,
        }
    }

    #[test]
    fn only_pokeidle_bonuses_sorted_by_bonus_then_cost() {
        let got = pokeidle(vec![
            raw("PokeIdle +15% Shiny 1h", "", 1000),
            raw("+15% XP 3h", "Bônus no PokeIdle", 900),
            raw("PokeIdle XP 1h", "", 300),
            raw("PokeIdle Captura 1h", "", 500),
            raw("Hydrate!", "drink water", 100),
            raw("Exp boost", "pokeidle", 50),
            RawReward {
                enabled: false,
                ..raw("PokeIdle XP 10h", "", 3000)
            },
        ]);
        let summary: Vec<(Bonus, i64)> = got.iter().map(|r| (r.bonus, r.cost)).collect();
        assert_eq!(
            summary,
            [
                (Bonus::Xp, 300),
                (Bonus::Xp, 900),
                (Bonus::Capture, 500),
                (Bonus::Shiny, 1000)
            ]
        );
    }

    #[test]
    fn transaction_ids_look_like_ulids() {
        let a = transaction_id();
        assert_eq!(a.len(), 26);
        assert!(a.chars().all(|c| c.is_ascii_alphanumeric()));
        assert_ne!(a, transaction_id());
    }
}
