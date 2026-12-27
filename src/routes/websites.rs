//! Website hosting endpoints.
//!
//! The panel keeps the website records; the daemon runs the site containers,
//! stores their files and drives the Caddy reverse proxy that gives domains
//! their HTTPS certificates.

use std::collections::HashMap;

use axum::extract::{Query, State};
use axum::routing::{get, post};
use axum::{Json, Router};
use base64::Engine;
use serde_json::{json, Value};

use crate::docker::{website_container_name, ProxySite, WebsiteDeploy};
use crate::error::{ApiError, ApiResult};
use crate::fsops;
use crate::state::SharedState;

pub fn router() -> Router<SharedState> {
    Router::new()
        .route("/websites/deploy", post(deploy))
        .route("/websites/action", post(action))
        .route("/websites/remove", post(remove))
        .route("/websites/files", post(write_files))
        .route("/websites/files/delete", post(delete_file))
        .route("/websites/status", get(status))
        .route("/websites/logs", get(logs))
        .route("/websites/domains/sync", post(sync_domains))
}

fn text_field(body: &Value, key: &str) -> Option<String> {
    body.get(key)
        .and_then(|value| value.as_str())
        .map(|value| value.to_string())
}

fn require_id(body: &Value) -> ApiResult<String> {
    let id = text_field(body, "id")
        .ok_or_else(|| ApiError::bad("A website id is required and must be a string."))?;
    fsops::require_container_id(&id)?;
    Ok(id)
}

fn number_field(body: &Value, key: &str) -> Option<u64> {
    body.get(key).and_then(|value| value.as_u64())
}

fn env_from_value(value: Option<&Value>) -> HashMap<String, String> {
    let mut env = HashMap::new();
    if let Some(Value::Object(map)) = value {
        for (key, item) in map {
            let text = match item {
                Value::String(text) => text.clone(),
                Value::Null => String::new(),
                other => other.to_string(),
            };
            env.insert(key.clone(), text);
        }
    }
    env
}

/// A domain may only hold hostname characters (and a leading `*.` wildcard),
/// so it can never inject another directive into the Caddyfile.
fn valid_domain(domain: &str) -> bool {
    let domain = domain.trim().trim_start_matches("*.");
    if domain.is_empty() || domain.len() > 253 || !domain.contains('.') {
        return false;
    }
    if domain.starts_with('.') || domain.ends_with('.') || domain.contains("..") {
        return false;
    }
    domain
        .chars()
        .all(|ch| ch.is_ascii_alphanumeric() || ch == '-' || ch == '.')
}

/// Only http(s) URLs and `host:port` targets are allowed as proxy upstreams.
fn valid_upstream(upstream: &str) -> bool {
    let value = upstream.trim();
    !value.is_empty()
        && value.len() <= 300
        && value
            .chars()
            .all(|ch| ch.is_ascii_alphanumeric() || "._-:/[]".contains(ch))
        && (value.starts_with("http://")
            || value.starts_with("https://")
            || value.contains(':'))
}

async fn deploy(
    State(state): State<SharedState>,
    Json(body): Json<Value>,
) -> ApiResult<Json<Value>> {
    let id = require_id(&body)?;
    let kind = text_field(&body, "kind").unwrap_or_else(|| "static".to_string());
    let image = text_field(&body, "image")
        .filter(|value| !value.trim().is_empty())
        .ok_or_else(|| ApiError::bad("A Docker image is required for this website type."))?;
    let container_port = number_field(&body, "containerPort").unwrap_or(80) as u16;
    let host_port = number_field(&body, "hostPort")
        .ok_or_else(|| ApiError::bad("A host port is required."))?
        as u16;
    if container_port == 0 || host_port == 0 {
        return Err(ApiError::bad("Ports must be between 1 and 65535."));
    }
    let command = text_field(&body, "command");

    state
        .docker
        .deploy_website(WebsiteDeploy {
            id: &id,
            kind: &kind,
            image: &image,
            container_port,
            host_port,
            env: env_from_value(body.get("env")),
            command: command.as_deref(),
        })
        .await?;

    Ok(Json(json!({
        "message": format!("Website {id} deployed."),
        "container": website_container_name(&id),
    })))
}

async fn action(
    State(state): State<SharedState>,
    Json(body): Json<Value>,
) -> ApiResult<Json<Value>> {
    let id = require_id(&body)?;
    let action = text_field(&body, "action").unwrap_or_default();
    let name = website_container_name(&id);
    state.docker.website_action(&name, &action).await?;
    Ok(Json(json!({
        "message": format!("Website {id}: {action} done."),
    })))
}

async fn remove(
    State(state): State<SharedState>,
    Json(body): Json<Value>,
) -> ApiResult<Json<Value>> {
    let id = require_id(&body)?;
    let delete_files = body
        .get("deleteFiles")
        .and_then(|value| value.as_bool())
        .unwrap_or(false);
    state.docker.remove_website(&id, delete_files).await?;
    Ok(Json(json!({
        "message": format!("Website {id} removed."),
    })))
}

async fn status(
    State(state): State<SharedState>,
    Query(query): Query<HashMap<String, String>>,
) -> ApiResult<Json<Value>> {
    let id = query
        .get("id")
        .ok_or_else(|| ApiError::bad("A website id is required."))?;
    fsops::require_container_id(id)?;
    let name = website_container_name(id);
    match state.docker.inspect_state(&name).await {
        Some(info) => Ok(Json(json!({
            "running": info.running,
            "exists": true,
            "paused": info.paused,
            "startedAt": info.started_at,
        }))),
        None => Ok(Json(json!({ "running": false, "exists": false }))),
    }
}

async fn logs(
    State(state): State<SharedState>,
    Query(query): Query<HashMap<String, String>>,
) -> ApiResult<Json<Value>> {
    let id = query
        .get("id")
        .ok_or_else(|| ApiError::bad("A website id is required."))?;
    fsops::require_container_id(id)?;
    let lines = query
        .get("lines")
        .and_then(|value| value.parse::<usize>().ok())
        .unwrap_or(200)
        .clamp(1, 2000);
    let name = website_container_name(id);
    let output = state.docker.tail_logs(&name, lines).await;
    Ok(Json(json!({ "logs": output })))
}

/// Write files (plain text or base64) into the website folder.
async fn write_files(
    State(state): State<SharedState>,
    Json(body): Json<Value>,
) -> ApiResult<Json<Value>> {
    let id = require_id(&body)?;
    let files = body
        .get("files")
        .and_then(|value| value.as_array())
        .ok_or_else(|| ApiError::bad("A files array is required."))?;

    let dir = state.docker.website_dir(&id);
    let mut written: Vec<String> = Vec::new();

    for file in files {
        let path = text_field(file, "path")
            .ok_or_else(|| ApiError::bad("Each file needs a path."))?;
        let components = fsops::safe_components(&path)?;
        if components.is_empty() {
            return Err(ApiError::bad("A file path is required."));
        }
        let mut target = dir.clone();
        for part in &components {
            target.push(part);
        }
        if let Some(parent) = target.parent() {
            std::fs::create_dir_all(parent)
                .map_err(|err| ApiError::internal(format!("create folder failed: {err}")))?;
        }
        let content = text_field(file, "content").unwrap_or_default();
        let bytes = if text_field(file, "encoding").as_deref() == Some("base64") {
            base64::engine::general_purpose::STANDARD
                .decode(content.trim())
                .map_err(|_| ApiError::bad("Invalid base64 file content."))?
        } else {
            content.into_bytes()
        };
        let limited = bytes.len() > 25 * 1024 * 1024;
        if limited {
            return Err(ApiError::bad("A file is larger than 25 MB."));
        }
        std::fs::write(&target, &bytes)
            .map_err(|err| ApiError::internal(format!("write failed: {err}")))?;
        written.push(components.join("/"));
    }

    Ok(Json(json!({ "message": format!("{} file(s) written.", written.len()), "files": written })))
}

async fn delete_file(
    State(state): State<SharedState>,
    Json(body): Json<Value>,
) -> ApiResult<Json<Value>> {
    let id = require_id(&body)?;
    let path = text_field(&body, "path")
        .ok_or_else(|| ApiError::bad("A file path is required."))?;
    let components = fsops::safe_components(&path)?;
    if components.is_empty() {
        return Err(ApiError::bad("A file path is required."));
    }
    let dir = state.docker.website_dir(&id);
    let mut target = dir.clone();
    for part in &components {
        target.push(part);
    }
    if target.is_dir() {
        std::fs::remove_dir_all(&target)
            .map_err(|err| ApiError::internal(format!("delete failed: {err}")))?;
    } else if target.exists() {
        std::fs::remove_file(&target)
            .map_err(|err| ApiError::internal(format!("delete failed: {err}")))?;
    }
    Ok(Json(json!({ "message": "File removed." })))
}

/// Push the full domain list of a node to the Caddy proxy.
async fn sync_domains(
    State(state): State<SharedState>,
    Json(body): Json<Value>,
) -> ApiResult<Json<Value>> {
    let email = text_field(&body, "email");
    if let Some(mail) = email.as_deref() {
        let mail = mail.trim();
        if !mail.is_empty()
            && !mail
                .chars()
                .all(|ch| ch.is_ascii_alphanumeric() || "@._+-".contains(ch))
        {
            return Err(ApiError::bad("Invalid certificate email address."));
        }
    }

    let mut sites: Vec<ProxySite> = Vec::new();
    if let Some(Value::Array(routes)) = body.get("routes") {
        for route in routes {
            let domain = text_field(route, "domain")
                .map(|value| value.trim().to_ascii_lowercase())
                .unwrap_or_default();
            if !valid_domain(&domain) {
                return Err(ApiError::bad(format!("Invalid domain name: {domain}")));
            }
            let upstream = match text_field(route, "upstream").filter(|v| !v.trim().is_empty()) {
                Some(value) => value.trim().to_string(),
                None => {
                    let port = number_field(route, "port")
                        .ok_or_else(|| ApiError::bad("Each route needs a port or upstream."))?;
                    format!("host.docker.internal:{port}")
                }
            };
            if !valid_upstream(&upstream) {
                return Err(ApiError::bad(format!("Invalid upstream: {upstream}")));
            }
            let ssl = text_field(route, "ssl").unwrap_or_else(|| "letsencrypt".to_string());
            let ssl = match ssl.as_str() {
                "none" => "none",
                "internal" => "internal",
                _ => "letsencrypt",
            }
            .to_string();
            sites.push(ProxySite { domain, upstream, ssl });
        }
    }

    state.docker.sync_proxy(email.as_deref(), &sites).await?;
    Ok(Json(json!({
        "message": format!("{} domain route(s) synced.", sites.len()),
        "routes": sites.len(),
        "proxy": crate::docker::PROXY_CONTAINER,
    })))
}
