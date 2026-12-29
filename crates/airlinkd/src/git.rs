//! Deploys a Git repository. `git` runs in its own short-lived container; only the result is copied in.

use crate::files;
use crate::jobs::{Ctx, Done, Fail};
use airlink_fs::{Kind, Root};
use airlink_proto::GitDeployJob;
use serde_json::json;
use sha2::{Digest, Sha256};
use std::collections::BTreeMap;
use std::io::{Read, Write};
use std::sync::Arc;

const IMAGE: &str = "docker.io/alpine/git:latest";
const SCRIPT: &str = r#"set -e
export HOME=/tmp GIT_TERMINAL_PROMPT=0 GIT_CONFIG_NOSYSTEM=1
git config --global safe.directory '*'
git config --global credential.helper '!f() { echo "username=$GIT_USERNAME"; echo "password=$GIT_SECRET"; }; f'
git config --global protocol.allow never
git config --global protocol.https.allow always
case "$GIT_URL" in https://*) ;; *)
  git config --global protocol.ssh.allow always
  umask 077; mkdir -p /tmp/ssh; printf '%s\n' "$GIT_SECRET" > /tmp/ssh/key; touch /mnt/server/hosts
  export GIT_SSH_COMMAND='ssh -F /dev/null -i /tmp/ssh/key -o IdentitiesOnly=yes -o BatchMode=yes -o StrictHostKeyChecking=accept-new -o UserKnownHostsFile=/mnt/server/hosts -o ConnectTimeout=20' ;;
esac
rm -rf /mnt/server/repo; mkdir /mnt/server/repo; cd /mnt/server/repo
git init -q .
git remote add origin "$GIT_URL"
git fetch -q --depth 1 origin -- "${GIT_REF:-HEAD}"
git -c advice.detachedHead=false checkout -q FETCH_HEAD
git submodule update -q --init --recursive --depth 1
git log -1 --format='%H%n%an%n%s' > /mnt/server/info
"#;

pub async fn deploy(c: Arc<Ctx>, j: GitDeployJob) -> Done {
    let ssh = !j.url.starts_with("https://");
    if j.url.starts_with('-') || j.url.contains(char::is_whitespace) || ssh && !is_ssh(&j.url) {
        return Err(Fail::new("invalid_url", "Use an https:// or SSH address."));
    }
    for r in [&j.branch, &j.commit] {
        if r.starts_with('-')
            || r.contains(|c: char| c.is_whitespace() || c.is_control() || ":^~?*[\\".contains(c))
        {
            return Err(Fail::new("invalid_branch", "This is not a valid branch or commit."));
        }
    }
    let _busy = c.server.reserve("deploy")?;
    let tmp = c.server.dir.join("git");
    let _ = std::fs::remove_dir_all(&tmp);
    std::fs::create_dir_all(&tmp)?;
    let gone = scopeguard(tmp.clone());
    // The key of an SSH host is trusted when it is seen first. If it changes later, git refuses to connect.
    let hosts = c.server.dir.join("git-hosts");
    if ssh && hosts.exists() {
        std::fs::copy(&hosts, tmp.join("hosts"))?;
    }
    let env = vec![
        format!("GIT_URL={}", j.url),
        format!("GIT_USERNAME={}", if j.username.is_empty() { "git" } else { &j.username }),
        format!("GIT_SECRET={}", j.secret),
        format!("GIT_REF={}", if j.commit.is_empty() { &j.branch } else { &j.commit }),
    ];
    c.phase("downloading");
    let code = crate::jobs::once(
        &c,
        crate::jobs::Once { image: IMAGE, entrypoint: "sh", script: SCRIPT, env, files: &tmp, echo: false },
    )
    .await?;
    if code != 0 {
        return Err(Fail::new(
            "git_failed",
            "Git could not download the repository. Check the address, branch and access token.",
        ));
    }
    if ssh {
        let known = Root::open(&tmp, 0, 0)?.read_limited("hosts", 100_000)?;
        std::fs::write(&hosts, known)?;
    }
    let r = c
        .clone()
        .blocking(move |c| copy(c, &j, &Root::open(&tmp, c.server.files.uid(), c.server.files.gid())?))
        .await;
    drop(gone);
    c.server.measure(&c.app).await;
    r
}
/// `git@host:path` or `ssh://user@host:port/path`. A host that starts with a dash would become an option of ssh.
fn is_ssh(url: &str) -> bool {
    let rest = url.strip_prefix("ssh://").unwrap_or(url);
    let Some((user, rest)) = rest.split_once('@') else { return false };
    let host = rest.split(['/', ':']).next().unwrap_or("");
    let plain = |s: &str| {
        !s.is_empty()
            && !s.starts_with('-')
            && s.chars().all(|c| c.is_ascii_alphanumeric() || "._-".contains(c))
    };
    plain(user) && plain(host) && (url.starts_with("ssh://") || rest[host.len()..].starts_with(':'))
}
struct Gone(std::path::PathBuf);
fn scopeguard(p: std::path::PathBuf) -> Gone {
    Gone(p)
}
impl Drop for Gone {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn hash(r: &Root, p: &str) -> std::io::Result<String> {
    let mut f = r.read(p)?;
    let mut h = Sha256::new();
    let mut b = vec![0; 64 << 10];
    loop {
        let n = f.read(&mut b)?;
        if n == 0 {
            return Ok(hex::encode(h.finalize()));
        }
        h.update(&b[..n]);
    }
}
fn copy(c: &Ctx, j: &GitDeployJob, src: &Root) -> std::io::Result<serde_json::Value> {
    let s = &c.server;
    let info = String::from_utf8_lossy(&src.read_limited("info", 10_000)?).into_owned();
    let mut info = info.lines();
    let base = files::join("repo", &j.subfolder);
    let ignore = crate::backup::globs(&j.ignore);
    // What the last deploy wrote. Files changed on the server since then are recognized by their hash.
    let state = s.dir.join(format!(
        "deploy-{}.json",
        &hex::encode(Sha256::digest(j.target.trim_matches('/').as_bytes()))[..16]
    ));
    let before: BTreeMap<String, String> =
        std::fs::read(&state).ok().and_then(|b| serde_json::from_slice(&b).ok()).unwrap_or_default();
    let mut now = BTreeMap::new();
    let (mut written, mut kept, mut removed) = (0u32, Vec::new(), 0u32);
    c.phase("copying");
    let mut list = Vec::new();
    src.walk(&base, &*c.cancel, &mut |p, e| {
        let rel = p[base.len()..].trim_start_matches('/').to_owned();
        if rel == ".git" || rel.starts_with(".git/") || ignore.as_ref().is_some_and(|g| g.is_match(&rel)) {
            return Ok(false);
        }
        if e.kind != Kind::Dir {
            list.push((p.to_owned(), rel, e.clone()));
        }
        Ok(true)
    })?;
    c.progress(0, list.len() as u64, "items");
    for (from, rel, e) in list {
        c.add(1);
        let to = files::join(&j.target, &rel);
        if s.denied(&to) || e.kind != Kind::File {
            continue;
        }
        let new = hash(src, &from)?;
        let cur = hash(&s.files, &to).ok();
        if cur.as_ref() == Some(&new) {
            now.insert(rel, new);
            continue;
        }
        // `keep` protects files that were edited on the server or were never part of a deploy.
        if j.conflict == "keep" && cur.is_some() && cur.as_ref() != before.get(&rel) {
            if let Some(b) = before.get(&rel) {
                now.insert(rel.clone(), b.clone());
            }
            kept.push(rel);
            continue;
        }
        files::room(s, e.size)?;
        if let Some((d, _)) = to.rsplit_once('/') {
            s.files.mkdirs(d)?;
        }
        let mut out = s.files.create(&to)?;
        std::io::copy(&mut src.read(&from)?, out.file())?;
        out.file().flush()?;
        out.mode = if e.mode & 0o100 != 0 { 0o755 } else { 0o644 };
        out.commit(true)?;
        files::used(s, e.size);
        written += 1;
        now.insert(rel, new);
    }
    for (rel, h) in &before {
        if now.contains_key(rel) || kept.contains(rel) {
            continue;
        }
        let p = files::join(&j.target, rel);
        if hash(&s.files, &p).is_ok_and(|x| x == *h) {
            files::delete(&c.app, s, &p, false, "", &*c.cancel, &mut || {})?;
            removed += 1;
        }
    }
    std::fs::write(&state, serde_json::to_vec(&now)?)?;
    kept.truncate(100);
    Ok(
        json!({ "commit": info.next(), "author": info.next(), "message": info.next(), "written": written, "removed": removed, "kept": kept }),
    )
}

#[cfg(test)]
mod tests {
    #[test]
    fn ssh_addresses() {
        for u in ["git@github.com:a/b.git", "ssh://git@host.example:2222/a/b", "me@10.0.0.1:x"] {
            assert!(super::is_ssh(u), "{u}");
        }
        for u in [
            "file:///etc",
            "/etc",
            "ext::sh -c x",
            "git@-oProxyCommand=x:a",
            "-x@host:a",
            "git@host",
            "http://a@b:c",
        ] {
            assert!(!super::is_ssh(u), "{u}");
        }
    }
}
