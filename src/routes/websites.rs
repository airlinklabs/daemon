//! Website hosting endpoints.
//!
//! The panel keeps the website records; the daemon runs the site containers,
//! stores their files and drives the Caddy reverse proxy that gives domains
//! their HTTPS certificates.

use std::collections::HashMap;
use std::path::Path;

use axum::extract::{Query, State};
use axum::routing::{get, post};
use axum::{Json, Router};
use base64::Engine;
use serde_json::{json, Value};

use crate::archive;
use crate::docker::{website_container_name, ProxySite, WebsiteDeploy};
use crate::error::{ApiError, ApiResult};
use crate::fsops::{self, Entry, MAX_LIST_ENTRIES};
use crate::state::SharedState;

pub fn router() -> Router<SharedState> {
    Router::new()
        .route("/websites/deploy", post(deploy))
        .route("/websites/action", post(action))
        .route("/websites/remove", post(remove))
        .route("/websites/files", post(write_files))
        .route("/websites/files/delete", post(delete_file))
        .route("/websites/files/list", get(list_files))
        .route("/websites/files/content", get(read_file))
        .route("/websites/files/download", get(download_file))
        .route("/websites/files/mkdir", post(mkdir_file))
        .route("/websites/files/rename", post(rename_file))
        .route("/websites/files/zip", post(zip_files))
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

/// Creates a zip archive from selected files or folders inside the website folder.
async fn zip_files(
    State(state): State<SharedState>,
    Json(body): Json<Value>,
) -> ApiResult<Json<Value>> {
    let id = require_id(&body)?;
    let zipname = text_field(&body, "zipname")
        .map(|name| name.trim().to_string())
        .filter(|name| !name.is_empty())
        .unwrap_or_else(|| "archive".to_string());
    let raw_paths: Vec<String> = match body.get("paths").or_else(|| body.get("path")) {
        Some(Value::Array(items)) => items
            .iter()
            .filter_map(|value| value.as_str().map(|text| text.to_string()))
            .collect(),
        Some(Value::String(single)) => single
            .split(',')
            .map(|part| part.trim().to_string())
            .filter(|part| !part.is_empty())
            .collect(),
        _ => Vec::new(),
    };
    let volume = state.docker.website_dir(&id);
    let mut sources: Vec<(std::path::PathBuf, String)> = Vec::new();
    for raw in &raw_paths {
        let clean = raw.trim();
        if clean.is_empty() {
            continue;
        }
        let Ok(full) = fsops::resolve_in_base(&volume, clean, true) else {
            continue;
        };
        sources.push((
            full,
            clean.trim_start_matches(['/', '\\']).to_string(),
        ));
    }
    if sources.is_empty() {
        return Err(ApiError::bad("No files selected."));
    }
    let safe_name = zipname.replace(['/', '\\'], "_");
    let zip_path = volume.join(format!("{safe_name}.zip"));
    let zip_for_task = zip_path.clone();
    tokio::task::spawn_blocking(move || archive::create_zip(&zip_for_task, &sources))
        .await
        .map_err(|e| ApiError::internal(format!("zip task failed: {e}")))??;
    Ok(Json(json!({ "message": "Archive created." })))
}

fn query_id(query: &HashMap<String, String>) -> ApiResult<String> {
    let id = query
        .get("id")
        .cloned()
        .ok_or_else(|| ApiError::bad("A website id is required."))?;
    fsops::require_container_id(&id)?;
    Ok(id)
}

fn relative_path(value: Option<&String>) -> String {
    value.cloned().unwrap_or_else(|| "/".to_string())
}

/// Lists files and folders inside the website folder.
async fn list_files(
    State(state): State<SharedState>,
    Query(query): Query<HashMap<String, String>>,
) -> ApiResult<Json<Value>> {
    let id = query_id(&query)?;
    let relative = relative_path(query.get("path"));
    let filter = query.get("filter").cloned().filter(|f| !f.is_empty());
    let payload = tokio::task::spawn_blocking({
        let state = state.clone();
        move || -> ApiResult<Value> {
            let base = state.docker.website_dir(&id);
            let target = fsops::resolve_in_base(&base, &relative, true)?;
            let read_dir = std::fs::read_dir(&target)
                .map_err(|e| ApiError::internal(format!("Error listing directory: {e}")))?;
            let mut entries: Vec<Entry> = Vec::new();
            for item in read_dir.flatten() {
                if entries.len() >= MAX_LIST_ENTRIES {
                    break;
                }
                let name = item.file_name().to_string_lossy().to_string();
                if let Some(filter) = filter.as_deref() {
                    if !name.contains(filter) {
                        continue;
                    }
                }
                let path = item.path();
                let Ok(meta) = std::fs::symlink_metadata(&path) else {
                    continue;
                };
                if meta.file_type().is_symlink() {
                    continue;
                }
                let is_dir = meta.is_dir();
                let size = if is_dir {
                    fsops::directory_size(&path, 20)
                } else {
                    meta.len()
                };
                let extension = if is_dir {
                    None
                } else {
                    Path::new(&name)
                        .extension()
                        .map(|e| e.to_string_lossy().to_string())
                };
                let category = extension.as_deref().and_then(|ext| state.category_for(ext));
                entries.push(Entry {
                    name,
                    kind: if is_dir { "directory" } else { "file" }.to_string(),
                    extension,
                    category,
                    size,
                });
            }
            serde_json::to_value(entries).map_err(|e| ApiError::internal(e.to_string()))
        }
    })
    .await
    .map_err(|e| ApiError::internal(format!("listing task failed: {e}")))??;
    Ok(Json(payload))
}

/// Reads one text file from the website folder.
async fn read_file(
    State(state): State<SharedState>,
    Query(query): Query<HashMap<String, String>>,
) -> ApiResult<axum::response::Response> {
    let id = query_id(&query)?;
    let relative = relative_path(query.get("path"));
    let base = state.docker.website_dir(&id);
    let path = fsops::resolve_in_base(&base, &relative, true)?;
    let bytes = tokio::task::spawn_blocking({
        let portable = state.cfg.compat.portable();
        move || -> std::io::Result<Vec<u8>> {
            use std::io::Read;
            let mut file = fsops::open_read(&path, portable)?;
            let mut buffer = Vec::new();
            file.read_to_end(&mut buffer)?;
            Ok(buffer)
        }
    })
    .await
    .map_err(|e| ApiError::internal(format!("read task failed: {e}")))?
    .map_err(|_| ApiError::not_found("File content could not be read or is not a text file."))?;

    use axum::response::IntoResponse;
    Ok((
        [(
            axum::http::header::CONTENT_TYPE,
            "text/plain; charset=utf-8",
        )],
        String::from_utf8_lossy(&bytes).to_string(),
    )
        .into_response())
}

/// Downloads one file from the website folder.
async fn download_file(
    State(state): State<SharedState>,
    Query(query): Query<HashMap<String, String>>,
) -> ApiResult<axum::response::Response> {
    let id = query_id(&query)?;
    let relative = relative_path(query.get("path"));
    let base = state.docker.website_dir(&id);
    let path = fsops::resolve_in_base(&base, &relative, true)?;
    if path.is_dir() {
        return Err(ApiError::bad("Path is a directory."));
    }
    crate::routes::instances::file_response(&path, "application/octet-stream").await
}

/// Creates a folder inside the website folder.
async fn mkdir_file(
    State(state): State<SharedState>,
    Json(body): Json<Value>,
) -> ApiResult<Json<Value>> {
    let id = require_id(&body)?;
    let relative = body_string_value(&body, "path").unwrap_or_default();
    let components = fsops::safe_components(&relative)?;
    if components.is_empty() {
        return Err(ApiError::bad("A folder path is required."));
    }
    let base = state.docker.website_dir(&id);
    let path = fsops::resolve_in_base(&base, &relative, false)?;
    std::fs::create_dir_all(&path)
        .map_err(|e| ApiError::internal(format!("mkdir failed: {e}")))?;
    Ok(Json(json!({ "message": "Directory created.", "path": relative })))
}

fn body_string_value(body: &Value, key: &str) -> Option<String> {
    body.get(key).and_then(|v| v.as_str()).map(|s| s.to_string())
}

/// Renames a file or folder inside the website folder.
async fn rename_file(
    State(state): State<SharedState>,
    Json(body): Json<Value>,
) -> ApiResult<Json<Value>> {
    let id = require_id(&body)?;
    let old_relative = body_string_value(&body, "path").unwrap_or_default();
    let new_relative = match body_string_value(&body, "newPath") {
        Some(value) if !value.trim().is_empty() => value,
        _ => {
            let name = body_string_value(&body, "newName")
                .ok_or_else(|| ApiError::bad("New path is required."))?;
            let components = fsops::safe_components(&old_relative)?;
            let parent = if components.len() > 1 {
                components[..components.len() - 1].join("/")
            } else {
                String::new()
            };
            if parent.is_empty() {
                name
            } else {
                format!("{parent}/{name}")
            }
        }
    };
    let base = state.docker.website_dir(&id);
    let old_path = fsops::resolve_in_base(&base, &old_relative, true)?;
    let new_path = fsops::resolve_in_base(&base, &new_relative, false)?;
    if new_path.exists() {
        let message = if new_path.is_dir() { "Folder already exists" } else { "File already exists" };
        return Err(ApiError::bad(message));
    }
    if let Some(parent) = new_path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    std::fs::rename(&old_path, &new_path)?;
    Ok(Json(json!({ "message": "File successfully renamed." })))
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
