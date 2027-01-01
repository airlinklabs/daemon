//! Long operations. Results are stored until the panel confirms them, so nothing is lost in between.

use crate::app::App;
use crate::console::Console;
use crate::runtime::Create;
use crate::server::Server;
use crate::{fetch, files};
use airlink_proto::{Ack, JobUpdate, Message, StartJob, envelope::Body, start_job::Job};
use futures_util::StreamExt;
use serde_json::{Value, json};
use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

pub struct Ctx {
    pub app: Arc<App>,
    pub id: String,
    pub server: Of,
    pub cancel: Arc<Stop>,
    progress: Mutex<JobUpdate>,
    dirty: AtomicBool,
}
/// The server a job belongs to. Jobs for virtual machines have none and run in code that never asks for it.
pub struct Of(Option<Arc<Server>>);
impl std::ops::Deref for Of {
    type Target = Arc<Server>;
    fn deref(&self) -> &Arc<Server> {
        self.0.as_ref().expect("this job has no server")
    }
}
#[derive(Default)]
pub struct Stop {
    flag: AtomicBool,
    wake: tokio::sync::Notify,
}
impl Stop {
    pub fn set(&self) {
        self.flag.store(true, Ordering::Relaxed);
        self.wake.notify_waiters();
    }
    pub async fn wait(&self) {
        loop {
            let n = self.wake.notified();
            if airlink_fs::Cancel::cancelled(self) {
                return;
            }
            tokio::select! { _ = n => {} _ = tokio::time::sleep(Duration::from_secs(1)) => {} }
        }
    }
}
impl airlink_fs::Cancel for Stop {
    fn cancelled(&self) -> bool {
        self.flag.load(Ordering::Relaxed)
    }
}
#[derive(Debug)]
pub struct Fail {
    pub code: String,
    pub message: String,
}
impl Fail {
    pub fn new(code: &str, message: impl Into<String>) -> Self {
        Self { code: code.into(), message: message.into() }
    }
}
impl From<std::io::Error> for Fail {
    fn from(e: std::io::Error) -> Self {
        Self::new(crate::api::io_code(&e).1, e.to_string())
    }
}
impl From<anyhow::Error> for Fail {
    fn from(e: anyhow::Error) -> Self {
        let t = format!("{e:#}");
        match t.split_once(": ").filter(|(c, _)| c.bytes().all(|b| b.is_ascii_lowercase() || b == b'_')) {
            Some((c, m)) => Self::new(c, m),
            None if t.bytes().all(|b| b.is_ascii_lowercase() || b == b'_') => Self::new(&t, t.clone()),
            None => Self::new("failed", t),
        }
    }
}
impl From<reqwest::Error> for Fail {
    fn from(e: reqwest::Error) -> Self {
        let t = format!("{:#}", anyhow::Error::from(e));
        if t.contains("address_blocked") {
            Self::new("address_blocked", "This address is not public.")
        } else {
            Self::new("download_failed", t)
        }
    }
}
pub type Done = Result<Value, Fail>;

impl Ctx {
    fn edit(&self, f: impl FnOnce(&mut JobUpdate)) {
        f(&mut self.progress.lock().unwrap_or_else(|e| e.into_inner()));
        self.dirty.store(true, Ordering::Relaxed);
    }
    pub fn phase(&self, p: &str) {
        self.edit(|u| {
            u.phase = p.into();
            u.done = 0;
            u.total = 0;
            u.unit.clear();
        });
    }
    pub fn progress(&self, done: u64, total: u64, unit: &str) {
        self.edit(|u| {
            u.done = done;
            u.total = total;
            if u.unit != unit {
                u.unit = unit.into();
            }
        });
    }
    pub fn add(&self, n: u64) {
        self.edit(|u| u.done += n);
    }
    pub fn log(&self, line: impl Into<String>) {
        self.edit(|u| {
            if u.log.len() < 5000 {
                u.log.push(line.into())
            }
        });
    }
    pub fn check(&self) -> Result<(), Fail> {
        if airlink_fs::Cancel::cancelled(&*self.cancel) {
            Err(Fail::new("cancelled", "Cancelled."))
        } else {
            Ok(())
        }
    }
    fn flush(&self) {
        if self.dirty.swap(false, Ordering::Relaxed) {
            let mut u = self.progress.lock().unwrap_or_else(|e| e.into_inner());
            let msg = u.clone();
            if self.app.link.send(Body::JobUpdate(msg)) {
                u.log.clear();
            }
        }
    }
    /// Runs file work on a blocking thread.
    pub async fn blocking<T: Send + 'static>(
        self: &Arc<Self>,
        f: impl FnOnce(&Ctx) -> std::io::Result<T> + Send + 'static,
    ) -> Result<T, Fail> {
        let c = self.clone();
        let r = tokio::task::spawn_blocking(move || f(&c))
            .await
            .map_err(|e| Fail::new("failed", e.to_string()))?;
        self.check()?;
        Ok(r?)
    }
}

#[derive(Default)]
pub struct Jobs(Mutex<HashMap<String, (String, Arc<Stop>)>>);
impl Jobs {
    pub fn cancel(&self, id: &str) {
        if let Some((_, c)) = self.0.lock().unwrap_or_else(|e| e.into_inner()).get(id) {
            c.set();
        }
    }
    pub fn cancel_server(&self, id: &str) {
        for (s, c) in self.0.lock().unwrap_or_else(|e| e.into_inner()).values() {
            if s == id {
                c.set();
            }
        }
    }
}
fn finished(app: &Arc<App>, u: JobUpdate) {
    let app = app.clone();
    tokio::spawn(async move {
        if let Ok(Body::Ack(Ack { ok: true, .. })) =
            app.link.request(Body::JobUpdate(u.clone()), Duration::from_secs(30)).await
        {
            let _ = app.store.job_acked(&u.job_id);
        }
    });
}
/// After reconnecting: deliver results the panel has not confirmed.
pub fn resend(app: &Arc<App>, saved: Vec<(String, u32, Option<Vec<u8>>)>) {
    for (_, _, f) in saved {
        if let Some(u) = f.and_then(|b| JobUpdate::decode(&*b).ok()) {
            finished(app, u);
        }
    }
}
/// Jobs that were running when the daemon stopped.
pub fn recover(app: &Arc<App>) {
    for (id, _, f) in app.store.jobs().unwrap_or_default() {
        if f.is_none() {
            let u = JobUpdate {
                job_id: id.clone(),
                status: "failed".into(),
                error_code: "interrupted".into(),
                error_message: "The daemon was restarted while this job was running.".into(),
                ..Default::default()
            };
            let _ = app.store.job_finished(&id, &u.encode_to_vec());
        }
    }
}

pub fn start(app: &Arc<App>, j: StartJob) {
    let fail = |code: &str, m: &str| {
        let u = JobUpdate {
            job_id: j.job_id.clone(),
            status: "failed".into(),
            error_code: code.into(),
            error_message: m.into(),
            ..Default::default()
        };
        let _ = app.store.job_started(&j.job_id, j.attempt);
        let _ = app.store.job_finished(&j.job_id, &u.encode_to_vec());
        finished(app, u);
    };
    let mut running = app.jobs.0.lock().unwrap_or_else(|e| e.into_inner());
    if running.contains_key(&j.job_id) {
        return;
    }
    // The same attempt again means the panel missed the result.
    if let Some((_, _, Some(b))) =
        app.store.jobs().unwrap_or_default().into_iter().find(|(id, a, _)| *id == j.job_id && *a == j.attempt)
    {
        if let Ok(u) = JobUpdate::decode(&*b) {
            finished(app, u);
        }
        return;
    }
    let server = app.server(&j.server_id);
    if server.is_none() && !matches!(j.job, Some(Job::Vm(_))) {
        let e = crate::storage::absent(app, &j.server_id).to_string();
        return if e.starts_with("storage_missing") {
            fail("storage_missing", "The disk with this server is not mounted.")
        } else {
            fail("server_not_found", "This node does not have the server.")
        };
    }
    let Some(job) = j.job else {
        return fail("unsupported", "This daemon does not know this kind of job. Update it.");
    };
    let _ = app.store.job_started(&j.job_id, j.attempt);
    let cancel = Arc::new(Stop::default());
    running.insert(j.job_id.clone(), (j.server_id.clone(), cancel.clone()));
    drop(running);
    let ctx = Arc::new(Ctx {
        app: app.clone(),
        id: j.job_id.clone(),
        server: Of(server),
        cancel,
        progress: Mutex::new(JobUpdate { job_id: j.job_id, status: "running".into(), ..Default::default() }),
        dirty: AtomicBool::new(true),
    });
    tokio::spawn(async move {
        let work = tokio::spawn(run(ctx.clone(), job));
        let ticker = async {
            loop {
                ctx.flush();
                tokio::time::sleep(Duration::from_millis(400)).await;
            }
        };
        let r = tokio::select! { r = work => r.unwrap_or_else(|e| Err(Fail::new("internal", e.to_string()))), _ = ticker => unreachable!() };
        let mut u = ctx.progress.lock().unwrap_or_else(|e| e.into_inner()).clone();
        match r {
            Ok(v) => {
                u.status = "succeeded".into();
                u.result_json = v.to_string();
            }
            Err(_) if airlink_fs::Cancel::cancelled(&*ctx.cancel) => u.status = "cancelled".into(),
            Err(e) => {
                u.status = "failed".into();
                u.error_code = e.code;
                u.error_message = e.message;
            }
        }
        let _ = ctx.app.store.job_finished(&ctx.id, &u.encode_to_vec());
        ctx.app.jobs.0.lock().unwrap_or_else(|e| e.into_inner()).remove(&ctx.id);
        finished(&ctx.app, u);
    });
}
async fn run(c: Arc<Ctx>, job: Job) -> Done {
    match job {
        Job::Install(j) => install(c, j).await,
        Job::Vm(j) => crate::vm::jobs::run(c, j).await,
        Job::MoveStorage(j) => crate::storage::relocate(c, j).await,
        Job::Archive(j) => {
            c.clone()
                .blocking(move |c| {
                    let s = &c.server;
                    files::denied(s, &j.target)?;
                    c.phase("packing");
                    let mut total = 0;
                    for p in &j.paths {
                        let p = files::join(&j.root, p);
                        let e = s.files.stat(&p)?;
                        total += if e.kind == airlink_fs::Kind::Dir {
                            s.files.usage(&p, &*c.cancel)?.0
                        } else {
                            e.size
                        };
                    }
                    c.progress(0, total, "bytes");
                    if let Some((d, _)) = j.target.rsplit_once('/') {
                        s.files.mkdirs(d)?;
                    }
                    let mut out = s.files.create(&j.target)?;
                    let fmt = if j.format.is_empty() { "tar.gz" } else { &j.format };
                    files::pack(
                        s,
                        &j.root,
                        &j.paths,
                        fmt,
                        Limited { w: out.file(), left: s.disk_left() },
                        &*c.cancel,
                        &mut |n| c.add(n),
                    )?;
                    let e = out.commit(false)?;
                    files::used(s, e.size);
                    Ok(json!({ "path": j.target, "size": e.size }))
                })
                .await
        }
        Job::Extract(j) => {
            c.clone()
                .blocking(move |c| {
                    let s = &c.server;
                    files::denied(s, &j.path)?;
                    c.phase("extracting");
                    c.progress(0, 0, "bytes");
                    s.files.mkdirs(&j.target)?;
                    let mut on = |n| {
                        c.add(n);
                        files::used(s, n);
                    };
                    let deny = |p: &str| s.denied(p);
                    let mut u = files::Unpack {
                        root: &s.files,
                        target: j.target.clone(),
                        left: s.disk_left(),
                        entries: 0,
                        cancel: &*c.cancel,
                        on: &mut on,
                        deny: &deny,
                    };
                    files::unpack(s, &j.path, &mut u)?;
                    Ok(json!({ "entries": u.entries }))
                })
                .await
        }
        Job::DeleteFiles(j) => {
            c.clone()
                .blocking(move |c| {
                    c.phase("deleting");
                    c.progress(0, j.paths.len() as u64, "items");
                    for p in &j.paths {
                        match files::delete(
                            &c.app,
                            &c.server,
                            &files::join(&j.root, p),
                            j.permanent,
                            "",
                            &*c.cancel,
                            &mut || {},
                        ) {
                            Err(e) if e.kind() != std::io::ErrorKind::NotFound => return Err(e),
                            _ => c.add(1),
                        }
                    }
                    Ok(Value::Null)
                })
                .await
        }
        Job::Copy(j) => {
            c.clone()
                .blocking(move |c| {
                    let s = &c.server;
                    c.phase("copying");
                    let list: Vec<_> = j.paths.iter().map(|p| files::join(&j.root, p)).collect();
                    let mut total = 0;
                    for p in &list {
                        files::denied(s, p)?;
                        let e = s.files.stat(p)?;
                        total += if e.kind == airlink_fs::Kind::Dir {
                            s.files.usage(p, &*c.cancel)?.0
                        } else {
                            e.size
                        };
                    }
                    files::room(s, total)?;
                    s.files.mkdirs(&j.target)?;
                    c.progress(0, total, "bytes");
                    for p in &list {
                        let name = p.rsplit('/').next().unwrap_or(p);
                        let mut to = files::join(&j.target, name);
                        // A copy next to the original gets a free name.
                        for n in 1..1000 {
                            if !s.files.exists(&to) {
                                break;
                            }
                            to = files::join(
                                &j.target,
                                &match name.rsplit_once('.').filter(|x| !x.0.is_empty()) {
                                    Some((a, b)) => format!("{a} ({n}).{b}"),
                                    None => format!("{name} ({n})"),
                                },
                            );
                        }
                        files::denied(s, &to)?;
                        s.files.copy(p, &to, &*c.cancel, &mut |n| {
                            c.add(n);
                            files::used(s, n);
                        })?;
                    }
                    Ok(Value::Null)
                })
                .await
        }
        Job::Backup(j) => crate::backup::create(c, j).await,
        Job::Restore(j) => crate::backup::restore(c, j).await,
        Job::Rollback(j) => crate::backup::rollback(c, j).await,
        Job::ForgetBackup(j) => crate::backup::forget(c, j).await,
        Job::Fetch(j) => fetch_file(c, j).await,
        Job::FetchMany(j) => fetch_many(c, j).await,
        Job::Import(j) => crate::import::run(c, j).await,
        Job::Script(j) => {
            c.phase("running");
            if let Some((d, _)) = j.output.rsplit_once('/') {
                c.server.files.mkdirs(d)?;
            }
            let code = once(
                &c,
                Once {
                    image: &j.image,
                    entrypoint: if j.shell == "bash" { "bash" } else { "sh" },
                    script: &j.script,
                    env: j.env.iter().map(|(k, v)| format!("{k}={v}")).collect(),
                    files: &c.server.dir.join("files"),
                    echo: false,
                },
            )
            .await?;
            if code != 0 {
                return Err(Fail::new(
                    "script_failed",
                    format!("The helper ended with exit code {code}. See the log."),
                ));
            }
            // The helper runs as root, so its files are handed to the server's user.
            let (s, o) = (c.server.clone(), j.output.clone());
            c.blocking(
                move |c| if o.is_empty() { s.files.chown_all(&*c.cancel) } else { s.files.own_file(&o) },
            )
            .await?;
            c.server.measure(&c.app).await;
            Ok(json!({ "path": j.output }))
        }
        Job::TransferSend(_) => crate::transfer::send(c).await,
        Job::TransferReceive(j) => crate::transfer::receive(c, j).await,
        Job::Scan(j) => crate::scan::run(c, j).await,
        Job::GitDeploy(j) => crate::git::deploy(c, j).await,
        #[allow(unreachable_patterns)]
        _ => Err(Fail::new("unsupported", "This daemon does not support this kind of job.")),
    }
}
struct Limited<W> {
    w: W,
    left: u64,
}
impl<W: std::io::Write> std::io::Write for Limited<W> {
    fn write(&mut self, b: &[u8]) -> std::io::Result<usize> {
        self.left = self.left.checked_sub(b.len() as u64).ok_or(std::io::ErrorKind::StorageFull)?;
        self.w.write(b)
    }
    fn flush(&mut self) -> std::io::Result<()> {
        self.w.flush()
    }
}

pub struct Once<'a> {
    pub image: &'a str,
    pub entrypoint: &'a str,
    pub script: &'a str,
    pub env: Vec<String>,
    pub files: &'a std::path::Path,
    pub echo: bool,
}
/// Runs one script in a short-lived container that sees only `files`. Returns its exit code, or -1 after four hours.
pub async fn once(c: &Arc<Ctx>, j: Once<'_>) -> Result<i64, Fail> {
    let (app, s): (_, &Arc<Server>) = (&c.app, &c.server);
    c.phase("downloading_image");
    if !app.rt.has_image(j.image).await {
        c.log(format!("Downloading image {}", j.image));
        let c2 = c.clone();
        tokio::select! { r = app.rt.pull(j.image, |a, b| c2.progress(a, b, "bytes")) => r.map_err(|e| Fail::new("image_unavailable", format!("{e:#}")))?, _ = c.cancel.wait() => return Err(Fail::new("cancelled", "Cancelled.")) }
    }
    c.phase("installing");
    app.rt.ensure_network(&s.net, &s.id).await?;
    crate::traffic::count(app, &s.id, &s.net.bridge);
    let name = format!("airlink-install-{}", s.id);
    app.rt.remove(&name).await?;
    let dir = s.dir.join("install");
    std::fs::create_dir_all(&dir)?;
    std::fs::write(dir.join("install.sh"), j.script.replace("\r\n", "\n"))?;
    let mut binds =
        vec![format!("{}:/mnt/server:rw", j.files.display()), format!("{}:/mnt/install:ro", dir.display())];
    binds.extend(app.cfg.docker.files.iter().map(|(h, c)| format!("{h}:{c}:ro")));
    let mut env: Vec<String> = app.cfg.docker.env.iter().map(|(k, v)| format!("{k}={v}")).collect();
    env.extend(j.env);
    let mut limits = s.spec().limits.clone().unwrap_or_default();
    // Installers unpack and compile, so they get at least 1 GB of memory and all cores.
    if limits.memory_bytes > 0 {
        limits.memory_bytes = limits.memory_bytes.max(1 << 30);
    }
    limits.cpu_percent = 0;
    limits.swap_bytes = 0;
    limits.pids = 2048;
    limits.oom_kill_disabled = false;
    limits.io_weight = 0;
    let ip = (u32::from(s.net.ip) + 1).into();
    app.rt
        .create(Create {
            name: name.clone(),
            server: &s.id,
            image: j.image,
            user: Some("0:0".into()),
            env,
            entrypoint: Some(vec![j.entrypoint.into()]),
            cmd: Some(vec!["/mnt/install/install.sh".into()]),
            binds,
            ports: vec![],
            net: &s.net,
            ip,
            limits,
            tmpfs_mb: 2048,
            working_dir: "/mnt/server",
            install: true,
        })
        .await?;
    let (mut out, stdin) = app.rt.attach(&name).await?;
    app.rt.start(&name).await?;
    drop(stdin);
    crate::net::apply(app).await;
    let lines = Console::new();
    let run = async {
        while let Some(b) = out.next().await {
            for l in lines.feed(&b).iter() {
                c.log(l.x.clone());
                if j.echo {
                    s.console.feed(format!("{}\n", l.x).as_bytes());
                }
            }
        }
        app.rt.wait(&name).await;
        app.rt.status(&name).await.ok().flatten().map_or(0, |s| s.exit_code)
    };
    let r = tokio::select! { r = run => Some(r), _ = c.cancel.wait() => None, _ = tokio::time::sleep(Duration::from_secs(4 * 3600)) => Some(-1) };
    app.rt.remove(&name).await?;
    let _ = std::fs::remove_dir_all(&dir);
    r.ok_or_else(|| Fail::new("cancelled", "Cancelled."))
}
async fn install(c: Arc<Ctx>, j: airlink_proto::InstallJob) -> Done {
    let (app, s) = (&c.app, &c.server);
    let guard = s.reserve("install")?;
    c.phase("stopping");
    s.stop(app).await?;
    let mut code = 0;
    if j.wipe {
        c.phase("wiping");
        let files = s.files.clone();
        c.blocking(move |c| files.clear(&*c.cancel)).await?;
    }
    if !j.image.is_empty() && !j.script.trim().is_empty() {
        code = once(
            &c,
            Once {
                image: &j.image,
                entrypoint: if j.entrypoint.is_empty() { "bash" } else { &j.entrypoint },
                script: &j.script,
                env: j.env.iter().map(|(k, v)| format!("{k}={v}")).collect(),
                files: &s.dir.join("files"),
                echo: true,
            },
        )
        .await?;
    }
    c.phase("finishing");
    let files = s.files.clone();
    c.blocking(move |c| files.chown_all(&*c.cancel)).await?;
    s.measure(app).await;
    // Many install scripts end with a non-zero status although everything worked, so it is only reported.
    if code == -1 {
        return Err(Fail::new("timeout", "The install script ran for more than four hours."));
    }
    if code != 0 {
        c.log(format!("The install script ended with exit code {code}."));
    }
    drop(guard);
    if j.start_after {
        let (s, app) = (Arc::<Server>::clone(s), app.clone());
        tokio::spawn(async move {
            let _ = s.start(&app).await;
        });
    }
    Ok(json!({ "exitCode": code }))
}
/// Downloads a set of files next to their targets first, so a failure in the middle changes nothing.
async fn fetch_many(c: Arc<Ctx>, j: airlink_proto::FetchManyJob) -> Done {
    use futures_util::{StreamExt, TryStreamExt};
    c.phase("downloading");
    c.progress(0, j.items.len() as u64, "files");
    let http = fetch::client(&c.app.cfg)?;
    let tmp = format!(".airlink-fetch-{}", c.id);
    let s = c.server.clone();
    let get = |(n, i): (usize, airlink_proto::fetch_many_job::Item)| {
        let (c, http, s, tmp) = (c.clone(), http.clone(), s.clone(), format!("{tmp}/{n}"));
        async move {
            files::denied(&s, &i.target)?;
            let url: reqwest::Url =
                i.url.parse().map_err(|_| Fail::new("invalid_url", "This is not a valid address."))?;
            if !fetch::allowed(&url) {
                return Err(Fail::new("address_blocked", "This address is not public."));
            }
            let mut r = http.get(url).send().await?.error_for_status()?;
            let mut p = s.files.create(&tmp)?;
            let (kind, want) = i.checksum.split_once(':').unwrap_or_default();
            let mut h = Hash::new(kind)?;
            let mut size = 0;
            while let Some(b) = r.chunk().await? {
                c.check()?;
                size += b.len() as u64;
                if size > s.disk_left() {
                    return Err(Fail::new("disk_full", "The disk limit of this server is reached."));
                }
                h.update(&b);
                std::io::Write::write_all(p.file(), &b)?;
            }
            if !want.is_empty() && !h.hex().eq_ignore_ascii_case(want) {
                return Err(Fail::new(
                    "checksum_mismatch",
                    format!("{} does not match its checksum.", i.target),
                ));
            }
            p.commit(true)?;
            files::used(&s, size);
            c.add(1);
            Ok::<_, Fail>((tmp, i.target))
        }
    };
    s.files.mkdirs(&tmp)?;
    let done: Result<Vec<_>, Fail> = futures_util::stream::iter(j.items.into_iter().enumerate())
        .map(get)
        .buffer_unordered(4)
        .try_collect()
        .await;
    let done = done.and_then(|l| {
        c.check()?;
        for p in &j.remove {
            if s.files.exists(p) {
                files::denied(&s, p)?;
                s.files.remove(p, &(), &mut || {})?;
            }
        }
        for (from, to) in &l {
            if let Some((d, _)) = to.rsplit_once('/') {
                s.files.mkdirs(d)?;
            }
            s.files.rename(from, to, true)?;
        }
        Ok(l.len())
    });
    let _ = s.files.remove(&tmp, &(), &mut || {});
    Ok(json!({ "files": done? }))
}
enum Hash {
    None,
    Sha1(sha1::Sha1),
    Sha256(sha2::Sha256),
    Sha512(sha2::Sha512),
}
impl Hash {
    fn new(k: &str) -> Result<Self, Fail> {
        use sha1::Digest;
        Ok(match k {
            "" => Self::None,
            "sha1" => Self::Sha1(sha1::Sha1::new()),
            "sha256" => Self::Sha256(sha2::Sha256::new()),
            "sha512" => Self::Sha512(sha2::Sha512::new()),
            _ => return Err(Fail::new("invalid_checksum", "Unknown checksum type.")),
        })
    }
    fn update(&mut self, b: &[u8]) {
        use sha1::Digest;
        match self {
            Self::None => {}
            Self::Sha1(h) => h.update(b),
            Self::Sha256(h) => h.update(b),
            Self::Sha512(h) => h.update(b),
        }
    }
    fn hex(self) -> String {
        use sha1::Digest;
        match self {
            Self::None => String::new(),
            Self::Sha1(h) => hex::encode(h.finalize()),
            Self::Sha256(h) => hex::encode(h.finalize()),
            Self::Sha512(h) => hex::encode(h.finalize()),
        }
    }
}
async fn fetch_file(c: Arc<Ctx>, j: airlink_proto::FetchJob) -> Done {
    let url: reqwest::Url =
        j.url.parse().map_err(|_| Fail::new("invalid_url", "This is not a valid address."))?;
    if !fetch::allowed(&url) {
        return Err(Fail::new("address_blocked", "This address is not public."));
    }
    c.phase("downloading");
    let r = tokio::select! { r = fetch::client(&c.app.cfg)?.get(url).send() => r?.error_for_status()?, _ = c.cancel.wait() => return Err(Fail::new("cancelled", "Cancelled.")) };
    let max = if j.max_bytes > 0 { j.max_bytes } else { u64::MAX }.min(c.server.disk_left());
    let total = r.content_length().unwrap_or(0);
    if total > max {
        return Err(Fail::new("disk_full", "The file is larger than the free space of this server."));
    }
    c.progress(0, total, "bytes");
    // A target that ends with a slash is a folder; the name then comes from the download.
    let path = if j.target.is_empty() || j.target.ends_with('/') {
        files::join(&j.target, &fetch::name(&r))
    } else {
        j.target.clone()
    };
    let s = c.server.clone();
    files::denied(&s, &path)?;
    if let Some((d, _)) = path.rsplit_once('/') {
        s.files.mkdirs(d)?;
    }
    let (tx, mut rx) = tokio::sync::mpsc::channel::<Option<bytes::Bytes>>(32);
    let (c2, p2, check) = (c.clone(), path.clone(), j.checksum.clone());
    let writer = tokio::task::spawn_blocking(move || -> Result<u64, Fail> {
        use sha1::Digest;
        use std::io::Write;
        let mut f = c2.server.files.create(&p2)?;
        let (mut a, mut b, mut d) = (sha1::Sha1::new(), sha2::Sha256::new(), sha2::Sha512::new());
        // Only an explicit end marker counts as complete; a dropped sender discards the file.
        loop {
            let Some(x) = rx.blocking_recv() else { return Err(Fail::new("cancelled", "Cancelled.")) };
            let Some(x) = x else { break };
            f.file().write_all(&x)?;
            if !check.is_empty() {
                a.update(&x);
                b.update(&x);
                d.update(&x);
            }
        }
        c2.check()?;
        if let Some((kind, want)) = check.split_once(':') {
            let got = match kind {
                "sha1" => hex::encode(a.finalize()),
                "sha256" => hex::encode(b.finalize()),
                "sha512" => hex::encode(d.finalize()),
                _ => return Err(Fail::new("invalid_checksum", "Unknown checksum type.")),
            };
            if !got.eq_ignore_ascii_case(want) {
                return Err(Fail::new(
                    "checksum_mismatch",
                    "The downloaded file does not match its checksum.",
                ));
            }
        }
        Ok(f.commit(true)?.size)
    });
    let mut stream = r.bytes_stream();
    let mut got = 0;
    let pump = async {
        while let Some(b) = stream.next().await {
            let b = b?;
            got += b.len() as u64;
            if got > max {
                return Err(Fail::new("disk_full", "The disk limit of this server is reached."));
            }
            c.add(b.len() as u64);
            if tx.send(Some(b)).await.is_err() {
                break;
            }
        }
        let _ = tx.send(None).await;
        Ok(())
    };
    let r = tokio::select! { r = pump => r, _ = c.cancel.wait() => Ok(()) };
    drop(tx);
    r?;
    let size = writer.await.map_err(|e| Fail::new("failed", e.to_string()))??;
    files::used(&s, size);
    if j.extract {
        let (dir, p) = (path.rsplit_once('/').map_or(String::new(), |x| x.0.into()), path.clone());
        c.phase("extracting");
        c.blocking(move |c| {
            let s = &c.server;
            let mut on = |n| c.add(n);
            let deny = |p: &str| s.denied(p);
            files::unpack(
                s,
                &p,
                &mut files::Unpack {
                    root: &s.files,
                    target: dir,
                    left: s.disk_left(),
                    entries: 0,
                    cancel: &*c.cancel,
                    on: &mut on,
                    deny: &deny,
                },
            )?;
            s.files.remove(&p, &(), &mut || {})
        })
        .await?;
    }
    Ok(json!({ "path": path, "size": size }))
}
