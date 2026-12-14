//! Points history: `~/.local/state/stream-idle/points.csv`, one row per
//! balance change or bonus claim. Rotated to `points.csv.1` past 5 MB.

use std::fs::{self, File};
use std::io::Write as _;
use std::time::{SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result};

use crate::config::state_dir;

const ROTATE_AT: u64 = 5 * 1024 * 1024;

pub struct PointsLog {
    file: File,
}

impl PointsLog {
    pub fn open() -> Result<Self> {
        let dir = state_dir()?;
        let path = dir.join("points.csv");
        if fs::metadata(&path).is_ok_and(|m| m.len() > ROTATE_AT) {
            fs::rename(&path, dir.join("points.csv.1")).context("cannot rotate points.csv")?;
        }
        let new = !path.exists();
        let mut options = File::options();
        #[cfg(unix)]
        std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
        let mut file = options
            .create(true)
            .append(true)
            .open(&path)
            .with_context(|| format!("cannot open {}", path.display()))?;
        if new {
            writeln!(file, "unix_time,platform,channel,event,balance,delta")?;
        }
        Ok(Self { file })
    }

    pub fn row(
        &mut self,
        platform: &str,
        channel: &str,
        event: &str,
        balance: Option<i64>,
        delta: Option<i64>,
    ) {
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |d| d.as_secs());
        let opt = |v: Option<i64>| v.map(|n| n.to_string()).unwrap_or_default();
        if let Err(e) = writeln!(
            self.file,
            "{now},{platform},{channel},{event},{},{}",
            opt(balance),
            opt(delta)
        ) {
            eprintln!("warning: cannot write points.csv: {e}");
        }
    }
}
