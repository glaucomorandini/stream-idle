//! Points history: `~/.local/state/stream-idle/points.csv`, one row per
//! balance change or bonus claim. Rotated to `points.csv.1` past 5 MB, or
//! when it has the columns of an older version.

use std::fs::{self, File};
use std::io::{BufRead as _, BufReader, Write as _};
use std::path::Path;
use std::time::{SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result};

use crate::config::state_dir;

const ROTATE_AT: u64 = 5 * 1024 * 1024;
const HEADER: &str = "unix_time,platform,account,channel,event,balance,delta";

pub struct PointsLog {
    file: File,
}

/// The first line of the file, without its line end.
fn first_line(path: &Path) -> Option<String> {
    let mut line = String::new();
    BufReader::new(File::open(path).ok()?)
        .read_line(&mut line)
        .ok()?;
    Some(line.trim_end().to_owned())
}

impl PointsLog {
    pub fn open() -> Result<Self> {
        Self::open_in(&state_dir()?)
    }

    fn open_in(dir: &Path) -> Result<Self> {
        let path = dir.join("points.csv");
        let too_big = fs::metadata(&path).is_ok_and(|m| m.len() > ROTATE_AT);
        let old_columns = path.exists() && first_line(&path).as_deref() != Some(HEADER);
        if too_big || old_columns {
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
            writeln!(file, "{HEADER}")?;
        }
        Ok(Self { file })
    }

    pub fn row(
        &mut self,
        platform: &str,
        account: &str,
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
            "{now},{platform},{account},{channel},{event},{},{}",
            opt(balance),
            opt(delta)
        ) {
            eprintln!("warning: cannot write points.csv: {e}");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rows_name_the_account() {
        let dir = tempfile::tempdir().unwrap();
        let mut log = PointsLog::open_in(dir.path()).unwrap();
        log.row("kick", "alt1", "chan", "balance", Some(120), Some(10));
        drop(log);
        let text = fs::read_to_string(dir.path().join("points.csv")).unwrap();
        let lines: Vec<&str> = text.lines().collect();
        assert_eq!(lines[0], HEADER);
        assert!(lines[1].ends_with(",kick,alt1,chan,balance,120,10"));
    }

    #[test]
    fn a_file_with_the_old_columns_is_rotated() {
        let dir = tempfile::tempdir().unwrap();
        let old = "unix_time,platform,channel,event,balance,delta\n1,twitch,a,balance,5,\n";
        fs::write(dir.path().join("points.csv"), old).unwrap();
        let mut log = PointsLog::open_in(dir.path()).unwrap();
        log.row("twitch", "main", "a", "claim", None, None);
        drop(log);
        let rotated = fs::read_to_string(dir.path().join("points.csv.1")).unwrap();
        assert_eq!(rotated, old);
        let text = fs::read_to_string(dir.path().join("points.csv")).unwrap();
        assert!(text.starts_with(HEADER));
        assert_eq!(text.lines().count(), 2);
    }

    #[test]
    fn a_current_file_is_appended_to() {
        let dir = tempfile::tempdir().unwrap();
        for _ in 0..2 {
            let mut log = PointsLog::open_in(dir.path()).unwrap();
            log.row("twitch", "main", "a", "claim", None, None);
        }
        let text = fs::read_to_string(dir.path().join("points.csv")).unwrap();
        assert_eq!(text.lines().count(), 3);
        assert!(!dir.path().join("points.csv.1").exists());
    }
}
