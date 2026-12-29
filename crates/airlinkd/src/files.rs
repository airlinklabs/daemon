//! File operations shared by the HTTP API, SFTP and jobs.

use crate::app::{App, now};
use crate::identity::random_id;
use crate::server::Server;
use crate::store::{Trashed, Version};
use airlink_fs::{Cancel, Entry, Kind, Root};
use serde_json::{Value, json};
use std::io::{self, BufReader, BufWriter, Read, Seek, Write};
use std::sync::atomic::Ordering;
use std::time::{Duration, Instant};

pub const EDIT_MAX: u64 = 8 << 20;
const VERSION_MAX: u64 = 2 << 20;
const ENTRIES_MAX: u32 = 1_000_000;

pub fn err(kind: io::ErrorKind, msg: &'static str) -> io::Error {
    io::Error::new(kind, msg)
}
pub fn denied(s: &Server, path: &str) -> io::Result<()> {
    if s.denied(path) { Err(err(io::ErrorKind::PermissionDenied, "file is protected")) } else { Ok(()) }
}
pub fn join(root: &str, name: &str) -> String {
    format!("{}/{}", root.trim_matches('/'), name.trim_start_matches('/')).trim_matches('/').to_owned()
}
pub fn entry(e: &Entry) -> Value {
    json!({ "name": e.name, "kind": match e.kind { Kind::File => "file", Kind::Dir => "dir", Kind::Symlink => "link", Kind::Other => "other" }, "size": e.size, "mode": format!("{:o}", e.mode & 0o777), "modified": e.mtime * 1000, "target": e.target, "etag": e.etag() })
}
/// Usage is only measured from time to time, so writes are added in between.
pub fn room(s: &Server, bytes: u64) -> io::Result<()> {
    if bytes > s.disk_left() { Err(err(io::ErrorKind::StorageFull, "disk limit reached")) } else { Ok(()) }
}
pub fn used(s: &Server, bytes: u64) {
    s.disk.fetch_add(bytes, Ordering::Relaxed);
}

/// Saves an edited text file and keeps the previous content as a version.
pub fn save(app: &App, s: &Server, path: &str, data: &[u8], user: &str) -> io::Result<Entry> {
    denied(s, path)?;
    room(s, data.len() as u64)?;
    let path = airlink_fs::components(path)?.join("/");
    let keep = app.settings.read().unwrap_or_else(|e| e.into_inner()).file_versions as usize;
    if keep > 0
        && let Ok(old) = s.files.read_limited(&path, VERSION_MAX)
        && old != data
    {
        let v = Version {
            id: random_id(),
            path: path.clone(),
            size: old.len() as u64,
            at: now(),
            user_id: user.into(),
        };
        if s.versions.write(&v.id, &old).is_ok() && app.store.version_add(&s.id, &v).is_ok() {
            for old in app.store.versions(&s.id, &path).unwrap_or_default().iter().skip(keep) {
                let _ = s.versions.remove(&old.id, &(), &mut || {});
                let _ = app.store.version_del(&s.id, &old.id);
            }
        }
    }
    let e = s.files.write(&path, data)?;
    used(s, data.len() as u64);
    Ok(e)
}
pub fn delete(
    app: &App,
    s: &Server,
    path: &str,
    permanent: bool,
    user: &str,
    cancel: &dyn Cancel,
    on: &mut dyn FnMut(),
) -> io::Result<()> {
    denied(s, path)?;
    let e = s.files.stat(path)?;
    let keep = app.settings.read().unwrap_or_else(|e| e.into_inner()).trash_retention_hours > 0;
    if permanent || !keep {
        return s.files.remove(path, cancel, on);
    }
    let size = if e.kind == Kind::Dir { s.files.usage(path, cancel)?.0 } else { e.size };
    let t = Trashed {
        id: random_id(),
        path: airlink_fs::components(path)?.join("/"),
        size,
        kind: if e.kind == Kind::Dir { "dir" } else { "file" }.into(),
        deleted_at: now(),
        user_id: user.into(),
    };
    s.files.rename_to(path, &s.trash, &t.id, false)?;
    app.store.trash_add(&s.id, &t).map_err(io::Error::other)?;
    on();
    Ok(())
}
/// Puts an item back. When the place is taken, the restored item gets a new name.
pub fn restore(app: &App, s: &Server, id: &str) -> io::Result<String> {
    let t = app
        .store
        .trash(&s.id)
        .map_err(io::Error::other)?
        .into_iter()
        .find(|t| t.id == id)
        .ok_or(io::ErrorKind::NotFound)?;
    if let Some((d, _)) = t.path.rsplit_once('/') {
        s.files.mkdirs(d)?;
    }
    let mut to = t.path.clone();
    for n in 1.. {
        match s.trash.rename_to(&t.id, &s.files, &to, false) {
            Ok(()) => break,
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists && n < 100 => {
                to = match t.path.rsplit_once('.').filter(|(a, b)| {
                    t.kind == "file" && !a.is_empty() && !a.ends_with('/') && !b.contains('/')
                }) {
                    Some((a, b)) => format!("{a} ({n}).{b}"),
                    None => format!("{} ({n})", t.path),
                }
            }
            Err(e) => return Err(e),
        }
    }
    app.store.trash_del(&s.id, id).map_err(io::Error::other)?;
    Ok(to)
}
pub fn empty_trash(app: &App, s: &Server, only: Option<&[String]>) -> io::Result<()> {
    for t in app.store.trash(&s.id).map_err(io::Error::other)? {
        if only.is_some_and(|o| !o.contains(&t.id)) {
            continue;
        }
        match s.trash.remove(&t.id, &(), &mut || {}) {
            Err(e) if e.kind() != io::ErrorKind::NotFound => return Err(e),
            _ => {}
        }
        app.store.trash_del(&s.id, &t.id).map_err(io::Error::other)?;
    }
    Ok(())
}
/// Removes expired trash and abandoned uploads.
pub fn sweep(app: &App) {
    let hours = app.settings.read().unwrap_or_else(|e| e.into_inner()).trash_retention_hours as i64;
    for (server, id) in app.store.trash_before(now() - hours * 3600).unwrap_or_default() {
        if let Some(s) = app.server(&server) {
            let _ = s.trash.remove(&id, &(), &mut || {});
        }
        let _ = app.store.trash_del(&server, &id);
    }
    for s in app.servers() {
        for e in s.uploads.list("/").unwrap_or_default() {
            if e.mtime < now() - 2 * 86_400 {
                let _ = s.uploads.remove(&e.name, &(), &mut || {});
            }
        }
    }
}

pub fn search(s: &Server, root: &str, query: &str, content: bool, limit: usize) -> io::Result<Value> {
    let q = query.to_lowercase();
    let end = Instant::now() + Duration::from_secs(20);
    let mut out = Vec::new();
    let mut cut = false;
    let r = s.files.walk(root, &(), &mut |p, e| {
        if out.len() >= limit || Instant::now() > end {
            cut = true;
            return Err(io::ErrorKind::Interrupted.into());
        }
        let mut hit = |line: Option<usize>, text: Option<String>| {
            let mut v = entry(e);
            v["path"] = p.into();
            v["line"] = line.into();
            v["text"] = text.into();
            out.push(v);
        };
        if e.name.to_lowercase().contains(&q) {
            hit(None, None);
        }
        if content
            && e.kind == Kind::File
            && e.size > 0
            && e.size <= 4 << 20
            && !s.denied(p)
            && let Ok(b) = s.files.read_limited(p, 4 << 20)
            && !b[..b.len().min(1024)].contains(&0)
        {
            let t = String::from_utf8_lossy(&b);
            for (i, l) in t.lines().enumerate().filter(|(_, l)| l.to_lowercase().contains(&q)).take(5) {
                hit(Some(i + 1), Some(l.trim().chars().take(200).collect()));
            }
        }
        Ok(true)
    });
    if let Err(e) = r
        && !cut
    {
        return Err(e);
    }
    Ok(json!({ "matches": out, "truncated": cut }))
}

/// Writes into an async body from a blocking thread. A closed receiver ends the work.
pub struct ChannelWriter(pub tokio::sync::mpsc::Sender<io::Result<bytes::Bytes>>);
impl Write for ChannelWriter {
    fn write(&mut self, b: &[u8]) -> io::Result<usize> {
        self.0
            .blocking_send(Ok(bytes::Bytes::copy_from_slice(b)))
            .map_err(|_| io::Error::from(io::ErrorKind::BrokenPipe))?;
        Ok(b.len())
    }
    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}
/// Packs files into `zip`, `tar.gz` or `tar.zst`.
pub fn pack(
    s: &Server,
    root: &str,
    paths: &[String],
    format: &str,
    out: impl Write,
    cancel: &dyn Cancel,
    on: &mut dyn FnMut(u64),
) -> io::Result<()> {
    let out = BufWriter::with_capacity(128 << 10, out);
    match format {
        "zip" => {
            let mut z = zip::ZipWriter::new_stream(out);
            visit(&s.files, &|p| s.denied(p), root, paths, cancel, &mut |name, full, e| {
                let secs = u64::try_from(e.mtime).unwrap_or(0);
                let opt = zip::write::SimpleFileOptions::default()
                    .unix_permissions(e.mode & 0o777)
                    .large_file(e.size > u32::MAX as u64)
                    .last_modified_time(dos_time(secs));
                match e.kind {
                    Kind::Dir => z.add_directory(name, opt)?,
                    Kind::Symlink => z.add_symlink(name, e.target.as_deref().unwrap_or(""), opt)?,
                    Kind::File => {
                        z.start_file(name, opt)?;
                        copy(&mut s.files.read(full)?, &mut z, cancel, on)?;
                    }
                    Kind::Other => {}
                }
                Ok(())
            })?;
            z.finish()?.into_inner().flush()
        }
        "tar.gz" => {
            let mut t = tar::Builder::new(flate2::write::GzEncoder::new(out, flate2::Compression::new(5)));
            tarball(&s.files, &|p| s.denied(p), root, paths, &mut t, cancel, on)?;
            t.into_inner()?.finish()?.flush()
        }
        "tar.zst" => {
            let mut t = tar::Builder::new(zstd::Encoder::new(out, 3)?);
            tarball(&s.files, &|p| s.denied(p), root, paths, &mut t, cancel, on)?;
            t.into_inner()?.finish()?.flush()
        }
        _ => Err(err(io::ErrorKind::InvalidInput, "unknown archive format")),
    }
}
fn dos_time(secs: u64) -> zip::DateTime {
    // Days to civil date, valid for the years a zip can store.
    let (days, rest) = (secs / 86_400, secs % 86_400);
    let z = days as i64 + 719_468;
    let era = z / 146_097;
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let (d, m) = (doy - (153 * mp + 2) / 5 + 1, if mp < 10 { mp + 3 } else { mp - 9 });
    let y = yoe + era * 400 + i64::from(m <= 2);
    zip::DateTime::from_date_and_time(
        y as u16,
        m as u8,
        d as u8,
        (rest / 3600) as u8,
        (rest / 60 % 60) as u8,
        (rest % 60) as u8,
    )
    .unwrap_or_default()
}
pub fn tarball(
    s: &Root,
    deny: &dyn Fn(&str) -> bool,
    root: &str,
    paths: &[String],
    t: &mut tar::Builder<impl Write>,
    cancel: &dyn Cancel,
    on: &mut dyn FnMut(u64),
) -> io::Result<()> {
    visit(s, deny, root, paths, cancel, &mut |name, full, e| {
        let mut h = tar::Header::new_gnu();
        h.set_mode(e.mode & 0o777);
        h.set_mtime(u64::try_from(e.mtime).unwrap_or(0));
        h.set_size(0);
        match e.kind {
            Kind::Dir => {
                h.set_entry_type(tar::EntryType::Directory);
                t.append_data(&mut h, format!("{name}/"), io::empty())
            }
            Kind::Symlink => {
                h.set_entry_type(tar::EntryType::Symlink);
                t.append_link(&mut h, name, e.target.as_deref().unwrap_or(""))
            }
            Kind::File => {
                // The file may grow or shrink while it is read; the header must match what follows.
                let f = s.read(full)?;
                let len = f.metadata()?.len();
                h.set_size(len);
                t.append_data(
                    &mut h,
                    name,
                    Counted { inner: f.take(len).chain(io::repeat(0)).take(len), cancel, on },
                )
            }
            Kind::Other => Ok(()),
        }
    })
}
struct Counted<'a, R> {
    inner: R,
    cancel: &'a dyn Cancel,
    on: &'a mut dyn FnMut(u64),
}
impl<R: Read> Read for Counted<'_, R> {
    fn read(&mut self, b: &mut [u8]) -> io::Result<usize> {
        if self.cancel.cancelled() {
            return Err(io::Error::other("cancelled"));
        }
        let n = self.inner.read(b)?;
        (self.on)(n as u64);
        Ok(n)
    }
}
fn copy(
    r: &mut dyn Read,
    w: &mut dyn Write,
    cancel: &dyn Cancel,
    on: &mut dyn FnMut(u64),
) -> io::Result<u64> {
    let mut buf = vec![0; 128 << 10];
    let mut total = 0;
    loop {
        if cancel.cancelled() {
            return Err(io::Error::other("cancelled"));
        }
        let n = r.read(&mut buf)?;
        if n == 0 {
            return Ok(total);
        }
        w.write_all(&buf[..n])?;
        total += n as u64;
        on(n as u64);
    }
}
/// Calls `f(name in archive, path on disk, entry)`. Files the egg protects are left out.
fn visit(
    s: &Root,
    deny: &dyn Fn(&str) -> bool,
    root: &str,
    paths: &[String],
    cancel: &dyn Cancel,
    f: &mut dyn FnMut(&str, &str, &Entry) -> io::Result<()>,
) -> io::Result<()> {
    let base = airlink_fs::components(root)?.join("/");
    let cut = if base.is_empty() { 0 } else { base.len() + 1 };
    let all: Vec<String>;
    let paths = if paths.is_empty() {
        all = s.list(root)?.into_iter().map(|e| e.name).collect();
        &all
    } else {
        paths
    };
    for p in paths {
        let full = airlink_fs::components(&join(&base, p))?.join("/");
        if full.len() <= cut || deny(&full) {
            continue;
        }
        let e = s.stat(&full)?;
        f(&full[cut..], &full, &e)?;
        if e.kind == Kind::Dir {
            s.walk(&full, cancel, &mut |p, e| {
                if deny(p) {
                    return Ok(false);
                }
                match f(&p[cut..], p, e) {
                    Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(false),
                    r => r.map(|()| true),
                }
            })?;
        }
    }
    Ok(())
}

/// Unpacks into a server folder. Every entry goes through [`Root`], so names and links cannot escape.
pub struct Unpack<'a> {
    pub root: &'a Root,
    pub target: String,
    pub left: u64,
    pub entries: u32,
    pub cancel: &'a dyn Cancel,
    pub on: &'a mut dyn FnMut(u64),
    pub deny: &'a dyn Fn(&str) -> bool,
}
impl Unpack<'_> {
    fn path(&mut self, name: &str) -> io::Result<Option<String>> {
        self.entries += 1;
        if self.entries > ENTRIES_MAX {
            return Err(err(io::ErrorKind::InvalidData, "archive has too many entries"));
        }
        let name = name.replace('\\', "/");
        let parts = airlink_fs::components(&name)
            .map_err(|_| err(io::ErrorKind::InvalidData, "archive contains an unsafe path"))?;
        if parts.is_empty() {
            return Ok(None);
        }
        let p = join(&self.target, &parts.join("/"));
        Ok((!(self.deny)(&p)).then_some(p))
    }
    pub fn dir(&mut self, name: &str) -> io::Result<()> {
        if let Some(p) = self.path(name)? {
            self.root.mkdirs(&p)?;
        }
        Ok(())
    }
    pub fn file(&mut self, name: &str, mode: Option<u32>, r: &mut dyn Read) -> io::Result<()> {
        let Some(p) = self.path(name)? else {
            return copy(r, &mut io::sink(), self.cancel, &mut |_| {}).map(drop);
        };
        if let Some((d, _)) = p.rsplit_once('/') {
            self.root.mkdirs(d)?;
        }
        let mut f = self.root.create(&p)?;
        let mut buf = vec![0; 128 << 10];
        loop {
            if self.cancel.cancelled() {
                return Err(io::Error::other("cancelled"));
            }
            let n = r.read(&mut buf)?;
            if n == 0 {
                break;
            }
            // Counting real output, not the sizes an archive claims, stops archive bombs.
            self.left = self
                .left
                .checked_sub(n as u64)
                .ok_or_else(|| err(io::ErrorKind::StorageFull, "disk limit reached"))?;
            f.file().write_all(&buf[..n])?;
            (self.on)(n as u64);
        }
        if let Some(m) = mode.filter(|m| m & 0o777 != 0) {
            f.mode = m & 0o777 | 0o600;
        }
        f.commit(true).map(drop)
    }
    pub fn link(&mut self, name: &str, target: &str) -> io::Result<()> {
        if let Some(p) = self.path(name)? {
            if let Some((d, _)) = p.rsplit_once('/') {
                self.root.mkdirs(d)?;
            }
            let _ = self.root.remove(&p, &(), &mut || {});
            self.root.symlink(target, &p)?;
        }
        Ok(())
    }
    pub fn tar(&mut self, r: impl Read) -> io::Result<()> {
        let mut a = tar::Archive::new(r);
        for e in a.entries()? {
            let mut e = e?;
            let name = String::from_utf8_lossy(&e.path_bytes()).into_owned();
            let mode = e.header().mode().ok();
            match e.header().entry_type() {
                tar::EntryType::Directory => self.dir(&name)?,
                tar::EntryType::Regular | tar::EntryType::Continuous | tar::EntryType::GNUSparse => {
                    self.file(&name, mode, &mut e)?
                }
                tar::EntryType::Symlink => {
                    if let Some(t) = e.link_name()? {
                        self.link(&name, &t.to_string_lossy())?;
                    }
                }
                // A hard link becomes a copy of a file from the same archive.
                tar::EntryType::Link => {
                    if let Some(t) = e.link_name()?
                        && let Some(src) = self.path(&t.to_string_lossy())?
                        && let Ok(mut f) = self.root.read(&src)
                    {
                        self.file(&name, mode, &mut f)?;
                    }
                }
                _ => {}
            }
        }
        Ok(())
    }
}
pub fn unpack(s: &Server, path: &str, u: &mut Unpack<'_>) -> io::Result<()> {
    let lower = path.to_lowercase();
    let f = s.files.read(path)?;
    let r = BufReader::with_capacity(128 << 10, f);
    let ends = |x: &[&str]| x.iter().any(|e| lower.ends_with(e));
    let stem = || path.rsplit('/').next().unwrap_or(path).rsplit_once('.').map_or(path, |x| x.0).to_owned();
    if ends(&[".zip", ".jar", ".mrpack", ".mcworld", ".mcpack"]) {
        let mut z = zip::ZipArchive::new(r).map_err(bad)?;
        for i in 0..z.len() {
            let mut e = z.by_index(i).map_err(bad)?;
            let name = e.name().map_err(bad)?.into_owned();
            if e.is_dir() {
                u.dir(&name)?;
            } else if e.is_symlink() {
                let mut t = String::new();
                (&mut e).take(4096).read_to_string(&mut t)?;
                u.link(&name, &t)?;
            } else {
                let m = e.unix_mode();
                u.file(&name, m, &mut e)?;
            }
        }
        Ok(())
    } else if ends(&[".tar"]) {
        u.tar(r)
    } else if ends(&[".tar.gz", ".tgz"]) {
        u.tar(flate2::read::MultiGzDecoder::new(r))
    } else if ends(&[".tar.bz2", ".tbz2"]) {
        u.tar(bzip2::read::MultiBzDecoder::new(r))
    } else if ends(&[".tar.xz", ".txz"]) {
        u.tar(xz2::read::XzDecoder::new_multi_decoder(r))
    } else if ends(&[".tar.zst", ".tzst"]) {
        u.tar(zstd::Decoder::new(r)?)
    } else if ends(&[".gz"]) {
        u.file(&stem(), None, &mut flate2::read::MultiGzDecoder::new(r))
    } else if ends(&[".bz2"]) {
        u.file(&stem(), None, &mut bzip2::read::MultiBzDecoder::new(r))
    } else if ends(&[".xz"]) {
        u.file(&stem(), None, &mut xz2::read::XzDecoder::new_multi_decoder(r))
    } else if ends(&[".zst"]) {
        u.file(&stem(), None, &mut zstd::Decoder::new(r)?)
    } else if ends(&[".7z"]) {
        let mut a =
            sevenz_rust2::ArchiveReader::new(r, sevenz_rust2::Password::empty()).map_err(io::Error::other)?;
        let mut fail = None;
        let _ = a
            .for_each_entries(|e, r| {
                let x = if e.is_directory() { u.dir(e.name()) } else { u.file(e.name(), None, r) };
                Ok(match x {
                    Ok(()) => true,
                    Err(e) => {
                        fail = Some(e);
                        false
                    }
                })
            })
            .map_err(|e| fail.get_or_insert_with(|| io::Error::other(e)).kind());
        fail.map_or(Ok(()), Err)
    } else {
        Err(err(io::ErrorKind::Unsupported, "archive format is not supported"))
    }
}
fn bad(e: zip::result::ZipError) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, e)
}
/// Contents of an archive, for the preview.
pub fn peek(s: &Server, path: &str) -> io::Result<Value> {
    const MAX: usize = 5000;
    let lower = path.to_lowercase();
    let f = s.files.read(path)?;
    let mut out = Vec::new();
    let mut add = |n: String, size: u64, dir: bool| {
        out.push(json!({ "name": n, "size": size, "dir": dir }));
        out.len() < MAX
    };
    let r = BufReader::new(f);
    let tar = |r: Box<dyn Read>, add: &mut dyn FnMut(String, u64, bool) -> bool| -> io::Result<()> {
        for e in tar::Archive::new(r.take(4 << 30)).entries()? {
            let e = e?;
            if !add(
                String::from_utf8_lossy(&e.path_bytes()).into_owned(),
                e.size(),
                e.header().entry_type().is_dir(),
            ) {
                break;
            }
        }
        Ok(())
    };
    if [".zip", ".jar", ".mrpack", ".mcworld", ".mcpack"].iter().any(|e| lower.ends_with(e)) {
        let mut z = zip::ZipArchive::new(r).map_err(bad)?;
        for i in 0..z.len() {
            let e = z.by_index_raw(i).map_err(bad)?;
            if !add(e.name().map_err(bad)?.into_owned(), e.size(), e.is_dir()) {
                break;
            }
        }
    } else if lower.ends_with(".tar") {
        tar(Box::new(r), &mut add)?;
    } else if lower.ends_with(".tar.gz") || lower.ends_with(".tgz") {
        tar(Box::new(flate2::read::MultiGzDecoder::new(r)), &mut add)?;
    } else if lower.ends_with(".tar.zst") {
        tar(Box::new(zstd::Decoder::new(r)?), &mut add)?;
    } else if lower.ends_with(".tar.xz") {
        tar(Box::new(xz2::read::XzDecoder::new_multi_decoder(r)), &mut add)?;
    } else if lower.ends_with(".7z") {
        let a =
            sevenz_rust2::ArchiveReader::new(r, sevenz_rust2::Password::empty()).map_err(io::Error::other)?;
        for e in &a.archive().files {
            if !add(e.name().to_owned(), e.size(), e.is_directory()) {
                break;
            }
        }
    } else {
        return Err(err(io::ErrorKind::Unsupported, "archive format is not supported"));
    }
    let cut = out.len() >= MAX;
    Ok(json!({ "entries": out, "truncated": cut }))
}
/// Reads a byte range for previews and resumed downloads.
pub fn seek(f: &mut std::fs::File, from: u64) -> io::Result<()> {
    f.seek(io::SeekFrom::Start(from)).map(drop)
}

#[cfg(test)]
mod tests {
    use super::*;
    fn root() -> (tempfile::TempDir, Root) {
        let t = tempfile::tempdir().unwrap();
        std::fs::create_dir(t.path().join("r")).unwrap();
        let r = Root::open(
            &t.path().join("r"),
            rustix::process::getuid().as_raw(),
            rustix::process::getgid().as_raw(),
        )
        .unwrap();
        (t, r)
    }
    fn into<'a>(r: &'a Root, left: u64, on: &'a mut dyn FnMut(u64)) -> Unpack<'a> {
        Unpack { root: r, target: "out".into(), left, entries: 0, cancel: &(), on, deny: &|_| false }
    }
    fn raw(name: &[u8], kind: tar::EntryType, link: &str, data: &[u8]) -> Vec<u8> {
        let mut h = tar::Header::new_gnu();
        h.as_old_mut().name[..name.len()].copy_from_slice(name);
        h.set_entry_type(kind);
        h.set_size(data.len() as u64);
        h.set_mode(0o644);
        if !link.is_empty() {
            h.set_link_name(link).unwrap();
        }
        h.set_cksum();
        let mut b = tar::Builder::new(Vec::new());
        b.append(&h, data).unwrap();
        b.into_inner().unwrap()
    }
    #[test]
    fn hostile_archives_stay_inside() {
        let (t, r) = root();
        std::fs::write(t.path().join("secret"), "s").unwrap();
        let mut on = |_| {};
        assert!(
            into(&r, 99, &mut on).tar(&raw(b"../secret", tar::EntryType::Regular, "", b"x")[..]).is_err()
        );
        into(&r, 99, &mut on).tar(&raw(b"/abs", tar::EntryType::Regular, "", b"x")[..]).unwrap();
        assert!(r.exists("out/abs"));
        // A link pointing outside may exist, but nothing is written through it.
        into(&r, 99, &mut on).tar(&raw(b"l", tar::EntryType::Symlink, "../..", b"")[..]).unwrap();
        assert!(into(&r, 99, &mut on).tar(&raw(b"l/secret", tar::EntryType::Regular, "", b"x")[..]).is_err());
        into(&r, 99, &mut on).tar(&raw(b"h", tar::EntryType::Link, "/etc/passwd", b"")[..]).unwrap();
        assert!(!r.exists("out/h"));
        assert_eq!(std::fs::read(t.path().join("secret")).unwrap(), b"s");
    }
    #[test]
    fn bombs_stop_at_the_limit() {
        let (_t, r) = root();
        let mut on = |_| {};
        let e =
            into(&r, 10, &mut on).tar(&raw(b"big", tar::EntryType::Regular, "", &[0; 100])[..]).unwrap_err();
        assert_eq!(e.kind(), io::ErrorKind::StorageFull);
        assert!(!r.exists("out/big"));
    }
    #[test]
    fn dates() {
        let d = dos_time(1_709_210_096);
        assert_eq!((d.year(), d.month(), d.day(), d.hour()), (2024, 2, 29, 12));
    }
}
