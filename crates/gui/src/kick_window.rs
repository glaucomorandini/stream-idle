//! Kick login window (child process of the main window): an embedded
//! WebKitGTK browser on kick.com/login. The user logs in there, captcha and
//! 2FA included; when the `session_token` cookie appears, the window closes,
//! the token is checked with Kick, saved to the keyring and the daemon is told.
//!
//! Protections, because WebKit grew to ~19 GB on kick.com in the first try:
//! - video, audio, WebGL and GPU acceleration are off (the page autoplays video);
//! - a watchdog kills the window and its WebKit processes past 1.5 GB in total;
//! - incognito: WebKit writes no cookies or cache to disk.

use std::collections::{HashMap, VecDeque};
use std::process::Command;
use std::thread;
use std::time::{Duration, Instant};

use anyhow::{Result, anyhow, bail};
use stream_idle_core::ipc::{self, Request};
use stream_idle_core::{login, secrets};
use tao::dpi::LogicalSize;
use tao::event::{Event, StartCause, WindowEvent};
use tao::event_loop::{ControlFlow, EventLoopBuilder};
use tao::platform::run_return::EventLoopExtRunReturn;
use tao::platform::unix::{EventLoopBuilderExtUnix, WindowExtUnix};
use tao::window::WindowBuilder;
use webkit2gtk::{HardwareAccelerationPolicy, SettingsExt, WebViewExt};
use wry::{WebViewBuilder, WebViewBuilderExtUnix, WebViewExtUnix};
use zeroize::Zeroizing;

const LOGIN_URL: &str = "https://kick.com/login";
const COOKIE_URL: &str = "https://kick.com";
const APP_ID: &str = "stream-idle-login";
const MEMORY_LIMIT: u64 = 1536 * 1024 * 1024;

pub fn run() -> Result<()> {
    start_memory_watchdog();
    let Some(token) = capture_token()? else {
        bail!("The login window was closed before logging in.");
    };
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?;
    let Some((token, account)) = rt.block_on(login::kick_accept(&token))? else {
        bail!("Kick did not accept the session from the login window.");
    };
    secrets::save_kick(&token)?;
    let _ = ipc::send(&Request::CredentialsChanged);
    println!("Logged in to Kick as {account}.");
    Ok(())
}

/// Shows the login page until the session cookie appears or the window is closed.
fn capture_token() -> Result<Option<Zeroizing<String>>> {
    let mut event_loop = EventLoopBuilder::new().with_app_id(APP_ID).build();
    let window = WindowBuilder::new()
        .with_title("stream-idle: log in to Kick")
        .with_inner_size(LogicalSize::new(520.0, 780.0))
        .with_focused(true)
        .build(&event_loop)?;
    let vbox = window
        .default_vbox()
        .ok_or_else(|| anyhow!("the window has no GTK container"))?;
    let webview = WebViewBuilder::new()
        .with_url(LOGIN_URL)
        .with_incognito(true)
        .with_autoplay(false)
        .build_gtk(vbox)?;
    if let Some(settings) = WebViewExt::settings(&webview.webview()) {
        settings.set_hardware_acceleration_policy(HardwareAccelerationPolicy::Never);
        settings.set_enable_webgl(false);
        settings.set_enable_media(false);
        settings.set_enable_mediasource(false);
        settings.set_enable_media_stream(false);
        settings.set_enable_webaudio(false);
        settings.set_media_playback_requires_user_gesture(true);
    }
    window.set_focus();

    let started = Instant::now();
    let mut raised = false;
    let mut token = None;
    event_loop.run_return(|event, _, flow| {
        *flow = ControlFlow::WaitUntil(Instant::now() + Duration::from_secs(1));
        match event {
            Event::NewEvents(StartCause::ResumeTimeReached { .. }) => {
                // Windows started from a background process can open behind others.
                if !raised && started.elapsed() > Duration::from_millis(800) {
                    raise_on_hyprland();
                    raised = true;
                }
                let found = webview
                    .cookies_for_url(COOKIE_URL)
                    .ok()
                    .and_then(|cookies| {
                        cookies
                            .iter()
                            .find(|c| c.name() == "session_token" && !c.value().is_empty())
                            .map(|c| Zeroizing::new(c.value().to_owned()))
                    });
                if found.is_some() {
                    token = found;
                    *flow = ControlFlow::Exit;
                }
            }
            Event::WindowEvent {
                event: WindowEvent::CloseRequested,
                ..
            } => *flow = ControlFlow::Exit,
            _ => {}
        }
    });
    Ok(token)
}

/// Best effort: focus the login window on Hyprland (Lua dispatcher first, then the classic one).
fn raise_on_hyprland() {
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
fn start_memory_watchdog() {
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
