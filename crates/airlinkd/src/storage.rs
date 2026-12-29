//! On which disk a server and its backups are kept. Without a choice that is the data folder. Other disks are named
//! by their mount point, and only mounted disks that this node reported count, never a free path.
//!
//! The node itself remembers where the files of a server are. A disk that is missing never leads to an empty folder:
//! its servers wait until it is back.

use crate::app::App;
use crate::jobs::{Ctx, Done, Fail};
use crate::quota::Quota;
use crate::server::Server;
use airlink_fs::{Cancel, Root};
use airlink_proto::MoveStorageJob;
use serde_json::json;
use std::borrow::Cow;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

/// The folder of this node on a mounted disk. Other nodes may see the same disk, for example a network share, so
/// each one only ever touches its own folder.
fn own(app: &App, mount: &str) -> PathBuf {
    Path::new(mount).join("airlink").join(&app.cfg.panel.node_id)
}
fn mounted(mount: &str) -> anyhow::Result<()> {
    anyhow::ensure!(
        crate::vm::host::mounts().iter().any(|m| m.path == mount),
        "storage_missing: {mount} is not mounted"
    );
    Ok(())
}
fn on(app: &App, mount: &str) -> anyhow::Result<PathBuf> {
    mounted(mount)?;
    Ok(own(app, mount))
}
pub fn server_dir(app: &App, storage: &str, id: &str) -> anyhow::Result<PathBuf> {
    let base = if storage.is_empty() { app.cfg.data_dir.clone() } else { on(app, storage)? };
    Ok(base.join("servers").join(id))
}
pub fn backup_base(app: &App, storage: &str) -> anyhow::Result<PathBuf> {
    if storage.is_empty() { Ok(app.cfg.backup_dir()) } else { Ok(on(app, storage)?.join("backups")) }
}
/// Every folder that can hold files or backups of a server.
pub fn everywhere(app: &App, id: &str) -> Vec<PathBuf> {
    let mut l = vec![app.cfg.data_dir.join("servers").join(id), app.cfg.backup_dir().join(id)];
    for m in crate::vm::host::mounts() {
        let base = own(app, &m.path);
        l.extend([base.join("servers").join(id), base.join("backups").join(id)]);
    }
    l
}
fn filled(p: &Path) -> bool {
    std::fs::read_dir(p).is_ok_and(|mut d| d.next().is_some())
}
/// The backups of a server that are already here, wherever they are. New ones go to `wanted`.
pub fn backups(app: &App, id: &str, wanted: &str) -> anyhow::Result<PathBuf> {
    let first = backup_base(app, wanted).map(|b| b.join(id));
    if let Ok(p) = &first
        && filled(p)
    {
        return first;
    }
    let others = crate::vm::host::mounts().into_iter().map(|m| own(app, &m.path).join("backups"));
    match [app.cfg.backup_dir()].into_iter().chain(others).map(|b| b.join(id)).find(|p| filled(p)) {
        Some(p) => Ok(p),
        None => first,
    }
}
pub fn quota<'a>(app: &'a App, storage: &str, dir: &Path) -> Cow<'a, Quota> {
    if storage.is_empty() { Cow::Borrowed(&app.quota) } else { Cow::Owned(Quota::of(&app.cfg, dir)) }
}
/// Why a server is not here: unknown, or waiting for its disk.
pub fn absent(app: &App, id: &str) -> anyhow::Error {
    match app.store.servers().unwrap_or_default().into_iter().find(|s| s.spec.id == id && !s.removed) {
        Some(s) if !s.spec.storage.is_empty() => {
            anyhow::anyhow!("storage_missing: {} is not mounted", s.spec.storage)
        }
        _ => anyhow::anyhow!("not_found"),
    }
}

/// Size of a tree and a fingerprint that changes with every write to it.
fn look(r: &Root, cancel: &dyn Cancel) -> io::Result<(u64, u64)> {
    use std::hash::{DefaultHasher, Hash, Hasher};
    let (mut size, mut h) = (0, DefaultHasher::new());
    r.walk("/", cancel, &mut |p, e| {
        if e.kind == airlink_fs::Kind::File {
            size += e.size;
        }
        (p, e.size, e.mode, e.mtime, e.mtime_nsec, e.ino, &e.target).hash(&mut h);
        Ok(true)
    })?;
    Ok((size, h.finish()))
}
/// Copies a folder of ours to another disk and compares both. The original stays.
async fn copy(c: &Arc<Ctx>, from: PathBuf, to: PathBuf) -> Result<(u64, u64), Fail> {
    let clean = to.clone();
    let r = c
        .blocking(move |c| {
            use std::os::unix::fs::PermissionsExt;
            let a = Root::open(&from, 0, 0)?;
            let before = look(&a, &*c.cancel)?;
            // What an interrupted attempt left behind.
            match std::fs::remove_dir_all(&to) {
                Err(e) if e.kind() != io::ErrorKind::NotFound => return Err(e),
                _ => {}
            }
            std::fs::create_dir_all(&to)?;
            std::fs::set_permissions(&to, std::fs::Permissions::from_mode(0o700))?;
            let f = rustix::fs::statvfs(&to)?;
            if f.f_bavail * f.f_frsize < before.0 + (512 << 20) {
                return Err(io::Error::new(io::ErrorKind::StorageFull, "not enough free space on this disk"));
            }
            let b = Root::open(&to, 0, 0)?;
            c.progress(0, before.0, "bytes");
            let copied = a.copy_to(&b, &*c.cancel, &mut |n| c.add(n))?;
            Ok((before, look(&a, &*c.cancel)?, copied))
        })
        .await
        .and_then(|(before, after, copied)| {
            if before != after || before.0 > copied.0 {
                return Err(Fail::new("files_changed", "Files changed while they were copied. Try again."));
            }
            Ok(copied)
        });
    if r.is_err() {
        let _ = tokio::fs::remove_dir_all(clean).await;
    }
    r
}
/// Moves the files of a server to another disk of this node. Until the copy is complete nothing changes.
pub async fn relocate(c: Arc<Ctx>, j: MoveStorageJob) -> Done {
    let (app, s) = (c.app.clone(), c.server.clone());
    let to = server_dir(&app, &j.storage, &s.id)?;
    if to == s.dir {
        return Ok(json!({ "size": 0, "files": 0 }));
    }
    c.phase("stopping");
    let busy = s.reserve("transfer")?;
    s.stop(&app).await?;
    app.rt.remove(&s.container()).await?;
    app.revoke(String::new(), s.id.clone());
    c.phase("copying");
    let (size, files) = copy(&c, s.dir.clone(), to.clone()).await?;
    c.phase("switching");
    let mut spec = (*s.spec()).clone();
    spec.storage = j.storage;
    let new = Server::open(&app, spec.clone(), s.slot, "offline", false)?;
    app.store.put_server(&spec, app.rt.slots())?;
    app.insert(new.clone());
    drop(busy);
    // Whoever connected in the meantime still sees the old folder.
    app.revoke(String::new(), s.id.clone());
    if let Err(e) = tokio::fs::remove_dir_all(&s.dir).await {
        tracing::warn!(server = s.id, "the old folder {} could not be removed: {e}", s.dir.display());
    }
    new.measure(&app).await;
    Ok(json!({ "size": size, "files": files }))
}
/// Brings older backups to the disk that is now used for them. All backups of a server are in one place.
pub async fn gather_backups(c: &Arc<Ctx>, wanted: &str) -> Result<(), Fail> {
    let to = backup_base(&c.app, wanted)?.join(&c.server.id);
    let from = backups(&c.app, &c.server.id, wanted)?;
    if from == to {
        return Ok(());
    }
    c.phase("copying_backups");
    copy(c, from.clone(), to).await?;
    Ok(tokio::fs::remove_dir_all(from).await?)
}

/// Loads servers whose disk was missing, for example because it was mounted after the daemon had started.
pub async fn watch(app: Arc<App>) {
    loop {
        tokio::time::sleep(Duration::from_secs(10)).await;
        let mut missing = std::collections::BTreeSet::new();
        let mut back = vec![];
        for s in app.store.servers().unwrap_or_default() {
            if s.removed
                || s.spec.storage.is_empty()
                || app.server(&s.spec.id).is_some()
                || app.is_removing(&s.spec.id)
            {
                continue;
            }
            let (id, storage) = (s.spec.id.clone(), s.spec.storage.clone());
            if mounted(&storage).is_err() {
                missing.insert(storage);
                continue;
            }
            match Server::open(&app, s.spec, s.slot, &s.state, s.desired) {
                Ok(o) if app.server(&id).is_none() && !app.is_removing(&id) => {
                    app.insert(o.clone());
                    back.push((o, s.desired));
                }
                Ok(_) => {}
                Err(e) => tracing::error!(server = id, "server could not be loaded: {e:#}"),
            }
        }
        if missing.is_empty() {
            app.clear_warning("storage");
        } else {
            let l: Vec<_> = missing.into_iter().collect();
            app.warn(
                "storage",
                format!("Not mounted: {}. The servers on it are not available.", l.join(", ")),
            );
        }
        if back.is_empty() {
            continue;
        }
        crate::net::apply(&app).await;
        for (s, desired) in back {
            let app = app.clone();
            tokio::spawn(async move { s.resume(&app, desired).await });
        }
        crate::link::report(&app).await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn only_mounted_disks_count() {
        for bad in ["/etc", "/nowhere", "..", "/proc"] {
            assert!(mounted(bad).unwrap_err().to_string().starts_with("storage_missing"), "{bad}");
        }
    }
}
