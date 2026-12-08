//! Slot assignment: which live channels a platform watches.
//!
//! Rules (agreed design):
//! - auto: random live channels from the list; a channel keeps its slot until
//!   it goes offline;
//! - manual: slot N watches `manual[N]` whenever it is live; while it is
//!   offline the slot runs as auto, and it switches back as soon as the pick
//!   is live again.

use std::collections::HashSet;

use crate::config::{Mode, PlatformConfig};

/// Small xorshift64* generator: enough to pick channels, no dependency.
pub struct Rng(u64);

impl Rng {
    pub fn from_entropy() -> Self {
        use std::io::Read;
        let mut buf = [0u8; 8];
        let seed = std::fs::File::open("/dev/urandom")
            .and_then(|mut f| f.read_exact(&mut buf))
            .map(|()| u64::from_le_bytes(buf))
            .unwrap_or_else(|_| {
                std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .map_or(0x9e37_79b9_7f4a_7c15, |d| d.as_nanos() as u64)
            });
        Self::new(seed)
    }

    pub fn new(seed: u64) -> Self {
        Self(seed | 1)
    }

    /// Uniform-enough index in `0..n`. `n` must be > 0.
    pub fn below(&mut self, n: usize) -> usize {
        self.0 ^= self.0 >> 12;
        self.0 ^= self.0 << 25;
        self.0 ^= self.0 >> 27;
        (self.0.wrapping_mul(0x2545_f491_4f6c_dd1d) % n as u64) as usize
    }
}

/// Every channel whose live state matters: the list plus the manual picks.
pub fn candidates(cfg: &PlatformConfig) -> Vec<String> {
    let mut all = cfg.channels.clone();
    if cfg.mode == Mode::Manual {
        for m in &cfg.manual {
            if !m.is_empty() && !all.contains(m) {
                all.push(m.clone());
            }
        }
    }
    all
}

/// Whether slot `i` currently holds its manual pick.
pub fn holds_manual_pick(cfg: &PlatformConfig, i: usize, channel: Option<&str>) -> bool {
    cfg.mode == Mode::Manual
        && channel.is_some()
        && cfg.manual.get(i).map(String::as_str) == channel
}

/// The new slot contents, given which channels are live and what the slots hold now.
pub fn assign(
    cfg: &PlatformConfig,
    is_live: impl Fn(&str) -> bool,
    current: &[Option<String>],
    rng: &mut Rng,
) -> Vec<Option<String>> {
    let n = cfg.slots;
    let mut out: Vec<Option<String>> = vec![None; n];
    let mut taken: HashSet<String> = HashSet::new();

    // 1. Live manual picks claim their own slot, even if another slot held them.
    if cfg.mode == Mode::Manual {
        for (i, pick) in cfg.manual.iter().take(n).enumerate() {
            if !pick.is_empty() && is_live(pick) && taken.insert(pick.clone()) {
                out[i] = Some(pick.clone());
            }
        }
    }

    // 2. Other slots keep their channel while it is live and still in the list.
    for (i, slot) in out.iter_mut().enumerate() {
        if slot.is_some() {
            continue;
        }
        if let Some(Some(c)) = current.get(i)
            && is_live(c)
            && cfg.channels.contains(c)
            && !taken.contains(c)
        {
            taken.insert(c.clone());
            *slot = Some(c.clone());
        }
    }

    // 3. Empty slots get random live channels from the list.
    let mut pool: Vec<&String> = cfg
        .channels
        .iter()
        .filter(|c| is_live(c) && !taken.contains(*c))
        .collect();
    for slot in out.iter_mut().filter(|s| s.is_none()) {
        if pool.is_empty() {
            break;
        }
        let picked = pool.swap_remove(rng.below(pool.len()));
        *slot = Some(picked.clone());
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn cfg(channels: &[&str], mode: Mode, slots: usize, manual: &[&str]) -> PlatformConfig {
        PlatformConfig {
            enabled: true,
            channels: channels.iter().map(|s| s.to_string()).collect(),
            mode,
            slots,
            manual: manual.iter().map(|s| s.to_string()).collect(),
            auto_follow: false,
        }
    }

    fn live(names: &[&str]) -> impl Fn(&str) -> bool {
        let set: HashSet<String> = names.iter().map(|s| s.to_string()).collect();
        move |c: &str| set.contains(c)
    }

    fn slots(v: &[Option<&str>]) -> Vec<Option<String>> {
        v.iter().map(|s| s.map(str::to_string)).collect()
    }

    #[test]
    fn auto_fills_slots_with_distinct_live_channels() {
        let c = cfg(&["a", "b", "c", "d"], Mode::Auto, 2, &[]);
        for seed in 1..50 {
            let out = assign(&c, live(&["a", "c", "d"]), &[], &mut Rng::new(seed));
            let (x, y) = (out[0].clone().unwrap(), out[1].clone().unwrap());
            assert_ne!(x, y);
            assert!(["a", "c", "d"].contains(&x.as_str()) && ["a", "c", "d"].contains(&y.as_str()));
        }
    }

    #[test]
    fn auto_keeps_a_channel_until_it_goes_offline() {
        let c = cfg(&["a", "b", "c"], Mode::Auto, 2, &[]);
        let now = slots(&[Some("a"), Some("b")]);
        let out = assign(&c, live(&["a", "b", "c"]), &now, &mut Rng::new(7));
        assert_eq!(out, now);
        let out = assign(&c, live(&["a", "c"]), &now, &mut Rng::new(7));
        assert_eq!(out, slots(&[Some("a"), Some("c")]));
    }

    #[test]
    fn slots_stay_empty_when_nothing_is_live() {
        let c = cfg(&["a", "b"], Mode::Auto, 3, &[]);
        let out = assign(&c, live(&["b"]), &[], &mut Rng::new(3));
        assert_eq!(out, slots(&[Some("b"), None, None]));
    }

    #[test]
    fn channel_removed_from_list_loses_its_slot() {
        let c = cfg(&["b"], Mode::Auto, 1, &[]);
        let out = assign(
            &c,
            live(&["a", "b"]),
            &slots(&[Some("a")]),
            &mut Rng::new(3),
        );
        assert_eq!(out, slots(&[Some("b")]));
    }

    #[test]
    fn manual_offline_pick_falls_back_to_auto_then_switches_back() {
        let c = cfg(&["a", "b", "c"], Mode::Manual, 2, &["a", "b"]);
        // "a" offline: slot 0 runs as auto (only "c" is free), slot 1 holds its pick.
        let out = assign(&c, live(&["b", "c"]), &[], &mut Rng::new(5));
        assert_eq!(out, slots(&[Some("c"), Some("b")]));
        assert!(!holds_manual_pick(&c, 0, out[0].as_deref()));
        assert!(holds_manual_pick(&c, 1, out[1].as_deref()));
        // "a" is live again: slot 0 switches back right away.
        let out = assign(&c, live(&["a", "b", "c"]), &out, &mut Rng::new(5));
        assert_eq!(out, slots(&[Some("a"), Some("b")]));
    }

    #[test]
    fn manual_pick_takes_its_slot_back_from_another_slot() {
        let c = cfg(&["a", "b", "c"], Mode::Manual, 2, &["a"]);
        // Slot 1 holds "a" as an auto fallback; "a" belongs to slot 0.
        let out = assign(
            &c,
            live(&["a", "c"]),
            &slots(&[Some("c"), Some("a")]),
            &mut Rng::new(9),
        );
        assert_eq!(out, slots(&[Some("a"), Some("c")]));
    }

    #[test]
    fn manual_pick_outside_the_list_is_watched() {
        let c = cfg(&["a"], Mode::Manual, 2, &["z"]);
        assert_eq!(candidates(&c), ["a", "z"]);
        let out = assign(&c, live(&["a", "z"]), &[], &mut Rng::new(1));
        assert_eq!(out, slots(&[Some("z"), Some("a")]));
    }

    #[test]
    fn auto_mode_ignores_manual_picks() {
        let c = cfg(&["a", "b"], Mode::Auto, 1, &["z"]);
        assert_eq!(candidates(&c), ["a", "b"]);
        let out = assign(&c, live(&["z"]), &[], &mut Rng::new(1));
        assert_eq!(out, slots(&[None]));
    }

    #[test]
    fn blank_manual_pick_leaves_the_slot_on_auto() {
        let c = cfg(&["a", "b"], Mode::Manual, 2, &["", "b"]);
        assert_eq!(candidates(&c), ["a", "b"]);
        let out = assign(&c, live(&["a", "b"]), &[], &mut Rng::new(1));
        assert_eq!(out, slots(&[Some("a"), Some("b")]));
        assert!(!holds_manual_pick(&c, 0, out[0].as_deref()));
        assert!(holds_manual_pick(&c, 1, out[1].as_deref()));
    }

    #[test]
    fn rng_stays_in_range() {
        let mut r = Rng::new(42);
        assert!((0..1000).all(|_| r.below(3) < 3));
    }
}
