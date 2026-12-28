//! Kick login window (child process of the main window): an embedded
//! system webview on kick.com/login. The user logs in there, captcha and
//! 2FA included; when the `session_token` cookie appears, the window closes,
//! the token is checked with Kick, saved to the keyring and the daemon is told.
//!
//! Linux WebKitGTK protections, because WebKit grew to ~19 GB on kick.com in the first try:
//! - video, audio, WebGL and GPU acceleration are off (the page autoplays video);
//! - a watchdog kills the window and its WebKit processes past 1.5 GB in total;
//! - incognito: WebKit writes no cookies or cache to disk.

use std::time::{Duration, Instant};

use anyhow::{Result, bail};
use stream_idle_core::ipc::{self, Request};
use stream_idle_core::config::MAIN_ACCOUNT;
use stream_idle_core::{login, secrets};
use tao::dpi::LogicalSize;
use tao::event::{Event, StartCause, WindowEvent};
use tao::event_loop::{ControlFlow, EventLoopBuilder};
use tao::platform::run_return::EventLoopExtRunReturn;
#[cfg(target_os = "linux")]
use tao::platform::unix::EventLoopBuilderExtUnix;
use tao::window::WindowBuilder;
use wry::WebViewBuilder;
use zeroize::Zeroizing;

#[cfg(target_os = "linux")]
mod linux;

const LOGIN_URL: &str = "https://kick.com/login";
const COOKIE_URL: &str = "https://kick.com";

pub fn run() -> Result<()> {
    #[cfg(target_os = "linux")]
    linux::start_memory_watchdog();
    let Some(token) = capture_token()? else {
        bail!("The login window was closed before logging in.");
    };
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?;
    let Some((token, account)) = rt.block_on(login::kick_accept(&token))? else {
        bail!("Kick did not accept the session from the login window.");
    };
    secrets::save_kick(MAIN_ACCOUNT, &token)?;
    let _ = ipc::send(&Request::CredentialsChanged {
        account: Some(MAIN_ACCOUNT.into()),
    });
    println!("Logged in to Kick as {account}.");
    Ok(())
}

/// Shows the login page until the session cookie appears or the window is closed.
fn capture_token() -> Result<Option<Zeroizing<String>>> {
    let mut builder = EventLoopBuilder::new();
    #[cfg(target_os = "linux")]
    builder.with_app_id(linux::APP_ID);
    let mut event_loop = builder.build();
    let window = WindowBuilder::new()
        .with_title("stream-idle: log in to Kick")
        .with_inner_size(LogicalSize::new(520.0, 780.0))
        .with_focused(true)
        .build(&event_loop)?;
    let builder = WebViewBuilder::new()
        .with_url(LOGIN_URL)
        .with_incognito(true)
        .with_autoplay(false);
    #[cfg(target_os = "linux")]
    let webview = linux::build_webview(builder, &window)?;
    #[cfg(windows)]
    let webview = builder.build(&window)?;
    window.set_focus();

    #[cfg(target_os = "linux")]
    let started = Instant::now();
    #[cfg(target_os = "linux")]
    let mut raised = false;
    let mut token = None;
    event_loop.run_return(|event, _, flow| {
        *flow = ControlFlow::WaitUntil(Instant::now() + Duration::from_secs(1));
        match event {
            Event::NewEvents(StartCause::ResumeTimeReached { .. }) => {
                // Windows started from a background process can open behind others.
                #[cfg(target_os = "linux")]
                if !raised && started.elapsed() > Duration::from_millis(800) {
                    linux::raise_on_hyprland();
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
