//! Control socket server: status, reload, credentials-changed.

use std::fs;
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context, Result, bail};
use stream_idle_core::config::{self, Config};
use stream_idle_core::ipc::{self, Request, Response};
use stream_idle_core::usage;
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::net::{UnixListener, UnixStream};
use tokio::sync::watch;

use crate::shared::Shared;

/// Binds the socket; fails if another daemon already answers on it.
pub fn bind() -> Result<UnixListener> {
    let path = ipc::socket_path()?;
    // Under systemd, RuntimeDirectory= creates it; otherwise create it here.
    if let Some(dir) = path.parent() {
        fs::create_dir_all(dir).with_context(|| format!("cannot create {}", dir.display()))?;
        fs::set_permissions(dir, fs::Permissions::from_mode(0o700))?;
    }
    if path.exists() {
        if std::os::unix::net::UnixStream::connect(&path).is_ok() {
            bail!(
                "another stream-idled is already running ({})",
                path.display()
            );
        }
        fs::remove_file(&path)
            .with_context(|| format!("cannot remove stale {}", path.display()))?;
    }
    let listener =
        UnixListener::bind(&path).with_context(|| format!("cannot bind {}", path.display()))?;
    fs::set_permissions(&path, fs::Permissions::from_mode(0o600))?;
    Ok(listener)
}

pub fn cleanup() {
    if let Ok(path) = ipc::socket_path() {
        let _ = fs::remove_file(path);
    }
}

pub async fn serve(
    listener: UnixListener,
    shared: Arc<Shared>,
    cfg_tx: watch::Sender<Arc<Config>>,
) {
    let my_uid = fs::metadata("/proc/self").map(|m| m.uid()).ok();
    loop {
        let Ok((stream, _)) = listener.accept().await else {
            continue;
        };
        // Only this user may talk to the daemon (the socket is 0600 as well).
        if stream.peer_cred().ok().map(|c| c.uid()) != my_uid {
            continue;
        }
        let handled =
            tokio::time::timeout(Duration::from_secs(5), handle(stream, &shared, &cfg_tx)).await;
        if let Ok(Err(e)) = handled {
            eprintln!("control socket: {e:#}");
        }
    }
}

async fn handle(
    stream: UnixStream,
    shared: &Shared,
    cfg_tx: &watch::Sender<Arc<Config>>,
) -> Result<()> {
    let (read, mut write) = stream.into_split();
    let mut line = String::new();
    BufReader::new(read.take(4096)).read_line(&mut line).await?;
    let resp = match serde_json::from_str::<Request>(&line) {
        Ok(Request::Status) => {
            let mut status = shared.status();
            status.usage = usage::of_self();
            Response {
                ok: true,
                status: Some(status),
                ..Response::default()
            }
        }
        Ok(Request::Reload) => match config::load(&shared.config_path) {
            Ok(cfg) => {
                cfg_tx.send_replace(Arc::new(cfg));
                shared.set_config_error(None);
                println!("config reloaded");
                Response {
                    ok: true,
                    ..Response::default()
                }
            }
            Err(e) => {
                // Keep farming with the previous config.
                let msg = format!("{e:#}");
                eprintln!("config reload failed: {msg}");
                shared.set_config_error(Some(msg.clone()));
                Response {
                    ok: false,
                    error: Some(msg),
                    ..Response::default()
                }
            }
        },
        Ok(Request::CredentialsChanged) => {
            shared.twitch_creds.notify_one();
            shared.kick_creds.notify_one();
            println!("logins changed: reloading them");
            Response {
                ok: true,
                ..Response::default()
            }
        }
        Err(_) => Response {
            ok: false,
            error: Some("bad request".into()),
            ..Response::default()
        },
    };
    let mut out = serde_json::to_string(&resp)?;
    out.push('\n');
    write.write_all(out.as_bytes()).await?;
    Ok(())
}
