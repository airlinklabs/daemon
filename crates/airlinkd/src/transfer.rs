//! Moving a server to another node. The new node pulls the files; the old copy stays untouched until
//! the panel has seen both sides agree.

use crate::files;
use crate::jobs::{Ctx, Done, Fail};
use airlink_proto::TransferReceiveJob;
use serde_json::json;
use std::io::{self, Read, Write};
use std::sync::Arc;

pub async fn send(c: Arc<Ctx>) -> Done {
    c.phase("stopping");
    let busy = c.server.reserve("transfer")?;
    c.server.stop(&c.app).await?;
    drop(busy);
    c.phase("measuring");
    let s = c.server.clone();
    let (size, files) = c.blocking(move |c| s.files.usage("/", &*c.cancel)).await?;
    Ok(json!({ "size": size, "files": files }))
}
/// The whole folder as zstd-compressed tar. The checksum in the frame covers every byte, and a cut-off stream has no valid end.
pub fn stream(root: &airlink_fs::Root, out: impl Write) -> io::Result<()> {
    let mut z = zstd::Encoder::new(io::BufWriter::with_capacity(256 << 10, out), 3)?;
    z.include_checksum(true)?;
    let mut t = tar::Builder::new(z);
    files::tarball(root, &|_| false, "", &[], &mut t, &(), &mut |_| {})?;
    t.into_inner()?.finish()?.flush()
}
pub fn unpack(
    r: impl Read,
    root: &airlink_fs::Root,
    cancel: &dyn airlink_fs::Cancel,
    on: &mut dyn FnMut(u64),
) -> io::Result<()> {
    let mut z = zstd::Decoder::new(r)?;
    files::Unpack { root, target: String::new(), left: u64::MAX, entries: 0, cancel, on, deny: &|_| false }
        .tar(&mut z)?;
    // The archive ends before the stream does; the checksum is only verified at the very end.
    io::copy(&mut z, &mut io::sink()).map(drop)
}
pub async fn receive(c: Arc<Ctx>, j: TransferReceiveJob) -> Done {
    let _busy = c.server.reserve("transfer")?;
    c.phase("connecting");
    let url = if j.source_url.starts_with('/') {
        format!("{}{}", c.app.cfg.origin(), j.source_url)
    } else {
        j.source_url.clone()
    };
    if j.clone {
        let (size, files) =
            pull(&c, &format!("{url}?live=true"), &j.token, c.server.files.clone(), true).await?;
        c.server.measure(&c.app).await;
        return Ok(json!({ "size": size, "files": files }));
    }
    // Backups kept on the node itself move along with the server.
    let dir = crate::storage::backup_base(&c.app, &j.backup_storage)?.join(&c.server.id);
    std::fs::create_dir_all(&dir)?;
    pull(&c, &format!("{url}?part=backups"), &j.token, airlink_fs::Root::open(&dir, 0, 0)?, false).await?;
    let (size, files) = pull(&c, &url, &j.token, c.server.files.clone(), true).await?;
    c.server.measure(&c.app).await;
    Ok(json!({ "size": size, "files": files }))
}
async fn pull(
    c: &Arc<Ctx>,
    url: &str,
    token: &str,
    root: airlink_fs::Root,
    own: bool,
) -> Result<(u64, u64), Fail> {
    let mut r = c
        .app
        .http
        .get(url)
        .bearer_auth(token)
        .timeout(std::time::Duration::from_secs(86_400))
        .send()
        .await?
        .error_for_status()?;
    let (tx, rx) = tokio::sync::mpsc::channel::<Option<bytes::Bytes>>(32);
    c.phase(if own { "copying" } else { "copying_backups" });
    c.progress(0, 0, "bytes");
    let work = tokio::spawn({
        let c = c.clone();
        async move {
            c.blocking(move |c| {
                root.clear(&*c.cancel)?;
                unpack(Chunks { rx, cur: bytes::Bytes::new(), end: false }, &root, &*c.cancel, &mut |n| {
                    c.add(n)
                })?;
                if own {
                    root.chown_all(&*c.cancel)?;
                }
                root.usage("/", &*c.cancel)
            })
            .await
        }
    });
    let feed = async {
        while let Some(b) = r.chunk().await? {
            if tx.send(Some(b)).await.is_err() {
                break;
            }
        }
        let _ = tx.send(None).await;
        Ok::<_, reqwest::Error>(())
    };
    let fed = tokio::select! { r = feed => r, _ = c.cancel.wait() => Ok(()) };
    drop(tx);
    let done = work.await.map_err(|e| Fail::new("internal", e.to_string()))?;
    fed?;
    done
}
/// Turns received chunks into a reader. Without the end marker the connection broke, which must not look like a normal end.
struct Chunks {
    rx: tokio::sync::mpsc::Receiver<Option<bytes::Bytes>>,
    cur: bytes::Bytes,
    end: bool,
}
impl Read for Chunks {
    fn read(&mut self, b: &mut [u8]) -> io::Result<usize> {
        while self.cur.is_empty() {
            if self.end {
                return Ok(0);
            }
            match self.rx.blocking_recv() {
                Some(Some(c)) => self.cur = c,
                Some(None) => self.end = true,
                None => {
                    return Err(io::Error::new(
                        io::ErrorKind::UnexpectedEof,
                        "the connection to the other node broke",
                    ));
                }
            }
        }
        let n = b.len().min(self.cur.len());
        b[..n].copy_from_slice(&self.cur.split_to(n));
        Ok(n)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use airlink_fs::Root;
    fn root(d: &std::path::Path) -> Root {
        std::fs::create_dir_all(d).unwrap();
        Root::open(d, rustix::process::getuid().as_raw(), rustix::process::getgid().as_raw()).unwrap()
    }
    #[test]
    fn copies_everything_and_notices_damage() {
        let t = tempfile::tempdir().unwrap();
        let a = root(&t.path().join("a"));
        a.mkdirs("w/empty").unwrap();
        a.write("w/data", &vec![7; 300_000]).unwrap();
        a.write("run.sh", b"#!/bin/sh").unwrap();
        a.chmod("run.sh", 0o755).unwrap();
        a.symlink("w/data", "link").unwrap();
        let mut b = Vec::new();
        stream(&a, &mut b).unwrap();
        let to = root(&t.path().join("b"));
        unpack(&b[..], &to, &(), &mut |_| {}).unwrap();
        assert_eq!(a.usage("/", &()).unwrap(), to.usage("/", &()).unwrap());
        assert_eq!(
            (
                to.stat("run.sh").unwrap().mode,
                to.stat("link").unwrap().target.as_deref(),
                to.exists("w/empty")
            ),
            (0o755, Some("w/data"), true)
        );
        let c = root(&t.path().join("c"));
        assert!(unpack(&b[..b.len() - 3], &c, &(), &mut |_| {}).is_err());
        // Some flipped bits change how the data is described, but not the data. Everything else has to be noticed.
        let good = zstd::decode_all(&b[..]).unwrap();
        let mut harmless = 0;
        for n in 0..b.len() {
            b[n] ^= 1;
            if unpack(&b[..], &c, &(), &mut |_| {}).is_ok() {
                assert!(zstd::decode_all(&b[..]).unwrap() == good, "damage in byte {n} went unnoticed");
                harmless += 1;
            }
            b[n] ^= 1;
        }
        assert!(harmless < b.len() / 4, "{harmless} of {} bytes", b.len());
    }
}
