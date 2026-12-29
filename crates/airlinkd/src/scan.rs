//! Looks for known signs of miners, stealers and backdoors. The rules come from the panel, so they can be
//! updated without a new daemon. A match is a hint for a person, never a reason to delete something.

use crate::jobs::{Ctx, Done, Fail};
use aho_corasick::AhoCorasick;
use airlink_fs::Kind;
use airlink_proto::ScanJob;
use serde::Deserialize;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::collections::{HashMap, HashSet};
use std::io::{Read, Seek};
use std::sync::Arc;

#[derive(Deserialize)]
struct Rule {
    id: String,
    severity: String,
    #[serde(default)]
    any: Vec<String>,
    #[serde(default)]
    all: Vec<String>,
    #[serde(default)]
    name: Vec<String>,
    #[serde(default)]
    sha256: Vec<String>,
    #[serde(default)]
    ext: Vec<String>,
}
pub struct Rules {
    rules: Vec<Rule>,
    ac: AhoCorasick,
    owner: Vec<(usize, bool)>,
    names: Vec<(usize, regex::Regex)>,
}
const MAX: u64 = 128 << 20;
/// Archives inside archives are opened up to this depth and this much unpacked data.
const DEPTH: u8 = 3;
const UNPACKED: u64 = 512 << 20;

impl Rules {
    pub fn parse(text: &str) -> anyhow::Result<Self> {
        let rules: Vec<Rule> = serde_json::from_str(text)?;
        let (mut pats, mut owner, mut names) = (Vec::new(), Vec::new(), Vec::new());
        for (i, r) in rules.iter().enumerate() {
            for (l, all) in [(&r.any, false), (&r.all, true)] {
                for p in l {
                    pats.push(p.clone());
                    owner.push((i, all));
                }
            }
            for n in &r.name {
                names.push((i, regex::RegexBuilder::new(n).case_insensitive(true).build()?));
            }
        }
        Ok(Self {
            ac: AhoCorasick::builder().ascii_case_insensitive(true).build(&pats)?,
            owner,
            names,
            rules,
        })
    }
    fn data(&self, path: &str, b: &[u8]) -> Vec<(usize, String)> {
        let mut any: HashMap<usize, String> = HashMap::new();
        let mut all: HashMap<usize, HashSet<usize>> = HashMap::new();
        for m in self.ac.find_overlapping_iter(b) {
            let p = m.pattern().as_usize();
            let (r, need) = self.owner[p];
            if need {
                all.entry(r).or_default().insert(p);
            } else {
                any.entry(r).or_insert_with(|| String::from_utf8_lossy(&b[m.start()..m.end()]).into_owned());
            }
        }
        let ext = path.rsplit_once('.').map_or(String::new(), |e| e.1.to_lowercase());
        (0..self.rules.len())
            .filter_map(|i| {
                let r = &self.rules[i];
                if r.any.is_empty() && r.all.is_empty() || !r.ext.is_empty() && !r.ext.contains(&ext) {
                    return None;
                }
                if !r.any.is_empty() && !any.contains_key(&i)
                    || !r.all.is_empty() && all.get(&i).map_or(0, HashSet::len) < r.all.len()
                {
                    return None;
                }
                Some((i, any.remove(&i).unwrap_or_else(|| r.all[0].clone())))
            })
            .collect()
    }
    /// Findings as (rule, matched text, place inside an archive).
    pub fn check(&self, path: &str, b: &[u8], depth: u8, left: &mut u64) -> Vec<(usize, String, String)> {
        let mut out: Vec<_> = self.data(path, b).into_iter().map(|(r, m)| (r, m, String::new())).collect();
        for (i, n) in &self.names {
            if n.is_match(path) {
                out.push((*i, path.rsplit('/').next().unwrap_or(path).to_owned(), String::new()));
            }
        }
        if depth < DEPTH
            && b.starts_with(b"PK\x03\x04")
            && let Ok(mut z) = zip::ZipArchive::new(std::io::Cursor::new(b))
        {
            for i in 0..z.len().min(100_000) {
                let Ok(e) = z.by_index(i) else { continue };
                let Ok(name) = e.name().map(|n| n.into_owned()) else { continue };
                if e.is_dir() || [".png", ".ogg", ".json", ".txt", ".md"].iter().any(|x| name.ends_with(x)) {
                    continue;
                }
                let mut d = Vec::new();
                if e.take((*left).min(32 << 20)).read_to_end(&mut d).is_err() {
                    continue;
                }
                *left = left.saturating_sub(d.len() as u64);
                for (r, m, inner) in self.check(&name, &d, depth + 1, left) {
                    out.push((r, m, if inner.is_empty() { name.clone() } else { format!("{name}!{inner}") }));
                }
                if *left == 0 {
                    break;
                }
            }
        }
        out
    }
}
pub async fn run(c: Arc<Ctx>, j: ScanJob) -> Done {
    let rules = Rules::parse(&j.rules).map_err(|e| Fail::new("invalid_rules", e.to_string()))?;
    let ignore: HashSet<String> = j.ignore_hashes.into_iter().collect();
    c.clone().blocking(move |c| {
        let f = &c.server.files;
        c.phase("scanning");
        let (total, _) = f.usage("/", &*c.cancel)?;
        c.progress(0, total, "bytes");
        let (mut seen, mut out) = (0u64, Vec::<Value>::new());
        f.walk("", &*c.cancel, &mut |p, e| {
            if e.kind != Kind::File { return Ok(true); }
            c.add(e.size);
            // Worlds and media are large and cannot run, so a quick scan leaves them out.
            if !j.deep && [".mca", ".mcr", ".dat", ".dat_old", ".nbt", ".png", ".ogg", ".gz", ".log"].iter().any(|x| p.ends_with(x)) { return Ok(true); }
            seen += 1;
            let Ok(mut r) = f.read(p) else { return Ok(true) };
            let mut b = Vec::new();
            (&mut r).take(MAX).read_to_end(&mut b)?;
            let mut h = Sha256::new();
            h.update(&b);
            if e.size > MAX { r.stream_position()?; std::io::copy(&mut r, &mut HashWriter(&mut h))?; }
            let sum = hex::encode(h.finalize());
            if ignore.contains(&sum) { return Ok(true); }
            let mut hits = rules.check(p, &b, 0, &mut { UNPACKED });
            for (i, r) in rules.rules.iter().enumerate() { if r.sha256.contains(&sum) { hits.push((i, sum.clone(), String::new())); } }
            let mut once = HashSet::new();
            for (i, m, inner) in hits { if once.insert(i) && out.len() < 1000 { let r = &rules.rules[i]; out.push(json!({ "path": p, "inner": inner, "rule": r.id, "severity": r.severity, "match": m.chars().take(120).collect::<String>(), "sha256": sum, "size": e.size, "modified": e.mtime })); } }
            Ok(true)
        })?;
        Ok(json!({ "files": seen, "findings": out }))
    }).await
}
struct HashWriter<'a>(&'a mut Sha256);
impl std::io::Write for HashWriter<'_> {
    fn write(&mut self, b: &[u8]) -> std::io::Result<usize> {
        self.0.update(b);
        Ok(b.len())
    }
    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;
    #[test]
    fn finds_nested_code_and_leaves_clean_files_alone() {
        let r = Rules::parse(r#"[{"id":"miner","severity":"high","any":["stratum+tcp://"]},{"id":"shell","severity":"high","all":["java/lang/Runtime","/bin/sh"],"ext":["class"]},{"id":"name","severity":"low","name":["(^|/)xmrig"]}]"#).unwrap();
        let zip = |n: &str, d: &[u8]| {
            let mut z = zip::ZipWriter::new(std::io::Cursor::new(Vec::new()));
            z.start_file(n, zip::write::SimpleFileOptions::default()).unwrap();
            z.write_all(d).unwrap();
            z.finish().unwrap().into_inner()
        };
        let jar = zip("lib/inner.jar", &zip("a/B.class", b"..java/lang/Runtime..exec../bin/sh"));
        let hit = r.check("plugins/x.jar", &jar, 0, &mut { UNPACKED });
        assert_eq!((hit.len(), hit[0].2.as_str()), (1, "lib/inner.jar!a/B.class"));
        assert!(r.check("notes.txt", b"java/lang/Runtime /bin/sh", 0, &mut { UNPACKED }).is_empty());
        assert_eq!(r.check("bin/XMRig-6", b"", 0, &mut { UNPACKED }).len(), 1);
        assert_eq!(r.check("c.json", b"STRATUM+tcp://pool", 0, &mut { UNPACKED }).len(), 1);
    }
}
