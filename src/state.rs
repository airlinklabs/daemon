//! Shared application state: Docker client, caches, install states, SFTP
//! sessions and the per-IP rate limiter buckets.

use std::collections::HashMap;
use std::net::IpAddr;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, RwLock};
use std::time::{Duration, Instant};

use serde_json::Value;
use crate::config::Config;
use crate::docker::{self, DockerApi};
use crate::events::EventBus;
use crate::fsops;
use crate::sftp::SftpManager;
use crate::{log_debug, log_error, log_info};

pub struct CachedListing {
    pub payload: Value,
    pub created: Instant,
}

#[derive(Clone, Copy)]
pub struct RateBucket {
    pub window_start: Instant,
    pub count: u32,
}

pub struct AppState {
    pub cfg: Arc<Config>,
    pub docker: DockerApi,
    pub events: EventBus,
    pub started_at: Instant,
    pub container_states: RwLock<HashMap<String, bool>>,
    pub install_states: RwLock<HashMap<String, String>>,
    pub listing_cache: RwLock<HashMap<String, CachedListing>>,
    pub rate: Mutex<HashMap<IpAddr, RateBucket>>,
    pub categories: HashMap<String, String>,
    pub sftp: SftpManager,
    install_log_path: PathBuf,
    pub requests_served: AtomicU64,
}

impl AppState {
    pub fn new(cfg: Config) -> Result<Arc<AppState>, String> {
        let cfg = Arc::new(cfg);
        fsops::ensure_dirs(&cfg)?;

        let client = docker::connect(&cfg)?;
        let docker = DockerApi::new(client, cfg.clone());

        let install_log_path = cfg.storage_dir().join("install_logs.json");
        let install_states = match std::fs::read_to_string(&install_log_path) {
            Ok(raw) => serde_json::from_str::<HashMap<String, String>>(&raw).unwrap_or_default(),
            Err(_) => HashMap::new(),
        };

        let categories = fsops::load_category_map(&cfg.storage_dir());
        let sftp = SftpManager::new(docker.clone());

        log_debug!("Loaded {} file categories", categories.len());

        Ok(Arc::new(AppState {
            docker,
            events: EventBus::new(),
            started_at: Instant::now(),
            container_states: RwLock::new(HashMap::new()),
            install_states: RwLock::new(install_states),
            listing_cache: RwLock::new(HashMap::new()),
            rate: Mutex::new(HashMap::new()),
            categories,
            sftp,
            cfg,
            install_log_path,
            requests_served: AtomicU64::new(0),
        }))
    }

    pub fn count_request(&self) {
        self.requests_served.fetch_add(1, Ordering::Relaxed);
    }

    pub fn requests(&self) -> u64 {
        self.requests_served.load(Ordering::Relaxed)
    }

    pub fn is_container_running(&self, id: &str) -> Option<bool> {
        self.container_states
            .read()
            .ok()
            .and_then(|map| map.get(id).copied())
    }

    pub fn set_container_running(&self, id: &str, running: bool) {
        if let Ok(mut map) = self.container_states.write() {
            map.insert(id.to_string(), running);
        }
    }

    pub fn forget_container(&self, id: &str) {
        if let Ok(mut map) = self.container_states.write() {
            map.remove(id);
        }
    }

    pub fn set_install_state(&self, id: &str, state: &str) {
        let snapshot = {
            let mut map = match self.install_states.write() {
                Ok(m) => m,
                Err(p) => p.into_inner(),
            };
            map.insert(id.to_string(), state.to_string());
            map.clone()
        };
        self.persist_install_states(&snapshot);
    }

    pub fn install_state(&self, id: &str) -> Option<String> {
        self.install_states
            .read()
            .ok()
            .and_then(|map| map.get(id).cloned())
    }

    fn persist_install_states(&self, states: &HashMap<String, String>) {
        match serde_json::to_vec_pretty(states) {
            Ok(data) => {
                if let Err(err) = fsops::write_file_atomic(&self.install_log_path, &data) {
                    log_error!("Failed to persist install states: {err}");
                }
            }
            Err(err) => log_error!("Failed to encode install states: {err}"),
        }
    }

    pub fn cached_listing(&self, key: &str, ttl: Duration) -> Option<Value> {
        let cache = self.listing_cache.read().ok()?;
        let entry = cache.get(key)?;
        if entry.created.elapsed() <= ttl {
            Some(entry.payload.clone())
        } else {
            None
        }
    }

    pub fn store_listing(&self, key: String, payload: Value) {
        if let Ok(mut cache) = self.listing_cache.write() {
            if cache.len() > 4096 {
                cache.clear();
            }
            cache.insert(
                key,
                CachedListing {
                    payload,
                    created: Instant::now(),
                },
            );
        }
    }

    pub fn category_for(&self, extension: &str) -> Option<String> {
        self.categories.get(extension).cloned()
    }

    /// Seed the in-memory container map and keep it in sync from Docker events.
    pub async fn start_docker_state_map(self: &Arc<Self>) {
        let states = self.docker.list_container_states().await;
        if let Ok(mut map) = self.container_states.write() {
            for (name, running) in states {
                map.insert(name, running);
            }
        }
        log_info!(
            "Container state map seeded with {} entries",
            self.container_states
                .read()
                .map(|m| m.len())
                .unwrap_or_default()
        );

        let state = self.clone();
        tokio::spawn(async move {
            state.subscribe_docker_events().await;
        });
    }

    async fn subscribe_docker_events(self: Arc<Self>) {
        use futures_util::StreamExt;
        loop {
            let options = bollard::system::EventsOptions::<String> {
                filters: HashMap::from([("type".to_string(), vec!["container".to_string()])]),
                ..Default::default()
            };
            let mut stream = self.docker.client.events(Some(options));
            log_info!("Docker event stream subscribed");
            while let Some(item) = stream.next().await {
                match item {
                    Ok(event) => {
                        let action = event.action.unwrap_or_default();
                        let actor = event.actor.unwrap_or_default();
                        let name = actor
                            .attributes
                            .as_ref()
                            .and_then(|a| a.get("name").cloned())
                            .unwrap_or_default();
                        let mut targets: Vec<String> = Vec::new();
                        if let Some(id) = actor.id {
                            targets.push(id);
                        }
                        if !name.is_empty() {
                            targets.push(name);
                        }
                        match action.as_str() {
                            "start" | "restart" | "unpause" => {
                                for t in &targets {
                                    self.set_container_running(t, true);
                                }
                            }
                            "die" | "stop" | "pause" | "kill" => {
                                for t in &targets {
                                    self.set_container_running(t, false);
                                }
                            }
                            "destroy" => {
                                for t in &targets {
                                    self.forget_container(t);
                                }
                            }
                            _ => {}
                        }
                    }
                    Err(err) => {
                        log_error!("Docker event stream error: {err}");
                        break;
                    }
                }
            }
            log_info!("Docker event stream ended - reconnecting in 2s");
            tokio::time::sleep(Duration::from_secs(2)).await;
        }
    }

    pub async fn resolve_running(&self, id: &str) -> crate::error::ApiResult<(bool, bool)> {
        if let Some(known) = self.is_container_running(id) {
            return Ok((known, true));
        }
        match self.docker.inspect_state(id).await {
            Some(state) => {
                self.set_container_running(id, state.running);
                Ok((state.running, true))
            }
            None => Ok((false, false)),
        }
    }

}

pub type SharedState = Arc<AppState>;
