//! Traffic between nodes over their talk address: images, backups and machines that move. The connection is
//! encrypted with a certificate the panel knows, and every request carries a permit of the panel for one file.

use super::file;
use crate::api::ApiErr;
use crate::app::App;
use crate::jobs::{Ctx, Fail};
use airlink_proto::{VmFile, VmPeer};
use axum::body::Body;
use axum::extract::{Path as P, Query, State};
use axum::http::{HeaderMap, header};
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use axum::{Json, Router};
use futures_util::StreamExt;
use rustls::client::danger::{HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier};
use rustls_pki_types::{CertificateDer, PrivateKeyDer, ServerName, UnixTime, pem::PemObject};
use serde_json::{Value, json};
use sha2::Digest;
use std::collections::HashMap;
use std::path::Path;
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::io::AsyncWriteExt;

const TEST_BYTES: usize = 32 << 20;

fn identity(app: &App) -> anyhow::Result<(CertificateDer<'static>, PrivateKeyDer<'static>)> {
    let (c, k) = (app.cfg.data_dir.join("vm-peer.crt"), app.cfg.data_dir.join("vm-peer.key"));
    if !c.exists() || !k.exists() {
        let made = rcgen::generate_simple_self_signed(vec!["airlink-node".to_owned()])?;
        use std::os::unix::fs::OpenOptionsExt;
        let mut f = std::fs::File::options().write(true).create(true).truncate(true).mode(0o600).open(&k)?;
        std::io::Write::write_all(&mut f, made.signing_key.serialize_pem().as_bytes())?;
        std::fs::write(&c, made.cert.pem())?;
    }
    Ok((CertificateDer::from_pem_file(&c)?, PrivateKeyDer::from_pem_file(&k)?))
}
pub fn fingerprint(app: &App) -> anyhow::Result<String> {
    Ok(hex::encode(sha2::Sha256::digest(identity(app)?.0)))
}

/// Accepts exactly one certificate: the one the other node reported to the panel.
#[derive(Debug)]
struct Pinned(Vec<u8>, Arc<rustls::crypto::CryptoProvider>);
impl ServerCertVerifier for Pinned {
    fn verify_server_cert(
        &self,
        cert: &CertificateDer<'_>,
        _: &[CertificateDer<'_>],
        _: &ServerName<'_>,
        _: &[u8],
        _: UnixTime,
    ) -> Result<ServerCertVerified, rustls::Error> {
        if sha2::Sha256::digest(cert).as_slice() == self.0 {
            Ok(ServerCertVerified::assertion())
        } else {
            Err(rustls::Error::General("this is not the expected node".into()))
        }
    }
    fn verify_tls12_signature(
        &self,
        m: &[u8],
        c: &CertificateDer<'_>,
        d: &rustls::DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        rustls::crypto::verify_tls12_signature(m, c, d, &self.1.signature_verification_algorithms)
    }
    fn verify_tls13_signature(
        &self,
        m: &[u8],
        c: &CertificateDer<'_>,
        d: &rustls::DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        rustls::crypto::verify_tls13_signature(m, c, d, &self.1.signature_verification_algorithms)
    }
    fn supported_verify_schemes(&self) -> Vec<rustls::SignatureScheme> {
        self.1.signature_verification_algorithms.supported_schemes()
    }
}
#[allow(deprecated)] // see link::tls
pub fn client(fingerprint: &str) -> anyhow::Result<reqwest::Client> {
    let print = hex::decode(fingerprint)?;
    anyhow::ensure!(print.len() == 32, "peer_unknown: the other node has not reported its certificate yet");
    let provider = Arc::new(rustls::crypto::ring::default_provider());
    let tls = rustls::ClientConfig::builder()
        .dangerous()
        .with_custom_certificate_verifier(Arc::new(Pinned(print, provider)))
        .with_no_client_auth();
    Ok(reqwest::Client::builder()
        .tls_backend_preconfigured(tls)
        .no_proxy()
        .redirect(reqwest::redirect::Policy::none())
        .connect_timeout(Duration::from_secs(5))
        .read_timeout(Duration::from_secs(60))
        .build()?)
}
pub fn address(f: &VmFile) -> String {
    let base = f.peer.as_ref().map_or("", |p| p.url.trim_end_matches('/'));
    format!("{base}/v1/vm/files/{}/{}/{}", f.pool_id, f.kind, f.name)
}
fn why(e: reqwest::Error) -> anyhow::Error {
    let t = format!("{:#}", anyhow::Error::from(e));
    anyhow::anyhow!("peer_unreachable: {t}")
}
/// Tests reachability, delay and speed.
pub async fn reach(p: &VmPeer) -> anyhow::Result<String> {
    let c = client(&p.fingerprint)?;
    let u = p.url.trim_end_matches('/');
    let get = |path: &str| c.get(format!("{u}{path}")).bearer_auth(&p.token).timeout(Duration::from_secs(20));
    get("/v1/vm/ping").send().await.map_err(why)?.error_for_status().map_err(why)?;
    // The first request also built the connection. The second one shows the real delay.
    let t = Instant::now();
    get("/v1/vm/ping").send().await.map_err(why)?.bytes().await.map_err(why)?;
    let ms = t.elapsed().as_secs_f64() * 1000.0;
    let t = Instant::now();
    let n = get("/v1/vm/speed").send().await.map_err(why)?.bytes().await.map_err(why)?.len();
    let bits = n as f64 * 8.0 / t.elapsed().as_secs_f64().max(0.001);
    Ok(json!({ "latency": (ms * 100.0).round() / 100.0, "speed": bits as u64 }).to_string())
}
pub async fn delete(_app: &App, f: &VmFile) -> Result<(), Fail> {
    let p = f.peer.as_ref().ok_or_else(|| Fail::new("invalid_job", "no node"))?;
    client(&p.fingerprint)?
        .delete(address(f))
        .bearer_auth(&p.token)
        .timeout(Duration::from_secs(60))
        .send()
        .await
        .map_err(why)?
        .error_for_status()
        .map_err(why)?;
    Ok(())
}
pub async fn send(c: &Arc<Ctx>, f: &VmFile, from: &Path) -> Result<(), Fail> {
    let p = f.peer.as_ref().ok_or_else(|| Fail::new("invalid_job", "no node"))?;
    let file = tokio::fs::File::open(from).await?;
    let len = file.metadata().await?.len();
    c.progress(0, len, "bytes");
    let ctx = c.clone();
    let body = tokio_util::io::ReaderStream::with_capacity(file, 256 << 10).inspect(move |b| {
        if let Ok(b) = b {
            ctx.add(b.len() as u64);
        }
    });
    let go = client(&p.fingerprint)?
        .put(address(f))
        .bearer_auth(&p.token)
        .header(header::CONTENT_LENGTH, len)
        .body(reqwest::Body::wrap_stream(body))
        .send();
    let r = tokio::select! { r = go => r.map_err(why)?, _ = c.cancel.wait() => return c.check() };
    if r.status().as_u16() == 507 {
        return Err(Fail::new("disk_full", "Not enough free space in the storage of the other node."));
    }
    r.error_for_status().map_err(why)?;
    Ok(())
}

fn allowed(app: &App, h: &HeaderMap, what: &str, perm: &str) -> Result<(), ApiErr> {
    let t =
        h.get(header::AUTHORIZATION).and_then(|v| v.to_str().ok()).and_then(|v| v.strip_prefix("Bearer "));
    match t.and_then(|t| app.verify(t)) {
        Some(c) if c.srv == what && c.can(perm) => Ok(()),
        _ => Err(ApiErr::new(403, "forbidden")),
    }
}
type A = State<Arc<App>>;
type F = P<(String, String, String)>;
fn open(a: &App, h: &HeaderMap, f: &F, perm: &str) -> Result<std::path::PathBuf, ApiErr> {
    let (pool, kind, name) = &f.0;
    allowed(a, h, &format!("{pool}/{kind}/{name}"), perm)?;
    file(a, pool, kind, name).map_err(|_| ApiErr::new(404, "pool_missing"))
}
async fn read(a: A, h: HeaderMap, f: F) -> Result<Response, ApiErr> {
    let p = open(&a, &h, &f, "node.vm.read")?;
    let file = tokio::fs::File::open(p).await?;
    let len = file.metadata().await?.len();
    let s = tokio_util::io::ReaderStream::with_capacity(file, 256 << 10);
    Ok(([(header::CONTENT_LENGTH, len)], Body::from_stream(s)).into_response())
}
async fn write(a: A, h: HeaderMap, f: F, body: Body) -> Result<Response, ApiErr> {
    let p = open(&a, &h, &f, "node.vm.write")?;
    let need =
        h.get(header::CONTENT_LENGTH).and_then(|v| v.to_str().ok()).and_then(|v| v.parse::<u64>().ok());
    let Some(need) = need else { return Err(ApiErr::new(411, "length_required")) };
    let free = rustix::fs::statvfs(p.parent().unwrap_or(&p)).map_err(std::io::Error::from)?;
    if free.f_bavail * free.f_frsize < need + (512 << 20) {
        return Err(ApiErr::new(507, "disk_full"));
    }
    let part = p.with_file_name(format!("part-{}", crate::identity::random_id()));
    let r = async {
        super::jobs::target(&part, None)?;
        let mut out = tokio::fs::File::options().write(true).open(&part).await?;
        let mut s = body.into_data_stream();
        let mut n = 0;
        while let Some(b) = s.next().await {
            let b = b.map_err(std::io::Error::other)?;
            n += b.len() as u64;
            out.write_all(&b).await?;
        }
        if n != need {
            return Err(std::io::Error::other("incomplete"));
        }
        out.sync_all().await?;
        tokio::fs::rename(&part, &p).await
    }
    .await;
    if r.is_err() {
        let _ = tokio::fs::remove_file(&part).await;
    }
    r?;
    Ok(Json(Value::Null).into_response())
}
async fn erase(a: A, h: HeaderMap, f: F) -> Result<Response, ApiErr> {
    let p = open(&a, &h, &f, "node.vm.write")?;
    match tokio::fs::remove_file(p).await {
        Err(e) if e.kind() != std::io::ErrorKind::NotFound => Err(e.into()),
        _ => Ok(Json(Value::Null).into_response()),
    }
}
async fn ping(a: A, h: HeaderMap) -> Result<Response, ApiErr> {
    allowed(&a, &h, "ping", "node.vm.read")?;
    Ok(Json(json!({ "node": a.cfg.panel.node_id })).into_response())
}
async fn speed(a: A, h: HeaderMap, _: Query<HashMap<String, String>>) -> Result<Response, ApiErr> {
    allowed(&a, &h, "ping", "node.vm.read")?;
    Ok(vec![0u8; TEST_BYTES].into_response())
}

/// Listens on the talk address, and only there.
pub fn listen(app: &Arc<App>) {
    let h = app.vms.host();
    let want = if h.enabled { h.talk_ip.parse::<std::net::IpAddr>().ok() } else { None }
        .map(|i| std::net::SocketAddr::new(i, h.talk_port.try_into().unwrap_or(8444)).to_string());
    let mut l = app.vms.listener.lock().unwrap_or_else(|e| e.into_inner());
    if l.as_ref().map(|x| &x.0) == want.as_ref() && l.as_ref().is_none_or(|x| !x.1.is_finished()) {
        return;
    }
    if let Some((_, t)) = l.take() {
        t.abort();
    }
    let Some(addr) = want else {
        app.vms.problem(None, "talk");
        return;
    };
    let (a, at) = (app.clone(), addr.clone());
    let task = tokio::spawn(async move {
        // The address may belong to a VPN that starts later.
        loop {
            match serve(&a, &at).await {
                Ok(()) => {}
                Err(e) => a.vms.problem(Some(format!("cannot listen on {at}: {e:#}")), "talk"),
            }
            tokio::time::sleep(Duration::from_secs(15)).await;
        }
    });
    *l = Some((addr, task.abort_handle()));
}
#[allow(deprecated)] // see link::tls
async fn serve(app: &Arc<App>, addr: &str) -> anyhow::Result<()> {
    let (cert, key) = identity(app)?;
    let tls = rustls::ServerConfig::builder().with_no_client_auth().with_single_cert(vec![cert], key)?;
    let tls = tokio_rustls::TlsAcceptor::from(Arc::new(tls));
    let l = tokio::net::TcpListener::bind(addr).await?;
    app.vms.problem(None, "talk");
    let r = Router::new()
        .route("/v1/vm/ping", get(ping))
        .route("/v1/vm/speed", get(speed))
        .route("/v1/vm/files/{pool}/{kind}/{name}", get(read).put(write).delete(erase))
        .layer(axum::extract::DefaultBodyLimit::disable())
        .with_state(app.clone());
    let slots = Arc::new(tokio::sync::Semaphore::new(256));
    // Ends together with this task.
    let mut open = tokio::task::JoinSet::new();
    loop {
        let (s, _) = l.accept().await?;
        while open.try_join_next().is_some() {}
        let Ok(slot) = slots.clone().try_acquire_owned() else { continue };
        let _ = s.set_nodelay(true);
        let (tls, r) = (tls.clone(), r.clone());
        open.spawn(async move {
            let _slot = slot;
            let Ok(Ok(s)) = tokio::time::timeout(Duration::from_secs(10), tls.accept(s)).await else {
                return;
            };
            let svc = hyper::service::service_fn(move |q: hyper::Request<hyper::body::Incoming>| {
                tower::ServiceExt::oneshot(r.clone(), q.map(Body::new))
            });
            let _ = hyper::server::conn::http1::Builder::new()
                .timer(hyper_util::rt::TokioTimer::new())
                .header_read_timeout(Duration::from_secs(30))
                .serve_connection(hyper_util::rt::TokioIo::new(s), svc)
                .await;
        });
    }
}
