//! Disk limits. With project quotas the filesystem enforces them. Otherwise usage is measured:
//! writes through Airlink are refused at the limit, and a running server that stays above it is stopped.

use crate::config::Config;
use std::path::Path;
use std::process::Command;

#[derive(Debug, Clone, PartialEq)]
pub enum Quota {
    Project { mount: String },
    Scan,
}
impl Quota {
    pub fn detect(cfg: &Config) -> Self {
        Self::of(cfg, &cfg.data_dir)
    }
    /// Every disk can be different.
    pub fn of(cfg: &Config, dir: &Path) -> Self {
        if cfg.limits.quota == "scan" {
            return Self::Scan;
        }
        let Ok(dir) = dir.canonicalize() else { return Self::Scan };
        let Ok(mounts) = std::fs::read_to_string("/proc/self/mounts") else { return Self::Scan };
        let best = mounts
            .lines()
            .filter_map(|l| {
                let f: Vec<_> = l.split(' ').collect();
                (f.len() > 3 && dir.starts_with(f[1]))
                    .then(|| (f[1].to_owned(), f[2].to_owned(), f[3].to_owned()))
            })
            .max_by_key(|m| m.0.len());
        match best {
            Some((mount, fs, opts))
                if ["ext4", "xfs"].contains(&&*fs)
                    && opts.split(',').any(|o| o == "prjquota" || o == "pquota")
                    && Command::new("setquota").arg("-V").output().is_ok() =>
            {
                Self::Project { mount }
            }
            _ => Self::Scan,
        }
    }
    pub fn name(&self) -> &'static str {
        if matches!(self, Self::Scan) { "scan" } else { "project" }
    }
    /// Sets the limit for a server folder. The slot doubles as project id.
    pub fn set(&self, dir: &Path, slot: u32, bytes: u64) -> Result<(), String> {
        let Self::Project { mount } = self else { return Ok(()) };
        let id = (1_000_000 + slot).to_string();
        let kb = bytes.div_ceil(1024).to_string();
        let path = dir.to_str().ok_or("the folder name is not valid")?;
        // The folder itself is marked last. Once it is, everything in it is as well, because new files inherit it.
        if run("lsattr", &["-pd", path])?.split_whitespace().next() != Some(&id) {
            // Only folders can pass the project on. `-execdir` keeps swapped folders from leading outside.
            #[rustfmt::skip]
            run("find", &[
                path, "-xdev", "-mindepth", "1",
                "(", "-type", "d", "-execdir", "chattr", "+P", "-p", &id, "{}", "+", ")", "-o",
                "(", "-type", "f", "-execdir", "chattr", "-p", &id, "{}", "+", ")",
            ])?;
            run("chattr", &["+P", "-p", &id, path])?;
        }
        run("setquota", &["-P", &id, "0", &kb, "0", "0", mount]).map(drop)
    }
}
fn run(cmd: &str, args: &[&str]) -> Result<String, String> {
    let o = Command::new(cmd).args(args).output().map_err(|e| format!("{cmd}: {e}"))?;
    if !o.status.success() {
        return Err(format!("{cmd}: {}", String::from_utf8_lossy(&o.stderr).trim()));
    }
    Ok(String::from_utf8_lossy(&o.stdout).into_owned())
}

#[cfg(test)]
mod tests {
    use super::*;
    /// Needs root and a file system with project quotas: AIRLINK_QUOTA_DIR=/mnt/quota cargo test quota -- --ignored
    #[test]
    #[ignore = "needs AIRLINK_QUOTA_DIR"]
    fn the_file_system_enforces_limits() {
        let base = std::path::PathBuf::from(std::env::var("AIRLINK_QUOTA_DIR").expect("AIRLINK_QUOTA_DIR"));
        let cfg: Config = toml::from_str(&format!(
            "data_dir = {base:?}\n[panel]\nurl = \"http://localhost\"\nnode_id = \"\"\npanel_id = \"\""
        ))
        .unwrap();
        let q = Quota::detect(&cfg);
        assert_eq!(q.name(), "project");
        let (a, b) = (base.join("a"), base.join("b"));
        for d in [&a, &b] {
            std::fs::create_dir_all(d).unwrap();
        }
        q.set(&a, 1, 5 << 20).unwrap();
        q.set(&b, 2, 0).unwrap();
        // Root may exceed quotas, so the files are written by a normal user, like in a container.
        let fill = |d: &Path| {
            use std::os::unix::{fs::chown, process::CommandExt};
            chown(d, Some(65534), Some(65534)).unwrap();
            let write = |i: &i32| {
                Command::new("dd")
                    .args(["if=/dev/zero", "bs=1M", "count=1"])
                    .arg(format!("of={}", d.join(i.to_string()).display()))
                    .uid(65534)
                    .gid(65534)
                    .output()
                    .unwrap()
                    .status
                    .success()
            };
            (0..20).take_while(write).count()
        };
        let n = fill(&a);
        assert!((4..=5).contains(&n), "{n} MiB fit into a limit of 5 MiB");
        assert_eq!(fill(&b), 20, "0 means no limit");
        q.set(&a, 1, 20 << 20).unwrap();
        assert!(fill(&a) >= 18, "a raised limit applies at once");
        // A server that had files before it got a limit, for example after quotas were switched on.
        let c = base.join("c");
        std::fs::create_dir_all(c.join("world")).unwrap();
        std::fs::write(c.join("world/old"), vec![7; 3 << 20]).unwrap();
        std::os::unix::fs::symlink("/etc/passwd", c.join("link")).unwrap();
        q.set(&c, 3, 5 << 20).unwrap();
        let n = fill(&c.join("world"));
        assert!((1..=2).contains(&n), "{n} MiB fit next to 3 MiB in a limit of 5 MiB");
    }
}
