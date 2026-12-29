//! Copies servers and backups of another panel on the same machine. The source is only read.
use crate::jobs::{Ctx, Done, Fail};
use airlink_fs::Root;
use airlink_proto::ImportJob;
use serde_json::{Value, json};
use std::path::{Path, PathBuf};
use std::sync::Arc;

/// Resolves links first, so a link inside an allowed folder cannot lead out of it.
fn allowed(roots: &[PathBuf], path: &str) -> Option<PathBuf> {
    let p = Path::new(path).canonicalize().ok()?;
    roots.iter().filter_map(|r| r.canonicalize().ok()).any(|r| p != r && p.starts_with(&r)).then_some(p)
}
fn below(roots: &[PathBuf], path: &str) -> bool {
    let p = Path::new(path);
    p.is_absolute()
        && !p.components().any(|c| c == std::path::Component::ParentDir)
        && roots.iter().any(|r| p.starts_with(r))
}
pub fn check(cfg: &crate::config::Config, paths: &[String]) -> Value {
    paths
        .iter()
        .map(|p| {
            let v = match allowed(&cfg.allowed_imports, p) {
                Some(f) if f.is_dir() => "dir",
                Some(_) => "file",
                None if below(&cfg.allowed_imports, p) && !Path::new(p).exists() => "missing",
                None => "not_allowed",
            };
            (p.clone(), Value::from(v))
        })
        .collect::<serde_json::Map<_, _>>()
        .into()
}
pub async fn run(c: Arc<Ctx>, j: ImportJob) -> Done {
    let from = allowed(&c.app.cfg.allowed_imports, &j.path).ok_or_else(|| {
        Fail::new(
            "import_not_allowed",
            format!(
                "{} does not exist or is not listed under allowed_imports in this node's daemon.toml.",
                j.path
            ),
        )
    })?;
    match j.backup {
        None => folder(c, from).await,
        Some(b) => archive(c, from, b).await,
    }
}
async fn folder(c: Arc<Ctx>, from: PathBuf) -> Done {
    let _busy = c.server.reserve("import")?;
    if c.server.is_active() {
        return Err(Fail::new("server_running", "The server has to be stopped."));
    }
    c.phase("measuring");
    let (size, files) = c
        .clone()
        .blocking(move |c| {
            let src = Root::open(&from, 0, 0)?;
            let (size, _) = src.usage("/", &*c.cancel)?;
            c.phase("copying");
            c.progress(0, size, "bytes");
            let dst = &c.server.files;
            dst.clear(&*c.cancel)?;
            let (r, w) = std::io::pipe()?;
            std::thread::scope(|s| {
                let sender = s.spawn(move || crate::transfer::stream(&src, w));
                let got = crate::transfer::unpack(r, dst, &*c.cancel, &mut |n| c.add(n));
                let sent = sender.join().unwrap_or_else(|_| Err(std::io::Error::other("copy failed")));
                got.and(sent)
            })?;
            dst.chown_all(&*c.cancel)?;
            dst.usage("/", &*c.cancel)
        })
        .await?;
    c.server.measure(&c.app).await;
    Ok(json!({ "size": size, "files": files }))
}
/// Turns an archive into a normal backup, so it can be restored like any other.
async fn archive(c: Arc<Ctx>, from: PathBuf, j: airlink_proto::BackupJob) -> Done {
    let repo = j.repo.clone().ok_or_else(|| Fail::new("invalid", "missing repository"))?;
    let store = crate::backup::storage(&c.app, &c.server.id, &repo)?;
    struct Tmp(PathBuf);
    impl Drop for Tmp {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }
    let tmp = Tmp(c.app.cfg.data_dir.join("tmp").join(format!("import-{}", c.id)));
    std::fs::create_dir_all(&tmp.0)?;
    std::fs::set_permissions(&tmp.0, std::os::unix::fs::PermissionsExt::from_mode(0o700))?;
    let root = Root::open(&tmp.0, 0, 0)?;
    c.phase("extracting");
    c.progress(0, 0, "bytes");
    let r2 = root.clone();
    c.clone()
        .blocking(move |c| {
            let f = std::io::BufReader::with_capacity(256 << 10, std::fs::File::open(&from)?);
            let mut on = |n| c.add(n);
            let mut u = crate::files::Unpack {
                root: &r2,
                target: String::new(),
                left: u64::MAX,
                entries: 0,
                cancel: &*c.cancel,
                on: &mut on,
                deny: &|_| false,
            };
            u.tar(flate2::read::MultiGzDecoder::new(f))
        })
        .await?;
    c.progress(0, 0, "bytes");
    crate::backup::save(&c, root, store, repo, j).await
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn only_listed_folders_are_readable() {
        let d = tempfile::tempdir().unwrap();
        let p = |s: &str| d.path().join(s);
        std::fs::create_dir_all(p("ok/a")).unwrap();
        std::fs::create_dir_all(p("secret")).unwrap();
        std::os::unix::fs::symlink(p("secret"), p("ok/link")).unwrap();
        let roots = [p("ok")];
        let t = |s: &str| allowed(&roots, p(s).to_str().unwrap()).is_some();
        assert!(t("ok/a"));
        assert!(!t("ok") && !t("ok/link") && !t("ok/../secret") && !t("secret") && !t("ok/none"));
        assert!(!below(&roots, p("ok/../secret").to_str().unwrap()));
    }
}
