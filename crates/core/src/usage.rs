//! RAM and CPU time of this process, for the daemon and GUI status display.

use serde::{Deserialize, Serialize};

/// Linux reports CPU time in clock ticks: 100 per second on mainstream kernels.
#[cfg(unix)]
const TICKS_PER_SEC: f64 = 100.0;
#[cfg(unix)]
const PAGE_BYTES: u64 = 4096;

#[derive(Clone, Copy, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct Usage {
    /// Resident memory.
    pub rss_bytes: u64,
    /// CPU time used since the process started (user + system).
    pub cpu_secs: f64,
}

#[cfg(unix)]
pub fn of_self() -> Option<Usage> {
    let statm = std::fs::read_to_string("/proc/self/statm").ok()?;
    let rss_pages: u64 = statm.split_whitespace().nth(1)?.parse().ok()?;
    let stat = std::fs::read_to_string("/proc/self/stat").ok()?;
    // The command name (field 2) may contain spaces: count fields after its ')'.
    // The rest starts at field 3, so utime (14) and stime (15) are items 11 and 12.
    let rest: Vec<&str> = stat[stat.rfind(')')? + 1..].split_whitespace().collect();
    let utime: f64 = rest.get(11)?.parse().ok()?;
    let stime: f64 = rest.get(12)?.parse().ok()?;
    Some(Usage {
        rss_bytes: rss_pages * PAGE_BYTES,
        cpu_secs: (utime + stime) / TICKS_PER_SEC,
    })
}

#[cfg(windows)]
pub fn of_self() -> Option<Usage> {
    use windows_sys::Win32::Foundation::FILETIME;
    use windows_sys::Win32::System::ProcessStatus::{
        K32GetProcessMemoryInfo, PROCESS_MEMORY_COUNTERS,
    };
    use windows_sys::Win32::System::Threading::{GetCurrentProcess, GetProcessTimes};

    let mut memory = PROCESS_MEMORY_COUNTERS::default();
    let [mut created, mut exited, mut kernel, mut user] = [FILETIME::default(); 4];
    // The current-process pseudo-handle needs no cleanup. All out parameters
    // point to live, correctly sized structures.
    unsafe {
        let process = GetCurrentProcess();
        let size = size_of::<PROCESS_MEMORY_COUNTERS>() as u32;
        if K32GetProcessMemoryInfo(process, &mut memory, size) == 0
            || GetProcessTimes(process, &mut created, &mut exited, &mut kernel, &mut user) == 0
        {
            return None;
        }
    }
    let ticks = |t: FILETIME| (u64::from(t.dwHighDateTime) << 32) | u64::from(t.dwLowDateTime);
    Some(Usage {
        rss_bytes: memory.WorkingSetSize as u64,
        cpu_secs: (ticks(kernel) + ticks(user)) as f64 / 10_000_000.0,
    })
}

/// CPU use in percent of one core between two samples `wall_secs` apart.
pub fn cpu_percent(before: Usage, after: Usage, wall_secs: f64) -> f64 {
    if wall_secs <= 0.0 {
        return 0.0;
    }
    (after.cpu_secs - before.cpu_secs).max(0.0) / wall_secs * 100.0
}

/// "13.7 MB".
pub fn megabytes(bytes: u64) -> String {
    format!("{:.1} MB", bytes as f64 / (1024.0 * 1024.0))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn own_usage_is_readable() {
        let u = of_self().unwrap();
        assert!(u.rss_bytes > 0);
        assert!(u.cpu_secs >= 0.0);
    }

    #[test]
    fn cpu_percent_from_two_samples() {
        let a = Usage {
            rss_bytes: 0,
            cpu_secs: 1.0,
        };
        let b = Usage {
            rss_bytes: 0,
            cpu_secs: 1.5,
        };
        assert!((cpu_percent(a, b, 5.0) - 10.0).abs() < 1e-9);
        assert_eq!(cpu_percent(b, a, 5.0), 0.0);
        assert_eq!(cpu_percent(a, b, 0.0), 0.0);
        assert_eq!(megabytes(14_366_720), "13.7 MB");
    }
}
