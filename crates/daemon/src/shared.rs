//! State shared between the farm loops and the control socket.

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::{Arc, Mutex, MutexGuard};

use stream_idle_core::config::Config;
use stream_idle_core::ipc::{AccountStatus, PlatformStatus, Status};
use stream_idle_core::redeem::Site;
use tokio::sync::Notify;

#[derive(Default)]
struct State {
    /// What each (account, platform) farm last published.
    platforms: HashMap<(String, Site), PlatformStatus>,
    config_error: Option<String>,
}

pub struct Shared {
    state: Mutex<State>,
    /// Fired when a login changed in the keyring.
    pub twitch_creds: Notify,
    pub kick_creds: Notify,
    pub config_path: PathBuf,
}

impl Shared {
    pub fn new(config_path: PathBuf) -> Arc<Self> {
        Arc::new(Self {
            state: Mutex::new(State::default()),
            twitch_creds: Notify::new(),
            kick_creds: Notify::new(),
            config_path,
        })
    }

    fn lock(&self) -> MutexGuard<'_, State> {
        // A poisoned lock only means a panic elsewhere; the status is still usable.
        self.state.lock().unwrap_or_else(|p| p.into_inner())
    }

    /// The accounts of `cfg`, in its order and with its labels, as their farms
    /// last reported them.
    pub fn status(&self, cfg: &Config) -> Status {
        let state = self.lock();
        let get = |id: &str, site: Site| {
            state
                .platforms
                .get(&(id.to_owned(), site))
                .cloned()
                .unwrap_or_else(|| PlatformStatus {
                    state: "starting".into(),
                    ..PlatformStatus::default()
                })
        };
        Status {
            accounts: cfg
                .accounts
                .iter()
                .map(|a| AccountStatus {
                    id: a.id.clone(),
                    label: a.label.clone(),
                    twitch: get(&a.id, Site::Twitch),
                    kick: get(&a.id, Site::Kick),
                })
                .collect(),
            config_error: state.config_error.clone(),
            usage: None,
        }
    }

    pub fn set_platform(&self, account: &str, site: Site, s: PlatformStatus) {
        self.lock().platforms.insert((account.to_owned(), site), s);
    }

    pub fn set_config_error(&self, e: Option<String>) {
        self.lock().config_error = e;
    }
}
