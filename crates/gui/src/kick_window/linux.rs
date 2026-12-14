use anyhow::{Result, anyhow};
use std::collections::{HashMap, VecDeque};
use std::process::Command;
use std::thread;
use std::time::Duration;
use tao::platform::unix::WindowExtUnix;
use tao::window::Window;
use webkit2gtk::{HardwareAccelerationPolicy, SettingsExt, WebViewExt};
use wry::{WebView, WebViewBuilder, WebViewBuilderExtUnix, WebViewExtUnix};

pub(super) const APP_ID: &str = "stream-idle-login";
const MEMORY_LIMIT: u64 = 1536 * 1024 * 1024;

pub(super) fn build_webview(builder: WebViewBuilder<'_>, window: &Window) -> Result<WebView> {
    let vbox = window
        .default_vbox()
        .ok_or_else(|| anyhow!("the window has no GTK container"))?;
    let webview = builder.build_gtk(vbox)?;
    if let Some(settings) = WebViewExt::settings(&webview.webview()) {
        settings.set_hardware_acceleration_policy(HardwareAccelerationPolicy::Never);
        settings.set_enable_webgl(false);
        settings.set_enable_media(false);
        settings.set_enable_mediasource(false);
        settings.set_enable_media_stream(false);
        settings.set_enable_webaudio(false);
        settings.set_media_playback_requires_user_gesture(true);
    }
    Ok(webview)
}

/// Best effort: focus the login window on Hyprland (Lua dispatcher first, then the classic one).
pub(super) fn raise_on_hyprland() {
    if std::env::var_os("HYPRLAND_INSTANCE_SIGNATURE").is_none() {
        return;
    }
    let attempts = [
        format!(r#"hl.dsp.focus({{ window = "class:{APP_ID}" }})"#),
        format!("focuswindow class:{APP_ID}"),
    ];
    for dispatch in attempts {
        let ok = Command::new("hyprctl")
            .args(["dispatch", &dispatch])
            .output()
            .is_ok_and(|o| o.status.success() && String::from_utf8_lossy(&o.stdout).trim() == "ok");
        if ok {
            return;
        }
    }
}

/// Kills this process and its WebKit children if together they use more than
/// [`MEMORY_LIMIT`] of RAM.
pub(super) fn start_memory_watchdog() {
    let me = std::process::id();
    thread::spawn(move || {
        loop {
            thread::sleep(Duration::from_secs(1));
            let tree = process_tree(me);
            let total: u64 = tree.iter().map(|&pid| rss_bytes(pid)).sum();
            if total > MEMORY_LIMIT {
                eprintln!(
                    "The Kick login page used {} MB of memory: closed it to protect the system. Use \"Paste token\" instead.",
                    total >> 20
                );
                for pid in tree.iter().filter(|&&p| p != me) {
                    let _ = Command::new("kill").args(["-9", &pid.to_string()]).status();
                }
                std::process::exit(3);
            }
        }
    });
}

/// `root` and all its descendants, from /proc.
fn process_tree(root: u32) -> Vec<u32> {
    let mut children: HashMap<u32, Vec<u32>> = HashMap::new();
    if let Ok(entries) = std::fs::read_dir("/proc") {
        for entry in entries.flatten() {
            let Some(pid) = entry
                .file_name()
                .to_str()
                .and_then(|s| s.parse::<u32>().ok())
            else {
                continue;
            };
            if let Some(ppid) = parent_pid(pid) {
                children.entry(ppid).or_default().push(pid);
            }
        }
    }
    let mut out = Vec::new();
    let mut queue = VecDeque::from([root]);
    while let Some(pid) = queue.pop_front() {
        out.push(pid);
        queue.extend(children.get(&pid).into_iter().flatten().copied());
    }
    out
}

/// Field 4 of /proc/<pid>/stat; the command name (field 2) may contain spaces.
fn parent_pid(pid: u32) -> Option<u32> {
    let stat = std::fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
    let after_name = &stat[stat.rfind(')')? + 1..];
    after_name.split_whitespace().nth(1)?.parse().ok()
}

fn rss_bytes(pid: u32) -> u64 {
    std::fs::read_to_string(format!("/proc/{pid}/statm"))
        .ok()
        .and_then(|s| s.split_whitespace().nth(1)?.parse::<u64>().ok())
        .map_or(0, |pages| pages * 4096)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn own_process_is_found_with_its_parent_and_memory() {
        let me = std::process::id();
        assert!(parent_pid(me).is_some());
        assert!(process_tree(me).contains(&me));
        assert!(rss_bytes(me) > 0);
    }
}
