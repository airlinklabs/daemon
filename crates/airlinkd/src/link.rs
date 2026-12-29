//! The connection to the panel. The daemon dials out, proves its identity with its own key and then
//! serves requests. Everything the panel must not miss is kept locally until it arrives.

use crate::app::App;
use crate::config::Config;
use crate::identity;
use airlink_proto::{
    Ack, Envelope, Hello, MAJOR, MINOR, Message, Protocol, ServerState, StateReport, envelope::Body,
};
use futures_util::{SinkExt, StreamExt};
use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::sync::{mpsc, oneshot};
use tokio_tungstenite::tungstenite::{self, client::IntoClientRequest, http::HeaderValue};

type Ws = tokio_tungstenite::WebSocketStream<tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>>;
#[derive(Default)]
pub struct Link {
    out: Mutex<Option<mpsc::Sender<Envelope>>>,
    waiting: Mutex<HashMap<u64, oneshot::Sender<Body>>>,
    next: AtomicU64,
    pub online: AtomicBool,
}

/// Uses ring, because the default provider needs a C toolchain that static builds do not have.
#[allow(deprecated)]
pub fn tls(cfg: &Config) -> anyhow::Result<Arc<rustls::ClientConfig>> {
    let mut roots = rustls::RootCertStore::empty();
    for c in rustls_native_certs::load_native_certs().certs {
        let _ = roots.add(c);
    }
    if let Some(p) = &cfg.panel.ca_file {
        for c in <rustls_pki_types::CertificateDer as rustls_pki_types::pem::PemObject>::pem_file_iter(p)? {
            roots.add(c?)?;
        }
    }
    Ok(Arc::new(rustls::ClientConfig::builder().with_root_certificates(roots).with_no_client_auth()))
}
pub fn http_client(cfg: &Config) -> anyhow::Result<reqwest::Client> {
    let c = (*tls(cfg)?).clone();
    Ok(reqwest::Client::builder()
        .tls_backend_preconfigured(c)
        .user_agent("airlinkd")
        .connect_timeout(Duration::from_secs(15))
        .read_timeout(Duration::from_secs(60))
        .build()?)
}
async fn dial(app: &App, path: &str, headers: &[(&'static str, &str)]) -> anyhow::Result<Ws> {
    let u = app.cfg.panel.url.trim_end_matches('/');
    let ws = u
        .strip_prefix("https://")
        .map(|r| format!("wss://{r}"))
        .or_else(|| u.strip_prefix("http://").map(|r| format!("ws://{r}")))
        .ok_or_else(|| anyhow::anyhow!("panel.url must start with https:// or http://"))?;
    let mut req = format!("{ws}{path}").into_client_request()?;
    for (k, v) in headers {
        req.headers_mut().insert(*k, HeaderValue::from_str(v)?);
    }
    let conf = tungstenite::protocol::WebSocketConfig::default()
        .max_message_size(Some(64 << 20))
        .max_frame_size(Some(64 << 20));
    let connect = tokio_tungstenite::connect_async_tls_with_config(
        req,
        Some(conf),
        true,
        Some(tokio_tungstenite::Connector::Rustls(tls(&app.cfg)?)),
    );
    Ok(tokio::time::timeout(Duration::from_secs(20), connect)
        .await
        .map_err(|_| anyhow::anyhow!("connection timed out"))??
        .0)
}
fn bin(e: &Envelope) -> tungstenite::Message {
    tungstenite::Message::Binary(e.encode_to_vec().into())
}

impl Link {
    fn sender(&self) -> Option<mpsc::Sender<Envelope>> {
        self.out.lock().unwrap_or_else(|e| e.into_inner()).clone()
    }
    fn post(&self, e: Envelope) -> bool {
        self.sender().is_some_and(|s| s.try_send(e).is_ok())
    }
    pub fn send(&self, b: Body) -> bool {
        self.post(Envelope { id: 0, reply_to: 0, body: Some(b) })
    }
    /// Sends now, or stores the message until the panel is reachable again.
    pub fn queue(&self, app: &App, b: Body) {
        let e = Envelope { id: 0, reply_to: 0, body: Some(b) };
        if !self.post(e.clone())
            && let Err(err) = app.store.outbox_push(&e.encode_to_vec())
        {
            tracing::error!("event lost: {err}");
        }
    }
    pub async fn request(&self, b: Body, timeout: Duration) -> anyhow::Result<Body> {
        let id = self.next.fetch_add(1, Ordering::Relaxed) + 1;
        let (tx, rx) = oneshot::channel();
        self.waiting.lock().unwrap_or_else(|e| e.into_inner()).insert(id, tx);
        let sent = match self.sender() {
            Some(s) => s.send(Envelope { id, reply_to: 0, body: Some(b) }).await.is_ok(),
            None => false,
        };
        let r = if sent {
            tokio::time::timeout(timeout, rx).await
        } else {
            {
                drop(rx);
                Ok(Err(oneshot::channel::<()>().1.await.unwrap_err()))
            }
        };
        self.waiting.lock().unwrap_or_else(|e| e.into_inner()).remove(&id);
        match r {
            Ok(Ok(b)) => Ok(b),
            Ok(Err(_)) => anyhow::bail!("the panel is not connected"),
            Err(_) => anyhow::bail!("the panel did not answer in time"),
        }
    }
}

pub async fn run(app: Arc<App>) {
    let mut wait = 1u64;
    loop {
        let started = std::time::Instant::now();
        match session(&app).await {
            Ok(()) => tracing::warn!("panel closed the connection"),
            Err(e) => tracing::warn!("panel connection: {e:#}"),
        }
        app.link.online.store(false, Ordering::Relaxed);
        *app.link.out.lock().unwrap_or_else(|e| e.into_inner()) = None;
        app.link.waiting.lock().unwrap_or_else(|e| e.into_inner()).clear();
        if started.elapsed().as_secs() > 60 {
            wait = 1;
        }
        // Jitter keeps many nodes from returning in the same second.
        let jitter = u64::from(identity::random::<1>()[0]) * 4;
        tokio::time::sleep(Duration::from_millis(wait * 1000 + jitter)).await;
        wait = (wait * 2).min(30);
    }
}
async fn session(app: &Arc<App>) -> anyhow::Result<()> {
    let mut ws = dial(app, "/api/node/v1/connect", &[]).await?;
    let info = crate::stats::node_info(app).await;
    loop {
        let m = tokio::time::timeout(Duration::from_secs(15), ws.next())
            .await?
            .ok_or_else(|| anyhow::anyhow!("connection closed during the handshake"))??;
        let tungstenite::Message::Binary(b) = m else { continue };
        match Envelope::decode(b)?.body {
            Some(Body::Challenge(c)) => {
                anyhow::ensure!(
                    c.panel_id == app.cfg.panel.panel_id,
                    "This is a different panel than the one this node was connected to. Connect the node again."
                );
                anyhow::ensure!(
                    c.supported_majors.contains(&MAJOR),
                    "This daemon speaks protocol {MAJOR}, the panel needs {:?}. Update the older side.",
                    c.supported_majors
                );
                let signature = identity::answer(&app.key, &c.nonce, &c.panel_id, &app.cfg.panel.node_id);
                let capabilities = [
                    "files", "sftp", "backup", "transfer", "firewall", "scan", "git", "sleep", "kvm",
                    "storage",
                    "tunnel",
                ]
                .map(String::from)
                .to_vec();
                ws.send(bin(&Envelope {
                    id: 0,
                    reply_to: 0,
                    body: Some(Body::Hello(Hello {
                        node_id: app.cfg.panel.node_id.clone(),
                        protocol: Some(Protocol { major: MAJOR, minor: MINOR }),
                        daemon_version: crate::version().into(),
                        capabilities,
                        signature,
                        info: Some(info.clone()),
                    })),
                }))
                .await?;
            }
            Some(Body::Welcome(w)) => {
                app.set_panel_key(&w.token_public_key);
                if let Some(mut s) = w.settings {
                    if s.max_sessions == 0 {
                        s.max_sessions = 64;
                    }
                    *app.settings.write().unwrap_or_else(|e| e.into_inner()) = s;
                }
                let skew = (w.server_time_ms - crate::console::now_ms()) / 1000;
                if skew.abs() > 20 {
                    app.warn(
                        "clock",
                        format!(
                            "The clocks of panel and node differ by {} seconds. Enable time synchronization.",
                            skew.abs()
                        ),
                    );
                } else {
                    app.clear_warning("clock");
                }
                break;
            }
            Some(Body::Reject(r)) => anyhow::bail!("rejected by the panel: {}", r.message),
            _ => {}
        }
    }
    let (mut tx, mut rx) = ws.split();
    let (out, mut queue) = mpsc::channel::<Envelope>(4096);
    *app.link.out.lock().unwrap_or_else(|e| e.into_inner()) = Some(out);
    let writer = tokio::spawn(async move {
        let mut ping = tokio::time::interval(Duration::from_secs(20));
        loop {
            let m = tokio::select! { e = queue.recv() => match e { Some(e) => bin(&e), None => break }, _ = ping.tick() => tungstenite::Message::Ping(Default::default()) };
            if tx.send(m).await.is_err() {
                break;
            }
        }
        let _ = tx.close().await;
    });
    tracing::info!(panel = app.cfg.panel.url, "connected");
    app.link.online.store(true, Ordering::Relaxed);
    let r = async {
        loop {
            // The panel pings every 15 seconds, so silence means a dead connection.
            let Some(m) = tokio::time::timeout(Duration::from_secs(60), rx.next())
                .await
                .map_err(|_| anyhow::anyhow!("no sign of life from the panel"))?
            else {
                return Ok(());
            };
            if let tungstenite::Message::Binary(b) = m? {
                handle(app, Envelope::decode(b)?).await;
            }
        }
    }
    .await;
    writer.abort();
    r
}

fn ack<T: Into<Option<String>>>(r: anyhow::Result<T>) -> Ack {
    match r {
        Ok(d) => Ack { ok: true, data_json: d.into().unwrap_or_default(), ..Default::default() },
        Err(e) => {
            let t = e.to_string();
            let code = t
                .split(':')
                .next()
                .filter(|c| c.len() < 40 && c.bytes().all(|b| b.is_ascii_lowercase() || b == b'_'))
                .unwrap_or("node_error")
                .to_owned();
            Ack { ok: false, error_code: code, message: t, ..Default::default() }
        }
    }
}
async fn handle(app: &Arc<App>, e: Envelope) {
    let Some(body) = e.body else { return };
    if e.reply_to != 0 {
        if let Some(w) = app.link.waiting.lock().unwrap_or_else(|e| e.into_inner()).remove(&e.reply_to) {
            let _ = w.send(body);
        }
        return;
    }
    let id = e.id;
    let reply = move |app: &App, a: Ack| {
        if id != 0 {
            app.link.post(Envelope { id: 0, reply_to: id, body: Some(Body::Ack(a)) });
        }
    };
    match body {
        // State changes are applied in order; everything else runs on its own.
        Body::SyncState(s) => {
            for spec in s.servers {
                let id = spec.id.clone();
                if let Err(e) = app.apply_settled(spec).await {
                    tracing::error!(server = id, "could not apply: {e:#}");
                }
            }
            reply(app, ack(Ok(None)));
            let app = app.clone();
            tokio::spawn(async move {
                for id in s.removed {
                    if app.server(&id).is_some()
                        && let Err(e) = app.remove(&id, false).await
                    {
                        tracing::error!(server = id, "could not remove: {e:#}");
                    }
                }
                crate::net::apply(&app).await;
                report(&app).await;
                crate::vm::report(&app).await;
            });
        }
        Body::ApplyServer(a) => {
            let r = match a.spec {
                Some(s) => app.apply_settled(s).await,
                None => Ok(()),
            };
            reply(app, ack(r.map(|()| None)));
            let app = app.clone();
            tokio::spawn(async move { crate::net::apply(&app).await });
        }
        Body::SyncVms(s) => {
            let old = crate::vm::accept(app, s);
            let app = app.clone();
            tokio::spawn(async move {
                match old {
                    Ok(old) => {
                        crate::vm::settle(&app, old).await;
                        reply(&app, ack(Ok(None)));
                    }
                    Err(e) => reply(&app, ack::<Option<String>>(Err(e))),
                }
            });
        }
        Body::SyncTunnel(t) => {
            let saved = crate::tunnel::accept(app, t);
            let app = app.clone();
            tokio::spawn(async move {
                let r = match saved {
                    Ok(()) => crate::tunnel::apply(&app).await,
                    Err(e) => Err(e),
                };
                reply(&app, ack::<Option<String>>(r.map(|()| None)));
            });
        }
        Body::StartJob(j) => {
            crate::jobs::start(app, j);
            reply(app, ack(Ok(None)));
        }
        Body::CancelJob(j) => app.jobs.cancel(&j.job_id),
        Body::RevokeSessions(r) => app.revoke(r.user_id, r.server_id),
        body => {
            let app = app.clone();
            tokio::spawn(async move {
                let r: anyhow::Result<Option<String>> = match body {
                    Body::Power(p) => {
                        crate::server::power(&app, &p.server_id, &p.action).await.map(|()| None)
                    }
                    Body::SendCommand(c) => match app.server(&c.server_id) {
                        Some(s) if c.hide.is_empty() => s.send(&c.command).await.map(|()| None),
                        Some(s) => s.ask(&c.command, &c.hide).await.map(|()| None),
                        None => Err(anyhow::anyhow!("not_found")),
                    },
                    Body::RemoveServer(r) => app.remove(&r.server_id, r.delete_files).await.map(|()| None),
                    Body::Diagnose(_) => Ok(Some(crate::stats::diagnose(&app).await)),
                    Body::CheckPaths(c) => Ok(Some(crate::import::check(&app.cfg, &c.paths).to_string())),
                    Body::ReadConfig(_) => toml::to_string_pretty(&app.cfg)
                        .map(|t| Some(serde_json::json!({ "config": t }).to_string()))
                        .map_err(Into::into),
                    Body::VmPower(p) => crate::vm::power(&app, &p.vm_id, &p.action).await.map(|()| None),
                    Body::VmCheck(_) => Ok(Some(crate::vm::host::check(&app).await.to_string())),
                    Body::VmReach(r) => crate::vm::peer::reach(&r.peer.unwrap_or_default()).await.map(Some),
                    Body::TunnelCheck(_) => Ok(Some(crate::tunnel::state(&app).await.to_string())),
                    Body::VmLog(l) => crate::vm::log(&app, &l.vm_id).map(Some),
                    Body::UpdateDaemon(u) => request_update(&app.cfg, &u.version).map(|()| None),
                    Body::OpenTunnel(t) => {
                        if let Err(e) = tunnel(&app, &t.tunnel_id, &t.secret).await {
                            tracing::debug!("tunnel: {e:#}");
                        }
                        return;
                    }
                    _ => Err(anyhow::anyhow!("unsupported")),
                };
                reply(&app, ack(r));
            });
        }
    }
}
/// The daemon does not replace itself. The updater service checks the signature, swaps the file and restarts it.
fn request_update(cfg: &crate::config::Config, version: &str) -> anyhow::Result<()> {
    let dir =
        cfg.update_dir.as_deref().filter(|d| d.is_dir()).ok_or_else(|| {
            anyhow::anyhow!("update_manual: this node was not installed with the installer")
        })?;
    anyhow::ensure!(
        !version.is_empty() && version.bytes().all(|b| b.is_ascii_alphanumeric() || b".-+".contains(&b)),
        "invalid_version"
    );
    let f = dir.join("request.json");
    std::fs::write(
        f.with_extension("tmp"),
        serde_json::json!({ "component": "daemon", "version": version }).to_string(),
    )?;
    Ok(std::fs::rename(f.with_extension("tmp"), f)?)
}
pub async fn report(app: &Arc<App>) {
    let servers = app
        .servers()
        .iter()
        .map(|s| ServerState {
            server_id: s.id.clone(),
            generation: s.spec().generation,
            state: s.state().into(),
            storage: s.spec().storage.clone(),
        })
        .collect();
    let saved = app.store.jobs().unwrap_or_default();
    app.link
        .send(Body::StateReport(StateReport { servers, jobs: saved.iter().map(|j| j.0.clone()).collect() }));
    crate::jobs::resend(app, saved);
    while let Ok(list) = app.store.outbox()
        && let Some(last) = list.last().map(|l| l.0)
    {
        for (_, b) in &list {
            if let Ok(e) = Envelope::decode(&**b)
                && !app.link.post(e)
            {
                return;
            }
        }
        let _ = app.store.outbox_drop(last);
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}
/// Serves this node's HTTP API over a socket the panel asked for.
async fn tunnel(app: &Arc<App>, id: &str, secret: &str) -> anyhow::Result<()> {
    let ws = dial(app, "/api/node/v1/tunnel", &[("x-tunnel-id", id), ("x-tunnel-secret", secret)]).await?;
    let (near, far) = tokio::io::duplex(256 << 10);
    let (mut tx, mut rx) = ws.split();
    let (mut r, mut w) = tokio::io::split(far);
    let up = async {
        use tokio::io::AsyncReadExt;
        let mut buf = bytes::BytesMut::with_capacity(64 << 10);
        loop {
            buf.reserve(64 << 10);
            if r.read_buf(&mut buf).await? == 0 {
                break;
            }
            tx.send(tungstenite::Message::Binary(buf.split().freeze())).await?;
        }
        tx.close().await?;
        anyhow::Ok(())
    };
    let down = async {
        use tokio::io::AsyncWriteExt;
        while let Some(m) = rx.next().await {
            match m? {
                tungstenite::Message::Binary(b) => w.write_all(&b).await?,
                tungstenite::Message::Close(_) => break,
                _ => {}
            }
        }
        w.shutdown().await?;
        anyhow::Ok(())
    };
    // An upgraded connection outlives the HTTP server, so only the two pumps decide when the tunnel ends.
    tokio::spawn(crate::api::serve(app.clone(), near, None));
    tokio::pin!(up, down);
    tokio::select! { _ = &mut up => { let _ = tokio::time::timeout(Duration::from_secs(5), down).await; } _ = &mut down => {} }
    Ok(())
}
