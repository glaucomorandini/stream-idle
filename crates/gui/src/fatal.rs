//! Windows only: the window has no console, so an error that stops it would
//! vanish without a trace. Show it in a message box and keep the last one in
//! `%LOCALAPPDATA%\stream-idle\gui-error.log`.

use std::fs;
use std::path::PathBuf;
use std::time::{SystemTime, UNIX_EPOCH};

use windows_sys::Win32::UI::WindowsAndMessaging::{
    MB_ICONERROR, MB_OK, MB_SETFOREGROUND, MB_TOPMOST, MessageBoxW,
};

/// Reports panics too: with `panic = "abort"` the hook is the last code that runs.
pub fn install_panic_hook() {
    let default = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        default(info);
        report(&format!("stream-idle stopped unexpectedly.\n\n{info}"));
    }));
}

/// Saves `message` to the log file and shows it in a message box.
pub fn report(message: &str) {
    let text = match save(message) {
        Some(path) => format!("{message}\n\nSaved in {}", path.display()),
        None => message.to_owned(),
    };
    let text = wide(&text);
    let caption = wide("stream-idle");
    // SAFETY: both strings are NUL-terminated UTF-16 and outlive the call.
    unsafe {
        MessageBoxW(
            std::ptr::null_mut(),
            text.as_ptr(),
            caption.as_ptr(),
            MB_OK | MB_ICONERROR | MB_SETFOREGROUND | MB_TOPMOST,
        );
    }
}

fn save(message: &str) -> Option<PathBuf> {
    let path = stream_idle_core::config::state_dir()
        .ok()?
        .join("gui-error.log");
    let secs = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_secs());
    fs::write(&path, format!("unix time {secs}\n{message}\n")).ok()?;
    Some(path)
}

fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}
