//! Built-in SFTP access.
//!
//! Matches the Node implementation: each credential spawns a short-lived
//! `atmoz/sftp` container bound to the server volume, on a free port, with a
//! 24 hour TTL. Works on Linux, macOS and Windows nodes (Docker Desktop).

use std::collections::{HashMap, HashSet};
use std::net::TcpListener;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use rand::Rng;
use serde::Serialize;

use crate::docker::DockerApi;
use crate::error::{ApiError, ApiResult};
use crate::fsops;
use crate::log_info;

pub const SESSION_TTL_MS: i64 = 24 * 60 * 60 * 1000;
const SFTP_USER_PREFIX: &str = "alsftp_";
const PORT_RANGE_START: u16 = 3003;
const PORT_RANGE_END: u16 = 4000;

fn blocked_ports() -> HashSet<u16> {
    [
        3000, 3001, 3002, 3003, 3306, 3389, 4000, 5432, 5900, 6379, 8080, 8443, 8888,
    ]
    .into_iter()
    .collect()
}

#[derive(Clone)]
struct Session {
    container_id: String,
    username: String,
    sftp_container: String,
    port: u16,
}

#[derive(Clone, Serialize)]
pub struct SftpCredential {
    pub username: String,
    pub password: String,
    pub host: String,
    pub port: u16,
    #[serde(rename = "expiresAt")]
    pub expires_at: i64,
}

#[derive(Clone)]
pub struct SftpManager {
    docker: DockerApi,
    sessions: Arc<Mutex<HashMap<String, Session>>>,
}

impl SftpManager {
    pub fn new(docker: DockerApi) -> Self {
        SftpManager {
            docker,
            sessions: Arc::new(Mutex::new(HashMap::new())),
        }
    }

    fn used_ports(&self) -> HashSet<u16> {
        self.sessions
            .lock()
            .map(|map| map.values().map(|s| s.port).collect())
            .unwrap_or_default()
    }

    pub fn active_count(&self) -> usize {
        self.sessions.lock().map(|m| m.len()).unwrap_or(0)
    }

    pub async fn generate(&self, container_id: &str) -> ApiResult<SftpCredential> {
        fsops::require_container_id(container_id)?;

        let volume = self.docker.volume_path(container_id);
        if !volume.exists() {
            return Err(ApiError::not_found(format!(
                "Volume for container {container_id} does not exist"
            )));
        }

        let key = format!("container:{container_id}");
        self.revoke(&key).await;

        let port = self.allocate_port()?;
        let username = generate_username(container_id);
        let password = generate_password();
        let sftp_container = format!("alsftp_{container_id}");
        let expires_at = chrono::Utc::now().timestamp_millis() + SESSION_TTL_MS;

        self.docker
            .create_sftp_container(&sftp_container, &username, &password, &volume, port)
            .await?;

        let session = Session {
            container_id: container_id.to_string(),
            username: username.clone(),
            sftp_container,
            port,
        };

        let sessions = self.sessions.clone();
        let docker = self.docker.clone();
        let key_for_task = key.clone();
        let ttl = Duration::from_millis(SESSION_TTL_MS as u64);
        tokio::spawn(async move {
            tokio::time::sleep(ttl).await;
            revoke_inner(&docker, &sessions, &key_for_task).await;
        });

        if let Ok(mut map) = self.sessions.lock() {
            map.insert(key, session);
        }

        log_info!("SFTP session started for container {container_id}: user={username} port={port}");

        Ok(SftpCredential {
            username,
            password,
            host: self.docker.cfg.remote.clone(),
            port,
            expires_at,
        })
    }

    pub async fn revoke(&self, key: &str) {
        revoke_inner(&self.docker, &self.sessions, key).await;
    }

    pub async fn revoke_for_container(&self, container_id: &str) {
        self.revoke(&format!("container:{container_id}")).await;
    }

    fn allocate_port(&self) -> ApiResult<u16> {
        let used = self.used_ports();
        let blocked = blocked_ports();
        for port in PORT_RANGE_START..=PORT_RANGE_END {
            if blocked.contains(&port) || used.contains(&port) {
                continue;
            }
            if TcpListener::bind(("0.0.0.0", port)).is_ok() {
                return Ok(port);
            }
        }
        Err(ApiError::internal("No free SFTP ports available in range."))
    }
}

async fn revoke_inner(
    docker: &DockerApi,
    sessions: &Arc<Mutex<HashMap<String, Session>>>,
    key: &str,
) {
    let session = sessions.lock().ok().and_then(|mut map| map.remove(key));
    let Some(session) = session else { return };

    let _ = docker
        .client
        .stop_container(
            &session.sftp_container,
            Some(bollard::container::StopContainerOptions { t: 3 }),
        )
        .await;
    let _ = docker
        .client
        .remove_container(
            &session.sftp_container,
            Some(bollard::container::RemoveContainerOptions {
                force: true,
                ..Default::default()
            }),
        )
        .await;

    log_info!(
        "SFTP session ended for container {}: user={}",
        session.container_id,
        session.username
    );
}

fn generate_username(container_id: &str) -> String {
    use sha2::{Digest, Sha256};
    let mut hasher = Sha256::new();
    hasher.update(container_id.as_bytes());
    hasher.update(
        chrono::Utc::now()
            .timestamp_nanos_opt()
            .unwrap_or(0)
            .to_le_bytes(),
    );
    let digest = hasher.finalize();
    format!("{SFTP_USER_PREFIX}{}", &hex::encode(digest)[..8])
}

fn generate_password() -> String {
    let mut rng = rand::thread_rng();
    let bytes: [u8; 24] = rng.gen();
    base64_url(&bytes)
}

fn base64_url(bytes: &[u8]) -> String {
    use base64::Engine;
    base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(bytes)
}
