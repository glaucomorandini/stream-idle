//! Slot assignment: which live channels a platform watches.
//!
//! Rules (agreed design):
//! - auto: the slots hold the first live channels of the list, in list order.
//!   When a channel higher in the list goes live, it takes the place of the
//!   lowest one being watched;
//! - manual: slot N watches `manual[N]` whenever it is live; while it is
//!   offline the slot runs as auto, and it switches back as soon as the pick
//!   is live again.
//!
//! A channel that stays among the chosen ones keeps its slot number.

use std::collections::HashSet;

use crate::config::{Mode, PlatformConfig};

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

    // 2. The other slots go to the first live channels of the list.
    let free = out.iter().filter(|s| s.is_none()).count();
    let wanted: Vec<String> = cfg
        .channels
        .iter()
        .filter(|c| is_live(c) && !taken.contains(*c))
        .take(free)
        .cloned()
        .collect();

    // 3. A wanted channel already in a free slot keeps that slot.
    for (i, slot) in out.iter_mut().enumerate() {
        if slot.is_some() {
            continue;
        }
        if let Some(Some(c)) = current.get(i)
            && wanted.contains(c)
            && taken.insert(c.clone())
        {
            *slot = Some(c.clone());
        }
    }

    // 4. The other wanted channels fill the remaining slots, in list order.
    let mut rest = wanted.into_iter().filter(|c| !taken.contains(c));
    for slot in out.iter_mut().filter(|s| s.is_none()) {
        match rest.next() {
            Some(c) => *slot = Some(c),
            None => break,
        }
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
    fn auto_watches_the_first_live_channels_in_list_order() {
        let c = cfg(&["a", "b", "c", "d"], Mode::Auto, 2, &[]);
        let out = assign(&c, live(&["d", "c", "a"]), &[]);
        assert_eq!(out, slots(&[Some("a"), Some("c")]));
    }

    #[test]
    fn chosen_channels_keep_their_slot_number() {
        let c = cfg(&["a", "b", "c"], Mode::Auto, 2, &[]);
        let now = slots(&[Some("c"), Some("a")]);
        let out = assign(&c, live(&["a", "b", "c"]), &now);
        // "b" outranks "c": it takes c's slot; "a" stays where it is.
        assert_eq!(out, slots(&[Some("b"), Some("a")]));
        let out = assign(&c, live(&["a", "c"]), &now);
        assert_eq!(out, now);
    }

    #[test]
    fn a_higher_channel_going_live_replaces_the_lowest_one() {
        let c = cfg(&["a", "b", "c", "d"], Mode::Auto, 2, &[]);
        let now = assign(&c, live(&["c", "d"]), &[]);
        assert_eq!(now, slots(&[Some("c"), Some("d")]));
        let out = assign(&c, live(&["a", "c", "d"]), &now);
        assert_eq!(out, slots(&[Some("c"), Some("a")]));
    }

    #[test]
    fn a_channel_going_offline_frees_its_slot_for_the_next_one() {
        let c = cfg(&["a", "b", "c"], Mode::Auto, 2, &[]);
        let now = slots(&[Some("a"), Some("b")]);
        let out = assign(&c, live(&["b", "c"]), &now);
        assert_eq!(out, slots(&[Some("c"), Some("b")]));
    }

    #[test]
    fn slots_stay_empty_when_nothing_is_live() {
        let c = cfg(&["a", "b"], Mode::Auto, 3, &[]);
        let out = assign(&c, live(&["b"]), &[]);
        assert_eq!(out, slots(&[Some("b"), None, None]));
    }

    #[test]
    fn channel_removed_from_list_loses_its_slot() {
        let c = cfg(&["b"], Mode::Auto, 1, &[]);
        let out = assign(&c, live(&["a", "b"]), &slots(&[Some("a")]));
        assert_eq!(out, slots(&[Some("b")]));
    }

    #[test]
    fn manual_offline_pick_falls_back_to_auto_then_switches_back() {
        let c = cfg(&["a", "b", "c"], Mode::Manual, 2, &["a", "b"]);
        // "a" offline: slot 0 runs as auto (only "c" is free), slot 1 holds its pick.
        let out = assign(&c, live(&["b", "c"]), &[]);
        assert_eq!(out, slots(&[Some("c"), Some("b")]));
        assert!(!holds_manual_pick(&c, 0, out[0].as_deref()));
        assert!(holds_manual_pick(&c, 1, out[1].as_deref()));
        // "a" is live again: slot 0 switches back right away.
        let out = assign(&c, live(&["a", "b", "c"]), &out);
        assert_eq!(out, slots(&[Some("a"), Some("b")]));
    }

    #[test]
    fn manual_pick_takes_its_slot_back_from_another_slot() {
        let c = cfg(&["a", "b", "c"], Mode::Manual, 2, &["a"]);
        // Slot 1 holds "a" as an auto fallback; "a" belongs to slot 0.
        let out = assign(&c, live(&["a", "c"]), &slots(&[Some("c"), Some("a")]));
        assert_eq!(out, slots(&[Some("a"), Some("c")]));
    }

    #[test]
    fn manual_free_slots_follow_list_order() {
        let c = cfg(&["a", "b", "c", "d"], Mode::Manual, 3, &["", "d"]);
        let out = assign(&c, live(&["c", "b", "d"]), &[]);
        assert_eq!(out, slots(&[Some("b"), Some("d"), Some("c")]));
    }

    #[test]
    fn manual_pick_outside_the_list_is_watched() {
        let c = cfg(&["a"], Mode::Manual, 2, &["z"]);
        assert_eq!(candidates(&c), ["a", "z"]);
        let out = assign(&c, live(&["a", "z"]), &[]);
        assert_eq!(out, slots(&[Some("z"), Some("a")]));
    }

    #[test]
    fn auto_mode_ignores_manual_picks() {
        let c = cfg(&["a", "b"], Mode::Auto, 1, &["z"]);
        assert_eq!(candidates(&c), ["a", "b"]);
        let out = assign(&c, live(&["z"]), &[]);
        assert_eq!(out, slots(&[None]));
    }

    #[test]
    fn blank_manual_pick_leaves_the_slot_on_auto() {
        let c = cfg(&["a", "b"], Mode::Manual, 2, &["", "b"]);
        assert_eq!(candidates(&c), ["a", "b"]);
        let out = assign(&c, live(&["a", "b"]), &[]);
        assert_eq!(out, slots(&[Some("a"), Some("b")]));
        assert!(!holds_manual_pick(&c, 0, out[0].as_deref()));
        assert!(holds_manual_pick(&c, 1, out[1].as_deref()));
    }
}
