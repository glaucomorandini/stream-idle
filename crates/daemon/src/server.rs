//! Control channel server for status, configuration and credential changes.

use std::sync::Arc;
use std::time::Duration;

use anyhow::Result;
use stream_idle_core::config::{self, Config};
use stream_idle_core::ipc::{Request, Response};
use stream_idle_core::usage;
use tokio::io::{AsyncBufReadExt, AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt, BufReader};
use tokio::sync::watch;

use crate::shared::Shared;

#[cfg(unix)]
mod unix;
#[cfg(unix)]
pub use unix::{Listener, bind, cleanup};
#[cfg(windows)]
mod windows;
#[cfg(windows)]
pub use windows::{Listener, bind};

pub async fn serve(
    mut listener: Listener,
    shared: Arc<Shared>,
    cfg_tx: watch::Sender<Arc<Config>>,
) -> Result<()> {
    loop {
        let stream = listener.accept().await?;
        let handled =
            tokio::time::timeout(Duration::from_secs(5), handle(stream, &shared, &cfg_tx)).await;
        if let Ok(Err(e)) = handled {
            eprintln!("control socket: {e:#}");
        }
    }
}

async fn handle(
    stream: impl AsyncRead + AsyncWrite + Unpin,
    shared: &Shared,
    cfg_tx: &watch::Sender<Arc<Config>>,
) -> Result<()> {
    let (read, mut write) = tokio::io::split(stream);
    let mut line = String::new();
    BufReader::new(read.take(4096)).read_line(&mut line).await?;
    let resp = match serde_json::from_str::<Request>(&line) {
        Ok(Request::Status) => {
            let mut status = shared.status(&cfg_tx.borrow());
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
        Ok(Request::CredentialsChanged { account }) => {
            shared.creds_changed(account.as_deref());
            match &account {
                Some(id) => println!("account {id}: logins changed: reloading them"),
                None => println!("logins changed: reloading them"),
            }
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
