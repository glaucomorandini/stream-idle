//! State shared between the farm loops and the control socket.

use std::path::PathBuf;
use std::sync::{Arc, Mutex, MutexGuard};

use stream_idle_core::ipc::{PlatformStatus, Status};
use tokio::sync::Notify;

pub struct Shared {
    status: Mutex<Status>,
    /// Fired when a login changed in the keyring.
    pub twitch_creds: Notify,
    pub kick_creds: Notify,
    pub config_path: PathBuf,
}

impl Shared {
    pub fn new(config_path: PathBuf) -> Arc<Self> {
        Arc::new(Self {
            status: Mutex::new(Status::default()),
            twitch_creds: Notify::new(),
            kick_creds: Notify::new(),
            config_path,
        })
    }

    fn lock(&self) -> MutexGuard<'_, Status> {
        // A poisoned lock only means a panic elsewhere; the status is still usable.
        self.status.lock().unwrap_or_else(|p| p.into_inner())
    }

    pub fn status(&self) -> Status {
        self.lock().clone()
    }

    pub fn set_twitch(&self, s: PlatformStatus) {
        self.lock().twitch = s;
    }

    pub fn set_kick(&self, s: PlatformStatus) {
        self.lock().kick = s;
    }

    pub fn set_config_error(&self, e: Option<String>) {
        self.lock().config_error = e;
    }
}
