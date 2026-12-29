//! HTTP and WebSocket API for files and the console. Browsers reach it directly or through the panel;
//! both present the same signed, short-lived token, and permissions are checked here either way.

use crate::app::App;
use crate::console::Event;
use crate::files;
use crate::identity::{Claims, random_id};
use crate::server::Server;
use axum::body::Body;
use axum::extract::ws::{CloseFrame, Message, WebSocket, WebSocketUpgrade};
use axum::extract::{Path, Query, Request, State};
use axum::http::{HeaderMap, HeaderValue, Method, StatusCode, header};
use axum::response::{IntoResponse, Response};
use axum::routing::{any, get, patch, post};
use axum::{Extension, Json, Router};
use futures_util::{SinkExt, StreamExt};
use serde::Deserialize;
use serde_json::{Value, json};
use std::collections::HashMap;
use std::io::{self, Read, Write};
use std::net::IpAddr;
use std::sync::Arc;
use std::time::Duration;
use tokio::io::{AsyncRead, AsyncWrite};

pub struct ApiErr(StatusCode, String, Value);
impl ApiErr {
    pub fn new(s: u16, code: &str) -> Self {
        Self(StatusCode::from_u16(s).unwrap_or(StatusCode::INTERNAL_SERVER_ERROR), code.into(), json!({}))
    }
}
impl IntoResponse for ApiErr {
    fn into_response(self) -> Response {
        let body = json!({ "type": format!("urn:airlink:error:{}", self.1), "title": self.1.replace('_', " "), "status": self.0.as_u16(), "code": self.1, "params": self.2 });
        (self.0, [(header::CONTENT_TYPE, "application/problem+json")], body.to_string()).into_response()
    }
}
pub fn io_code(e: &io::Error) -> (u16, &'static str) {
    use io::ErrorKind as K;
    match e.kind() {
        K::NotFound => (404, "file_not_found"),
        K::PermissionDenied => (403, "path_not_allowed"),
        K::AlreadyExists => (409, "already_exists"),
        K::DirectoryNotEmpty => (409, "folder_not_empty"),
        K::IsADirectory => (400, "is_a_folder"),
        K::NotADirectory => (400, "not_a_folder"),
        K::FileTooLarge => (413, "file_too_large"),
        K::StorageFull | K::QuotaExceeded => (507, "disk_full"),
        K::InvalidInput => (400, "invalid_path"),
        K::InvalidData => (422, "invalid_archive"),
        K::Unsupported => (415, "unsupported_format"),
        K::Interrupted => (499, "cancelled"),
        _ => (500, "file_error"),
    }
}
impl From<io::Error> for ApiErr {
    fn from(e: io::Error) -> Self {
        let (s, c) = io_code(&e);
        if s == 500 {
            tracing::warn!("file error: {e}");
        }
        Self::new(s, c)
    }
}
type Res<T = Response> = Result<T, ApiErr>;

/// Where a request came from. Forwarded addresses count only when the panel or a local proxy sent them.
#[derive(Clone, Copy)]
struct Peer {
    ip: Option<IpAddr>,
    trusted: bool,
}
struct Ctx {
    app: Arc<App>,
    server: Arc<Server>,
    claims: Claims,
    ip: String,
}
impl Ctx {
    fn audit(&self, action: &str, detail: Value) {
        self.app.audit(&self.server.id, &self.claims.sub, &self.ip, action, detail);
    }
    /// Runs file work away from the async threads.
    async fn run<T: Send + 'static>(
        self: &Arc<Self>,
        f: impl FnOnce(&Ctx) -> io::Result<T> + Send + 'static,
    ) -> Res<T> {
        let c = self.clone();
        Ok(tokio::task::spawn_blocking(move || f(&c)).await.map_err(|_| ApiErr::new(500, "internal"))??)
    }
}
type Q = Query<HashMap<String, String>>;
fn token(h: &HeaderMap, q: &HashMap<String, String>) -> Option<String> {
    if let Some(t) =
        h.get(header::AUTHORIZATION).and_then(|v| v.to_str().ok()).and_then(|v| v.strip_prefix("Bearer "))
    {
        return Some(t.into());
    }
    // Browsers cannot set headers for sockets and downloads.
    if let Some(p) = h.get(header::SEC_WEBSOCKET_PROTOCOL).and_then(|v| v.to_str().ok()) {
        return p.split(',').map(str::trim).find(|p| p.matches('.').count() == 2).map(Into::into);
    }
    q.get("token").cloned()
}
fn guard(
    app: &Arc<App>,
    peer: Peer,
    h: &HeaderMap,
    q: &HashMap<String, String>,
    id: &str,
    perm: &str,
) -> Res<Arc<Ctx>> {
    let claims = token(h, q).and_then(|t| app.verify(&t)).ok_or_else(|| ApiErr::new(401, "invalid_token"))?;
    if claims.srv != id || !claims.can(perm) {
        return Err(ApiErr(StatusCode::FORBIDDEN, "forbidden".into(), json!({ "permission": perm })));
    }
    let server = app.server(id).ok_or_else(|| ApiErr::new(404, "server_not_found"))?;
    let forwarded = if peer.trusted {
        h.get("x-forwarded-for")
            .and_then(|v| v.to_str().ok())
            .and_then(|v| v.split(',').next_back())
            .map(|s| s.trim().to_owned())
    } else {
        None
    };
    Ok(Arc::new(Ctx {
        app: app.clone(),
        server,
        claims,
        ip: forwarded.or_else(|| peer.ip.map(|i| i.to_string())).unwrap_or_default(),
    }))
}
fn need<'a>(q: &'a HashMap<String, String>, k: &str) -> Res<&'a str> {
    q.get(k)
        .map(String::as_str)
        .ok_or_else(|| ApiErr(StatusCode::BAD_REQUEST, "missing_parameter".into(), json!({ "name": k })))
}
type S = State<Arc<App>>;
type P = Path<String>;
type E = Extension<Peer>;

macro_rules! ctx {
    ($a:ident, $e:ident, $h:ident, $q:ident, $id:ident, $p:literal) => {
        guard(&$a.0, $e.0, &$h, &$q.0, &$id.0, $p)?
    };
}

async fn list(a: S, e: E, h: HeaderMap, q: Q, id: P) -> Res {
    let c = ctx!(a, e, h, q, id, "server.files.read");
    let p = q.get("path").cloned().unwrap_or_default();
    let v = c
        .run(move |c| {
            Ok(c.server
                .files
                .list(&p)?
                .iter()
                .map(|e| {
                    let mut v = files::entry(e);
                    if c.server.denied(&files::join(&p, &e.name)) {
                        v["protected"] = true.into();
                    }
                    v
                })
                .collect::<Vec<_>>())
        })
        .await?;
    let l = c.server.spec().limits.clone().unwrap_or_default();
    Ok(Json(json!({ "entries": v, "disk": { "used": c.server.disk.load(std::sync::atomic::Ordering::Relaxed), "limit": l.disk_bytes } })).into_response())
}
async fn read(a: S, e: E, h: HeaderMap, q: Q, id: P) -> Res {
    let c = ctx!(a, e, h, q, id, "server.files.read");
    let p = need(&q, "path")?.to_owned();
    let (b, e) = c
        .run(move |c| {
            files::denied(&c.server, &p)?;
            let b = c.server.files.read_limited(&p, files::EDIT_MAX)?;
            Ok((b, c.server.files.stat(&p)?))
        })
        .await?;
    Ok(([(header::CONTENT_TYPE, "text/plain; charset=utf-8".to_owned()), (header::ETAG, e.etag())], b)
        .into_response())
}
async fn write(a: S, e: E, h: HeaderMap, q: Q, id: P, body: Body) -> Res {
    let c = ctx!(a, e, h, q, id, "server.files.write");
    let p = need(&q, "path")?.to_owned();
    let data = axum::body::to_bytes(body, files::EDIT_MAX as usize)
        .await
        .map_err(|_| ApiErr::new(413, "file_too_large"))?;
    let want = h.get(header::IF_MATCH).and_then(|v| v.to_str().ok()).map(str::to_owned);
    let create = h.get(header::IF_NONE_MATCH).is_some_and(|v| v == "*");
    let (p2, n) = (p.clone(), data.len());
    let e = c
        .run(move |c| {
            let now = c.server.files.stat(&p2);
            if create && now.is_ok() {
                return Err(io::ErrorKind::AlreadyExists.into());
            }
            if let Some(w) = want
                && !now.is_ok_and(|e| e.etag() == w)
            {
                return Err(io::Error::from(io::ErrorKind::ResourceBusy));
            }
            files::save(&c.app, &c.server, &p2, &data, &c.claims.sub)
        })
        .await
        .map_err(|e| if e.1 == "file_error" { ApiErr::new(412, "file_changed") } else { e })?;
    c.audit("files.write", json!({ "path": p, "size": n }));
    Ok(([(header::ETAG, e.etag())], Json(files::entry(&e))).into_response())
}
async fn stat(a: S, e: E, h: HeaderMap, q: Q, id: P) -> Res {
    let c = ctx!(a, e, h, q, id, "server.files.read");
    let p = need(&q, "path")?.to_owned();
    Ok(Json(c.run(move |c| Ok(files::entry(&c.server.files.stat(&p)?))).await?).into_response())
}
async fn size(a: S, e: E, h: HeaderMap, q: Q, id: P) -> Res {
    let c = ctx!(a, e, h, q, id, "server.files.read");
    let p = q.get("path").cloned().unwrap_or_default();
    let (b, n) = c.run(move |c| c.server.files.usage(&p, &())).await?;
    Ok(Json(json!({ "bytes": b, "entries": n })).into_response())
}
async fn peek(a: S, e: E, h: HeaderMap, q: Q, id: P) -> Res {
    let c = ctx!(a, e, h, q, id, "server.files.read");
    let p = need(&q, "path")?.to_owned();
    Ok(Json(
        c.run(move |c| {
            files::denied(&c.server, &p)?;
            files::peek(&c.server, &p)
        })
        .await?,
    )
    .into_response())
}
async fn search(a: S, e: E, h: HeaderMap, q: Q, id: P) -> Res {
    let c = ctx!(a, e, h, q, id, "server.files.read");
    let (query, root, content) = (
        need(&q, "q")?.to_owned(),
        q.get("root").cloned().unwrap_or_default(),
        q.get("content").is_some_and(|v| v == "true"),
    );
    if query.is_empty() || query.len() > 200 {
        return Err(ApiErr::new(422, "invalid_query"));
    }
    Ok(Json(c.run(move |c| files::search(&c.server, &root, &query, content, 300)).await?).into_response())
}
fn attachment(name: &str, inline: bool) -> HeaderValue {
    let ascii: String = name
        .chars()
        .map(|c| if c.is_ascii_graphic() && !"\"\\".contains(c) || c == ' ' { c } else { '_' })
        .collect();
    let enc: String = name
        .bytes()
        .map(|b| {
            if b.is_ascii_alphanumeric() || b"-._".contains(&b) {
                (b as char).to_string()
            } else {
                format!("%{b:02X}")
            }
        })
        .collect();
    HeaderValue::from_str(&format!(
        "{}; filename=\"{ascii}\"; filename*=UTF-8''{enc}",
        if inline { "inline" } else { "attachment" }
    ))
    .unwrap_or(HeaderValue::from_static("attachment"))
}
/// Only types that cannot run scripts are ever shown inline.
fn media(name: &str) -> Option<&'static str> {
    Some(match name.rsplit_once('.')?.1.to_lowercase().as_str() {
        "png" => "image/png",
        "jpg" | "jpeg" => "image/jpeg",
        "gif" => "image/gif",
        "webp" => "image/webp",
        "avif" => "image/avif",
        "ico" => "image/x-icon",
        "bmp" => "image/bmp",
        "mp3" => "audio/mpeg",
        "ogg" | "oga" => "audio/ogg",
        "wav" => "audio/wav",
        "flac" => "audio/flac",
        "m4a" => "audio/mp4",
        "mp4" => "video/mp4",
        "webm" => "video/webm",
        _ => return None,
    })
}
fn stream<F: FnOnce(files::ChannelWriter) -> io::Result<()> + Send + 'static>(f: F) -> Body {
    let (tx, mut rx) = tokio::sync::mpsc::channel(16);
    let end = tx.clone();
    tokio::task::spawn_blocking(move || {
        if let Err(e) = f(files::ChannelWriter(tx)) {
            let _ = end.blocking_send(Err(e));
        }
    });
    Body::from_stream(futures_util::stream::poll_fn(move |cx| rx.poll_recv(cx)))
}
async fn download(a: S, e: E, h: HeaderMap, q: Q, id: P) -> Res {
    let c = ctx!(a, e, h, q, id, "server.files.read");
    let inline = q.contains_key("inline");
    if let Some(p) = q.get("path") {
        let (p, p2) = (p.clone(), p.clone());
        let name = p.rsplit('/').next().unwrap_or("download").to_owned();
        let (f, e) = c
            .run(move |c| {
                files::denied(&c.server, &p2)?;
                let f = c.server.files.read(&p2)?;
                let m = f.metadata()?;
                Ok((f, m))
            })
            .await?;
        let len = e.len();
        let range = h.get(header::RANGE).and_then(|v| v.to_str().ok()).and_then(|r| {
            let (a, b) = r.strip_prefix("bytes=")?.split_once('-')?;
            if a.is_empty() {
                let n: u64 = b.parse().ok()?;
                return Some((len.saturating_sub(n), len.checked_sub(1)?));
            }
            let a: u64 = a.parse().ok()?;
            let b = b.parse().unwrap_or(u64::MAX).min(len.checked_sub(1)?);
            (a <= b).then_some((a, b))
        });
        let (from, n) = range.map_or((0, len), |(a, b)| (a, b - a + 1));
        // The panel reads config files itself. That is not activity of a person.
        if !inline && from == 0 && !c.claims.sub.is_empty() {
            c.audit("files.download", json!({ "path": p }));
        }
        let kind = media(&name).filter(|_| inline);
        let mut r = Response::new(stream(move |mut w| {
            let mut f = f;
            files::seek(&mut f, from)?;
            let mut f = f.take(n);
            let mut b = vec![0; 256 << 10];
            loop {
                let n = f.read(&mut b)?;
                if n == 0 {
                    return Ok(());
                }
                w.write_all(&b[..n])?;
            }
        }));
        let hm = r.headers_mut();
        hm.insert(header::CONTENT_LENGTH, n.into());
        hm.insert(header::ACCEPT_RANGES, HeaderValue::from_static("bytes"));
        hm.insert(header::CONTENT_TYPE, HeaderValue::from_static(kind.unwrap_or("application/octet-stream")));
        hm.insert(header::CONTENT_DISPOSITION, attachment(&name, kind.is_some()));
        if range.is_some() {
            hm.insert(
                header::CONTENT_RANGE,
                HeaderValue::from_str(&format!("bytes {from}-{}/{len}", from + n - 1))
                    .map_err(|_| ApiErr::new(500, "internal"))?,
            );
            *r.status_mut() = StatusCode::PARTIAL_CONTENT;
        }
        return Ok(r);
    }
    let root = q.get("root").cloned().unwrap_or_default();
    let paths: Vec<String> = serde_json::from_str(q.get("paths").map_or("[]", |p| p))
        .map_err(|_| ApiErr::new(422, "invalid_paths"))?;
    let (r2, p2) = (root.clone(), paths.clone());
    c.run(move |c| {
        for p in &p2 {
            c.server.files.stat(&files::join(&r2, p))?;
        }
        Ok(())
    })
    .await?;
    let name = if let [p] = &paths[..] {
        p.rsplit('/').next().unwrap_or("files").to_owned()
    } else {
        root.rsplit('/').find(|p| !p.is_empty()).unwrap_or("files").to_owned()
    };
    c.audit("files.download", json!({ "root": root, "paths": paths }));
    let s = c.server.clone();
    let body = stream(move |w| files::pack(&s, &root, &paths, "zip", w, &(), &mut |_| {}));
    Ok((
        [
            (header::CONTENT_TYPE, HeaderValue::from_static("application/zip")),
            (header::CONTENT_DISPOSITION, attachment(&format!("{name}.zip"), false)),
        ],
        body,
    )
        .into_response())
}
#[derive(Deserialize)]
struct PathBody {
    path: String,
}
async fn mkdir(a: S, e: E, h: HeaderMap, q: Q, id: P, Json(b): Json<PathBody>) -> Res {
    let c = ctx!(a, e, h, q, id, "server.files.write");
    let p = b.path.clone();
    c.run(move |c| {
        files::denied(&c.server, &p)?;
        if c.server.files.exists(&p) {
            return Err(io::ErrorKind::AlreadyExists.into());
        }
        c.server.files.mkdirs(&p)
    })
    .await?;
    c.audit("files.mkdir", json!({ "path": b.path }));
    Ok(StatusCode::NO_CONTENT.into_response())
}
#[derive(Deserialize)]
struct Item {
    from: String,
    to: String,
}
#[derive(Deserialize)]
struct MoveBody {
    #[serde(default)]
    root: String,
    items: Vec<Item>,
    #[serde(default)]
    overwrite: bool,
}
async fn rename(a: S, e: E, h: HeaderMap, q: Q, id: P, Json(b): Json<MoveBody>) -> Res {
    let c = ctx!(a, e, h, q, id, "server.files.write");
    let detail = json!({ "root": b.root, "items": b.items.iter().take(20).map(|i| json!([i.from, i.to])).collect::<Vec<_>>() });
    c.run(move |c| {
        for i in &b.items {
            let (f, t) = (files::join(&b.root, &i.from), files::join(&b.root, &i.to));
            files::denied(&c.server, &f)?;
            files::denied(&c.server, &t)?;
            if let Some((d, _)) = t.rsplit_once('/') {
                c.server.files.mkdirs(d)?;
            }
            c.server.files.rename(&f, &t, b.overwrite)?;
        }
        Ok(())
    })
    .await?;
    c.audit("files.move", detail);
    Ok(StatusCode::NO_CONTENT.into_response())
}
#[derive(Deserialize)]
struct Chmod {
    path: String,
    mode: String,
}
#[derive(Deserialize)]
struct ChmodBody {
    #[serde(default)]
    root: String,
    items: Vec<Chmod>,
}
async fn chmod(a: S, e: E, h: HeaderMap, q: Q, id: P, Json(b): Json<ChmodBody>) -> Res {
    let c = ctx!(a, e, h, q, id, "server.files.write");
    let detail = json!({ "root": b.root, "items": b.items.iter().take(20).map(|i| json!([i.path, i.mode])).collect::<Vec<_>>() });
    let modes = b
        .items
        .iter()
        .map(|i| u32::from_str_radix(&i.mode, 8).ok().filter(|m| *m <= 0o777))
        .collect::<Option<Vec<_>>>()
        .ok_or_else(|| ApiErr::new(422, "invalid_mode"))?;
    c.run(move |c| {
        for (i, m) in b.items.iter().zip(modes) {
            let p = files::join(&b.root, &i.path);
            files::denied(&c.server, &p)?;
            c.server.files.chmod(&p, m)?;
        }
        Ok(())
    })
    .await?;
    c.audit("files.chmod", detail);
    Ok(StatusCode::NO_CONTENT.into_response())
}
#[derive(Deserialize)]
struct DeleteBody {
    #[serde(default)]
    root: String,
    paths: Vec<String>,
    #[serde(default)]
    permanent: bool,
}
async fn delete(a: S, e: E, h: HeaderMap, q: Q, id: P, Json(b): Json<DeleteBody>) -> Res {
    let c = ctx!(a, e, h, q, id, "server.files.delete");
    let detail = json!({ "root": b.root, "paths": b.paths.iter().take(20).collect::<Vec<_>>(), "count": b.paths.len(), "permanent": b.permanent });
    let before = c.app.store.trash(&c.server.id).unwrap_or_default().first().map(|t| t.id.clone());
    c.run(move |c| {
        for p in &b.paths {
            files::delete(
                &c.app,
                &c.server,
                &files::join(&b.root, p),
                b.permanent,
                &c.claims.sub,
                &(),
                &mut || {},
            )?;
        }
        Ok(())
    })
    .await?;
    c.audit("files.delete", detail);
    // The ids let the interface offer an undo.
    let ids: Vec<_> = c
        .app
        .store
        .trash(&c.server.id)
        .unwrap_or_default()
        .into_iter()
        .map(|t| t.id)
        .take_while(|i| Some(i) != before.as_ref())
        .collect();
    Ok(Json(json!({ "trash": ids })).into_response())
}
async fn trash(a: S, e: E, h: HeaderMap, q: Q, id: P) -> Res {
    let c = ctx!(a, e, h, q, id, "server.files.read");
    let hours = c.app.settings.read().unwrap_or_else(|e| e.into_inner()).trash_retention_hours;
    Ok(Json(json!({ "items": c.app.store.trash(&c.server.id).unwrap_or_default(), "retentionHours": hours }))
        .into_response())
}
#[derive(Deserialize)]
struct Ids {
    #[serde(default)]
    ids: Option<Vec<String>>,
}
async fn untrash(a: S, e: E, h: HeaderMap, q: Q, id: P, Json(b): Json<Ids>) -> Res {
    let c = ctx!(a, e, h, q, id, "server.files.write");
    let paths = c
        .run(move |c| {
            b.ids
                .unwrap_or_default()
                .iter()
                .map(|i| files::restore(&c.app, &c.server, i))
                .collect::<io::Result<Vec<_>>>()
        })
        .await?;
    c.audit("files.restore", json!({ "paths": paths }));
    Ok(Json(json!({ "paths": paths })).into_response())
}
async fn empty(a: S, e: E, h: HeaderMap, q: Q, id: P, Json(b): Json<Ids>) -> Res {
    let c = ctx!(a, e, h, q, id, "server.files.delete");
    c.audit("files.trash.empty", json!({ "ids": b.ids }));
    c.run(move |c| files::empty_trash(&c.app, &c.server, b.ids.as_deref())).await?;
    Ok(StatusCode::NO_CONTENT.into_response())
}
async fn versions(a: S, e: E, h: HeaderMap, q: Q, id: P) -> Res {
    let c = ctx!(a, e, h, q, id, "server.files.read");
    let p = airlink_fs::components(need(&q, "path")?)?.join("/");
    files::denied(&c.server, &p)?;
    Ok(Json(c.app.store.versions(&c.server.id, &p).unwrap_or_default()).into_response())
}
async fn version(a: S, e: E, h: HeaderMap, q: Q, id: P) -> Res {
    let c = ctx!(a, e, h, q, id, "server.files.read");
    let v = need(&q, "id")?.to_owned();
    let p = c
        .app
        .store
        .version_path(&c.server.id, &v)
        .ok()
        .flatten()
        .ok_or_else(|| ApiErr::new(404, "file_not_found"))?;
    files::denied(&c.server, &p)?;
    Ok((
        [(header::CONTENT_TYPE, "text/plain; charset=utf-8")],
        c.run(move |c| c.server.versions.read_limited(&v, files::EDIT_MAX)).await?,
    )
        .into_response())
}

#[derive(Deserialize, serde::Serialize)]
struct Upload {
    path: String,
    size: u64,
    #[serde(default)]
    overwrite: bool,
    #[serde(default)]
    fingerprint: String,
}
const PART: u64 = 16 << 20;
/// Starts an upload, or returns the existing one with the same path, size and fingerprint.
async fn upload(a: S, e: E, h: HeaderMap, q: Q, id: P, Json(b): Json<Upload>) -> Res {
    use sha2::{Digest, Sha256};
    let c = ctx!(a, e, h, q, id, "server.files.write");
    let (id, offset) = c
        .run(move |c| {
            let s = &c.server;
            files::denied(s, &b.path)?;
            if airlink_fs::components(&b.path)?.is_empty() {
                return Err(io::ErrorKind::InvalidInput.into());
            }
            let id = hex::encode(
                &Sha256::digest(format!("{}\0{}\0{}\0{}", c.claims.sub, b.path, b.size, b.fingerprint))[..16],
            );
            if let Ok(e) = s.uploads.stat(&id) {
                return Ok((id, e.size));
            }
            if !b.overwrite && s.files.exists(&b.path) {
                return Err(io::ErrorKind::AlreadyExists.into());
            }
            files::room(s, b.size)?;
            s.uploads.write(&format!("{id}.json"), &serde_json::to_vec(&b)?)?;
            s.uploads.write(&id, b"")?;
            if b.size == 0 {
                finish(c, &id, &b)?;
            }
            Ok((id, 0))
        })
        .await?;
    Ok(Json(json!({ "id": id, "offset": offset, "chunkSize": PART })).into_response())
}
fn finish(c: &Ctx, id: &str, b: &Upload) -> io::Result<()> {
    let s = &c.server;
    if let Some((d, _)) = b.path.rsplit_once('/') {
        s.files.mkdirs(d)?;
    }
    let r = s.uploads.rename_to(id, &s.files, &b.path, b.overwrite);
    let _ = s.uploads.remove(&format!("{id}.json"), &(), &mut || {});
    if r.is_err() {
        let _ = s.uploads.remove(id, &(), &mut || {});
    }
    r?;
    files::used(s, b.size);
    c.audit("files.upload", json!({ "path": b.path, "size": b.size }));
    Ok(())
}
fn upload_id(id: &str) -> Res<()> {
    if id.len() == 32 && id.bytes().all(|b| b.is_ascii_hexdigit()) {
        Ok(())
    } else {
        Err(ApiErr::new(404, "upload_not_found"))
    }
}
async fn upload_part(
    a: S,
    e: E,
    h: HeaderMap,
    q: Q,
    Path((id, up)): Path<(String, String)>,
    body: Body,
) -> Res {
    let c = guard(&a, e.0, &h, &q, &id, "server.files.write")?;
    upload_id(&up)?;
    let (u2, at) = (
        up.clone(),
        h.get("upload-offset")
            .and_then(|v| v.to_str().ok())
            .and_then(|v| v.parse::<u64>().ok())
            .ok_or_else(|| ApiErr::new(400, "missing_offset"))?,
    );
    let (meta, mut f) = c
        .run(move |c| {
            let m: Upload =
                serde_json::from_slice(&c.server.uploads.read_limited(&format!("{u2}.json"), 64 << 10)?)?;
            // This folder is never visible to the server's container, so its path is safe to use.
            let f = std::fs::OpenOptions::new().append(true).open(c.server.dir.join("uploads").join(&u2))?;
            if f.metadata()?.len() != at {
                return Err(io::ErrorKind::ResourceBusy.into());
            }
            Ok((m, f))
        })
        .await
        .map_err(|e| {
            if e.1 == "file_not_found" {
                ApiErr::new(404, "upload_not_found")
            } else {
                ApiErr::new(409, "offset_mismatch")
            }
        })?;
    let mut stream = body.into_data_stream();
    let mut have = at;
    while let Some(b) = stream.next().await {
        // What arrived before a dropped connection stays, so the client can continue from there.
        let Ok(b) = b else { break };
        have += b.len() as u64;
        if have > meta.size {
            return Err(ApiErr::new(413, "file_too_large"));
        }
        f = tokio::task::spawn_blocking(move || f.write_all(&b).map(|()| f))
            .await
            .map_err(|_| ApiErr::new(500, "internal"))??;
    }
    drop(f);
    let done = have == meta.size;
    if done {
        c.run(move |c| finish(c, &up, &meta)).await?;
    }
    Ok(([("upload-offset", have.to_string())], Json(json!({ "offset": have, "done": done }))).into_response())
}
async fn upload_drop(a: S, e: E, h: HeaderMap, q: Q, Path((id, up)): Path<(String, String)>) -> Res {
    let c = guard(&a, e.0, &h, &q, &id, "server.files.write")?;
    upload_id(&up)?;
    c.run(move |c| {
        let _ = c.server.uploads.remove(&format!("{up}.json"), &(), &mut || {});
        let _ = c.server.uploads.remove(&up, &(), &mut || {});
        Ok(())
    })
    .await?;
    Ok(StatusCode::NO_CONTENT.into_response())
}

async fn log(a: S, e: E, h: HeaderMap, q: Q, id: P) -> Res {
    let c = ctx!(a, e, h, q, id, "server.console.read");
    let n = q.get("lines").and_then(|n| n.parse().ok()).unwrap_or(5000usize);
    let l = c.server.console.tail(n, q.contains_key("all"));
    if q.get("format").is_some_and(|f| f == "text") {
        return Ok((
            [
                (header::CONTENT_TYPE, HeaderValue::from_static("text/plain; charset=utf-8")),
                (header::CONTENT_DISPOSITION, attachment("console.log", false)),
            ],
            l.iter().map(|l| format!("{}\n", crate::console::plain(&l.x))).collect::<String>(),
        )
            .into_response());
    }
    Ok(Json(json!({ "lines": l })).into_response())
}
async fn stats(a: S, e: E, h: HeaderMap, q: Q, id: P) -> Res {
    let c = ctx!(a, e, h, q, id, "server.console.read");
    Ok(Json(crate::stats::view(&c.server)).into_response())
}
async fn processes(a: S, e: E, h: HeaderMap, q: Q, id: P) -> Res {
    let c = ctx!(a, e, h, q, id, "server.console.read");
    Ok(Json(json!({ "list": c.run(|c| Ok(crate::stats::processes(&c.server))).await? })).into_response())
}
fn vm_guard(
    a: &App,
    h: &HeaderMap,
    q: &Q,
    id: &str,
) -> Result<(crate::identity::Claims, airlink_proto::VmSpec), ApiErr> {
    let claims = token(h, q).and_then(|t| a.verify(&t)).ok_or_else(|| ApiErr::new(401, "invalid_token"))?;
    if claims.srv != id || !claims.can("vm.screen") {
        return Err(ApiErr::new(403, "forbidden"));
    }
    let vm = a.vms.get(id).ok_or_else(|| ApiErr::new(404, "vm_missing"))?;
    Ok((claims, vm))
}
/// Ends when the person loses access.
async fn vm_gone(
    revoked: &mut tokio::sync::broadcast::Receiver<(String, String)>,
    c: &crate::identity::Claims,
) {
    while let Ok((u, s)) = revoked.recv().await {
        if (u.is_empty() || u == c.sub) && (s.is_empty() || s == c.srv) {
            break;
        }
    }
}
/// The screen of a virtual machine: the bytes of its VNC socket, unchanged.
async fn vm_screen(a: S, h: HeaderMap, q: Q, id: P, up: WebSocketUpgrade) -> Res {
    let (claims, vm) = vm_guard(&a, &h, &q, &id.0)?;
    let s = crate::vm::qemu::connect(&vm, "vnc").await.map_err(|_| ApiErr::new(409, "vm_off"))?;
    let mut revoked = a.revoke.subscribe();
    Ok(up.protocols(["binary"]).on_upgrade(move |ws| async move {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let (mut tx, mut rx) = ws.split();
        let (mut r, mut w) = s.into_split();
        let down = async {
            let mut buf = vec![0u8; 64 << 10];
            while let Ok(n @ 1..) = r.read(&mut buf).await {
                if tx.send(Message::Binary(bytes::Bytes::copy_from_slice(&buf[..n]))).await.is_err() {
                    break;
                }
            }
        };
        let send = async {
            while let Some(Ok(m)) = rx.next().await {
                if let Message::Binary(b) = m
                    && w.write_all(&b).await.is_err()
                {
                    break;
                }
            }
        };
        tokio::select! { _ = down => {} _ = send => {} _ = vm_gone(&mut revoked, &claims) => {} }
    }))
}
/// The terminal of a virtual machine. The old output comes first, then a text message, then everything live.
async fn vm_console(a: S, h: HeaderMap, q: Q, id: P, up: WebSocketUpgrade) -> Res {
    let (claims, _) = vm_guard(&a, &h, &q, &id.0)?;
    let t = crate::vm::tty::get(&a, &id.0).ok_or_else(|| ApiErr::new(409, "vm_off"))?;
    let mut revoked = a.revoke.subscribe();
    Ok(up.max_message_size(64 << 10).on_upgrade(move |ws| async move {
        let (mut tx, mut rx) = ws.split();
        let down = async {
            let (old, mut new) = t.watch();
            if tx.send(Message::Binary(old)).await.is_err() || tx.send(Message::Text("live".into())).await.is_err() {
                return;
            }
            loop {
                match new.recv().await {
                    Ok(b) => {
                        if tx.send(Message::Binary(b)).await.is_err() {
                            return;
                        }
                    }
                    // Too slow for this much output: what was missed is not worth waiting for.
                    Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => {}
                    Err(_) => return,
                }
            }
        };
        let send = async {
            while let Some(Ok(m)) = rx.next().await {
                if let Message::Binary(b) = m
                    && !t.send(b).await
                {
                    break;
                }
            }
        };
        tokio::select! { _ = down => {} _ = send => {} _ = t.closed() => {} _ = vm_gone(&mut revoked, &claims) => {} }
    }))
}
async fn console(a: S, e: E, h: HeaderMap, q: Q, id: P, up: WebSocketUpgrade) -> Res {
    let c = ctx!(a, e, h, q, id, "server.console.read");
    let after = q.get("after").and_then(|n| n.parse().ok()).unwrap_or(0);
    let max = c.app.settings.read().unwrap_or_else(|e| e.into_inner()).max_sessions as usize;
    if c.server.console.viewers() >= max {
        return Err(ApiErr::new(429, "too_many_sessions"));
    }
    Ok(up
        .protocols(["airlink"])
        .max_message_size(16 << 10)
        .on_upgrade(move |ws| viewer(c, ws, after))
        .into_response())
}
async fn viewer(c: Arc<Ctx>, ws: WebSocket, after: u64) {
    let s = &c.server;
    let mut events = s.console.tx.subscribe();
    let mut revoked = c.app.revoke.subscribe();
    let (mut tx, mut rx) = ws.split();
    let msg = |v: Value| Message::Text(v.to_string().into());
    // The run id tells a client that numbering started over with a new daemon process.
    let last = s.console.since(after);
    let mut seen = last.last().map_or(after, |l| l.s);
    if tx.send(msg(json!({ "t": "hello", "run": run_id(), "state": s.state(), "stats": crate::stats::view(s), "lines": last }))).await.is_err() { return; }
    let mut claims = c.claims.clone();
    let mut until = tokio::time::Instant::now() + Duration::from_secs(claims.ses);
    let (mut budget, mut refill) = (20u32, tokio::time::interval(Duration::from_millis(250)));
    let close = |code, why: &'static str| Message::Close(Some(CloseFrame { code, reason: why.into() }));
    let mut ping = tokio::time::interval(Duration::from_secs(25));
    loop {
        let out = tokio::select! {
            e = events.recv() => match e {
                Ok(Event::Lines(l)) => { let new: Vec<_> = l.iter().filter(|l| l.s > seen).collect(); let Some(n) = new.last() else { continue }; seen = n.s; json!({ "t": "lines", "lines": new }) }
                Ok(Event::Partial(p)) => json!({ "t": "partial", "text": &*p }),
                Ok(Event::State(st)) => json!({ "t": "state", "state": st }),
                Ok(Event::Stats(v)) => json!({ "t": "stats", "stats": &*v }),
                // A slow viewer skips ahead and gets the lines that are still in the history.
                Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => { let l = s.console.since(seen); let Some(n) = l.last() else { continue }; seen = n.s; json!({ "t": "lines", "lines": l }) }
                Err(_) => break,
            },
            _ = refill.tick() => { budget = (budget + 1).min(20); continue }
            _ = ping.tick() => { if tx.send(Message::Ping(Default::default())).await.is_err() { break; } continue }
            _ = tokio::time::sleep_until(until) => { let _ = tx.send(close(4401, "token expired")).await; break }
            r = revoked.recv() => { if let Ok((u, sv)) = r && (u.is_empty() || u == claims.sub) && (sv.is_empty() || sv == s.id) { let _ = tx.send(close(4403, "access revoked")).await; break } continue }
            m = rx.next() => {
                let Some(Ok(m)) = m else { break };
                let Message::Text(t) = m else { continue };
                let Ok(v) = serde_json::from_str::<Value>(&t) else { continue };
                match v["t"].as_str() {
                    Some("command") => {
                        let Some(line) = v["text"].as_str().filter(|l| l.len() <= 4000 && !l.contains(['\n', '\r', '\0'])) else { continue };
                        let e = if !claims.can("server.console.send") { "forbidden" } else if budget == 0 { "too_fast" } else { budget -= 1; match s.send(line).await { Ok(()) => { c.audit("console.command", json!({ "command": line })); continue } Err(e) if e.to_string().starts_with("server_offline") => "server_offline", Err(_) => "server_not_reading" } };
                        json!({ "t": "error", "code": e })
                    }
                    // A fresh token keeps the session open without reconnecting.
                    Some("auth") => match v["token"].as_str().and_then(|t| c.app.verify(t)).filter(|n| n.sub == claims.sub && n.srv == claims.srv && n.can("server.console.read")) { Some(n) => { until = tokio::time::Instant::now() + Duration::from_secs(n.ses); claims = n; continue } None => { let _ = tx.send(close(4401, "invalid token")).await; break } },
                    _ => continue,
                }
            }
        };
        if tx.send(msg(out)).await.is_err() {
            break;
        }
    }
}
/// Files for another node that takes over this server.
async fn transfer(a: S, e: E, h: HeaderMap, q: Q, id: P) -> Res {
    let c = ctx!(a, e, h, q, id, "node.transfer");
    if q.get("live").is_some_and(|v| v == "true") {
        return Ok(stream(move |w| crate::transfer::stream(&c.server.files, w)).into_response());
    }
    if c.server.is_active() {
        return Err(ApiErr::new(409, "server_running"));
    }
    let busy = c.server.reserve("transfer").map_err(|_| ApiErr::new(409, "server_busy"))?;
    if q.get("part").is_some_and(|p| p == "backups") {
        let dir = crate::storage::backups(&c.app, &c.server.id, "")
            .map_err(|_| ApiErr::new(409, "storage_missing"))?;
        std::fs::create_dir_all(&dir)?;
        let r = airlink_fs::Root::open(&dir, 0, 0)?;
        return Ok(stream(move |w| {
            let _b = busy;
            crate::transfer::stream(&r, w)
        })
        .into_response());
    }
    Ok(stream(move |w| {
        let _b = busy;
        crate::transfer::stream(&c.server.files, w)
    })
    .into_response())
}
#[derive(Deserialize)]
struct BackupQuery {
    repo: String,
    kind: String,
    password: String,
    #[serde(default)]
    snapshot: String,
    #[serde(default)]
    path: String,
}
/// Reading backups. Only the panel can sign this permission, because the request contains the repository password.
async fn backup(
    a: S,
    e: E,
    h: HeaderMap,
    q: Q,
    Path((id, op)): Path<(String, String)>,
    Json(b): Json<BackupQuery>,
) -> Res {
    let c = guard(&a.0, e.0, &h, &q.0, &id, "node.backup")?;
    let store = crate::backup::storage(
        &c.app,
        &c.server.id,
        &airlink_proto::BackupRepo { repo_id: b.repo, kind: b.kind, ..Default::default() },
    )
    .map_err(|_| ApiErr::new(422, "invalid_repository"))?;
    let fail = |f: crate::jobs::Fail| {
        tracing::warn!("backup: {}", f.message);
        ApiErr(StatusCode::UNPROCESSABLE_ENTITY, f.code, json!({ "message": f.message }))
    };
    match op.as_str() {
        "browse" => Ok(Json(
            tokio::task::spawn_blocking(move || {
                crate::backup::browse(store, &b.password, &b.snapshot, &b.path)
            })
            .await
            .map_err(|_| ApiErr::new(500, "internal"))?
            .map_err(fail)?,
        )
        .into_response()),
        "verify" => {
            let r = tokio::task::spawn_blocking(move || {
                crate::backup::verify(store, &b.password).map_err(|e| e.to_string())
            })
            .await
            .map_err(|_| ApiErr::new(500, "internal"))?;
            Ok(Json(json!({ "ok": r.is_ok(), "message": r.err() })).into_response())
        }
        "download" => Ok(stream(move |w| {
            crate::backup::export(store, &b.password, &b.snapshot, w).map_err(|f| io::Error::other(f.message))
        })
        .into_response()),
        _ => Err(ApiErr::new(404, "not_found")),
    }
}
#[derive(Deserialize)]
struct Isolate {
    id: String,
    path: String,
}
/// Moves a suspicious file out of reach of the server and its users, or back.
async fn quarantine(
    a: S,
    e: E,
    h: HeaderMap,
    q: Q,
    Path((id, op)): Path<(String, String)>,
    Json(b): Json<Isolate>,
) -> Res {
    let c = guard(&a.0, e.0, &h, &q.0, &id, "node.quarantine")?;
    if b.id.is_empty() || !b.id.bytes().all(|x| x.is_ascii_hexdigit() || x == b'-') {
        return Err(ApiErr::new(422, "invalid_id"));
    }
    let dir = c.server.dir.join("quarantine");
    std::fs::create_dir_all(&dir)?;
    std::fs::set_permissions(&dir, std::os::unix::fs::PermissionsExt::from_mode(0o700))?;
    let safe = airlink_fs::Root::open(&dir, 0, 0)?;
    match op.as_str() {
        "add" => c.server.files.rename_to(&b.path, &safe, &b.id, false)?,
        "restore" => {
            if let Some((d, _)) = b.path.rsplit_once('/') {
                c.server.files.mkdirs(d)?;
            }
            safe.rename_to(&b.id, &c.server.files, &b.path, false)?
        }
        "delete" => safe.remove(&b.id, &(), &mut || {})?,
        _ => return Err(ApiErr::new(404, "not_found")),
    }
    Ok(StatusCode::NO_CONTENT.into_response())
}
#[derive(serde::Deserialize)]
struct Inspect {
    paths: Vec<String>,
    #[serde(default)]
    entries: Vec<String>,
    #[serde(default)]
    hash: bool,
}
/// Reads small text entries and checksums of archives, so the panel can identify them without downloading them.
async fn inspect(a: S, e: E, h: HeaderMap, q: Q, id: P, Json(b): Json<Inspect>) -> Res {
    let c = ctx!(a, e, h, q, id, "server.files.read");
    let out = c
        .run(move |c| {
            Ok(b.paths
                .iter()
                .take(1000)
                .map(|p| {
                    let one = || -> io::Result<Value> {
                        use io::{Read, Seek};
                        crate::files::denied(&c.server, p)?;
                        let mut f = c.server.files.read(p)?;
                        let size = f.metadata()?.len();
                        let mut v = json!({ "path": p, "size": size, "entries": {} });
                        if b.hash {
                            use sha1::Digest;
                            let (mut x, mut y) = (sha1::Sha1::new(), sha2::Sha512::new());
                            let mut buf = vec![0; 1 << 16];
                            loop {
                                let n = f.read(&mut buf)?;
                                if n == 0 {
                                    break;
                                }
                                x.update(&buf[..n]);
                                y.update(&buf[..n]);
                            }
                            v["sha1"] = hex::encode(x.finalize()).into();
                            v["sha512"] = hex::encode(y.finalize()).into();
                            f.rewind()?;
                        }
                        if let Ok(mut z) = zip::ZipArchive::new(io::BufReader::new(f)) {
                            for n in b.entries.iter().take(20) {
                                if let Ok(x) = z.by_name(n) {
                                    let mut t = Vec::new();
                                    x.take(256 << 10).read_to_end(&mut t)?;
                                    v["entries"][n] = String::from_utf8_lossy(&t).into();
                                }
                            }
                        }
                        Ok(v)
                    };
                    one().unwrap_or_else(|_| json!({ "path": p, "error": true }))
                })
                .collect::<Vec<_>>())
        })
        .await?;
    Ok(Json(json!({ "files": out })).into_response())
}
#[derive(serde::Deserialize)]
struct Ext {
    sha256: String,
    caps: Vec<String>,
    #[serde(default)]
    input: Value,
    module: Option<String>,
}
/// Runs the sandboxed part of a plugin for one server.
async fn ext(a: S, e: E, h: HeaderMap, q: Q, Path(id): Path<String>, Json(b): Json<Ext>) -> Res {
    let c = guard(&a.0, e.0, &h, &q.0, &id, "node.ext")?;
    let m = match (c.app.modules.get(&b.sha256), b.module) {
        (Some(m), _) => m,
        (None, Some(d)) => {
            let app = c.app.clone();
            let sha = b.sha256.clone();
            tokio::task::spawn_blocking(move || {
                app.modules.add(
                    &sha,
                    &base64::Engine::decode(&base64::engine::general_purpose::STANDARD, d)
                        .map_err(|e| e.to_string())?,
                )
            })
            .await
            .map_err(|_| ApiErr::new(500, "internal"))?
            .map_err(|m| {
                ApiErr(StatusCode::UNPROCESSABLE_ENTITY, "invalid_module".into(), json!({ "message": m }))
            })?
        }
        (None, None) => return Err(ApiErr::new(409, "module_missing")),
    };
    let (app, server) = (c.app.clone(), c.server.clone());
    let r = tokio::task::spawn_blocking(move || crate::ext::run(app, server, &m, b.caps, &b.input))
        .await
        .map_err(|_| ApiErr::new(500, "internal"))?;
    Ok(Json(r.map_err(|m| ApiErr(StatusCode::BAD_GATEWAY, "module_failed".into(), json!({ "message": m })))?)
        .into_response())
}
/// The `Authorization` header that a visitor sent. The panel uses the real one for itself.
const AUTH: &str = "x-airlink-authorization";
async fn web_root(a: S, e: E, Path((id, port)): Path<(String, u16)>, q: Q, r: Request) -> Res {
    web(a, e, Path((id, port, String::new())), q, r).await
}
/// Passes a web request on to a port inside the server's own network, for live maps and similar pages.
async fn web(a: S, e: E, Path((id, port, path)): Path<(String, u16, String)>, q: Q, mut r: Request) -> Res {
    let c = guard(&a.0, e.0, r.headers(), &q.0, &id, "node.web")?;
    if !c.server.is_active() {
        return Err(ApiErr::new(503, "server_offline"));
    }
    // A WebSocket. Once the page agrees, both sides talk to each other directly.
    let upgrade = r.headers().get(header::UPGRADE).cloned();
    let client = upgrade.is_some().then(|| hyper::upgrade::on(&mut r));
    let (parts, body) = r.into_parts();
    let query = parts.uri.query().map(|q| format!("?{q}")).unwrap_or_default();
    let mut up = c.app.web.request(parts.method, format!("http://{}:{port}/{path}{query}", c.server.net.ip));
    for (k, v) in &parts.headers {
        if ![
            header::HOST,
            header::AUTHORIZATION,
            header::CONNECTION,
            header::TRANSFER_ENCODING,
            header::UPGRADE,
        ]
        .contains(k)
            && k != AUTH
        {
            up = up.header(k, v);
        }
    }
    // Pages build links from the name in the address bar, and may ask for a password of their own.
    if let Some(h) = parts.headers.get("x-forwarded-host") {
        up = up.header(header::HOST, h);
    }
    if let Some(v) = parts.headers.get(AUTH) {
        up = up.header(header::AUTHORIZATION, v);
    }
    up = match upgrade {
        Some(u) => up.header(header::CONNECTION, "upgrade").header(header::UPGRADE, u),
        None => up.body(reqwest::Body::wrap_stream(body.into_data_stream())),
    };
    let res = up.send().await.map_err(|_| ApiErr::new(502, "service_unreachable"))?;
    let switched = res.status() == StatusCode::SWITCHING_PROTOCOLS;
    let mut out = Response::builder().status(res.status());
    for (k, v) in res.headers() {
        if switched || ![header::CONNECTION, header::TRANSFER_ENCODING].contains(k) {
            out = out.header(k, v);
        }
    }
    // Tells the panel that these headers are the page's own.
    out = out.header("x-airlink-web", "1");
    if let (true, Some(client)) = (switched, client) {
        tokio::spawn(async move {
            if let (Ok(a), Ok(mut b)) = (client.await, res.upgrade().await) {
                let mut a = hyper_util::rt::TokioIo::new(a);
                let _ = tokio::io::copy_bidirectional(&mut a, &mut b).await;
            }
        });
        return out.body(Body::empty()).map_err(|_| ApiErr::new(502, "service_unreachable"));
    }
    out = out.header(
        header::CONTENT_SECURITY_POLICY,
        res.headers()
            .get(header::CONTENT_SECURITY_POLICY)
            .cloned()
            .unwrap_or(HeaderValue::from_static("frame-ancestors *")),
    );
    out.body(Body::from_stream(res.bytes_stream())).map_err(|_| ApiErr::new(502, "service_unreachable"))
}
fn run_id() -> &'static str {
    static ID: std::sync::OnceLock<String> = std::sync::OnceLock::new();
    ID.get_or_init(random_id)
}

pub fn router(app: Arc<App>) -> Router {
    let cors = HeaderValue::from_str(&app.cfg.origin()).unwrap_or(HeaderValue::from_static("null"));
    let node = app.cfg.panel.node_id.clone();
    Router::new()
        .route("/v1/vms/{id}/screen", any(vm_screen))
        .route("/v1/vms/{id}/console", any(vm_console))
        .route("/v1/ping", get(move || async move { Json(json!({ "node": node })) }))
        .nest(
            "/v1/servers/{id}",
            Router::new()
                .route("/files", get(list))
                .route("/files/content", get(read).put(write))
                .route("/files/stat", get(stat))
                .route("/files/size", get(size))
                .route("/files/archive", get(peek))
                .route("/files/search", get(search))
                .route("/files/download", get(download))
                .route("/files/mkdir", post(mkdir))
                .route("/files/move", post(rename))
                .route("/files/chmod", post(chmod))
                .route("/files/delete", post(delete))
                .route("/files/uploads", post(upload))
                .route("/files/uploads/{upload}", patch(upload_part).delete(upload_drop))
                .route("/files/trash", get(trash))
                .route("/files/trash/restore", post(untrash))
                .route("/files/trash/empty", post(empty))
                .route("/files/versions", get(versions))
                .route("/files/versions/content", get(version))
                .route("/transfer", get(transfer))
                .route("/backups/{op}", post(backup))
                .route("/quarantine/{op}", post(quarantine))
                .route("/files/inspect", post(inspect))
                .route("/ext", post(ext).layer(axum::extract::DefaultBodyLimit::max(16 << 20)))
                .route("/web/{port}/{*path}", any(web))
                .route("/web/{port}/", any(web_root))
                .route("/console", any(console))
                .route("/console/log", get(log))
                .route("/stats", get(stats))
                .route("/processes", get(processes)),
        )
        .fallback(|| async { ApiErr::new(404, "not_found") })
        .layer(axum::middleware::from_fn(move |r: Request, next: axum::middleware::Next| {
            let cors = cors.clone();
            async move {
                let mut res = if r.method() == Method::OPTIONS {
                    StatusCode::NO_CONTENT.into_response()
                } else {
                    next.run(r).await
                };
                if res.headers().contains_key("x-airlink-web") {
                    return res;
                }
                let h = res.headers_mut();
                h.insert(header::ACCESS_CONTROL_ALLOW_ORIGIN, cors);
                h.insert(header::VARY, HeaderValue::from_static("Origin"));
                h.insert(
                    header::ACCESS_CONTROL_ALLOW_HEADERS,
                    HeaderValue::from_static(
                        "authorization, content-type, if-match, if-none-match, upload-offset, range",
                    ),
                );
                h.insert(
                    header::ACCESS_CONTROL_ALLOW_METHODS,
                    HeaderValue::from_static("GET, POST, PUT, PATCH, DELETE"),
                );
                h.insert(
                    header::ACCESS_CONTROL_EXPOSE_HEADERS,
                    HeaderValue::from_static("etag, upload-offset, content-disposition"),
                );
                h.insert(header::ACCESS_CONTROL_MAX_AGE, HeaderValue::from_static("7200"));
                h.insert(header::X_CONTENT_TYPE_OPTIONS, HeaderValue::from_static("nosniff"));
                h.insert(header::CACHE_CONTROL, HeaderValue::from_static("private, no-store"));
                h.entry(header::CONTENT_SECURITY_POLICY)
                    .or_insert(HeaderValue::from_static("sandbox; default-src 'none'"));
                res
            }
        }))
        .with_state(app)
}
pub async fn serve(
    app: Arc<App>,
    io: impl AsyncRead + AsyncWrite + Unpin + Send + 'static,
    ip: Option<IpAddr>,
) {
    use tower::ServiceExt;
    let peer = Peer { ip, trusted: ip.is_none_or(|i| i.is_loopback()) };
    let r = router(app).layer(Extension(peer));
    let svc = hyper::service::service_fn(move |q: hyper::Request<hyper::body::Incoming>| {
        r.clone().oneshot(q.map(Body::new))
    });
    let _ = hyper::server::conn::http1::Builder::new()
        .timer(hyper_util::rt::TokioTimer::new())
        .header_read_timeout(if ip.is_some() { Some(Duration::from_secs(30)) } else { None })
        .serve_connection(hyper_util::rt::TokioIo::new(io), svc)
        .with_upgrades()
        .await;
}
/// Listener for direct browser connections.
pub async fn listen(app: Arc<App>) -> anyhow::Result<()> {
    let l = tokio::net::TcpListener::bind(&app.cfg.direct.listen)
        .await
        .map_err(|e| anyhow::anyhow!("cannot listen on {}: {e}", app.cfg.direct.listen))?;
    let slots = Arc::new(tokio::sync::Semaphore::new(4096));
    let mut tls: Option<(std::time::SystemTime, tokio_rustls::TlsAcceptor)> = None;
    loop {
        let Ok((s, addr)) = l.accept().await else {
            tokio::time::sleep(Duration::from_millis(100)).await;
            continue;
        };
        let Ok(slot) = slots.clone().try_acquire_owned() else { continue };
        let _ = s.set_nodelay(true);
        let acceptor = if let (Some(c), Some(k)) = (&app.cfg.direct.cert_file, &app.cfg.direct.key_file) {
            // Renewed certificates are picked up without a restart.
            let at = std::fs::metadata(c).and_then(|m| m.modified()).unwrap_or(std::time::UNIX_EPOCH);
            if tls.as_ref().is_none_or(|t| t.0 != at) {
                match certificate(c, k) {
                    Ok(a) => {
                        tls = Some((at, a));
                        app.clear_warning("tls");
                    }
                    Err(e) => app
                        .warn("tls", format!("The certificate for direct connections cannot be used: {e:#}")),
                }
            }
            match &tls {
                Some(t) => Some(t.1.clone()),
                None => continue,
            }
        } else {
            None
        };
        let app = app.clone();
        tokio::spawn(async move {
            let _slot = slot;
            match acceptor {
                Some(a) => {
                    if let Ok(Ok(s)) = tokio::time::timeout(Duration::from_secs(10), a.accept(s)).await {
                        serve(app, s, Some(addr.ip())).await;
                    }
                }
                None => serve(app, s, Some(addr.ip())).await,
            }
        });
    }
}
#[allow(deprecated)] // see link::tls
fn certificate(cert: &std::path::Path, key: &std::path::Path) -> anyhow::Result<tokio_rustls::TlsAcceptor> {
    use rustls_pki_types::{CertificateDer, PrivateKeyDer, pem::PemObject};
    let certs = CertificateDer::pem_file_iter(cert)?.collect::<Result<Vec<_>, _>>()?;
    let key = PrivateKeyDer::from_pem_file(key)?;
    Ok(tokio_rustls::TlsAcceptor::from(Arc::new(
        rustls::ServerConfig::builder().with_no_client_auth().with_single_cert(certs, key)?,
    )))
}
