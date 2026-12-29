//! File access confined to one directory.
//!
//! Every operation starts at an open handle on the root. The kernel resolves paths with
//! `RESOLVE_BENEATH`, so `..`, absolute symlinks, symlinks that leave the root and components swapped
//! during resolution all fail with `EXDEV` instead of escaping. Paths are never joined and reopened.
//! New content is written to a temporary file and renamed, so an existing hard link, device or pipe at
//! the target is replaced and never written through.

use rustix::fs::{self as rfs, AtFlags, CWD, FileType, Gid, Mode, OFlags, RenameFlags, ResolveFlags, Uid};
use std::fs::File;
use std::io;
use std::os::fd::{AsFd, OwnedFd};
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

pub const MAX_PATH: usize = 4096;
const TMP_PREFIX: &str = ".airlink-tmp-";

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Kind {
    File,
    Dir,
    Symlink,
    Other,
}

#[derive(Debug, Clone)]
pub struct Entry {
    pub name: String,
    pub kind: Kind,
    pub size: u64,
    pub mode: u32,
    pub mtime: i64,
    pub mtime_nsec: u32,
    pub ino: u64,
    pub target: Option<String>,
}
impl Entry {
    /// Changes whenever the file is replaced or modified.
    pub fn etag(&self) -> String {
        format!("\"{:x}-{:x}-{:x}.{:x}\"", self.ino, self.size, self.mtime, self.mtime_nsec)
    }
}

fn invalid(msg: &'static str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidInput, msg)
}

/// Splits a client path into components. `/` and an empty path mean the root itself.
pub fn components(path: &str) -> io::Result<Vec<&str>> {
    if path.len() > MAX_PATH {
        return Err(invalid("path too long"));
    }
    if path.contains('\0') {
        return Err(invalid("path contains NUL"));
    }
    let mut out = Vec::new();
    for c in path.split('/') {
        match c {
            "" | "." => {}
            ".." => return Err(invalid("path contains ..")),
            c if c.len() > 255 => return Err(invalid("name too long")),
            c => out.push(c),
        }
    }
    Ok(out)
}
fn rel(parts: &[&str]) -> String {
    if parts.is_empty() { ".".into() } else { parts.join("/") }
}

#[derive(Clone)]
pub struct Root {
    fd: Arc<OwnedFd>,
    uid: u32,
    gid: u32,
}

/// Stops long operations between two entries.
pub trait Cancel: Sync {
    fn cancelled(&self) -> bool;
}
impl Cancel for () {
    fn cancelled(&self) -> bool {
        false
    }
}
impl Cancel for std::sync::atomic::AtomicBool {
    fn cancelled(&self) -> bool {
        self.load(Ordering::Relaxed)
    }
}
fn check(c: &dyn Cancel) -> io::Result<()> {
    if c.cancelled() { Err(io::Error::new(io::ErrorKind::Interrupted, "cancelled")) } else { Ok(()) }
}

impl Root {
    /// New files are owned by `uid`/`gid`. The path itself must come from the daemon, not from a client.
    pub fn open(path: &Path, uid: u32, gid: u32) -> io::Result<Self> {
        let fd = rfs::openat(CWD, path, OFlags::PATH | OFlags::DIRECTORY | OFlags::CLOEXEC, Mode::empty())?;
        Ok(Self { fd: Arc::new(fd), uid, gid })
    }
    fn at(&self, parts: &[&str], flags: OFlags) -> io::Result<OwnedFd> {
        let how = ResolveFlags::BENEATH | ResolveFlags::NO_MAGICLINKS;
        for _ in 0..16 {
            match rfs::openat2(&*self.fd, rel(parts), flags | OFlags::CLOEXEC, Mode::empty(), how) {
                // The kernel asks for a retry when something was renamed during resolution.
                Err(rustix::io::Errno::AGAIN) => continue,
                Err(rustix::io::Errno::XDEV) => {
                    return Err(io::Error::new(
                        io::ErrorKind::PermissionDenied,
                        "path leaves the server directory",
                    ));
                }
                r => return Ok(r?),
            }
        }
        Err(io::Error::new(io::ErrorKind::ResourceBusy, "path is changing"))
    }
    pub fn dir(&self, path: &str) -> io::Result<OwnedFd> {
        self.at(&components(path)?, OFlags::RDONLY | OFlags::DIRECTORY)
    }
    /// Opens the containing directory and returns it with the final name, which is not resolved.
    fn parent<'a>(&self, path: &'a str) -> io::Result<(OwnedFd, &'a str)> {
        let mut parts = components(path)?;
        let name = parts.pop().ok_or_else(|| invalid("the server directory itself cannot be changed"))?;
        Ok((self.at(&parts, OFlags::RDONLY | OFlags::DIRECTORY)?, name))
    }
    /// Opens a regular file for reading. Pipes and devices are refused without blocking.
    pub fn read(&self, path: &str) -> io::Result<File> {
        let fd = self.at(&components(path)?, OFlags::RDONLY | OFlags::NONBLOCK | OFlags::NOCTTY)?;
        match FileType::from_raw_mode(rfs::fstat(&fd)?.st_mode) {
            FileType::RegularFile => Ok(File::from(fd)),
            FileType::Directory => Err(io::Error::new(io::ErrorKind::IsADirectory, "is a directory")),
            _ => Err(invalid("not a regular file")),
        }
    }
    /// Opens an existing file for changes in place, for clients that append or resume. A file with
    /// several hard links is refused, because the change would also reach the other names.
    pub fn update(&self, path: &str) -> io::Result<File> {
        let fd = self.at(&components(path)?, OFlags::RDWR | OFlags::NONBLOCK | OFlags::NOCTTY)?;
        let st = rfs::fstat(&fd)?;
        if FileType::from_raw_mode(st.st_mode) != FileType::RegularFile {
            return Err(invalid("not a regular file"));
        }
        if st.st_nlink > 1 {
            return Err(io::Error::new(io::ErrorKind::PermissionDenied, "file has several names"));
        }
        Ok(File::from(fd))
    }
    pub fn rmdir(&self, path: &str) -> io::Result<()> {
        let (d, n) = self.parent(path)?;
        Ok(rfs::unlinkat(&d, n, AtFlags::REMOVEDIR)?)
    }
    pub fn read_limited(&self, path: &str, max: u64) -> io::Result<Vec<u8>> {
        use std::io::Read;
        let mut f = self.read(path)?;
        if f.metadata()?.len() > max {
            return Err(io::Error::new(io::ErrorKind::FileTooLarge, "file too large"));
        }
        let mut out = Vec::new();
        f.by_ref().take(max + 1).read_to_end(&mut out)?;
        if out.len() as u64 > max {
            return Err(io::Error::new(io::ErrorKind::FileTooLarge, "file too large"));
        }
        Ok(out)
    }
    fn entry(dir: impl AsFd, name: &str) -> io::Result<Entry> {
        let st = rfs::statat(&dir, name, AtFlags::SYMLINK_NOFOLLOW)?;
        let kind = match FileType::from_raw_mode(st.st_mode) {
            FileType::RegularFile => Kind::File,
            FileType::Directory => Kind::Dir,
            FileType::Symlink => Kind::Symlink,
            _ => Kind::Other,
        };
        let target = if kind == Kind::Symlink {
            rfs::readlinkat(&dir, name, Vec::new()).ok().map(|t| t.to_string_lossy().into_owned())
        } else {
            None
        };
        Ok(Entry {
            name: name.into(),
            kind,
            size: st.st_size as u64,
            mode: st.st_mode & 0o7777,
            mtime: st.st_mtime as i64,
            mtime_nsec: st.st_mtime_nsec as u32,
            ino: st.st_ino,
            target,
        })
    }
    /// Metadata of the entry itself; a symlink is not followed.
    pub fn stat(&self, path: &str) -> io::Result<Entry> {
        if components(path)?.is_empty() {
            let mut e = Self::entry(&*self.fd, ".")?;
            e.name = "/".into();
            return Ok(e);
        }
        let (d, n) = self.parent(path)?;
        Self::entry(&d, n)
    }
    pub fn uid(&self) -> u32 {
        self.uid
    }
    pub fn gid(&self) -> u32 {
        self.gid
    }
    pub fn exists(&self, path: &str) -> bool {
        self.stat(path).is_ok()
    }
    fn names(dir: impl AsFd) -> io::Result<Vec<String>> {
        let mut out = Vec::new();
        for e in rfs::Dir::read_from(dir)? {
            let e = e?;
            // Names that are not UTF-8 cannot be addressed through the API.
            if let Ok(n) = e.file_name().to_str()
                && n != "."
                && n != ".."
                && !n.starts_with(TMP_PREFIX)
            {
                out.push(n.to_owned());
            }
        }
        Ok(out)
    }
    pub fn list(&self, path: &str) -> io::Result<Vec<Entry>> {
        let d = self.dir(path)?;
        // An entry may vanish between listing and stat.
        Ok(Self::names(&d)?.iter().filter_map(|n| Self::entry(&d, n).ok()).collect())
    }
    fn own(&self, fd: impl AsFd) -> io::Result<()> {
        Ok(rfs::fchown(fd, Some(Uid::from_raw(self.uid)), Some(Gid::from_raw(self.gid)))?)
    }
    /// Creates a directory and all missing parents.
    pub fn mkdirs(&self, path: &str) -> io::Result<()> {
        let parts = components(path)?;
        for i in 1..=parts.len() {
            let parent = self.at(&parts[..i - 1], OFlags::RDONLY | OFlags::DIRECTORY)?;
            match rfs::mkdirat(&parent, parts[i - 1], Mode::from_raw_mode(0o755)) {
                Ok(()) => self.own(rfs::openat(
                    &parent,
                    parts[i - 1],
                    OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC,
                    Mode::empty(),
                )?)?,
                Err(rustix::io::Errno::EXIST) => {}
                Err(e) => return Err(e.into()),
            }
        }
        self.dir(path).map(drop)
    }
    /// Starts writing a file. Nothing is visible at `path` until [`Pending::commit`].
    pub fn create(&self, path: &str) -> io::Result<Pending> {
        static N: AtomicU64 = AtomicU64::new(0);
        let (dir, name) = self.parent(path)?;
        let tmp = format!("{TMP_PREFIX}{}-{}", std::process::id(), N.fetch_add(1, Ordering::Relaxed));
        let fd = rfs::openat(
            &dir,
            &tmp,
            OFlags::RDWR | OFlags::CREATE | OFlags::EXCL | OFlags::NOFOLLOW | OFlags::CLOEXEC,
            Mode::from_raw_mode(0o600),
        )?;
        self.own(&fd)?;
        // Keep the permissions of the file being replaced.
        let mode = match Self::entry(&dir, name) {
            Ok(e) if e.kind == Kind::File => e.mode & 0o777,
            _ => 0o644,
        };
        Ok(Pending { file: Some(File::from(fd)), dir, tmp, name: name.into(), mode, done: false })
    }
    pub fn write(&self, path: &str, data: &[u8]) -> io::Result<Entry> {
        use std::io::Write;
        let mut p = self.create(path)?;
        p.file().write_all(data)?;
        p.commit(true)
    }
    pub fn rename(&self, from: &str, to: &str, overwrite: bool) -> io::Result<()> {
        self.rename_to(from, self, to, overwrite)
    }
    /// Moves between two roots on the same filesystem, for example into the recycle bin.
    pub fn rename_to(&self, from: &str, other: &Root, to: &str, overwrite: bool) -> io::Result<()> {
        let (a, x) = self.parent(from)?;
        let (b, y) = other.parent(to)?;
        Ok(rfs::renameat_with(
            &a,
            x,
            &b,
            y,
            if overwrite { RenameFlags::empty() } else { RenameFlags::NOREPLACE },
        )?)
    }
    /// Gives one file to the server's user.
    pub fn own_file(&self, path: &str) -> io::Result<()> {
        let f = self.read(path)?;
        Ok(rfs::fchown(
            &f,
            Some(rustix::fs::Uid::from_raw(self.uid)),
            Some(rustix::fs::Gid::from_raw(self.gid)),
        )?)
    }
    pub fn chmod(&self, path: &str, mode: u32) -> io::Result<()> {
        let (d, n) = self.parent(path)?;
        let fd = rfs::openat(
            &d,
            n,
            OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::NONBLOCK | OFlags::NOCTTY | OFlags::CLOEXEC,
            Mode::empty(),
        )?;
        // Set-user-ID and similar bits have no use here.
        Ok(rfs::fchmod(&fd, Mode::from_raw_mode(mode & 0o777))?)
    }
    /// Links are harmless to the daemon because every later access resolves beneath the root.
    pub fn symlink(&self, target: &str, path: &str) -> io::Result<()> {
        if target.contains('\0') || target.len() > MAX_PATH {
            return Err(invalid("bad link target"));
        }
        let (d, n) = self.parent(path)?;
        rfs::symlinkat(target, &d, n)?;
        Ok(rfs::chownat(
            &d,
            n,
            Some(Uid::from_raw(self.uid)),
            Some(Gid::from_raw(self.gid)),
            AtFlags::SYMLINK_NOFOLLOW,
        )?)
    }
    /// Deletes a file, link or whole tree. Links are removed, never followed.
    pub fn remove(&self, path: &str, cancel: &dyn Cancel, on: &mut dyn FnMut()) -> io::Result<()> {
        let (d, n) = self.parent(path)?;
        Self::remove_at(&d, n, cancel, on, 0)
    }
    fn remove_at(
        dir: &OwnedFd,
        name: &str,
        cancel: &dyn Cancel,
        on: &mut dyn FnMut(),
        depth: usize,
    ) -> io::Result<()> {
        check(cancel)?;
        match rfs::unlinkat(dir, name, AtFlags::empty()) {
            Ok(()) => {
                on();
                return Ok(());
            }
            Err(rustix::io::Errno::ISDIR | rustix::io::Errno::PERM) => {}
            Err(e) => return Err(e.into()),
        }
        if depth > 512 {
            return Err(invalid("directories nested too deeply"));
        }
        let sub = rfs::openat(
            dir,
            name,
            OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC,
            Mode::empty(),
        )?;
        for e in rfs::Dir::read_from(&sub)? {
            let e = e?;
            let b = e.file_name().to_bytes();
            if b == b"." || b == b".." {
                continue;
            }
            match e.file_name().to_str() {
                Ok(n) => match Self::remove_at(&sub, n, cancel, on, depth + 1) {
                    Err(e) if e.kind() == io::ErrorKind::NotFound => {}
                    r => r?,
                },
                Err(_) => {
                    rfs::unlinkat(&sub, e.file_name(), AtFlags::empty())
                        .or_else(|_| rfs::unlinkat(&sub, e.file_name(), AtFlags::REMOVEDIR))?;
                }
            }
        }
        rfs::unlinkat(dir, name, AtFlags::REMOVEDIR)?;
        on();
        Ok(())
    }
    /// Empties the root without removing it.
    pub fn clear(&self, cancel: &dyn Cancel) -> io::Result<()> {
        for e in self.list("/")? {
            self.remove(&e.name, cancel, &mut || {})?;
        }
        Ok(())
    }
    /// Visits everything below `path`, parents first. Return `false` to skip a directory. Links are not followed.
    pub fn walk(
        &self,
        path: &str,
        cancel: &dyn Cancel,
        f: &mut dyn FnMut(&str, &Entry) -> io::Result<bool>,
    ) -> io::Result<()> {
        let base = components(path)?.join("/");
        self.walk_fd(self.dir(path)?, &base, cancel, f, 0)
    }
    fn walk_fd(
        &self,
        dir: OwnedFd,
        base: &str,
        cancel: &dyn Cancel,
        f: &mut dyn FnMut(&str, &Entry) -> io::Result<bool>,
        depth: usize,
    ) -> io::Result<()> {
        if depth > 512 {
            return Ok(());
        }
        for n in Self::names(&dir)? {
            check(cancel)?;
            let Ok(e) = Self::entry(&dir, &n) else { continue };
            let p = if base.is_empty() { n.clone() } else { format!("{base}/{n}") };
            if f(&p, &e)?
                && e.kind == Kind::Dir
                && let Ok(sub) = rfs::openat(
                    &dir,
                    &*n,
                    OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC,
                    Mode::empty(),
                )
            {
                self.walk_fd(sub, &p, cancel, f, depth + 1)?;
            }
        }
        Ok(())
    }
    /// Bytes on disk and number of entries.
    pub fn usage(&self, path: &str, cancel: &dyn Cancel) -> io::Result<(u64, u64)> {
        let (mut bytes, mut n) = (0, 0);
        self.walk(path, cancel, &mut |_, e| {
            if e.kind == Kind::File {
                bytes += e.size;
            }
            n += 1;
            Ok(true)
        })?;
        Ok((bytes, n))
    }
    /// Gives everything to the server's user, for example after an install script ran as root.
    pub fn chown_all(&self, cancel: &dyn Cancel) -> io::Result<()> {
        let (u, g) = (Some(Uid::from_raw(self.uid)), Some(Gid::from_raw(self.gid)));
        rfs::fchown(self.dir("/")?, u, g)?;
        self.chown_dir(self.dir("/")?, u, g, cancel, 0)
    }
    fn chown_dir(
        &self,
        dir: OwnedFd,
        u: Option<Uid>,
        g: Option<Gid>,
        cancel: &dyn Cancel,
        depth: usize,
    ) -> io::Result<()> {
        if depth > 512 {
            return Ok(());
        }
        for e in rfs::Dir::read_from(&dir)? {
            check(cancel)?;
            let e = e?;
            let b = e.file_name().to_bytes();
            if b == b"." || b == b".." {
                continue;
            }
            match rfs::chownat(&dir, e.file_name(), u, g, AtFlags::SYMLINK_NOFOLLOW) {
                Ok(()) | Err(rustix::io::Errno::NOENT) => {}
                Err(e) => return Err(e.into()),
            }
            if e.file_type() == FileType::Directory
                && let Ok(sub) = rfs::openat(
                    &dir,
                    e.file_name(),
                    OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC,
                    Mode::empty(),
                )
            {
                self.chown_dir(sub, u, g, cancel, depth + 1)?;
            }
        }
        Ok(())
    }
    /// Copies a file or tree. The target must not exist.
    pub fn copy(&self, from: &str, to: &str, cancel: &dyn Cancel, on: &mut dyn FnMut(u64)) -> io::Result<()> {
        if self.exists(to) {
            return Err(io::ErrorKind::AlreadyExists.into());
        }
        let (a, b) = (components(from)?, components(to)?);
        if b.starts_with(&a) {
            return Err(invalid("a folder cannot be copied into itself"));
        }
        let e = self.stat(from)?;
        self.copy_entry(&a.join("/"), &e, &b.join("/"), cancel, on)?;
        if e.kind != Kind::Dir {
            return Ok(());
        }
        let (src, dst) = (a.join("/"), b.join("/"));
        self.walk(from, cancel, &mut |p, e| {
            self.copy_entry(p, e, &format!("{dst}{}", &p[src.len()..]), cancel, on)?;
            Ok(true)
        })
    }
    fn copy_entry(
        &self,
        p: &str,
        e: &Entry,
        target: &str,
        cancel: &dyn Cancel,
        on: &mut dyn FnMut(u64),
    ) -> io::Result<()> {
        use std::io::{Read, Write};
        match e.kind {
            Kind::Dir => self.mkdirs(target),
            Kind::Symlink => self.symlink(e.target.as_deref().unwrap_or(""), target),
            Kind::File => {
                let mut src = self.read(p)?;
                let mut out = self.create(target)?;
                out.mode = e.mode & 0o777;
                let mut buf = vec![0; 256 * 1024];
                loop {
                    check(cancel)?;
                    let n = src.read(&mut buf)?;
                    if n == 0 {
                        break;
                    }
                    out.file().write_all(&buf[..n])?;
                    on(n as u64);
                }
                out.commit(false).map(drop)
            }
            Kind::Other => Ok(()),
        }
    }
}

/// Moving to another disk: a complete copy, after which the original may be deleted.
impl Root {
    /// Copies everything in this root into another, empty one, with owners, permissions and times. Links are copied
    /// as links and never followed. Names do not have to be UTF-8. Pipes, sockets and devices are left out, and so
    /// are unfinished writes. When it returns, the copy is on the disk. Returns bytes and number of entries.
    pub fn copy_to(&self, to: &Root, cancel: &dyn Cancel, on: &mut dyn FnMut(u64)) -> io::Result<(u64, u64)> {
        let target = to.dir("/")?;
        let mut sum = (0, 0);
        copy_dir(&self.dir("/")?, &target, cancel, on, &mut sum, 0)?;
        rfs::syncfs(&target)?;
        Ok(sum)
    }
}
fn copy_dir(
    from: &OwnedFd,
    to: &OwnedFd,
    cancel: &dyn Cancel,
    on: &mut dyn FnMut(u64),
    sum: &mut (u64, u64),
    depth: usize,
) -> io::Result<()> {
    use std::io::{Read, Write};
    if depth > 512 {
        return Err(invalid("folders are nested too deeply"));
    }
    let open = OFlags::NOFOLLOW | OFlags::CLOEXEC;
    for e in rfs::Dir::read_from(from)? {
        check(cancel)?;
        let e = e?;
        let name = e.file_name();
        let b = name.to_bytes();
        if b == b"." || b == b".." || b.starts_with(TMP_PREFIX.as_bytes()) {
            continue;
        }
        let st = rfs::statat(from, name, AtFlags::SYMLINK_NOFOLLOW)?;
        let (u, g) = (Some(Uid::from_raw(st.st_uid)), Some(Gid::from_raw(st.st_gid)));
        let mode = Mode::from_raw_mode(st.st_mode & 0o7777);
        let time = rfs::Timespec { tv_sec: st.st_mtime as _, tv_nsec: st.st_mtime_nsec as _ };
        let times = rfs::Timestamps { last_access: time, last_modification: time };
        match FileType::from_raw_mode(st.st_mode) {
            FileType::Directory => {
                let src = rfs::openat(from, name, open | OFlags::RDONLY | OFlags::DIRECTORY, Mode::empty())?;
                rfs::mkdirat(to, name, Mode::from_raw_mode(0o700))?;
                let dst = rfs::openat(to, name, open | OFlags::RDONLY | OFlags::DIRECTORY, Mode::empty())?;
                copy_dir(&src, &dst, cancel, on, sum, depth + 1)?;
                rfs::fchown(&dst, u, g)?;
                rfs::fchmod(&dst, mode)?;
                rfs::futimens(&dst, &times)?;
            }
            FileType::RegularFile => {
                // A pipe that took the place of the file must not block.
                let how = open | OFlags::RDONLY | OFlags::NONBLOCK | OFlags::NOCTTY;
                let mut src = File::from(rfs::openat(from, name, how, Mode::empty())?);
                if !src.metadata()?.is_file() {
                    return Err(io::Error::new(
                        io::ErrorKind::ResourceBusy,
                        "a file changed while it was copied",
                    ));
                }
                let new = open | OFlags::WRONLY | OFlags::CREATE | OFlags::EXCL;
                let mut dst = File::from(rfs::openat(to, name, new, Mode::from_raw_mode(0o600))?);
                let mut buf = vec![0; 256 * 1024];
                loop {
                    check(cancel)?;
                    let n = src.read(&mut buf)?;
                    if n == 0 {
                        break;
                    }
                    dst.write_all(&buf[..n])?;
                    sum.0 += n as u64;
                    on(n as u64);
                }
                rfs::fchown(&dst, u, g)?;
                rfs::fchmod(&dst, mode)?;
                rfs::futimens(&dst, &times)?;
            }
            FileType::Symlink => {
                let target = rfs::readlinkat(from, name, Vec::new())?;
                rfs::symlinkat(&*target, to, name)?;
                rfs::chownat(to, name, u, g, AtFlags::SYMLINK_NOFOLLOW)?;
            }
            _ => continue,
        }
        sum.1 += 1;
    }
    Ok(())
}

/// A file being written. Dropping it without committing removes the temporary file.
pub struct Pending {
    file: Option<File>,
    dir: OwnedFd,
    tmp: String,
    name: String,
    pub mode: u32,
    done: bool,
}
impl Pending {
    pub fn file(&mut self) -> &mut File {
        self.file.as_mut().expect("file is present until commit")
    }
    pub fn commit(mut self, overwrite: bool) -> io::Result<Entry> {
        let f = self.file.take().expect("file is present until commit");
        rfs::fchmod(&f, Mode::from_raw_mode(self.mode & 0o777))?;
        drop(f);
        rfs::renameat_with(
            &self.dir,
            &self.tmp,
            &self.dir,
            &self.name,
            if overwrite { RenameFlags::empty() } else { RenameFlags::NOREPLACE },
        )?;
        self.done = true;
        Root::entry(&self.dir, &self.name)
    }
}
impl Drop for Pending {
    fn drop(&mut self) {
        if !self.done {
            let _ = rfs::unlinkat(&self.dir, &self.tmp, AtFlags::empty());
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use proptest::prelude::*;
    use std::os::unix::fs::symlink;

    fn setup() -> (tempfile::TempDir, Root) {
        let t = tempfile::tempdir().unwrap();
        std::fs::create_dir(t.path().join("root")).unwrap();
        std::fs::write(t.path().join("secret"), "secret").unwrap();
        let (u, g) = (rustix::process::getuid().as_raw(), rustix::process::getgid().as_raw());
        let r = Root::open(&t.path().join("root"), u, g).unwrap();
        (t, r)
    }
    #[test]
    fn writes_reads_and_lists() {
        let (_t, r) = setup();
        r.mkdirs("a/b").unwrap();
        let e = r.write("/a/b/c.txt", b"hi").unwrap();
        assert_eq!(r.read_limited("a/b/c.txt", 10).unwrap(), b"hi");
        assert_eq!(r.list("a/b").unwrap()[0].etag(), e.etag());
        assert_ne!(r.write("a/b/c.txt", b"ho").unwrap().etag(), e.etag());
        assert!(r.read_limited("a/b/c.txt", 1).is_err());
    }
    #[test]
    fn links_cannot_escape() {
        let (t, r) = setup();
        let root = t.path().join("root");
        symlink("../secret", root.join("rel")).unwrap();
        symlink(t.path().join("secret"), root.join("abs")).unwrap();
        symlink("..", root.join("up")).unwrap();
        symlink("/proc/self/root", root.join("magic")).unwrap();
        for p in ["rel", "abs", "up/secret", "magic/etc/passwd", "../secret", "up"] {
            assert!(r.read(p).is_err(), "{p} was readable");
        }
        assert!(r.write("up/x", b"x").is_err());
        assert!(r.mkdirs("up/x").is_err());
        assert!(r.list("up").is_err());
        assert!(r.rename("rel", "up/stolen", true).is_err());
        assert!(r.chmod("rel", 0o777).is_err());
        // Writing "through" a link replaces the link and leaves its target alone.
        r.write("rel", b"new").unwrap();
        assert_eq!(std::fs::read(t.path().join("secret")).unwrap(), b"secret");
        // Links that stay inside work.
        r.write("real", b"ok").unwrap();
        symlink("real", root.join("inside")).unwrap();
        assert_eq!(r.read_limited("inside", 9).unwrap(), b"ok");
    }
    #[test]
    fn a_copy_for_another_disk_is_complete() {
        use std::os::unix::ffi::OsStrExt;
        use std::os::unix::fs::{MetadataExt, PermissionsExt};
        let (t, r) = setup();
        let (a, b) = (t.path().join("root"), t.path().join("other"));
        std::fs::create_dir(&b).unwrap();
        r.mkdirs("world/empty").unwrap();
        r.write("world/data", &vec![7; 600_000]).unwrap();
        r.write("run.sh", b"#!/bin/sh").unwrap();
        r.chmod("run.sh", 0o755).unwrap();
        let odd = std::ffi::OsStr::from_bytes(b"caf\xe9\\x");
        std::fs::write(a.join(odd), "old name").unwrap();
        symlink(t.path().join("secret"), a.join("out")).unwrap();
        rustix::fs::mknodat(CWD, a.join("pipe"), FileType::Fifo, Mode::from_raw_mode(0o644), 0).unwrap();
        std::fs::File::open(a.join("run.sh"))
            .unwrap()
            .set_modified(std::time::UNIX_EPOCH + std::time::Duration::from_secs(1_000_000))
            .unwrap();
        std::fs::set_permissions(a.join("world"), std::fs::Permissions::from_mode(0o750)).unwrap();
        let to = Root::open(&b, r.uid(), r.gid()).unwrap();
        let mut n = 0;
        let sum = r.copy_to(&to, &(), &mut |k| n += k).unwrap();
        assert_eq!(sum, (600_017, 6));
        assert_eq!(n, sum.0);
        assert_eq!(std::fs::read(b.join("world/data")).unwrap(), vec![7; 600_000]);
        assert_eq!(std::fs::read(b.join(odd)).unwrap(), b"old name");
        assert_eq!(std::fs::read_link(b.join("out")).unwrap(), t.path().join("secret"));
        let m = std::fs::metadata(b.join("run.sh")).unwrap();
        assert_eq!((m.mode() & 0o777, m.mtime()), (0o755, 1_000_000));
        assert_eq!(std::fs::metadata(b.join("world")).unwrap().mode() & 0o777, 0o750);
        assert!(b.join("world/empty").is_dir() && !b.join("pipe").exists());
        // Into something that is not empty, or cancelled: an error, not a mixture.
        assert!(r.copy_to(&to, &(), &mut |_| {}).is_err());
        let stop = std::sync::atomic::AtomicBool::new(true);
        assert!(r.copy_to(&to, &stop, &mut |_| {}).is_err());
    }
    #[test]
    fn removing_a_tree_does_not_follow_links() {
        let (t, r) = setup();
        r.mkdirs("d/e").unwrap();
        symlink(t.path(), t.path().join("root/d/e/out")).unwrap();
        r.remove("d", &(), &mut || {}).unwrap();
        assert!(t.path().join("secret").exists() && !r.exists("d"));
        assert!(r.remove("/", &(), &mut || {}).is_err());
    }
    #[test]
    fn hard_links_are_not_written_through() {
        let (t, r) = setup();
        std::fs::hard_link(t.path().join("secret"), t.path().join("root/link")).unwrap();
        r.write("link", b"changed").unwrap();
        assert_eq!(std::fs::read(t.path().join("secret")).unwrap(), b"secret");
    }
    #[test]
    fn pipes_do_not_block() {
        let (t, r) = setup();
        rustix::fs::mknodat(CWD, t.path().join("root/fifo"), FileType::Fifo, Mode::from_raw_mode(0o644), 0)
            .unwrap();
        assert!(r.read("fifo").is_err());
    }
    #[test]
    fn swapping_a_folder_for_a_link_never_escapes() {
        let (t, r) = setup();
        let root = t.path().join("root");
        std::fs::create_dir(t.path().join("outside")).unwrap();
        std::fs::create_dir(root.join("d")).unwrap();
        symlink("../outside", root.join("l")).unwrap();
        let stop = std::sync::atomic::AtomicBool::new(false);
        std::thread::scope(|s| {
            s.spawn(|| {
                while !stop.load(Ordering::Relaxed) {
                    let _ =
                        rfs::renameat_with(CWD, root.join("d"), CWD, root.join("l"), RenameFlags::EXCHANGE);
                }
            });
            for _ in 0..20_000 {
                let _ = r.write("d/f", b"x");
            }
            stop.store(true, Ordering::Relaxed);
        });
        assert_eq!(std::fs::read_dir(t.path().join("outside")).unwrap().count(), 0);
    }
    #[test]
    fn copies_trees() {
        let (_t, r) = setup();
        r.mkdirs("a/b").unwrap();
        r.write("a/b/f", b"1").unwrap();
        r.copy("a", "c", &(), &mut |_| {}).unwrap();
        assert_eq!(r.read_limited("c/b/f", 9).unwrap(), b"1");
        assert!(r.copy("a", "a/x", &(), &mut |_| {}).is_err());
    }
    proptest! {
        #[test]
        fn accepted_paths_have_no_dangerous_parts(p in "[a./\\x00-]{0,40}") {
            if let Ok(c) = components(&p) { for x in c { prop_assert!(!x.is_empty() && x != "." && x != ".." && !x.contains('/') && !x.contains('\0')); } }
        }
        #[test]
        fn nothing_outside_is_ever_created(p in "[a-c./]{1,30}") {
            let (t, r) = setup();
            let _ = r.mkdirs(&p);
            let _ = r.write(&p, b"x");
            let mut names: Vec<_> = std::fs::read_dir(t.path()).unwrap().map(|e| e.unwrap().file_name().into_string().unwrap()).collect();
            names.sort();
            prop_assert_eq!(names, vec!["root", "secret"]);
        }
    }
}
