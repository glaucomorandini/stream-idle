//! "Last error" of a farm loop. It is cleared after a full round (every
//! channel checked) that had no new error, so the window never shows stale ones.

use std::time::Instant;

#[derive(Default)]
pub struct LastError {
    last: Option<(String, Instant)>,
    /// Errors since the start of the last full round.
    since_full: usize,
}

impl LastError {
    pub fn begin_round(&mut self, full: bool) {
        if full {
            self.since_full = 0;
        }
    }

    pub fn set(&mut self, msg: String) {
        self.last = Some((msg, Instant::now()));
        self.since_full += 1;
    }

    /// A full round that finished without errors clears the last one.
    pub fn end_round(&mut self, full: bool) {
        if full && self.since_full == 0 {
            self.last = None;
        }
    }

    pub fn message(&self) -> Option<String> {
        self.last.as_ref().map(|(m, _)| m.clone())
    }

    pub fn age_secs(&self) -> Option<u64> {
        self.last.as_ref().map(|(_, at)| at.elapsed().as_secs())
    }
}

#[cfg(test)]
mod tests {
    use super::LastError;

    #[test]
    fn cleared_only_by_a_clean_full_round() {
        let mut e = LastError::default();
        e.begin_round(true);
        e.set("boom".into());
        e.end_round(true);
        assert_eq!(e.message().as_deref(), Some("boom"));
        // A clean slot-only round keeps it.
        e.begin_round(false);
        e.end_round(false);
        assert!(e.message().is_some());
        // A clean full round clears it.
        e.begin_round(true);
        e.end_round(true);
        assert_eq!(e.message(), None);
    }
}
