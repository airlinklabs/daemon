//! Backups in the open restic format: incremental, compressed, encrypted and verifiable.
//! Reading and writing server files goes through [`Root`], never through paths, so a server cannot
//! trick a backup into copying files of the host.

use crate::app::App;
use crate::console::{Event, plain};
use crate::jobs::{Ctx, Done, Fail};
use crate::server::Server;
use airlink_fs::{Cancel, Entry, Kind, Root};
use airlink_proto::{
    BackupJob, BackupRepo, BlobOp, BlobRequest, ForgetBackupJob, RestoreJob, RollbackJob, envelope::Body,
};
use bytes::Bytes;
use rustic_core::repofile::{Metadata, Node, NodeType, SnapshotFile};
use rustic_core::{
    BackupOptions, BytesList, CheckOptions, ConfigOptions, Credentials, ErrorKind, FileType, Id, KeyOptions,
    LsOptions, OpenStatus, Progress, ProgressBars, ProgressType, PruneOptions, ReadBackend, ReadSource,
    ReadSourceEntry, ReadSourceOpen, Repository, RepositoryBackends, RepositoryOptions, RusticError,
    RusticProgress, RusticResult, WriteBackend,
};
use serde_json::{Value, json};
use std::collections::HashMap;
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, LazyLock, Mutex};
use std::time::Duration;

/// Where repository files live. The panel hands out one-time addresses for remote storage,
/// so a node never holds storage credentials.
#[derive(Clone)]
pub enum Storage {
    Local(PathBuf),
    Panel { app: Arc<App>, repo: String, rt: tokio::runtime::Handle },
}
#[derive(Clone)]
struct Backend {
    s: Storage,
    cancel: Option<Arc<crate::jobs::Stop>>,
}
impl std::fmt::Debug for Backend {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("storage")
    }
}
type Any = Box<dyn std::error::Error + Send + Sync>;
fn wrap<T>(r: Result<T, Any>) -> RusticResult<T> {
    r.map_err(|e| {
        let t = e.to_string();
        Box::new(
            *RusticError::with_source(ErrorKind::Backend, "Storage: {reason}", e).attach_context("reason", t),
        )
    })
}
fn key(t: FileType, id: &Id) -> String {
    let h = id.to_hex();
    let h = h.as_str();
    match t {
        FileType::Config => "config".into(),
        FileType::Pack => format!("data/{}/{h}", &h[..2]),
        t => format!("{}/{h}", t.dirname()),
    }
}

impl Storage {
    /// Runs one operation on remote storage and retries what may be temporary.
    fn remote(
        &self,
        method: &str,
        key: &str,
        range: Option<(u32, u32)>,
        body: Option<Vec<Bytes>>,
    ) -> Result<Bytes, Any> {
        let Self::Panel { app, repo, rt } = self else { return Err("not remote".into()) };
        rt.block_on(async {
            let mut last: Any = "".into();
            for wait in [0, 1, 3, 10, 30] {
                tokio::time::sleep(Duration::from_secs(wait)).await;
                let r = async {
                    let Body::BlobResult(r) = app
                        .link
                        .request(
                            Body::BlobRequest(BlobRequest {
                                repo_id: repo.clone(),
                                ops: vec![BlobOp {
                                    method: method.into(),
                                    key: key.into(),
                                    prefix: String::new(),
                                }],
                            }),
                            Duration::from_secs(30),
                        )
                        .await?
                    else {
                        anyhow::bail!("unexpected answer")
                    };
                    if !r.error.is_empty() {
                        anyhow::bail!(r.error);
                    }
                    let url = r.urls.first().ok_or_else(|| anyhow::anyhow!("no address"))?;
                    let url =
                        if url.starts_with('/') { format!("{}{url}", app.cfg.origin()) } else { url.clone() };
                    let mut q = app.http.request(method.parse()?, url).timeout(Duration::from_secs(1800));
                    if let Some((o, l)) = range {
                        q = q.header("range", format!("bytes={o}-{}", u64::from(o) + u64::from(l) - 1));
                    }
                    if let Some(b) = &body {
                        let n: usize = b.iter().map(Bytes::len).sum();
                        q = q.header("content-length", n).body(reqwest::Body::wrap_stream(
                            futures_util::stream::iter(b.clone().into_iter().map(Ok::<_, std::io::Error>)),
                        ));
                    }
                    let r = q.send().await?;
                    if method == "DELETE" && r.status() == 404 {
                        return Ok(Bytes::new());
                    }
                    anyhow::Ok(r.error_for_status()?.bytes().await?)
                }
                .await;
                match r {
                    Ok(b) => return Ok(b),
                    Err(e) => last = e.into(),
                }
            }
            Err(last)
        })
    }
    fn list(&self, prefix: &str) -> Result<Vec<(String, u64)>, Any> {
        match self {
            Self::Local(d) => {
                let mut out = Vec::new();
                let dir = d.join(prefix);
                if prefix == "config" {
                    return Ok(std::fs::metadata(&dir)
                        .map(|m| vec![("config".into(), m.len())])
                        .unwrap_or_default());
                }
                let mut stack = vec![dir];
                while let Some(d) = stack.pop() {
                    let it = match std::fs::read_dir(&d) {
                        Ok(i) => i,
                        Err(e) if e.kind() == std::io::ErrorKind::NotFound => continue,
                        Err(e) => return Err(e.into()),
                    };
                    for e in it {
                        let e = e?;
                        let m = e.metadata()?;
                        if m.is_dir() {
                            stack.push(e.path());
                        } else if let Some(n) = e.file_name().to_str().filter(|n| !n.ends_with(".tmp")) {
                            out.push((n.to_owned(), m.len()));
                        }
                    }
                }
                Ok(out)
            }
            Self::Panel { app, repo, rt } => rt.block_on(async {
                match app
                    .link
                    .request(
                        Body::BlobRequest(BlobRequest {
                            repo_id: repo.clone(),
                            ops: vec![BlobOp {
                                method: "LIST".into(),
                                key: String::new(),
                                prefix: prefix.into(),
                            }],
                        }),
                        Duration::from_secs(120),
                    )
                    .await?
                {
                    Body::BlobResult(r) if r.error.is_empty() => Ok(r
                        .items
                        .into_iter()
                        .map(|i| (i.key.rsplit('/').next().unwrap_or(&i.key).to_owned(), i.size))
                        .collect()),
                    Body::BlobResult(r) => Err(r.error.into()),
                    _ => Err("unexpected answer".into()),
                }
            }),
        }
    }
    fn get(&self, key: &str, range: Option<(u32, u32)>) -> Result<Bytes, Any> {
        match self {
            Self::Local(d) => {
                let mut f = std::fs::File::open(d.join(key))?;
                if let Some((o, l)) = range {
                    use std::os::unix::fs::FileExt;
                    let mut b = vec![0; l as usize];
                    f.read_exact_at(&mut b, o.into())?;
                    Ok(b.into())
                } else {
                    let mut b = Vec::new();
                    f.read_to_end(&mut b)?;
                    Ok(b.into())
                }
            }
            Self::Panel { .. } => self.remote("GET", key, range, None),
        }
    }
    fn put(&self, key: &str, data: BytesList) -> Result<(), Any> {
        match self {
            Self::Local(d) => {
                let p = d.join(key);
                let dir = p.parent().ok_or("bad key")?;
                std::fs::create_dir_all(dir)?;
                let tmp = p.with_extension("tmp");
                let mut f = std::fs::File::create(&tmp)?;
                for b in data.slice() {
                    f.write_all(b)?;
                }
                // Nothing refers to a file before it is safely on disk.
                f.sync_all()?;
                std::fs::rename(&tmp, &p)?;
                std::fs::File::open(dir)?.sync_all()?;
                Ok(())
            }
            Self::Panel { .. } => self.remote("PUT", key, None, Some(data.into_vec())).map(drop),
        }
    }
    fn delete(&self, key: &str) -> Result<(), Any> {
        match self {
            Self::Local(d) => match std::fs::remove_file(d.join(key)) {
                Err(e) if e.kind() != std::io::ErrorKind::NotFound => Err(e.into()),
                _ => Ok(()),
            },
            Self::Panel { .. } => self.remote("DELETE", key, None, None).map(drop),
        }
    }
}
impl ReadBackend for Backend {
    fn location(&self) -> String {
        "airlink".into()
    }
    fn list_with_size(&self, t: FileType) -> RusticResult<Vec<(Id, u32)>> {
        let l = wrap(self.s.list(match t {
            FileType::Config => "config",
            t => t.dirname(),
        }))?;
        if t == FileType::Config {
            return Ok(l.first().map(|x| (Id::default(), x.1 as u32)).into_iter().collect());
        }
        Ok(l.into_iter().filter_map(|(n, s)| Some((n.parse().ok()?, s as u32))).collect())
    }
    fn read_full(&self, t: FileType, id: &Id) -> RusticResult<Bytes> {
        wrap(self.s.get(&key(t, id), None))
    }
    fn read_partial(&self, t: FileType, id: &Id, _c: bool, offset: u32, length: u32) -> RusticResult<Bytes> {
        wrap(self.s.get(&key(t, id), Some((offset, length))))
    }
    fn warmup_path(&self, t: FileType, id: &Id) -> String {
        key(t, id)
    }
}
impl WriteBackend for Backend {
    fn write_bytes(&self, t: FileType, id: &Id, _c: bool, content: BytesList) -> RusticResult<()> {
        if self.cancel.as_ref().is_some_and(|c| c.cancelled()) {
            return wrap(Err("cancelled".into()));
        }
        wrap(self.s.put(&key(t, id), content))
    }
    fn remove(&self, t: FileType, id: &Id, _c: bool) -> RusticResult<()> {
        wrap(self.s.delete(&key(t, id)))
    }
}

/// The files of one server as backup source, sorted so unchanged files are recognized.
struct Source {
    root: Root,
    ignore: Option<globset::GlobSet>,
    size: u64,
}
struct Walk {
    root: Root,
    ignore: Option<globset::GlobSet>,
    stack: Vec<std::vec::IntoIter<(String, Entry)>>,
}
struct Reader {
    root: Root,
    path: String,
}
impl ReadSourceOpen for Reader {
    type Reader = std::fs::File;
    fn open(self) -> RusticResult<std::fs::File> {
        wrap(self.root.read(&self.path).map_err(Into::into))
    }
}
fn children(root: &Root, dir: &str) -> std::io::Result<std::vec::IntoIter<(String, Entry)>> {
    let mut l: Vec<_> = root
        .list(dir)?
        .into_iter()
        .map(|e| (if dir.is_empty() { e.name.clone() } else { format!("{dir}/{}", e.name) }, e))
        .collect();
    l.sort_by(|a, b| a.1.name.cmp(&b.1.name));
    Ok(l.into_iter())
}
impl Iterator for Walk {
    type Item = RusticResult<ReadSourceEntry<Reader>>;
    fn next(&mut self) -> Option<Self::Item> {
        loop {
            let Some((path, e)) = self.stack.last_mut()?.next() else {
                self.stack.pop();
                continue;
            };
            if self.ignore.as_ref().is_some_and(|g| g.is_match(&path)) {
                continue;
            }
            let node_type = match e.kind {
                Kind::File => NodeType::File,
                Kind::Dir => NodeType::Dir,
                Kind::Symlink => NodeType::from_link(Path::new(e.target.as_deref().unwrap_or(""))),
                Kind::Other => continue,
            };
            if e.kind == Kind::Dir
                && let Ok(c) = children(&self.root, &path)
            {
                self.stack.push(c);
            }
            let at = rustic_core::jiff::Timestamp::new(e.mtime, e.mtime_nsec as i32).ok();
            let meta = Metadata {
                mode: Some(e.mode),
                mtime: at,
                ctime: at,
                inode: e.ino,
                size: if e.kind == Kind::File { e.size } else { 0 },
                links: 1,
                ..Default::default()
            };
            let open = (e.kind == Kind::File).then(|| Reader { root: self.root.clone(), path: path.clone() });
            return Some(Ok(ReadSourceEntry {
                path: Path::new("/server").join(&path),
                node: Node::new_node(e.name.as_ref(), node_type, meta),
                open,
            }));
        }
    }
}
impl ReadSource for Source {
    type Open = Reader;
    type Iter = Walk;
    fn size(&self) -> RusticResult<Option<u64>> {
        Ok(Some(self.size))
    }
    fn entries(&self) -> Walk {
        Walk {
            root: self.root.clone(),
            ignore: self.ignore.clone(),
            stack: children(&self.root, "").ok().into_iter().collect(),
        }
    }
}

struct Bars(Option<Arc<Ctx>>);
impl std::fmt::Debug for Bars {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("bars")
    }
}
impl ProgressBars for Bars {
    fn progress(&self, t: ProgressType, _p: &str) -> Progress {
        match (&self.0, t) {
            (Some(c), ProgressType::Bytes) => Progress::new(Bar(c.clone())),
            _ => Progress::hidden(),
        }
    }
}
struct Bar(Arc<Ctx>);
impl std::fmt::Debug for Bar {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("bar")
    }
}
impl RusticProgress for Bar {
    fn is_hidden(&self) -> bool {
        false
    }
    fn set_length(&self, n: u64) {
        self.0.progress(0, n, "bytes");
    }
    fn set_title(&self, _t: &str) {}
    fn inc(&self, n: u64) {
        self.0.add(n);
    }
    fn finish(&self) {}
}

pub fn globs(list: &[String]) -> Option<globset::GlobSet> {
    let mut b = globset::GlobSetBuilder::new();
    for l in list.iter().map(|l| l.trim()).filter(|l| !l.is_empty() && !l.starts_with('#')) {
        let any = !l.trim_end_matches('/').contains('/');
        let l = l.trim_matches('/');
        for p in [l.to_owned(), format!("{l}/**")] {
            let p = if any { format!("**/{p}") } else { p };
            if let Ok(g) = globset::GlobBuilder::new(&p).literal_separator(true).build() {
                b.add(g);
            }
        }
    }
    b.build().ok().filter(|g| !g.is_empty())
}
/// Repositories are locked inside this process; no other node ever writes to the same one.
fn lock(repo: &str) -> Arc<Mutex<()>> {
    static L: LazyLock<Mutex<HashMap<String, Arc<Mutex<()>>>>> = LazyLock::new(Mutex::default);
    L.lock().unwrap_or_else(|e| e.into_inner()).entry(repo.into()).or_default().clone()
}
pub fn storage(app: &Arc<App>, server: &str, r: &BackupRepo) -> anyhow::Result<Storage> {
    anyhow::ensure!(
        !r.repo_id.is_empty() && r.repo_id.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-'),
        "invalid repository id"
    );
    Ok(match r.kind.as_str() {
        "local" => Storage::Local(crate::storage::backups(app, server, &r.storage)?.join(&r.repo_id)),
        "panel" => Storage::Panel {
            app: app.clone(),
            repo: r.repo_id.clone(),
            rt: tokio::runtime::Handle::current(),
        },
        k => anyhow::bail!("unsupported: storage {k}"),
    })
}
fn open(
    s: Storage,
    password: &str,
    create: bool,
    ctx: Option<Arc<Ctx>>,
) -> RusticResult<Repository<OpenStatus>> {
    let be = Arc::new(Backend { s, cancel: ctx.as_ref().map(|c| c.cancel.clone()) });
    let repo = Repository::new_with_progress(
        &RepositoryOptions::default().no_cache(true),
        &RepositoryBackends::new(be, None),
        Bars(ctx),
    )?;
    let cred = Credentials::password(password);
    if create && repo.config_id()?.is_none() {
        repo.init(&cred, &KeyOptions::default(), &ConfigOptions::default())
    } else {
        repo.open(&cred)
    }
}
impl From<Box<RusticError>> for Fail {
    fn from(e: Box<RusticError>) -> Self {
        let t = e.to_string();
        tracing::debug!("{t}");
        Self::new(
            "backup_failed",
            t.lines().filter(|l| !l.trim().is_empty()).take(6).collect::<Vec<_>>().join(" "),
        )
    }
}

/// Asks the game to write its data and pause saving while files are copied.
async fn pause(s: &Arc<Server>, c: &Ctx) -> bool {
    let spec = s.spec();
    let Some(h) = spec.backup_hooks.as_ref().filter(|h| !h.before.is_empty() && s.state() == "running")
    else {
        return false;
    };
    let mut rx = s.console.tx.subscribe();
    for l in &h.before {
        let _ = s.send(l).await;
    }
    if !h.wait_for.is_empty() {
        let hit = |t: &str| {
            h.wait_for.strip_prefix("regex:").map_or_else(
                || t.contains(&h.wait_for),
                |r| regex::Regex::new(r).is_ok_and(|r| r.is_match(t)),
            )
        };
        let wait = async {
            while let Ok(e) = rx.recv().await {
                if let Event::Lines(l) = e
                    && l.iter().any(|l| hit(&plain(&l.x)))
                {
                    return;
                }
            }
        };
        if tokio::time::timeout(Duration::from_secs(60), wait).await.is_err() {
            c.log("The game did not confirm saving in time. The backup continues.");
        }
    }
    true
}
async fn resume(s: &Arc<Server>) {
    if let Some(h) = &s.spec().backup_hooks {
        for l in &h.after {
            let _ = s.send(l).await;
        }
    }
}

/// Writes one snapshot of a folder, usually the files of the server.
pub async fn save(c: &Arc<Ctx>, root: Root, store: Storage, repo: BackupRepo, j: BackupJob) -> Done {
    let c2 = c.clone();
    tokio::task::spawn_blocking(move || -> Done {
        let l = lock(&repo.repo_id);
        let _l = l.lock().unwrap_or_else(|e| e.into_inner());
        let c = c2;
        let ignore = globs(&j.ignore);
        let size = root.usage("/", &*c.cancel)?.0;
        c.phase("uploading");
        let repo = open(store, &repo.password, true, Some(c.clone()))?.to_indexed_ids()?;
        let snap =
            SnapshotFile { hostname: c.server.id.clone(), label: j.backup_id.clone(), ..Default::default() };
        let src = Source { root: root.clone(), ignore, size };
        let done = repo.archive(&BackupOptions::default().no_scan(false), &src, snap, &[PathBuf::from("/server")]);
        c.check()?;
        let s = done?;
        let sum = s.summary.unwrap_or_default();
        Ok(json!({ "snapshotId": s.id.to_hex().as_str(), "size": sum.total_bytes_processed, "added": sum.data_added_packed, "files": sum.total_files_processed }))
    }).await.map_err(|e| Fail::new("internal", e.to_string()))?
}
pub async fn create(c: Arc<Ctx>, j: BackupJob) -> Done {
    let repo = j.repo.clone().ok_or_else(|| Fail::new("invalid", "missing repository"))?;
    if repo.kind == "local" {
        crate::storage::gather_backups(&c, &repo.storage).await?;
    }
    let store = storage(&c.app, &c.server.id, &repo)?;
    let _busy = if j.consistent && !c.server.is_active() { Some(c.server.reserve("backup")?) } else { None };
    c.phase("preparing");
    let paused = j.consistent && pause(&c.server, &c).await;
    let r = save(&c, c.server.files.clone(), store, repo, j).await;
    if paused {
        resume(&c.server).await;
    }
    r
}
/// Stops the server, lets `work` change its files and starts it again if it was running.
/// `work` gets a flag that it sets once files change. Until then a failure leaves the server as it was.
async fn while_stopped(
    c: Arc<Ctx>,
    work: impl FnOnce(&Arc<Ctx>, &AtomicBool) -> Done + Send + 'static,
) -> Done {
    let busy = c.server.reserve("restore")?;
    let was = c.server.is_active();
    let touched = Arc::new(AtomicBool::new(false));
    let t = touched.clone();
    c.phase("stopping");
    c.server.stop(&c.app).await?;
    let c2 = c.clone();
    let r = tokio::task::spawn_blocking(move || {
        c2.phase("preparing");
        work(&c2, &t)
    })
    .await
    .map_err(|e| Fail::new("internal", e.to_string()))?;
    c.server.measure(&c.app).await;
    drop(busy);
    // Half restored files must not run: a world could be damaged for good.
    if was && (r.is_ok() || !touched.load(Ordering::Relaxed)) {
        let (s, app) = (c.server.clone(), c.app.clone());
        tokio::spawn(async move {
            let _ = s.start(&app).await;
        });
    }
    r
}
/// Puts one entry of a snapshot into the folder. `dump` writes the content of a file.
fn put_back(
    f: &Root,
    p: &str,
    n: &Node,
    dump: impl FnOnce(&mut std::fs::File) -> RusticResult<()>,
) -> Result<(), Fail> {
    match &n.node_type {
        NodeType::Dir => f.mkdirs(p)?,
        NodeType::File => {
            if let Some((d, _)) = p.rsplit_once('/') {
                f.mkdirs(d)?;
            }
            let mut out = f.create(p)?;
            dump(out.file())?;
            if let Some(m) = n.meta.mode {
                out.mode = m & 0o777;
            }
            if let Some(t) = &n.meta.mtime {
                let _ = out.file().set_modified(
                    std::time::UNIX_EPOCH + Duration::from_millis(t.as_millisecond().max(0) as u64),
                );
            }
            out.commit(true)?;
        }
        NodeType::Symlink { linktarget, .. } => {
            let _ = f.remove(p, &(), &mut || {});
            f.symlink(linktarget, p)?;
        }
        _ => {}
    }
    Ok(())
}
pub async fn restore(c: Arc<Ctx>, j: RestoreJob) -> Done {
    let repo = j.repo.clone().ok_or_else(|| Fail::new("invalid", "missing repository"))?;
    let store = storage(&c.app, &c.server.id, &repo)?;
    while_stopped(c, move |c, touched| {
        let repo = open(store, &repo.password, false, None)?.to_indexed()?;
        let snap = repo.get_snapshot_from_str(&j.snapshot_id, |_| true)?;
        let top = repo.node_from_snapshot_and_path(&snap, "/server")?;
        let want: Vec<String> = j.paths.iter().map(|p| p.trim_matches('/').to_owned()).collect();
        let picked = |p: &str| {
            want.is_empty()
                || want
                    .iter()
                    .any(|w| p == w || p.strip_prefix(w.as_str()).is_some_and(|r| r.starts_with('/')))
        };
        let mut list = Vec::new();
        let mut total = 0;
        for x in repo.ls(&top, &LsOptions::default())? {
            let (p, n) = x?;
            let p = p.to_string_lossy().trim_start_matches('/').to_owned();
            if picked(&p) {
                total += n.meta.size;
                list.push((p, n));
            }
        }
        if list.is_empty() && !want.is_empty() {
            return Err(Fail::new("file_not_found", "The selected files are not in this backup."));
        }
        touched.store(true, Ordering::Relaxed);
        // Everything is checked for readability first, so a damaged backup never replaces working files.
        if want.is_empty() && j.wipe {
            c.phase("wiping");
            c.server.files.clear(&*c.cancel)?;
        }
        c.phase("restoring");
        c.progress(0, total, "bytes");
        for (p, n) in &list {
            c.check()?;
            put_back(&c.server.files, p, n, |f| repo.dump(n, f))?;
            if n.node_type == NodeType::File {
                c.add(n.meta.size);
            }
        }
        Ok(json!({ "files": list.len(), "size": total }))
    })
    .await
}
pub async fn rollback(c: Arc<Ctx>, j: RollbackJob) -> Done {
    let repo = j.repo.clone().ok_or_else(|| Fail::new("invalid", "missing repository"))?;
    let store = storage(&c.app, &c.server.id, &repo)?;
    while_stopped(c, move |c, touched| {
        let (changed, removed) = rewind(
            store,
            &repo.password,
            &j.snapshot_id,
            &c.server.files,
            globs(&j.keep).as_ref(),
            &*c.cancel,
            &mut |total| {
                touched.store(true, Ordering::Relaxed);
                c.phase("restoring");
                c.progress(0, total, "bytes");
            },
            &mut |n| c.add(n),
        )?;
        c.check()?;
        Ok(json!({ "files": changed, "removed": removed }))
    })
    .await
}
/// Makes a folder equal to a snapshot and leaves alone what matches `keep`. Returns how many files went back and how many entries went away.
#[allow(clippy::too_many_arguments)]
fn rewind(
    store: Storage,
    password: &str,
    snapshot: &str,
    f: &Root,
    keep: Option<&globset::GlobSet>,
    cancel: &dyn Cancel,
    begin: &mut dyn FnMut(u64),
    on: &mut dyn FnMut(u64),
) -> Result<(u64, u64), Fail> {
    let repo = open(store, password, false, None)?.to_indexed()?;
    let snap = repo.get_snapshot_from_str(snapshot, |_| true)?;
    let top = repo.node_from_snapshot_and_path(&snap, "/server")?;
    let mut then = std::collections::BTreeMap::new();
    for x in repo.ls(&top, &LsOptions::default())? {
        let (p, n) = x?;
        let p = p.to_string_lossy().trim_start_matches('/').to_owned();
        if !p.is_empty() && !keep.is_some_and(|k| k.is_match(&p)) {
            then.insert(p, n);
        }
    }
    let same = |e: &Entry, n: &Node| match (&e.kind, &n.node_type) {
        (Kind::Dir, NodeType::Dir) => true,
        (Kind::File, NodeType::File) => {
            e.size == n.meta.size
                && n.meta.mtime.as_ref().is_some_and(|t| {
                    t.as_millisecond() == e.mtime * 1000 + i64::from(e.mtime_nsec) / 1_000_000
                })
        }
        _ => false,
    };
    // Looks at everything before the first change.
    let mut gone = Vec::new();
    let mut stack = vec![children(f, "")?];
    while let Some(l) = stack.last_mut() {
        let Some((p, e)) = l.next() else {
            stack.pop();
            continue;
        };
        if cancel.cancelled() {
            return Err(Fail::new("cancelled", "cancelled"));
        }
        if keep.is_some_and(|k| k.is_match(&p)) {
            continue;
        }
        match then.get(&p) {
            Some(n) if same(&e, n) => {
                // Folders stay in the list, so an empty one is never missing.
                if e.kind == Kind::File {
                    then.remove(&p);
                }
            }
            // A file that changed is replaced in one step below.
            Some(n) if e.kind == Kind::File && n.node_type == NodeType::File => {}
            _ => gone.push((p.clone(), e.kind == Kind::Dir)),
        }
        if e.kind == Kind::Dir {
            stack.push(children(f, &p)?);
        }
    }
    begin(then.values().map(|n| n.meta.size).sum());
    let mut removed = 0;
    // From the inside out. A folder that still has something to keep stays.
    for (p, dir) in gone.iter().rev() {
        if *dir {
            removed += u64::from(f.rmdir(p).is_ok());
        } else {
            f.remove(p, cancel, &mut || {})?;
            removed += 1;
        }
    }
    let mut changed = 0;
    for (p, n) in &then {
        if cancel.cancelled() {
            return Err(Fail::new("cancelled", "cancelled"));
        }
        put_back(f, p, n, |o| repo.dump(n, o))?;
        if n.node_type != NodeType::Dir {
            changed += 1;
            on(n.meta.size);
        }
    }
    Ok((changed, removed))
}
pub async fn forget(c: Arc<Ctx>, j: ForgetBackupJob) -> Done {
    let repo = j.repo.clone().ok_or_else(|| Fail::new("invalid", "missing repository"))?;
    let store = storage(&c.app, &c.server.id, &repo)?;
    c.phase("deleting");
    tokio::task::spawn_blocking(move || -> Done {
        let l = lock(&repo.repo_id);
        let _l = l.lock().unwrap_or_else(|e| e.into_inner());
        remove(store, &repo.password, &j.snapshot_id)?;
        Ok(Value::Null)
    })
    .await
    .map_err(|e| Fail::new("internal", e.to_string()))?
}
fn remove(store: Storage, password: &str, id: &str) -> RusticResult<()> {
    let repo = open(store, password, false, None)?;
    match repo.get_snapshot_from_str(id, |_| true) {
        Ok(s) => repo.delete_snapshots(&[s.id])?,
        Err(e) => tracing::info!("snapshot is already gone: {e}"),
    }
    let mut o = PruneOptions::default();
    // Safe without a waiting period, because the lock keeps other writers out.
    o.instant_delete = true;
    o.keep_pack = rustic_core::jiff::Span::new();
    let plan = repo.prune_plan(&o)?;
    repo.prune(&o, plan)
}
pub fn verify(store: Storage, password: &str) -> RusticResult<()> {
    let mut o = CheckOptions::default();
    o.read_data = true;
    open(store, password, false, None)?.check(o)?.is_ok()
}
/// Lists one folder of a backup.
pub fn browse(store: Storage, password: &str, snapshot: &str, path: &str) -> Result<Value, Fail> {
    let repo = open(store, password, false, None)?.to_indexed()?;
    let snap = repo.get_snapshot_from_str(snapshot, |_| true)?;
    let node = repo.node_from_snapshot_and_path(
        &snap,
        format!("/server/{}", path.trim_matches('/')).trim_end_matches('/'),
    )?;
    let tree = node.subtree.ok_or_else(|| Fail::new("not_a_folder", "not a folder"))?;
    Ok(
        json!({ "entries": repo.get_tree(&tree)?.nodes.iter().map(|n| json!({ "name": n.name().to_string_lossy(), "kind": match n.node_type { NodeType::Dir => "dir", NodeType::File => "file", _ => "link" }, "size": n.meta.size, "modified": n.meta.mtime.as_ref().map(|t| t.as_millisecond()) })).collect::<Vec<_>>() }),
    )
}
/// Streams a backup as `.tar.gz`, for downloads.
pub fn export(store: Storage, password: &str, snapshot: &str, out: impl Write) -> Result<(), Fail> {
    let repo = open(store, password, false, None)?.to_indexed()?;
    let snap = repo.get_snapshot_from_str(snapshot, |_| true)?;
    let top = repo.node_from_snapshot_and_path(&snap, "/server")?;
    let mut t = tar::Builder::new(flate2::write::GzEncoder::new(
        std::io::BufWriter::with_capacity(128 << 10, out),
        flate2::Compression::new(4),
    ));
    for x in repo.ls(&top, &LsOptions::default())? {
        let (p, n) = x?;
        let p = p.to_string_lossy().trim_start_matches('/').to_owned();
        if p.is_empty() {
            continue;
        }
        let mut h = tar::Header::new_gnu();
        h.set_mode(n.meta.mode.unwrap_or(0o644) & 0o777);
        h.set_mtime(n.meta.mtime.as_ref().map_or(0, |t| t.as_second().max(0) as u64));
        h.set_size(0);
        match &n.node_type {
            NodeType::Dir => {
                h.set_entry_type(tar::EntryType::Directory);
                t.append_data(&mut h, format!("{p}/"), std::io::empty())?;
            }
            NodeType::Symlink { linktarget, .. } => {
                h.set_entry_type(tar::EntryType::Symlink);
                t.append_link(&mut h, &p, linktarget)?;
            }
            NodeType::File => {
                h.set_size(n.meta.size);
                let file = repo.open_file(&n)?;
                struct R<F> {
                    f: F,
                    at: usize,
                    size: u64,
                    buf: Bytes,
                }
                impl<F: FnMut(usize, usize) -> std::io::Result<Bytes>> Read for R<F> {
                    fn read(&mut self, b: &mut [u8]) -> std::io::Result<usize> {
                        if self.buf.is_empty() {
                            if self.at as u64 >= self.size {
                                return Ok(0);
                            }
                            self.buf = (self.f)(self.at, 1 << 20)?;
                            self.at += self.buf.len();
                        }
                        let n = b.len().min(self.buf.len());
                        b[..n].copy_from_slice(&self.buf.split_to(n));
                        Ok(n)
                    }
                }
                t.append_data(
                    &mut h,
                    &p,
                    R {
                        f: |o, l| repo.read_file_at(&file, o, l).map_err(std::io::Error::other),
                        at: 0,
                        size: n.meta.size,
                        buf: Bytes::new(),
                    },
                )?;
            }
            _ => {}
        }
    }
    t.into_inner()?.finish()?.flush()?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    fn put(r: &Root, p: &str, b: &[u8]) {
        if let Some((d, _)) = p.rsplit_once('/') {
            r.mkdirs(d).unwrap();
        }
        r.write(p, b).unwrap();
    }
    fn root(d: &Path) -> Root {
        std::fs::create_dir_all(d).unwrap();
        Root::open(d, rustix::process::getuid().as_raw(), rustix::process::getgid().as_raw()).unwrap()
    }
    fn save(s: &Storage, r: &Root, ignore: &[&str]) -> RusticResult<SnapshotFile> {
        let repo = open(s.clone(), "pw", true, None)?.to_indexed_ids()?;
        repo.archive(
            &BackupOptions::default(),
            &Source {
                root: r.clone(),
                ignore: globs(&ignore.iter().map(|s| s.to_string()).collect::<Vec<_>>()),
                size: 0,
            },
            SnapshotFile::default(),
            &[PathBuf::from("/server")],
        )
    }
    fn unpack(s: &Storage, id: &str) -> HashMap<String, Vec<u8>> {
        let mut o = Vec::new();
        export(s.clone(), "pw", id, &mut o).unwrap();
        tar::Archive::new(flate2::read::GzDecoder::new(&o[..]))
            .entries()
            .unwrap()
            .map(|e| {
                let mut e = e.unwrap();
                let mut b = Vec::new();
                e.read_to_end(&mut b).unwrap();
                (e.path().unwrap().to_string_lossy().into_owned(), b)
            })
            .collect()
    }
    #[test]
    fn incremental_backups_restore_exactly_and_survive_pruning() {
        let t = tempfile::tempdir().unwrap();
        let r = root(&t.path().join("files"));
        let s = Storage::Local(t.path().join("repo"));
        let big: Vec<u8> =
            (0..6_000_000u32).flat_map(|i| (i.wrapping_mul(2_654_435_761)).to_le_bytes()).collect();
        put(&r, "world/region/r.0.0.mca", &big);
        put(&r, "a.txt", b"one");
        put(&r, "logs/x.log", b"no");
        std::os::unix::fs::symlink("/etc/passwd", t.path().join("files/evil")).unwrap();
        let first = save(&s, &r, &["logs/"]).unwrap();
        put(&r, "a.txt", b"two");
        let second = save(&s, &r, &["logs/"]).unwrap();
        assert!(
            second.summary.as_ref().unwrap().data_added_packed < 100_000,
            "unchanged data must not be stored again"
        );
        let f = unpack(&s, first.id.to_hex().as_str());
        assert_eq!(
            (f["a.txt"].as_slice(), &f["world/region/r.0.0.mca"], f.contains_key("logs/x.log")),
            (&b"one"[..], &big, false)
        );
        assert!(f["evil"].is_empty(), "links are stored as links");
        remove(s.clone(), "pw", first.id.to_hex().as_str()).unwrap();
        assert_eq!(unpack(&s, second.id.to_hex().as_str())["a.txt"], b"two");
        verify(s.clone(), "pw").unwrap();
        assert!(open(s, "wrong", false, None).is_err());
    }
    #[test]
    fn a_rollback_undoes_changes_and_leaves_worlds_alone() {
        let t = tempfile::tempdir().unwrap();
        let r = root(&t.path().join("files"));
        let s = Storage::Local(t.path().join("repo"));
        let keep = ["/world/", "logs/", "*.db"];
        put(&r, "server.properties", b"motd=old");
        put(&r, "plugins/A/config.yml", b"a: 1");
        put(&r, "plugins/gone.jar", b"jar");
        put(&r, "same.txt", b"same");
        put(&r, "swap", b"a file");
        put(&r, "world/level.dat", b"day 1");
        r.mkdirs("empty").unwrap();
        let id = save(&s, &r, &keep).unwrap().id.to_hex().to_string();
        let inode = r.stat("same.txt").unwrap().ino;
        put(&r, "server.properties", b"motd=newer");
        put(&r, "plugins/A/config.yml", b"a: 22");
        put(&r, "plugins/New/config.yml", b"new");
        put(&r, "plugins/New/data.db", b"money");
        put(&r, "plugins/Other/lang/en.yml", b"new");
        put(&r, "world/level.dat", b"day 2");
        for p in ["plugins/gone.jar", "swap", "empty"] {
            r.remove(p, &(), &mut || {}).unwrap();
        }
        put(&r, "swap/inside", b"now a folder");
        std::os::unix::fs::symlink("/etc", t.path().join("files/link")).unwrap();
        let k = globs(&keep.map(String::from));
        let back = || {
            rewind(s.clone(), "pw", &id, &r, k.as_ref(), &(), &mut |_| {}, &mut |_| {}).map_err(|e| e.message)
        };
        assert_eq!(back().unwrap().0, 4);
        let read = |p: &str| r.read_limited(p, 100).map(|b| String::from_utf8(b).unwrap()).ok();
        for (p, now) in [
            ("server.properties", Some("motd=old")),
            ("plugins/A/config.yml", Some("a: 1")),
            ("plugins/gone.jar", Some("jar")),
            ("swap", Some("a file")),
            ("plugins/New/config.yml", None),
            ("plugins/New/data.db", Some("money")),
            ("world/level.dat", Some("day 2")),
        ] {
            assert_eq!(read(p).as_deref(), now, "{p}");
        }
        assert!(r.exists("empty") && !r.exists("plugins/Other") && !r.exists("link"));
        assert_eq!(r.stat("same.txt").unwrap().ino, inode, "what did not change is not written again");
        assert_eq!(back().unwrap(), (0, 0));
    }
    #[test]
    fn an_interrupted_backup_does_no_harm_and_damage_is_found() {
        let t = tempfile::tempdir().unwrap();
        let r = root(&t.path().join("files"));
        let dir = t.path().join("repo");
        let s = Storage::Local(dir.clone());
        put(&r, "a", b"kept");
        let good = save(&s, &r, &[]).unwrap();
        // Half-written leftovers of a crash: a temporary file and a pack nobody refers to.
        std::fs::create_dir_all(dir.join("data/ab")).unwrap();
        std::fs::write(dir.join("data/ab/x.tmp"), b"half").unwrap();
        put(&r, "b", b"later");
        let later = save(&s, &r, &[]).unwrap();
        assert_eq!(unpack(&s, good.id.to_hex().as_str())["a"], b"kept");
        assert_eq!(unpack(&s, later.id.to_hex().as_str())["b"], b"later");
        verify(s.clone(), "pw").unwrap();
        for d in std::fs::read_dir(dir.join("data")).unwrap() {
            for f in std::fs::read_dir(d.unwrap().path()).unwrap() {
                let p = f.unwrap().path();
                let mut b = std::fs::read(&p).unwrap();
                let n = b.len() / 3;
                b[n] ^= 0xff;
                std::fs::write(p, b).unwrap();
            }
        }
        assert!(verify(s, "pw").is_err());
    }
}
