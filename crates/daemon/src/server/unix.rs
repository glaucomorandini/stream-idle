use std::fs;
use std::os::unix::fs::{MetadataExt, PermissionsExt};

use anyhow::{Context, Result, bail};
use stream_idle_core::ipc;
use tokio::net::{UnixListener, UnixStream};

/// Binds the socket; fails if another daemon already answers on it.
pub fn bind() -> Result<Listener> {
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
    let uid = fs::metadata(&path)?.uid();
    Ok(Listener {
        socket: listener,
        uid,
    })
}

pub fn cleanup() {
    if let Ok(path) = ipc::socket_path() {
        let _ = fs::remove_file(path);
    }
}

pub struct Listener {
    socket: UnixListener,
    uid: u32,
}

impl Listener {
    pub async fn accept(&mut self) -> Result<UnixStream> {
        loop {
            let Ok((stream, _)) = self.socket.accept().await else {
                continue;
            };
            if stream.peer_cred().is_ok_and(|peer| peer.uid() == self.uid) {
                return Ok(stream);
            }
        }
    }
}
