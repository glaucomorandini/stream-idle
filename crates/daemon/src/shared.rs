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
    /// Per (account, platform): fired when that login changed in the keyring.
    creds: Mutex<HashMap<(String, Site), Arc<Notify>>>,
    pub config_path: PathBuf,
}

/// A poisoned lock only means a panic elsewhere; the data is still usable.
fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|p| p.into_inner())
}

impl Shared {
    pub fn new(config_path: PathBuf) -> Arc<Self> {
        Arc::new(Self {
            state: Mutex::new(State::default()),
            creds: Mutex::new(HashMap::new()),
            config_path,
        })
    }

    fn lock(&self) -> MutexGuard<'_, State> {
        lock(&self.state)
    }

    /// What a farm waits on to reload its login.
    pub fn creds_notify(&self, account: &str, site: Site) -> Arc<Notify> {
        lock(&self.creds)
            .entry((account.to_owned(), site))
            .or_default()
            .clone()
    }

    /// Tells the farms of `account`, or of every account, to reload their logins.
    pub fn creds_changed(&self, account: Option<&str>) {
        for ((id, _), notify) in lock(&self.creds).iter() {
            if account.is_none_or(|a| a == id) {
                notify.notify_one();
            }
        }
    }

    /// Forgets a removed account's status.
    pub fn forget(&self, account: &str) {
        self.lock().platforms.retain(|(id, _), _| id != account);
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
