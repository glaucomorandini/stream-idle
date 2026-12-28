//! What the Kick farms of all accounts share. They all run from one IP, and
//! Kick rate-limits bursts from it (HTTP 429), so:
//! - live state is public: a channel is fetched once for every account that
//!   asks within [`CACHE_TTL`];
//! - channel checks are at least [`PACE`] apart, whichever account makes them;
//! - a 429 pauses the checks of every account (the viewer sockets keep running).

use std::collections::HashMap;
use std::sync::{Mutex, MutexGuard};
use std::time::Duration;

use anyhow::Result;
use stream_idle_core::kick::{ChannelInfo, Kick};
use tokio::time::Instant;

/// Gap between channel checks, across all accounts.
pub const PACE: Duration = Duration::from_secs(1);
/// How long a channel's live state is reused. Under the 60 s tick, so each
/// farm still sees a fresh answer every round.
const CACHE_TTL: Duration = Duration::from_secs(55);

#[derive(Default)]
pub struct KickShared {
    cache: Mutex<HashMap<String, (Instant, Option<ChannelInfo>)>>,
    /// When the next channel check may start. An async lock: waiting farms queue in order.
    next_check: tokio::sync::Mutex<Option<Instant>>,
    paused_until: Mutex<Option<Instant>>,
}

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|p| p.into_inner())
}

impl KickShared {
    /// Waits for this farm's turn to check a channel.
    pub async fn pace(&self) {
        let mut next = self.next_check.lock().await;
        if let Some(t) = *next {
            tokio::time::sleep_until(t).await;
        }
        *next = Some(Instant::now() + PACE);
    }

    /// The channel's info, from the cache when another account fetched it lately.
    pub async fn channel(&self, kick: &Kick, slug: &str) -> Result<Option<ChannelInfo>> {
        if let Some(hit) = self.cached(slug) {
            return Ok(hit);
        }
        let info = kick.channel(slug).await?;
        self.store(slug, info.clone());
        Ok(info)
    }

    fn cached(&self, slug: &str) -> Option<Option<ChannelInfo>> {
        let mut cache = lock(&self.cache);
        cache.retain(|_, (at, _)| at.elapsed() < CACHE_TTL);
        cache.get(slug).map(|(_, info)| info.clone())
    }

    fn store(&self, slug: &str, info: Option<ChannelInfo>) {
        lock(&self.cache).insert(slug.to_owned(), (Instant::now(), info));
    }

    /// Kick rate-limited one of the accounts: every account stops checking.
    pub fn pause(&self, wait: Duration) {
        let until = Instant::now() + wait;
        let mut p = lock(&self.paused_until);
        *p = Some(p.map_or(until, |t| t.max(until)));
    }

    pub fn paused(&self) -> bool {
        lock(&self.paused_until).is_some_and(|t| Instant::now() < t)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test(start_paused = true)]
    async fn checks_are_paced_across_callers() {
        let shared = std::sync::Arc::new(KickShared::default());
        let start = Instant::now();
        let mut tasks = tokio::task::JoinSet::new();
        for _ in 0..4 {
            let shared = shared.clone();
            tasks.spawn(async move {
                shared.pace().await;
                Instant::now()
            });
        }
        let mut times: Vec<Duration> = tasks
            .join_all()
            .await
            .into_iter()
            .map(|t| t - start)
            .collect();
        times.sort();
        assert_eq!(times, [0, 1, 2, 3].map(Duration::from_secs));
    }

    #[tokio::test(start_paused = true)]
    async fn cached_answers_expire() {
        let shared = KickShared::default();
        assert!(shared.cached("a").is_none());
        shared.store("a", None);
        assert!(matches!(shared.cached("a"), Some(None)));
        tokio::time::advance(CACHE_TTL).await;
        assert!(shared.cached("a").is_none());
    }

    #[tokio::test(start_paused = true)]
    async fn a_pause_holds_until_its_longest_wait() {
        let shared = KickShared::default();
        assert!(!shared.paused());
        shared.pause(Duration::from_secs(120));
        shared.pause(Duration::from_secs(30));
        tokio::time::advance(Duration::from_secs(119)).await;
        assert!(shared.paused());
        tokio::time::advance(Duration::from_secs(1)).await;
        assert!(!shared.paused());
    }
}
