//! Test suite.
//!
//! Unit checks for the protocol/parsing helpers plus HTTP-level tests that boot
//! the real router on a loopback port and drive it exactly like the panel does
//! (auth, HMAC, rate limits, filesystem API, backups, archives).

use std::collections::HashMap;
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use base64::Engine as _;
use serde_json::{json, Value};

use crate::app::build_router;
use crate::config::{CompatMode, Config};
use crate::state::AppState;

const KEY: &str = "testkey123";

fn unique_dir(tag: &str) -> PathBuf {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    let mut path = std::env::temp_dir();
    path.push(format!(
        "airlinkd-test-{tag}-{}-{nanos}",
        std::process::id()
    ));
    std::fs::create_dir_all(&path).expect("create temp dir");
    path
}

fn base64(value: &str) -> String {
    base64::engine::general_purpose::STANDARD.encode(value.as_bytes())
}

fn base_config(dir: &Path, key: &str) -> Config {
    Config {
        remote: "127.0.0.1".to_string(),
        key: key.to_string(),
        port: 0,
        debug: false,
        environment: "test".to_string(),
        version: "2.0.0".to_string(),
        stats_interval_ms: 60_000,
        require_hmac: false,
        allowed_ips: Vec::new(),
        data_dir: dir.to_path_buf(),
        docker_host: None,
        compat: CompatMode::Auto,
        max_body_bytes: 16 * 1024 * 1024,
        max_requests_per_minute: 0,
        skip_docker_check: true,
    }
}

struct Server {
    base: String,
    key: String,
    dir: PathBuf,
    http: reqwest::Client,
}

impl Drop for Server {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

impl Server {
    async fn start(tune: impl FnOnce(&mut Config)) -> Server {
        Server::with_key(KEY, tune).await
    }

    async fn with_key(key: &str, tune: impl FnOnce(&mut Config)) -> Server {
        let dir = unique_dir("api");
        std::fs::create_dir_all(dir.join("volumes").join("demo")).expect("volume dir");
        let mut cfg = base_config(&dir, key);
        tune(&mut cfg);
        crate::logging::init(cfg.debug, cfg.logs_dir());

        let state = AppState::new(cfg).expect("app state");
        let app = build_router(state);
        let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0))
            .await
            .expect("bind loopback");
        let addr = listener.local_addr().expect("local addr");
        tokio::spawn(async move {
            let _ = axum::serve(
                listener,
                app.into_make_service_with_connect_info::<SocketAddr>(),
            )
            .await;
        });

        Server {
            base: format!("http://{addr}"),
            key: key.to_string(),
            dir,
            http: reqwest::Client::builder()
                .timeout(Duration::from_secs(20))
                .build()
                .expect("http client"),
        }
    }

    fn url(&self, path: &str) -> String {
        format!("{}{}", self.base, path)
    }

    fn auth_header(&self) -> String {
        format!("Basic {}", base64(&format!("Airlink:{}", self.key)))
    }

    fn volume(&self, name: &str) -> PathBuf {
        self.dir.join("volumes").join(name)
    }

    async fn get(&self, path: &str) -> reqwest::Response {
        self.http
            .get(self.url(path))
            .header(reqwest::header::AUTHORIZATION, self.auth_header())
            .send()
            .await
            .expect("GET request")
    }

    async fn post(&self, path: &str, body: Value) -> reqwest::Response {
        self.http
            .post(self.url(path))
            .header(reqwest::header::AUTHORIZATION, self.auth_header())
            .header(reqwest::header::CONTENT_TYPE, "application/json")
            .body(serde_json::to_vec(&body).expect("json body"))
            .send()
            .await
            .expect("POST request")
    }

    async fn delete(&self, path: &str, body: Value) -> reqwest::Response {
        self.http
            .delete(self.url(path))
            .header(reqwest::header::AUTHORIZATION, self.auth_header())
            .header(reqwest::header::CONTENT_TYPE, "application/json")
            .body(serde_json::to_vec(&body).expect("json body"))
            .send()
            .await
            .expect("DELETE request")
    }
}

async fn json_of(response: reqwest::Response) -> Value {
    let text = response.text().await.expect("body");
    serde_json::from_str(&text).unwrap_or_else(|e| panic!("invalid json ({e}): {text}"))
}

fn signed_get(server: &Server, path: &str, timestamp: i64) -> reqwest::RequestBuilder {
    let signature =
        hex::encode(crate::security::sign(&server.key, "GET", path, "", timestamp).expect("hmac"));
    server
        .http
        .get(server.url(path))
        .header(reqwest::header::AUTHORIZATION, server.auth_header())
        .header("x-airlink-timestamp", timestamp.to_string())
        .header("x-airlink-signature", signature)
}

// ---------------------------------------------------------------------------
// Security pipeline
// ---------------------------------------------------------------------------

#[tokio::test]
async fn rejects_missing_and_wrong_credentials() {
    let server = Server::start(|_| {}).await;

    let anonymous = server
        .http
        .get(server.url("/health"))
        .send()
        .await
        .expect("anonymous request");
    assert_eq!(anonymous.status(), 401);
    assert!(anonymous
        .headers()
        .get(reqwest::header::WWW_AUTHENTICATE)
        .is_some());

    let wrong = server
        .http
        .get(server.url("/health"))
        .header(
            reqwest::header::AUTHORIZATION,
            format!("Basic {}", base64("Airlink:not-the-key")),
        )
        .send()
        .await
        .expect("wrong key request");
    assert_eq!(wrong.status(), 401);
}

#[tokio::test]
async fn health_reports_platform_and_compat_mode() {
    let server = Server::start(|cfg| cfg.compat = CompatMode::Force).await;
    let response = server.get("/health").await;
    assert_eq!(response.status(), 200);
    let body = json_of(response).await;
    assert_eq!(body["status"], "ok");
    assert_eq!(body["compatMode"], "force");
    assert_eq!(body["platform"], std::env::consts::OS);
}

#[tokio::test]
async fn index_route_answers_authenticated_requests() {
    let server = Server::start(|_| {}).await;
    assert_eq!(server.get("/").await.status(), 200);
}

#[tokio::test]
async fn hmac_signature_is_verified() {
    let server = Server::start(|_| {}).await;
    let now = chrono::Utc::now().timestamp();

    assert_eq!(
        signed_get(&server, "/health", now)
            .send()
            .await
            .unwrap()
            .status(),
        200
    );

    let tampered = server
        .http
        .get(server.url("/health"))
        .header(reqwest::header::AUTHORIZATION, server.auth_header())
        .header("x-airlink-timestamp", now.to_string())
        .header("x-airlink-signature", "00".repeat(32))
        .send()
        .await
        .unwrap();
    assert_eq!(tampered.status(), 401);

    let stale = signed_get(&server, "/health", now - 600)
        .send()
        .await
        .unwrap();
    assert_eq!(stale.status(), 401);
}

#[tokio::test]
async fn strict_hmac_rejects_unsigned_requests() {
    let server = Server::start(|cfg| cfg.require_hmac = true).await;
    assert_eq!(server.get("/health").await.status(), 401);
    let now = chrono::Utc::now().timestamp();
    assert_eq!(
        signed_get(&server, "/health", now)
            .send()
            .await
            .unwrap()
            .status(),
        200
    );
}

#[tokio::test]
async fn ip_allowlist_blocks_unknown_addresses() {
    let server = Server::start(|cfg| {
        cfg.allowed_ips = vec!["203.0.113.7".parse().expect("ip")];
    })
    .await;
    assert_eq!(server.get("/health").await.status(), 403);
}

#[tokio::test]
async fn rate_limit_returns_429_after_the_budget() {
    let server = Server::start(|cfg| cfg.max_requests_per_minute = 2).await;
    assert_eq!(server.get("/health").await.status(), 200);
    assert_eq!(server.get("/health").await.status(), 200);
    assert_eq!(server.get("/health").await.status(), 429);
}

#[tokio::test]
async fn unsupported_content_types_are_rejected() {
    let server = Server::start(|_| {}).await;
    let response = server
        .http
        .post(server.url("/fs/mkdir"))
        .header(reqwest::header::AUTHORIZATION, server.auth_header())
        .header(
            reqwest::header::CONTENT_TYPE,
            "application/x-www-form-urlencoded",
        )
        .body("id=demo&path=/plugins")
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 415);
}

// ---------------------------------------------------------------------------
// Filesystem API
// ---------------------------------------------------------------------------

#[tokio::test]
async fn file_lifecycle_over_http() {
    let server = Server::start(|_| {}).await;
    let volume = server.volume("demo");

    assert_eq!(
        server
            .post("/fs/mkdir", json!({"id": "demo", "path": "/plugins"}))
            .await
            .status(),
        200
    );
    assert!(volume.join("plugins").is_dir());

    assert_eq!(
        server
            .post(
                "/fs/upload",
                json!({
                    "id": "demo",
                    "path": "/",
                    "fileName": "server.properties",
                    "fileContent": "motd=airlinkd\n",
                }),
            )
            .await
            .status(),
        200
    );
    assert_eq!(
        std::fs::read_to_string(volume.join("server.properties")).unwrap(),
        "motd=airlinkd\n"
    );

    let content = server
        .get("/fs/file/content?id=demo&path=/server.properties")
        .await;
    assert_eq!(content.status(), 200);
    assert!(content.text().await.unwrap().contains("motd=airlinkd"));

    let listing = json_of(server.get("/fs/list?id=demo&path=/").await).await;
    let entries = listing.as_array().expect("listing array");
    let names: Vec<&str> = entries
        .iter()
        .filter_map(|entry| entry["name"].as_str())
        .collect();
    assert!(names.contains(&"server.properties"));
    assert!(names.contains(&"plugins"));

    assert_eq!(
        server
            .post(
                "/fs/rename",
                json!({"id": "demo", "path": "/server.properties", "newPath": "/server.properties.bak"}),
            )
            .await
            .status(),
        200
    );
    assert!(volume.join("server.properties.bak").is_file());

    assert_eq!(
        server
            .post(
                "/fs/zip",
                json!({"id": "demo", "path": ["server.properties.bak", "plugins"], "zipname": "bundle"}),
            )
            .await
            .status(),
        200
    );
    assert!(volume.join("bundle.zip").is_file());

    std::fs::remove_file(volume.join("server.properties.bak")).unwrap();
    assert_eq!(
        server
            .post(
                "/fs/unzip",
                json!({"id": "demo", "path": "/", "zipname": "bundle.zip"})
            )
            .await
            .status(),
        200
    );
    assert!(volume.join("server.properties.bak").is_file());

    // DELETE carries its payload in the body — the guard must forward it.
    assert_eq!(
        server
            .delete(
                "/fs/rm",
                json!({"id": "demo", "path": "/server.properties.bak"})
            )
            .await
            .status(),
        200
    );
    assert!(!volume.join("server.properties.bak").exists());
}

#[tokio::test]
async fn path_traversal_is_rejected() {
    let server = Server::start(|_| {}).await;
    let escape_target = server.dir.join("escaped.txt");

    let upload = server
        .post(
            "/fs/upload",
            json!({
                "id": "demo",
                "path": "/../../",
                "fileName": "escaped.txt",
                "fileContent": "nope",
            }),
        )
        .await;
    assert_eq!(upload.status(), 400);
    assert!(!escape_target.exists());

    let listing = server.get("/fs/list?id=demo&path=/../../../etc").await;
    assert_eq!(listing.status(), 400);

    let rm = server
        .delete("/fs/rm", json!({"id": "demo", "path": "../demo/x.txt"}))
        .await;
    assert_eq!(rm.status(), 400);
}

#[tokio::test]
async fn invalid_container_ids_are_rejected() {
    let server = Server::start(|_| {}).await;
    let response = server.get("/container/status?id=../../etc").await;
    assert_eq!(response.status(), 400);
}

#[tokio::test]
async fn backups_create_restore_and_delete() {
    let server = Server::start(|_| {}).await;
    let volume = server.volume("demo");
    std::fs::create_dir_all(&volume).unwrap();
    std::fs::write(volume.join("app.jar"), b"original").unwrap();

    let created = server
        .post(
            "/container/backup",
            json!({"id": "demo", "name": "nightly"}),
        )
        .await;
    assert_eq!(created.status(), 200);
    let body = json_of(created).await;
    let backup_path = body["backup"]["filePath"]
        .as_str()
        .expect("backup path")
        .to_string();
    assert!(server.dir.join(&backup_path).is_file());

    std::fs::write(volume.join("app.jar"), b"modified").unwrap();
    let restored = server
        .post(
            "/container/restore",
            json!({"id": "demo", "backupPath": backup_path}),
        )
        .await;
    assert_eq!(restored.status(), 200);
    assert_eq!(
        std::fs::read_to_string(volume.join("app.jar")).unwrap(),
        "original"
    );

    let deleted = server
        .delete("/container/backup", json!({"backupPath": backup_path}))
        .await;
    assert_eq!(deleted.status(), 200);
    assert!(!server.dir.join(&backup_path).exists());
}

// ---------------------------------------------------------------------------
// Protocol helpers
// ---------------------------------------------------------------------------

#[test]
fn signature_matches_the_documented_openssl_vector() {
    let signature = crate::security::sign(KEY, "GET", "/stats", "", 1_700_000_000).expect("sign");
    assert_eq!(
        hex::encode(signature),
        "13b07764cc52ec12467ecc7c11bfb303a9ab638d8e8f99779f92f6a47ae8a040"
    );
}

#[test]
fn image_references_split_into_name_and_tag() {
    let cases = [
        ("alpine:3.19", ("alpine", "3.19")),
        ("ghcr.io/owner/app:1.2.3", ("ghcr.io/owner/app", "1.2.3")),
        ("alpine", ("alpine", "latest")),
        (
            "registry.example:5000/app",
            ("registry.example:5000/app", "latest"),
        ),
    ];
    for (input, (name, tag)) in cases {
        assert_eq!(
            crate::docker::split_image_reference(input),
            (name.to_string(), tag.to_string()),
            "{input}"
        );
    }
}

#[test]
fn port_bindings_are_parsed() {
    let bindings = crate::docker::parse_port_bindings("8080:8080,25565:25565/udp");
    assert!(bindings.contains_key("8080/tcp"));
    assert!(bindings.contains_key("25565/udp"));
    assert!(crate::docker::parse_port_bindings("").is_empty());
}

#[test]
fn start_commands_substitute_both_placeholder_styles() {
    let mut env = HashMap::new();
    env.insert("SERVER_PORT".to_string(), "25565".to_string());
    env.insert("MEMORY".to_string(), "2G".to_string());

    // Pterodactyl `{{VAR}}` style.
    assert_eq!(
        crate::docker::resolve_start_command("java -Xmx{{MEMORY}} -jar server.jar", &env),
        "java -Xmx2G -jar server.jar"
    );
    // Legacy `$ALVKT(VAR)` style.
    assert_eq!(
        crate::docker::resolve_start_command("java --port $ALVKT(SERVER_PORT)", &env),
        "java --port 25565"
    );
    // Unknown variables are dropped, literal text is preserved.
    assert_eq!(
        crate::docker::resolve_start_command("echo {{MISSING}} done", &env),
        "echo  done"
    );
}

#[test]
fn sandbox_rejects_path_escapes() {
    for bad in [
        "../etc/passwd",
        "..\\windows\\system32",
        "plugins/../../escape",
        "C:\\Windows",
        "/../../etc",
    ] {
        assert!(
            crate::fsops::safe_components(bad).is_err(),
            "{bad} must be rejected"
        );
    }
    assert_eq!(
        crate::fsops::safe_components("/plugins/config").unwrap(),
        vec!["plugins".to_string(), "config".to_string()]
    );
}

// ---------------------------------------------------------------------------
// Archives
// ---------------------------------------------------------------------------

#[test]
fn zip_roundtrip_preserves_files() {
    let dir = unique_dir("zip");
    let source = dir.join("src");
    std::fs::create_dir_all(source.join("plugins")).unwrap();
    std::fs::write(source.join("a.txt"), b"alpha").unwrap();
    std::fs::write(source.join("plugins/p.jar"), b"jar").unwrap();

    let archive = dir.join("bundle.zip");
    crate::archive::create_zip(&archive, &[(source.clone(), "src".to_string())]).unwrap();
    let out = dir.join("out");
    crate::archive::extract_zip(&archive, &out).unwrap();

    assert_eq!(
        std::fs::read_to_string(out.join("src/a.txt")).unwrap(),
        "alpha"
    );
    assert_eq!(
        std::fs::read_to_string(out.join("src/plugins/p.jar")).unwrap(),
        "jar"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn tar_gz_roundtrip_preserves_files() {
    let dir = unique_dir("tar");
    let source = dir.join("volume");
    std::fs::create_dir_all(&source).unwrap();
    std::fs::write(source.join("level.dat"), b"world").unwrap();

    let archive = dir.join("backup.tar.gz");
    crate::archive::create_tar_gz(&source, &archive).unwrap();
    let out = dir.join("restored");
    crate::archive::extract_tar(&archive, &out, true).unwrap();

    assert_eq!(
        std::fs::read_to_string(out.join("level.dat")).unwrap(),
        "world"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn sevenz_extraction_is_native() {
    let dir = unique_dir("7z");
    let source = dir.join("src");
    std::fs::create_dir_all(source.join("plugins")).unwrap();
    std::fs::write(source.join("server.properties"), b"motd=7z\n").unwrap();
    std::fs::write(source.join("plugins/p.jar"), b"jar").unwrap();

    let archive = dir.join("bundle.7z");
    sevenz_rust2::compress_to_path(&source, &archive).expect("compress 7z");
    let out = dir.join("out");
    crate::archive::extract_any(&archive, &out).expect("extract 7z");

    assert_eq!(
        std::fs::read_to_string(out.join("server.properties")).unwrap(),
        "motd=7z\n"
    );
    assert_eq!(
        std::fs::read_to_string(out.join("plugins/p.jar")).unwrap(),
        "jar"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

// ---------------------------------------------------------------------------
// Minecraft server list ping
// ---------------------------------------------------------------------------

fn write_varint(out: &mut Vec<u8>, mut value: i32) {
    loop {
        let mut byte = (value as u8) & 0x7f;
        value = ((value as u32) >> 7) as i32;
        if value != 0 {
            byte |= 0x80;
        }
        out.push(byte);
        if value == 0 {
            break;
        }
    }
}

#[tokio::test]
async fn minecraft_ping_reads_server_status() {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        let (mut socket, _) = listener.accept().await.unwrap();
        let mut scratch = [0u8; 2048];
        let _ = socket.read(&mut scratch).await;

        let payload = br#"{"version":{"name":"1.20.4"},"players":{"max":20,"online":1,"sample":[{"name":"Steve","id":"abc"}]},"description":{"text":"Hello"}}"#;
        let mut body = vec![0x00];
        write_varint(&mut body, payload.len() as i32);
        body.extend_from_slice(payload);
        let mut packet = Vec::new();
        write_varint(&mut packet, body.len() as i32);
        packet.extend_from_slice(&body);
        let _ = socket.write_all(&packet).await;
        let _ = socket.flush().await;
    });

    let status = crate::minecraft::ping("127.0.0.1", addr.port(), 3_000)
        .await
        .expect("ping");
    assert!(status.online);
    assert_eq!(status.max_players, 20);
    assert_eq!(status.online_players, 1);
    assert_eq!(status.description, "Hello");
    assert_eq!(status.version, "1.20.4");
    assert_eq!(
        status.players.first().map(|player| player.name.as_str()),
        Some("Steve")
    );
}

#[tokio::test]
async fn minecraft_ping_closed_port_is_transient() {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    drop(listener);

    let failure = crate::minecraft::ping("127.0.0.1", port, 2_000)
        .await
        .expect_err("closed port must fail");
    assert!(failure.transient, "{:?}", failure.message);
    assert!(!failure.message.is_empty());
}
