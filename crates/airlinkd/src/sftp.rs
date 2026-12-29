//! SFTP. Every session is bound to one server, and the panel decides who may log in.

use crate::app::App;
use crate::files;
use crate::server::Server;
use airlink_fs::{Entry, Kind, Pending};
use airlink_proto::{SftpAuth, envelope::Body};
use russh::server::{Auth, ChannelOpenHandle, Msg, Session, VerifiedPublicKey};
use russh::{Channel, ChannelId};
use russh_sftp::protocol::{
    Attrs, Data, File as SFile, FileAttributes, Handle, Name, OpenFlags, SftpHandle, SftpString, Status,
    StatusCode, Version,
};
use serde_json::json;
use std::collections::{HashMap, HashSet};
use std::fs::File;
use std::net::{IpAddr, SocketAddr};
use std::os::unix::fs::FileExt;
use std::sync::{Arc, Mutex};
use std::time::Duration;

struct Login {
    server: Arc<Server>,
    user: String,
    permissions: HashSet<String>,
    ip: String,
}
struct Client {
    app: Arc<App>,
    ip: Option<IpAddr>,
    login: Option<Arc<Login>>,
    channels: HashMap<ChannelId, Channel<Msg>>,
}
static PER_IP: Mutex<Option<HashMap<IpAddr, u32>>> = Mutex::new(None);

pub async fn listen(app: Arc<App>) -> anyhow::Result<()> {
    let path = app.cfg.data_dir.join("ssh_host_key");
    let seed: [u8; 32] = match std::fs::read(&path) {
        Ok(b) => b.as_slice().try_into()?,
        Err(_) => {
            let s = crate::identity::random::<32>();
            use std::io::Write;
            use std::os::unix::fs::OpenOptionsExt;
            std::fs::OpenOptions::new()
                .create(true)
                .write(true)
                .truncate(true)
                .mode(0o600)
                .open(&path)?
                .write_all(&s)?;
            s
        }
    };
    let key = russh::keys::PrivateKey::from(russh::keys::ssh_key::private::Ed25519Keypair::from_seed(&seed));
    let fingerprint = key.public_key().fingerprint(Default::default());
    let mut conf = russh::server::Config::default();
    conf.keys = vec![key];
    conf.auth_rejection_time = Duration::from_secs(2);
    conf.auth_rejection_time_initial = Some(Duration::ZERO);
    conf.max_auth_attempts = 6;
    conf.inactivity_timeout = Some(Duration::from_secs(900));
    conf.keepalive_interval = Some(Duration::from_secs(60));
    conf.nodelay = true;
    conf.window_size = 8 << 20;
    conf.maximum_packet_size = 65_535;
    let conf = Arc::new(conf);
    let l = tokio::net::TcpListener::bind(&app.cfg.sftp.listen)
        .await
        .map_err(|e| anyhow::anyhow!("cannot listen on {}: {e}", app.cfg.sftp.listen))?;
    tracing::info!(listen = app.cfg.sftp.listen, %fingerprint, "SFTP is ready");
    loop {
        let Ok((s, addr)) = l.accept().await else {
            tokio::time::sleep(Duration::from_millis(100)).await;
            continue;
        };
        if !enter(addr) {
            continue;
        }
        let (conf, app) = (conf.clone(), app.clone());
        tokio::spawn(async move {
            let c = Client { app, ip: Some(addr.ip()), login: None, channels: HashMap::new() };
            if let Ok(s) = russh::server::run_stream(conf, s, c).await {
                let _ = s.await;
            }
            if let Some(n) =
                PER_IP.lock().unwrap_or_else(|e| e.into_inner()).get_or_insert_default().get_mut(&addr.ip())
            {
                *n = n.saturating_sub(1);
            }
        });
    }
}
fn enter(a: SocketAddr) -> bool {
    let mut m = PER_IP.lock().unwrap_or_else(|e| e.into_inner());
    let m = m.get_or_insert_default();
    m.retain(|_, n| *n > 0);
    let n = m.entry(a.ip()).or_default();
    if *n >= 32 {
        return false;
    }
    *n += 1;
    true
}

impl Client {
    async fn login(&mut self, user: &str, password: &str, key: &str) -> Auth {
        let ip = self.ip.map(|i| i.to_string()).unwrap_or_default();
        let ask = Body::SftpAuth(SftpAuth {
            username: user.into(),
            password: password.into(),
            public_key: key.into(),
            ip: ip.clone(),
        });
        if let Ok(Body::SftpAuthResult(r)) = self.app.link.request(ask, Duration::from_secs(10)).await
            && r.ok
            && let Some(server) = self.app.server(&r.server_id)
        {
            self.app.audit(&server.id, &r.user_id, &ip, "sftp.login", json!({}));
            self.login = Some(Arc::new(Login {
                server,
                user: r.user_id,
                permissions: r.permissions.into_iter().collect(),
                ip,
            }));
            return Auth::Accept;
        }
        Auth::reject()
    }
}
impl russh::server::Handler for Client {
    type Error = russh::Error;
    async fn auth_password(&mut self, user: &str, password: &str) -> Result<Auth, Self::Error> {
        Ok(self.login(user, password, "").await)
    }
    async fn auth_publickey(&mut self, user: &str, key: VerifiedPublicKey<'_>) -> Result<Auth, Self::Error> {
        let k = key.public_key.to_openssh().unwrap_or_default();
        let k = k.split(' ').take(2).collect::<Vec<_>>().join(" ");
        Ok(self.login(user, "", &k).await)
    }
    async fn channel_open_session(
        &mut self,
        channel: Channel<Msg>,
        reply: ChannelOpenHandle,
        _s: &mut Session,
    ) -> Result<(), Self::Error> {
        self.channels.insert(channel.id(), channel);
        reply.accept().await;
        Ok(())
    }
    async fn subsystem_request(
        &mut self,
        id: ChannelId,
        name: &str,
        session: &mut Session,
    ) -> Result<(), Self::Error> {
        let (Some(login), Some(ch), "sftp") = (self.login.clone(), self.channels.remove(&id), name) else {
            session.channel_failure(id)?;
            return Ok(());
        };
        session.channel_success(id)?;
        let app = self.app.clone();
        let handle = session.handle();
        tokio::spawn(async move {
            let mut revoked = app.revoke.subscribe();
            let (user, server) = (login.user.clone(), login.server.id.clone());
            let work = russh_sftp::server::run(
                ch.into_stream(),
                Sftp { app, l: login, open: HashMap::new(), next: 0 },
            );
            let gone = async {
                loop {
                    match revoked.recv().await {
                        Ok((u, s)) if (u.is_empty() || u == user) && (s.is_empty() || s == server) => return,
                        Err(tokio::sync::broadcast::error::RecvError::Closed) => return,
                        _ => {}
                    }
                }
            };
            tokio::select! { _ = work => {} _ = gone => { let _ = handle.disconnect(russh::Disconnect::ByApplication, "Access was revoked.".into(), "en".into()).await; } }
        });
        Ok(())
    }
}

enum Open {
    Read(File),
    New(Box<Pending>, String),
    Update(File, String),
    Dir(Vec<Entry>),
}
struct Sftp {
    app: Arc<App>,
    l: Arc<Login>,
    open: HashMap<Vec<u8>, Open>,
    next: u64,
}
type R<T> = Result<T, StatusCode>;
fn code(e: std::io::Error) -> StatusCode {
    use std::io::ErrorKind as K;
    match e.kind() {
        K::NotFound => StatusCode::NoSuchFile,
        K::PermissionDenied => StatusCode::PermissionDenied,
        _ => StatusCode::Failure,
    }
}
fn ok(id: u32) -> Status {
    Status { id, status_code: StatusCode::Ok, error_message: "Ok".into(), language_tag: "en".into() }
}
/// Clients send `..`; it is resolved as text here, and the kernel enforces the boundary afterwards.
fn norm(p: &SftpString) -> R<String> {
    let s = std::str::from_utf8(p.as_bytes()).map_err(|_| StatusCode::BadMessage)?;
    let mut out: Vec<&str> = Vec::new();
    for c in s.split('/') {
        match c {
            "" | "." => {}
            ".." => {
                out.pop();
            }
            c => out.push(c),
        }
    }
    Ok(out.join("/"))
}
fn attrs(e: &Entry) -> FileAttributes {
    let t = match e.kind {
        Kind::Dir => 0o040_000,
        Kind::Symlink => 0o120_000,
        Kind::File => 0o100_000,
        Kind::Other => 0,
    };
    FileAttributes {
        size: Some(e.size),
        uid: Some(0),
        gid: Some(0),
        user: Some("container".into()),
        group: Some("container".into()),
        permissions: Some(t | e.mode),
        atime: Some(e.mtime as u32),
        mtime: Some(e.mtime as u32),
    }
}
impl Sftp {
    fn can(&self, p: &str) -> R<()> {
        if self.l.permissions.contains(p) { Ok(()) } else { Err(StatusCode::PermissionDenied) }
    }
    fn path(&self, p: &SftpString, perm: &str) -> R<String> {
        self.can(perm)?;
        let p = norm(p)?;
        if self.l.server.denied(&p) {
            return Err(StatusCode::PermissionDenied);
        }
        Ok(p)
    }
    fn audit(&self, action: &str, v: serde_json::Value) {
        self.app.audit(&self.l.server.id, &self.l.user, &self.l.ip, action, v);
    }
    fn add(&mut self, id: u32, o: Open) -> R<Handle> {
        if self.open.len() >= 256 {
            return Err(StatusCode::Failure);
        }
        self.next += 1;
        let h = self.next.to_string();
        self.open.insert(h.clone().into_bytes(), o);
        Ok(Handle { id, handle: h.into() })
    }
    fn look(&self, p: &str, follow: bool) -> R<FileAttributes> {
        // A file that is still being uploaded has its final name only in this session.
        if let Some(Open::New(f, _)) = self.open.values().find(|o| matches!(o, Open::New(_, n) if n == p)) {
            let _ = f;
            return Ok(FileAttributes {
                size: Some(0),
                permissions: Some(0o100_644),
                ..FileAttributes::empty()
            });
        }
        let s = &self.l.server.files;
        let e = s.stat(p).map_err(code)?;
        if follow && e.kind == Kind::Symlink {
            if let Ok(f) = s.read(p) {
                let m = f.metadata().map_err(code)?;
                return Ok(FileAttributes::from(&m));
            }
            if s.dir(p).is_ok() {
                return Ok(FileAttributes { permissions: Some(0o040_755), ..attrs(&e) });
            }
            return Err(StatusCode::NoSuchFile);
        }
        Ok(attrs(&e))
    }
    fn set(&self, p: &str, a: &FileAttributes) -> R<()> {
        if let Some(m) = a.permissions {
            self.l.server.files.chmod(p, m & 0o777).map_err(code)?;
        }
        if let Some(0) = a.size {
            self.l.server.files.write(p, b"").map_err(code)?;
        }
        Ok(())
    }
}
impl russh_sftp::server::Handler for Sftp {
    type Error = StatusCode;
    fn unimplemented(&self) -> StatusCode {
        StatusCode::OpUnsupported
    }
    async fn init(&mut self, _v: u32, _e: HashMap<String, String>) -> R<Version> {
        Ok(Version::new())
    }
    async fn realpath(&mut self, id: u32, path: SftpString) -> R<Name> {
        let p = norm(&path)?;
        Ok(Name { id, files: vec![SFile::new(format!("/{p}"), FileAttributes::empty())] })
    }
    async fn open(&mut self, id: u32, name: SftpString, f: OpenFlags, _a: FileAttributes) -> R<Handle> {
        let s = self.l.server.clone();
        if !f.contains(OpenFlags::WRITE) {
            let p = self.path(&name, "server.files.read")?;
            let file = s.files.read(&p).map_err(code)?;
            self.audit("files.download", json!({ "path": p, "via": "sftp" }));
            return self.add(id, Open::Read(file));
        }
        let p = self.path(&name, "server.files.write")?;
        files::room(&s, 1).map_err(code)?;
        let exists = s.files.exists(&p);
        if f.contains(OpenFlags::EXCLUDE) && exists || !f.contains(OpenFlags::CREATE) && !exists {
            return Err(StatusCode::Failure);
        }
        let o = if !exists || f.contains(OpenFlags::TRUNCATE) {
            Open::New(Box::new(s.files.create(&p).map_err(code)?), p)
        } else {
            Open::Update(s.files.update(&p).map_err(code)?, p)
        };
        self.add(id, o)
    }
    async fn close(&mut self, id: u32, h: SftpHandle) -> R<Status> {
        match self.open.remove(h.as_bytes()) {
            Some(Open::New(f, p)) => {
                let e = f.commit(true).map_err(code)?;
                self.audit("files.upload", json!({ "path": p, "size": e.size, "via": "sftp" }));
            }
            Some(Open::Update(_, p)) => self.audit("files.write", json!({ "path": p, "via": "sftp" })),
            Some(_) => {}
            None => return Err(StatusCode::Failure),
        }
        Ok(ok(id))
    }
    async fn read(&mut self, id: u32, h: SftpHandle, offset: u64, len: u32) -> R<Data> {
        let f = match self.open.get_mut(h.as_bytes()) {
            Some(Open::Read(f) | Open::Update(f, _)) => f,
            Some(Open::New(f, _)) => f.file(),
            _ => return Err(StatusCode::Failure),
        };
        let mut data = vec![0; len.min(256 << 10) as usize];
        let n = tokio::task::block_in_place(|| f.read_at(&mut data, offset)).map_err(code)?;
        if n == 0 {
            return Err(StatusCode::Eof);
        }
        data.truncate(n);
        Ok(Data { id, data })
    }
    async fn write(&mut self, id: u32, h: SftpHandle, offset: u64, data: Vec<u8>) -> R<Status> {
        files::room(&self.l.server, data.len() as u64).map_err(code)?;
        let f = match self.open.get_mut(h.as_bytes()) {
            Some(Open::Update(f, _)) => f,
            Some(Open::New(f, _)) => f.file(),
            _ => return Err(StatusCode::Failure),
        };
        tokio::task::block_in_place(|| f.write_all_at(&data, offset)).map_err(code)?;
        files::used(&self.l.server, data.len() as u64);
        Ok(ok(id))
    }
    async fn lstat(&mut self, id: u32, p: SftpString) -> R<Attrs> {
        self.can("server.files.read")?;
        Ok(Attrs { id, attrs: self.look(&norm(&p)?, false)? })
    }
    async fn stat(&mut self, id: u32, p: SftpString) -> R<Attrs> {
        self.can("server.files.read")?;
        Ok(Attrs { id, attrs: self.look(&norm(&p)?, true)? })
    }
    async fn fstat(&mut self, id: u32, h: SftpHandle) -> R<Attrs> {
        let f = match self.open.get_mut(h.as_bytes()) {
            Some(Open::Read(f) | Open::Update(f, _)) => f,
            Some(Open::New(f, _)) => f.file(),
            _ => return Err(StatusCode::Failure),
        };
        Ok(Attrs { id, attrs: FileAttributes::from(&f.metadata().map_err(code)?) })
    }
    async fn setstat(&mut self, id: u32, p: SftpString, a: FileAttributes) -> R<Status> {
        let p = self.path(&p, "server.files.write")?;
        self.set(&p, &a)?;
        Ok(ok(id))
    }
    async fn fsetstat(&mut self, id: u32, h: SftpHandle, a: FileAttributes) -> R<Status> {
        self.can("server.files.write")?;
        match self.open.get_mut(h.as_bytes()) {
            Some(Open::New(f, _)) => {
                if let Some(m) = a.permissions {
                    f.mode = m & 0o777;
                }
                if let Some(n) = a.size {
                    f.file().set_len(n).map_err(code)?;
                }
            }
            Some(Open::Update(f, _)) => {
                if let Some(n) = a.size {
                    f.set_len(n).map_err(code)?;
                }
            }
            _ => return Err(StatusCode::Failure),
        }
        Ok(ok(id))
    }
    async fn opendir(&mut self, id: u32, p: SftpString) -> R<Handle> {
        self.can("server.files.read")?;
        let (s, p) = (self.l.server.clone(), norm(&p)?);
        let l = tokio::task::spawn_blocking(move || s.files.list(&p))
            .await
            .map_err(|_| StatusCode::Failure)?
            .map_err(code)?;
        self.add(id, Open::Dir(l))
    }
    async fn readdir(&mut self, id: u32, h: SftpHandle) -> R<Name> {
        let Some(Open::Dir(l)) = self.open.get_mut(h.as_bytes()) else { return Err(StatusCode::Failure) };
        if l.is_empty() {
            return Err(StatusCode::Eof);
        }
        let part = l.split_off(l.len().saturating_sub(200));
        Ok(Name { id, files: part.iter().map(|e| SFile::new(e.name.clone(), attrs(e))).collect() })
    }
    async fn remove(&mut self, id: u32, p: SftpString) -> R<Status> {
        let p = self.path(&p, "server.files.delete")?;
        if self.l.server.files.stat(&p).map_err(code)?.kind == Kind::Dir {
            return Err(StatusCode::Failure);
        }
        files::delete(&self.app, &self.l.server, &p, false, &self.l.user, &(), &mut || {}).map_err(code)?;
        self.audit("files.delete", json!({ "path": p, "via": "sftp" }));
        Ok(ok(id))
    }
    async fn mkdir(&mut self, id: u32, p: SftpString, _a: FileAttributes) -> R<Status> {
        let p = self.path(&p, "server.files.write")?;
        if self.l.server.files.exists(&p) {
            return Err(StatusCode::Failure);
        }
        self.l.server.files.mkdirs(&p).map_err(code)?;
        self.audit("files.mkdir", json!({ "path": p, "via": "sftp" }));
        Ok(ok(id))
    }
    async fn rmdir(&mut self, id: u32, p: SftpString) -> R<Status> {
        let p = self.path(&p, "server.files.delete")?;
        self.l.server.files.rmdir(&p).map_err(code)?;
        self.audit("files.delete", json!({ "path": p, "via": "sftp" }));
        Ok(ok(id))
    }
    async fn rename(&mut self, id: u32, a: SftpString, b: SftpString) -> R<Status> {
        let (a, b) = (self.path(&a, "server.files.write")?, self.path(&b, "server.files.write")?);
        self.l.server.files.rename(&a, &b, false).map_err(code)?;
        self.audit("files.move", json!({ "items": [[a, b]], "via": "sftp" }));
        Ok(ok(id))
    }
    async fn readlink(&mut self, id: u32, p: SftpString) -> R<Name> {
        let p = self.path(&p, "server.files.read")?;
        let e = self.l.server.files.stat(&p).map_err(code)?;
        Ok(Name {
            id,
            files: vec![SFile::new(e.target.ok_or(StatusCode::Failure)?, FileAttributes::empty())],
        })
    }
    async fn symlink(&mut self, id: u32, target: SftpString, link: SftpString) -> R<Status> {
        let l = self.path(&link, "server.files.write")?;
        self.l.server.files.symlink(&String::from_utf8_lossy(target.as_bytes()), &l).map_err(code)?;
        Ok(ok(id))
    }
}
