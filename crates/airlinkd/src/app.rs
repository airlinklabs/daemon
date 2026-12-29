use crate::config::Config;
use crate::identity::{self, Claims};
use crate::jobs::Jobs;
use crate::link::Link;
use crate::runtime::Runtime;
use crate::server::Server;
use crate::store::Store;
use airlink_proto::{AuditEvent, NodeInfo, NodeSettings, ServerSpec, envelope::Body};
use ed25519_dalek::{SigningKey, VerifyingKey};
use std::collections::{BTreeMap, HashMap};
use std::sync::{Arc, Mutex, RwLock};
use tokio::sync::{Semaphore, broadcast};

pub struct App {
    pub cfg: Config,
    pub key: SigningKey,
    pub rt: Runtime,
    pub store: Store,
    pub link: Link,
    pub jobs: Jobs,
    servers: RwLock<HashMap<String, Arc<Server>>>,
    panel_key: RwLock<Option<VerifyingKey>>,
    pub settings: RwLock<NodeSettings>,
    warnings: Mutex<BTreeMap<&'static str, String>>,
    /// Sends (user, server); an empty value matches all.
    pub revoke: broadcast::Sender<(String, String)>,
    revoked: Mutex<Vec<(String, String, i64)>>,
    /// Servers whose removal is still running. One that comes back in the meantime has to wait for it.
    removing: Mutex<HashMap<String, tokio::sync::watch::Receiver<()>>>,
    used: Mutex<HashMap<String, i64>>,
    pub starts: Semaphore,
    pub quota: crate::quota::Quota,
    pub http: reqwest::Client,
    /// For pages inside servers: no redirects, no proxy, short connect timeout.
    pub web: reqwest::Client,
    pub ext_http: reqwest::Client,
    pub modules: crate::ext::Modules,
    pub node: Mutex<NodeInfo>,
    pub vms: crate::vm::Vms,
    pub tunnel: crate::tunnel::Tunnel,
    pub traffic: crate::traffic::Meter,
}
pub fn now() -> i64 {
    crate::console::now_ms() / 1000
}

impl App {
    pub fn new(cfg: Config, key: SigningKey) -> anyhow::Result<Arc<Self>> {
        std::fs::create_dir_all(cfg.data_dir.join("servers"))?;
        let store = Store::open(&cfg.data_dir.join("daemon.db"))?;
        // Works offline: tokens from before a panel outage are checked with the last known key.
        let panel_key =
            store.get("panel_key")?.and_then(|b| identity::parse_key(&String::from_utf8_lossy(&b)));
        let settings = NodeSettings { max_sessions: 64, trash_retention_hours: 72, file_versions: 20 };
        Ok(Arc::new(Self {
            rt: Runtime::connect(&cfg)?,
            link: Link::default(),
            jobs: Jobs::default(),
            servers: RwLock::default(),
            panel_key: RwLock::new(panel_key),
            settings: RwLock::new(settings),
            warnings: Mutex::default(),
            revoke: broadcast::channel(256).0,
            revoked: Mutex::default(),
            removing: Mutex::default(),
            used: Mutex::default(),
            starts: Semaphore::new(cfg.limits.parallel_starts.max(1)),
            quota: crate::quota::Quota::detect(&cfg),
            http: crate::link::http_client(&cfg)?,
            web: reqwest::Client::builder()
                .no_proxy()
                .redirect(reqwest::redirect::Policy::none())
                .connect_timeout(std::time::Duration::from_secs(5))
                .build()?,
            ext_http: crate::fetch::strict(&cfg)?,
            modules: crate::ext::Modules::default(),
            node: Mutex::default(),
            vms: crate::vm::Vms::default(),
            tunnel: crate::tunnel::Tunnel::default(),
            traffic: Default::default(),
            store,
            cfg,
            key,
        }))
    }
    pub fn server(&self, id: &str) -> Option<Arc<Server>> {
        self.servers.read().unwrap_or_else(|e| e.into_inner()).get(id).cloned()
    }
    pub fn servers(&self) -> Vec<Arc<Server>> {
        self.servers.read().unwrap_or_else(|e| e.into_inner()).values().cloned().collect()
    }
    pub fn insert(&self, s: Arc<Server>) {
        self.servers.write().unwrap_or_else(|e| e.into_inner()).insert(s.id.clone(), s);
    }

    pub fn warn(&self, key: &'static str, text: String) {
        let mut w = self.warnings.lock().unwrap_or_else(|e| e.into_inner());
        if w.get(key) != Some(&text) {
            tracing::warn!("{text}");
            w.insert(key, text);
        }
    }
    pub fn clear_warning(&self, key: &'static str) {
        self.warnings.lock().unwrap_or_else(|e| e.into_inner()).remove(key);
    }
    pub fn warnings(&self) -> Vec<String> {
        self.warnings.lock().unwrap_or_else(|e| e.into_inner()).values().cloned().collect()
    }

    pub fn set_panel_key(&self, k: &str) {
        if let Some(v) = identity::parse_key(k) {
            *self.panel_key.write().unwrap_or_else(|e| e.into_inner()) = Some(v);
            let _ = self.store.set("panel_key", k.as_bytes());
        }
    }
    pub fn verify(&self, token: &str) -> Option<Claims> {
        let key = (*self.panel_key.read().unwrap_or_else(|e| e.into_inner()))?;
        let c = identity::verify(token, &key, &self.cfg.panel.panel_id, &self.cfg.panel.node_id, now())?;
        if self
            .revoked
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .iter()
            .any(|(u, s, at)| (u.is_empty() || *u == c.sub) && (s.is_empty() || *s == c.srv) && c.iat < *at)
        {
            return None;
        }
        if c.one {
            let mut used = self.used.lock().unwrap_or_else(|e| e.into_inner());
            used.retain(|_, exp| *exp > now());
            if used.insert(c.jti.clone(), c.exp + 60).is_some() {
                return None;
            }
        }
        Some(c)
    }
    /// Ends open sessions and rejects tokens issued before now.
    pub fn revoke(&self, user: String, server: String) {
        let mut r = self.revoked.lock().unwrap_or_else(|e| e.into_inner());
        r.retain(|x| x.2 > now() - 120);
        r.push((user.clone(), server.clone(), now()));
        drop(r);
        let _ = self.revoke.send((user, server));
    }
    pub fn audit(&self, server: &str, user: &str, ip: &str, action: &str, detail: serde_json::Value) {
        self.link.queue(
            self,
            Body::AuditEvent(AuditEvent {
                server_id: server.into(),
                user_id: user.into(),
                action: action.into(),
                ip: ip.into(),
                detail_json: detail.to_string(),
            }),
        );
    }

    pub fn load(self: &Arc<Self>) -> anyhow::Result<()> {
        for s in self.store.servers()? {
            if !s.removed {
                match Server::open(self, s.spec, s.slot, &s.state, s.desired) {
                    Ok(s) => self.insert(s),
                    Err(e) => tracing::error!("server could not be loaded: {e}"),
                }
            }
        }
        Ok(())
    }
    pub fn is_removing(&self, id: &str) -> bool {
        self.removing.lock().unwrap_or_else(|e| e.into_inner()).contains_key(id)
    }
    /// Makes the wanted state of one server real. Old generations are ignored.
    pub fn apply(self: &Arc<Self>, mut spec: ServerSpec) -> anyhow::Result<()> {
        anyhow::ensure!(
            spec.id.len() == 36 && spec.id.bytes().all(|b| b.is_ascii_hexdigit() || b == b'-'),
            "invalid server id"
        );
        // The files are where this node put them. Only a job moves them.
        if let Some(at) = self.store.storage_of(&spec.id)? {
            spec.storage = at;
        }
        if let Some(s) = self.server(&spec.id) {
            if spec.generation < s.spec().generation {
                return Ok(());
            }
            self.store.put_server(&spec, self.rt.slots())?;
            s.update(self, spec);
        } else {
            let slot = self.store.put_server(&spec, self.rt.slots())?;
            self.insert(Server::open(self, spec, slot, "offline", false)?);
        }
        Ok(())
    }
    /// Like `apply`, but waits when the same server is still being removed.
    pub async fn apply_settled(self: &Arc<Self>, spec: ServerSpec) -> anyhow::Result<()> {
        let wait = self.removing.lock().unwrap_or_else(|e| e.into_inner()).get(&spec.id).cloned();
        if let Some(mut w) = wait {
            let _ = w.changed().await;
        }
        self.apply(spec)
    }
    pub async fn remove(self: &Arc<Self>, id: &str, files: bool) -> anyhow::Result<()> {
        let (_done, rx) = tokio::sync::watch::channel(());
        let busy = {
            let mut m = self.removing.lock().unwrap_or_else(|e| e.into_inner());
            let b = m.get(id).cloned();
            if b.is_none() {
                m.insert(id.into(), rx);
            }
            b
        };
        if let Some(mut w) = busy {
            let _ = w.changed().await;
            return Ok(());
        }
        let r = self.remove_now(id, files).await;
        self.removing.lock().unwrap_or_else(|e| e.into_inner()).remove(id);
        r
    }
    async fn remove_now(self: &Arc<Self>, id: &str, files: bool) -> anyhow::Result<()> {
        let s = self.server(id);
        if let Some(s) = &s {
            self.jobs.cancel_server(id);
            self.revoke(String::new(), id.into());
            s.kill(self).await?;
            self.rt.remove(&s.container()).await?;
            self.rt.remove_network(&s.net).await;
            crate::traffic::forget(self, id);
            self.servers.write().unwrap_or_else(|e| e.into_inner()).remove(id);
            crate::net::apply(self).await;
        }
        self.store.mark_removed(id)?;
        if files {
            anyhow::ensure!(id.len() == 36 && !id.contains(['/', '.']), "invalid server id");
            // The server is only forgotten once its files are really gone, so its disk has to be there.
            crate::storage::server_dir(self, &self.store.storage_of(id)?.unwrap_or_default(), id)?;
            for dir in crate::storage::everywhere(self, id) {
                match tokio::fs::remove_dir_all(&dir).await {
                    Err(e) if e.kind() != std::io::ErrorKind::NotFound => return Err(e.into()),
                    _ => {}
                }
            }
            self.store.delete_server(id)?;
        }
        Ok(())
    }
}
