//! Request security pipeline, ported 1:1 from the Node daemon:
//!
//!   IP allowlist -> basic auth -> HMAC signature -> rate limit -> media type
//!
//! Every check is constant-time where it involves a secret and every request is
//! verified before it reaches a handler.

use std::net::{IpAddr, SocketAddr};
use std::time::{Duration, Instant};

use axum::body::Body;
use axum::extract::{ConnectInfo, Request, State};
use axum::http::{HeaderValue, Method, StatusCode};
use axum::middleware::Next;
use axum::response::{IntoResponse, Response};
use axum::Json;
use base64::Engine;
use hmac::{Hmac, Mac};
use serde_json::json;
use sha2::Sha256;

use crate::state::SharedState;
use crate::{log_debug, log_warn};

type HmacSha256 = Hmac<Sha256>;

const SIGNATURE_WINDOW_SECONDS: i64 = 30;

fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    let mut diff = 0u8;
    for (x, y) in a.iter().zip(b.iter()) {
        diff |= x ^ y;
    }
    diff == 0
}

fn canonical_ip(ip: IpAddr) -> IpAddr {
    match ip {
        IpAddr::V6(v6) => match v6.to_ipv4_mapped() {
            Some(v4) => IpAddr::V4(v4),
            None => IpAddr::V6(v6),
        },
        other => other,
    }
}

fn reject(status: StatusCode, message: &str) -> Response {
    (status, Json(json!({ "error": message }))).into_response()
}

fn sign(key: &str, method: &str, path: &str, body: &str, timestamp: i64) -> Option<Vec<u8>> {
    let mut mac = HmacSha256::new_from_slice(key.as_bytes()).ok()?;
    mac.update(format!("{timestamp}:{}:{path}:{body}", method.to_uppercase()).as_bytes());
    Some(mac.finalize().into_bytes().to_vec())
}

fn body_candidates(bytes: &[u8]) -> Vec<String> {
    if bytes.is_empty() {
        return vec![String::new()];
    }
    let raw = String::from_utf8_lossy(bytes).to_string();
    let mut candidates = vec![raw.clone()];
    // The panel signs `JSON.stringify(body)` before axios serialises it, so the
    // compact re-serialisation of the parsed body is the canonical form.
    if let Ok(value) = serde_json::from_str::<serde_json::Value>(&raw) {
        if let Ok(compact) = serde_json::to_string(&value) {
            if compact != raw {
                candidates.push(compact);
            }
        }
    }
    candidates
}

pub async fn guard(
    State(state): State<SharedState>,
    ConnectInfo(addr): ConnectInfo<SocketAddr>,
    req: Request,
    next: Next,
) -> Response {
    let ip = canonical_ip(addr.ip());
    let cfg = &state.cfg;

    // 1. IP allowlist (only enforced when ALLOWED_IPS is configured).
    if !cfg.allowed_ips.is_empty() && !cfg.allowed_ips.iter().any(|a| *a == ip) {
        log_warn!("Blocked connection from {ip} - not in ALLOWED_IPS");
        return reject(StatusCode::FORBIDDEN, "Access denied");
    }

    // 2. Basic auth: username `Airlink`, password = node key.
    let auth_ok = req
        .headers()
        .get(axum::http::header::AUTHORIZATION)
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.strip_prefix("Basic "))
        .and_then(|encoded| {
            base64::engine::general_purpose::STANDARD
                .decode(encoded.trim())
                .ok()
        })
        .map(|decoded| {
            let text = String::from_utf8_lossy(&decoded);
            match text.split_once(':') {
                Some((user, pass)) => {
                    let user_ok = user == "Airlink" || user.eq_ignore_ascii_case("airlink");
                    user_ok && constant_time_eq(pass.as_bytes(), cfg.key.as_bytes())
                }
                None => false,
            }
        })
        .unwrap_or(false);

    if !auth_ok {
        if cfg.debug {
            log_debug!("Rejected request: missing or invalid basic auth from {ip}");
        }
        let mut response = reject(StatusCode::UNAUTHORIZED, "Unauthorized");
        response.headers_mut().insert(
            axum::http::header::WWW_AUTHENTICATE,
            HeaderValue::from_static("Basic realm=\"airlinkd\""),
        );
        return response;
    }

    // 3. HMAC request signing (permissive unless REQUIRE_HMAC=true).
    let (parts, body) = req.into_parts();
    let method = parts.method.clone();
    let path = parts.uri.path().to_string();

    let ts_header = parts
        .headers
        .get("x-airlink-timestamp")
        .and_then(|v| v.to_str().ok())
        .map(|s| s.to_string());
    let sig_header = parts
        .headers
        .get("x-airlink-signature")
        .and_then(|v| v.to_str().ok())
        .map(|s| s.to_string());

    // Always buffer the body: DELETE handlers in the panel API carry JSON
    // bodies, and HMAC verification needs the exact bytes either way.
    let body_bytes = match axum::body::to_bytes(body, cfg.max_body_bytes).await {
        Ok(collected) => collected,
        Err(_) => return reject(StatusCode::PAYLOAD_TOO_LARGE, "Payload too large"),
    };

    match (ts_header, sig_header) {
        (Some(ts_raw), Some(sig_raw)) => {
            let timestamp = match ts_raw.parse::<i64>() {
                Ok(ts) => ts,
                Err(_) => return reject(StatusCode::UNAUTHORIZED, "Invalid timestamp header"),
            };
            let now = chrono::Utc::now().timestamp();
            if (now - timestamp).abs() > SIGNATURE_WINDOW_SECONDS {
                log_warn!(
                    "Rejected request with stale timestamp: {} {}",
                    method,
                    path
                );
                return reject(StatusCode::UNAUTHORIZED, "Request timestamp out of window");
            }

            let received = match hex::decode(sig_raw.trim()) {
                Ok(bytes) => bytes,
                Err(_) => return reject(StatusCode::UNAUTHORIZED, "Invalid signature"),
            };

            let method_str = method.as_str().to_string();
            let valid = body_candidates(&body_bytes).iter().any(|candidate| {
                sign(&cfg.key, &method_str, &path, candidate, timestamp)
                    .map(|expected| constant_time_eq(&expected, &received))
                    .unwrap_or(false)
            });

            if !valid {
                log_warn!("Rejected request with invalid HMAC: {method} {path} from {ip}");
                return reject(StatusCode::UNAUTHORIZED, "Invalid signature");
            }
        }
        _ => {
            if cfg.require_hmac {
                log_warn!("Rejected unsigned request: {method} {path} from {ip}");
                return reject(StatusCode::UNAUTHORIZED, "Missing HMAC signature headers");
            }
            log_debug!("Unsigned request allowed (REQUIRE_HMAC not set): {method} {path}");
        }
    }

    // 4. Rate limit: fixed one-minute window per IP.
    if !allow_request(&state, ip) {
        return reject(StatusCode::TOO_MANY_REQUESTS, "Too many requests");
    }

    // 5. Unsupported media types for mutating requests.
    if !matches!(method, Method::GET | Method::DELETE) {
        let content_type = parts
            .headers
            .get(axum::http::header::CONTENT_TYPE)
            .and_then(|v| v.to_str().ok())
            .unwrap_or("");
        if !content_type.is_empty()
            && !content_type.starts_with("application/json")
            && !content_type.starts_with("application/octet-stream")
            && !content_type.starts_with("text/")
            && !content_type.starts_with("multipart/")
        {
            return reject(StatusCode::UNSUPPORTED_MEDIA_TYPE, "Unsupported media type");
        }
    }

    state.count_request();

    let request = Request::from_parts(parts, Body::from(body_bytes));
    let mut response = next.run(request).await;

    // 6. Defence-in-depth headers (helmet equivalent).
    let headers = response.headers_mut();
    headers.insert(
        "x-content-type-options",
        HeaderValue::from_static("nosniff"),
    );
    headers.insert("x-frame-options", HeaderValue::from_static("DENY"));
    headers.insert("referrer-policy", HeaderValue::from_static("no-referrer"));
    headers.insert(
        "cross-origin-resource-policy",
        HeaderValue::from_static("same-origin"),
    );
    headers.insert("x-airlinkd-version", HeaderValue::from_static(env!("CARGO_PKG_VERSION")));
    response
}

fn allow_request(state: &SharedState, ip: IpAddr) -> bool {
    let limit = state.cfg.max_requests_per_minute;
    if limit == 0 {
        return true;
    }
    let Ok(mut buckets) = state.rate.lock() else {
        return true;
    };
    let now = Instant::now();
    let window = Duration::from_secs(60);

    if buckets.len() > 10_000 {
        buckets.retain(|_, bucket| now.duration_since(bucket.window_start) < window);
    }

    let entry = buckets.entry(ip).or_insert(crate::state::RateBucket {
        window_start: now,
        count: 0,
    });

    if now.duration_since(entry.window_start) >= window {
        entry.window_start = now;
        entry.count = 0;
    }
    entry.count = entry.count.saturating_add(1);
    entry.count <= limit
}

/// Generate the signature headers a panel would send (used by `dev sign`).
pub fn signature_headers(
    key: &str,
    method: &str,
    path: &str,
    body: &str,
) -> (String, String) {
    let timestamp = chrono::Utc::now().timestamp();
    let signature = sign(key, method, path, body, timestamp)
        .map(hex::encode)
        .unwrap_or_default();
    (timestamp.to_string(), signature)
}

pub fn basic_auth_header(key: &str) -> String {
    let encoded = base64::engine::general_purpose::STANDARD.encode(format!("Airlink:{key}"));
    format!("Basic {encoded}")
}
