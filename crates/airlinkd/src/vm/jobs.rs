//! Long work for virtual machines: setting the node up, images, disks and backups.

use super::host::{self, exec};
use super::{file, is_on, qemu, reserve, uid};
use crate::jobs::{Ctx, Done, Fail};
use airlink_proto::{VmCopy, VmFile, VmJob};
use anyhow::Context;
use futures_util::StreamExt;
use serde_json::{Value, json};
use sha2::Digest;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;
use tokio::io::AsyncWriteExt;

pub async fn run(c: Arc<Ctx>, j: VmJob) -> Done {
    match j.op.as_str() {
        "setup" => {
            c.phase("installing");
            tokio::select! { r = host::setup() => r?, _ = c.cancel.wait() => c.check()? }
            Ok(host::check(&c.app).await)
        }
        "prepare_disk" => {
            c.phase("formatting");
            Ok(host::prepare(&j.device).await?)
        }
        "fetch" => fetch(&c, one(&j)?).await,
        "copy" => copy(&c, &j).await,
        "grow" => grow(&c, &j).await,
        "delete" => {
            for f in &j.files {
                let to = f.to.as_ref().context("invalid_job: no file")?;
                if let Some(p) = local(&c, to)? {
                    remove(&p).await?;
                } else {
                    super::peer::delete(&c.app, to).await?;
                }
            }
            Ok(Value::Null)
        }
        "backup" => backup(&c, &j).await,
        _ => Err(Fail::new("unsupported", "This daemon does not know this kind of job. Update it.")),
    }
}
fn one(j: &VmJob) -> Result<&VmCopy, Fail> {
    j.files.first().ok_or_else(|| Fail::new("invalid_job", "no file"))
}
/// None when the file is on another node.
fn local(c: &Ctx, f: &VmFile) -> anyhow::Result<Option<PathBuf>> {
    if f.peer.is_some() { Ok(None) } else { file(&c.app, &f.pool_id, &f.kind, &f.name).map(Some) }
}
async fn remove(p: &Path) -> std::io::Result<()> {
    match tokio::fs::remove_file(p).await {
        Err(e) if e.kind() != std::io::ErrorKind::NotFound => Err(e),
        _ => Ok(()),
    }
}
/// Deletes a half-written file, however the job ends.
struct Part(PathBuf);
impl Part {
    fn beside(p: &Path) -> Self {
        Self(p.with_file_name(format!("part-{}", crate::identity::random_id())))
    }
}
impl Drop for Part {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0);
    }
}
fn room(dir: &Path, need: u64) -> Result<(), Fail> {
    let f = rustix::fs::statvfs(dir.parent().unwrap_or(dir)).map_err(std::io::Error::from)?;
    // A little stays free, because running machines on the same disk stop when it is full.
    if f.f_bavail * f.f_frsize < need + (512 << 20) {
        return Err(Fail::new("disk_full", "Not enough free space in this storage."));
    }
    Ok(())
}

/// Reads images for everybody. Files that belong to a machine are read as that machine.
const READER: u32 = 899_999;
/// Runs qemu-img without rights and with bounded memory, because images come from anywhere. It works as the
/// owner of `file`, so a broken image reaches nothing but itself.
async fn qemu_img(file: &Path, args: &[&str], secs: u64) -> anyhow::Result<String> {
    let owner = std::os::unix::fs::MetadataExt::uid(&std::fs::metadata(file)?);
    let id = if owner == 0 { READER } else { owner }.to_string();
    let mut a = vec!["--reuid", &id, "--regid", &id, "--clear-groups", "--no-new-privs", "--inh-caps=-all"];
    a.extend(["--bounding-set=-all", "prlimit", "--as=4294967296", "--", "qemu-img"]);
    a.extend(args);
    exec("setpriv", &a, None, secs).await
}
/// An empty file that the reader of `like` may fill.
/// Nobody else on this machine may look into it.
pub fn target(p: &Path, like: Option<&Path>) -> std::io::Result<()> {
    let owner = match like {
        Some(l) => std::os::unix::fs::MetadataExt::uid(&std::fs::metadata(l)?),
        None => 0,
    };
    let id = if owner == 0 { READER } else { owner };
    std::fs::File::create(p)?;
    std::fs::set_permissions(p, std::os::unix::fs::PermissionsExt::from_mode(0o600))?;
    std::os::unix::fs::chown(p, Some(id), Some(id))
}
/// What is inside. Images that point to other files are refused: they could read files of the node.
async fn inspect(p: &Path) -> anyhow::Result<(String, u64)> {
    let t = qemu_img(p, &["info", "--output=json", &p.display().to_string()], 60).await?;
    let v: Value = serde_json::from_str(&t)?;
    let d = &v["format-specific"]["data"];
    anyhow::ensure!(
        v["backing-filename"].is_null() && v["full-backing-filename"].is_null() && d["data-file"].is_null(),
        "image_not_allowed: this image refers to another file"
    );
    let format = v["format"].as_str().unwrap_or_default().to_owned();
    anyhow::ensure!(
        matches!(format.as_str(), "raw" | "qcow2" | "vmdk" | "vdi" | "vpc" | "vhdx"),
        "image_not_allowed: {format} images are not supported"
    );
    if format == "vmdk" {
        // Text descriptors can list any file as an extent.
        let n = d["extents"].as_array().map_or(0, Vec::len);
        let own = d["extents"][0]["filename"].as_str() == Some(&p.display().to_string());
        anyhow::ensure!(n == 1 && own, "image_not_allowed: this image refers to another file");
    }
    Ok((format, v["virtual-size"].as_u64().unwrap_or(0)))
}
async fn convert(c: &Arc<Ctx>, from: &Path, format: &str, to: &Path, pack: bool) -> Result<(), Fail> {
    target(to, Some(from))?;
    let (f, t) = (from.display().to_string(), to.display().to_string());
    let mut a = vec!["convert", "-f", format, "-O", "qcow2", "-t", "none", "-T", "none"];
    if pack {
        a.extend(["-c", "-o", "compression_type=zstd"]);
    }
    a.extend([f.as_str(), t.as_str()]);
    // The size of the result is the progress. Packed ones end earlier, which only looks faster.
    let total =
        std::fs::metadata(from).map(|m| std::os::unix::fs::MetadataExt::blocks(&m) * 512).unwrap_or(0);
    let watch = async {
        loop {
            let n =
                std::fs::metadata(to).map(|m| std::os::unix::fs::MetadataExt::blocks(&m) * 512).unwrap_or(0);
            c.progress(n.min(total), total, "bytes");
            tokio::time::sleep(Duration::from_secs(1)).await;
        }
    };
    tokio::select! {
        r = qemu_img(from, &a, 86_400) => r?,
        _ = watch => String::new(),
        _ = c.cancel.wait() => String::new(),
    };
    c.check()
}
/// Loads a file from the internet or another node.
async fn load(c: &Arc<Ctx>, f: &VmCopy, to: &Path) -> Result<(u64, String), Fail> {
    let r = if let Some((peer, src)) = f.from.as_ref().and_then(|s| Some((s.peer.as_ref()?, s))) {
        super::peer::client(&peer.fingerprint)?
            .get(super::peer::address(src))
            .bearer_auth(&peer.token)
            .send()
            .await?
    } else {
        let u: reqwest::Url =
            f.url.parse().map_err(|_| Fail::new("invalid_url", "This is not an address."))?;
        if !crate::fetch::allowed(&u) {
            return Err(Fail::new("address_blocked", "This address is not public."));
        }
        crate::fetch::client(&c.app.cfg)?.get(u).send().await?
    };
    let r = r.error_for_status()?;
    let total = r.content_length().unwrap_or(0);
    room(to, total)?;
    target(to, None)?;
    let mut out = tokio::fs::File::options().write(true).open(to).await?;
    let (mut done, mut hash) = (0u64, sha2::Sha256::new());
    let mut long = sha2::Sha512::new();
    let mut s = r.bytes_stream();
    while let Some(b) = s.next().await {
        let b = b?;
        c.check()?;
        done += b.len() as u64;
        if done > total && done % (64 << 20) < b.len() as u64 {
            room(to, 64 << 20)?;
        }
        if f.checksum.len() == 128 {
            long.update(&b)
        } else {
            hash.update(&b)
        }
        out.write_all(&b).await?;
        c.progress(done, total, "bytes");
    }
    out.sync_all().await?;
    if total > 0 && done != total {
        return Err(Fail::new("download_failed", "The connection ended too early."));
    }
    Ok((
        done,
        hex::encode(if f.checksum.len() == 128 {
            long.finalize().to_vec()
        } else {
            hash.finalize().to_vec()
        }),
    ))
}
async fn fetch(c: &Arc<Ctx>, f: &VmCopy) -> Done {
    let to = local(c, f.to.as_ref().context("invalid_job: no target")?)?.context("invalid_job: no target")?;
    c.phase("downloading");
    let part = Part::beside(&to);
    let (size, sum) = load(c, f, &part.0).await?;
    if !f.checksum.is_empty() && !f.checksum.eq_ignore_ascii_case(&sum) {
        return Err(Fail::new("checksum_mismatch", "The file is not the expected one."));
    }
    c.phase("checking");
    let (format, inner) = inspect(&part.0).await?;
    // From now on it is shared by all machines, and no program that reads images may change it.
    std::os::unix::fs::chown(&part.0, Some(0), Some(0))?;
    std::fs::set_permissions(&part.0, std::os::unix::fs::PermissionsExt::from_mode(0o644))?;
    tokio::fs::rename(&part.0, &to).await?;
    Ok(json!({ "size": size, "format": format, "virtualSize": inner }))
}
/// Builds disks: from an image, from a backup, from another node, or empty.
async fn copy(c: &Arc<Ctx>, j: &VmJob) -> Done {
    let _busy = reserve(&c.app, &j.vm_id)?;
    if is_on(&c.app, &j.vm_id) {
        return Err(Fail::new("vm_running", "The machine has to be off."));
    }
    let mut made = vec![];
    for f in &j.files {
        let to =
            local(c, f.to.as_ref().context("invalid_job: no target")?)?.context("invalid_job: no target")?;
        let part = Part::beside(&to);
        let p = part.0.display().to_string();
        if let Some(from) = &f.from {
            let (src, loaded) = match local(c, from)? {
                Some(l) => (l, None),
                None => {
                    c.phase("copying");
                    let l = Part::beside(&to);
                    load(c, f, &l.0).await?;
                    (l.0.clone(), Some(l))
                }
            };
            c.phase("building");
            let (format, inner) = inspect(&src).await?;
            if f.size > 0 && inner > f.size {
                return Err(Fail::new("disk_too_small", "The image needs a larger disk."));
            }
            room(&to, std::fs::metadata(&src)?.len())?;
            convert(c, &src, &format, &part.0, false).await?;
            drop(loaded);
            if f.size > inner {
                qemu_img(&part.0, &["resize", "-q", "-f", "qcow2", &p, &f.size.to_string()], 60).await?;
            }
        } else {
            target(&part.0, None)?;
            qemu_img(&part.0, &["create", "-q", "-f", "qcow2", &p, &f.size.to_string()], 60).await?;
        }
        made.push((part, to));
    }
    // All or nothing: the old disks stay until every new one is complete.
    for (part, to) in &made {
        tokio::fs::rename(&part.0, to).await?;
    }
    Ok(Value::Null)
}
async fn grow(c: &Arc<Ctx>, j: &VmJob) -> Done {
    let f = one(j)?;
    let to = f.to.as_ref().context("invalid_job: no disk")?;
    let p = local(c, to)?.context("invalid_job: no disk")?;
    let v = c.app.vms.get(&j.vm_id).context("vm_missing: this node does not have the machine")?;
    if is_on(&c.app, &v.id) {
        let i = v.disks.iter().position(|d| d.id == to.name).context("disk_missing: unknown disk")?;
        qemu::qmp(&c.app, &v, "block_resize", json!({ "device": format!("d{i}"), "size": f.size })).await?;
    } else {
        let _busy = reserve(&c.app, &j.vm_id)?;
        qemu_img(&p, &["resize", "-q", "-f", "qcow2", &p.display().to_string(), &f.size.to_string()], 60)
            .await?;
    }
    Ok(Value::Null)
}
/// Copies all disks of a machine at the same moment, also while it runs, then packs them.
async fn backup(c: &Arc<Ctx>, j: &VmJob) -> Done {
    let v = c.app.vms.get(&j.vm_id).context("vm_missing: this node does not have the machine")?;
    let live = is_on(&c.app, &v.id);
    let _busy = if live { None } else { Some(reserve(&c.app, &v.id)?) };
    let mut sources = vec![];
    for f in &j.files {
        let from = f.from.as_ref().context("invalid_job: no disk")?;
        let p = local(c, from)?.context("invalid_job: no disk")?;
        room(
            &p,
            std::os::unix::fs::MetadataExt::blocks(&std::fs::metadata(&p)?) * 512 * if live { 2 } else { 1 },
        )?;
        sources.push((f, from, p));
    }
    let mut parts = vec![];
    if live {
        c.phase("snapshot");
        parts = snapshot(c, &v, &sources).await?;
    }
    let mut size = 0;
    for (i, (f, _, p)) in sources.iter().enumerate() {
        c.phase("packing");
        let packed = Part::beside(p);
        convert(c, parts.get(i).map_or(p.as_path(), |x: &Part| x.0.as_path()), "qcow2", &packed.0, true)
            .await?;
        // A machine that was taken over must not reach its own backups.
        std::os::unix::fs::chown(&packed.0, Some(READER), Some(READER))?;
        let n = std::fs::metadata(&packed.0)?.len();
        size += n;
        let to = f.to.as_ref().context("invalid_job: no target")?;
        c.phase("saving");
        match local(c, to)? {
            None => super::peer::send(c, to, &packed.0).await?,
            Some(t) => {
                if tokio::fs::rename(&packed.0, &t).await.is_err() {
                    // Another disk of this node.
                    room(&t, n)?;
                    let part = Part::beside(&t);
                    target(&part.0, None)?;
                    tokio::fs::copy(&packed.0, &part.0).await?;
                    tokio::fs::rename(&part.0, &t).await?;
                }
            }
        }
    }
    Ok(json!({ "size": size }))
}
async fn snapshot(
    c: &Arc<Ctx>,
    v: &airlink_proto::VmSpec,
    sources: &[(&VmCopy, &VmFile, PathBuf)],
) -> Result<Vec<Part>, Fail> {
    let q = |cmd: &'static str, a: Value| {
        let app = c.app.clone();
        async move { qemu::qmp(&app, v, cmd, a).await }
    };
    let (mut parts, mut nodes, mut actions) = (vec![], vec![], vec![]);
    let made: Result<(), Fail> = async {
        for (_, from, p) in sources {
            let i = v.disks.iter().position(|d| d.id == from.name).context("disk_missing: unknown disk")?;
            // A disk that was just made larger has not its new size in the panel yet, so the machine is asked.
            let size = {
                let r = q("query-block", json!({})).await?;
                r.as_array()
                    .into_iter()
                    .flatten()
                    .find(|b| b["device"] == format!("d{i}"))
                    .and_then(|b| b["inserted"]["image"]["virtual-size"].as_u64())
                    .context("disk_missing: the machine does not use this disk yet")?
            };
            let part = Part::beside(p);
            let t = part.0.display().to_string();
            target(&part.0, None)?;
            qemu_img(&part.0, &["create", "-q", "-f", "qcow2", &t, &size.to_string()], 60).await?;
            std::os::unix::fs::chown(&part.0, Some(uid(v)), Some(uid(v)))?;
            allow(v, &part.0).await?;
            parts.push(part);
            let node = format!("bk{i}");
            q("blockdev-add", json!({ "driver": "qcow2", "node-name": node, "file": { "driver": "file", "filename": t } }))
                .await?;
            nodes.push(node.clone());
            actions.push(json!({ "type": "blockdev-backup", "data": { "device": format!("d{i}"), "target": node, "sync": "full", "job-id": node, "auto-dismiss": false } }));
        }
        q("transaction", json!({ "actions": actions })).await?;
        loop {
            tokio::time::sleep(Duration::from_secs(1)).await;
            c.check()?;
            let r = q("query-jobs", json!({})).await?;
            let mine: Vec<_> = r
                .as_array()
                .into_iter()
                .flatten()
                .filter(|b| b["id"].as_str().is_some_and(|i| i.starts_with("bk")))
                .collect();
            let sum = |k: &str| mine.iter().filter_map(|b| b[k].as_u64()).sum::<u64>();
            c.progress(sum("current-progress"), sum("total-progress"), "bytes");
            if let Some(e) = mine.iter().find_map(|b| b["error"].as_str()) {
                return Err(Fail::new("backup_failed", e));
            }
            if mine.iter().all(|b| b["status"] == "concluded") {
                return Ok(());
            }
        }
    }
    .await;
    for n in &nodes {
        if made.is_err() {
            let _ = q("job-cancel", json!({ "id": n })).await;
            tokio::time::sleep(Duration::from_millis(500)).await;
        }
        let _ = q("job-dismiss", json!({ "id": n })).await;
        let _ = q("blockdev-del", json!({ "node-name": n })).await;
    }
    made.map(|()| parts)
}
/// The service of a machine sees its own files only. A target for a backup is added while it runs.
async fn allow(v: &airlink_proto::VmSpec, p: &Path) -> anyhow::Result<()> {
    if host::systemd() {
        exec(
            "systemctl",
            &["bind", &format!("airlink-vm-{}.service", v.number), &p.display().to_string()],
            None,
            20,
        )
        .await?;
    }
    Ok(())
}
