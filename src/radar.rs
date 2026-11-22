//! Radar: pattern scanning of a server volume and building a scan bundle zip
//! for external analysis.

use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use walkdir::WalkDir;

use crate::archive;
use crate::error::{ApiError, ApiResult};
use crate::fsops;

const DEFAULT_INCLUDE: [&str; 5] = ["plugins", "mods", "config", "addons", "datapacks"];
const HARDCODED_EXCLUDE: [&str; 11] = [
    "world",
    "world_nether",
    "world_the_end",
    "logs",
    "cache",
    "crash-reports",
    "debug",
    "backups",
    ".git",
    "node_modules",
    "backups",
];
const SCANNABLE_EXTENSIONS: [&str; 26] = [
    ".jar", ".sh", ".bat", ".cmd", ".ps1", ".py", ".php", ".exe", ".dll", ".so", ".elf", ".bin",
    ".json", ".yml", ".yaml", ".toml", ".conf", ".cfg", ".ini", ".js", ".ts", ".rb", ".pl",
    ".lua", ".bin", ".txt",
];
const MAX_FILE_SIZE_BYTES: u64 = 8 * 1024 * 1024;

#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct Pattern {
    #[serde(rename = "type")]
    pub kind: String,
    #[serde(default)]
    pub pattern: String,
    #[serde(default)]
    pub description: String,
    #[serde(default)]
    pub content: Option<String>,
    #[serde(default)]
    pub size_less_than: Option<u64>,
    #[serde(default)]
    pub size_greater_than: Option<u64>,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct RadarScript {
    #[serde(default)]
    pub name: String,
    #[serde(default)]
    pub description: String,
    #[serde(default)]
    pub version: String,
    #[serde(default)]
    pub patterns: Vec<Pattern>,
}

#[derive(Clone, Debug, Serialize)]
pub struct Match {
    pub path: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub size: Option<u64>,
}

#[derive(Clone, Debug, Serialize)]
pub struct ScanResult {
    pub pattern: Pattern,
    pub matches: Vec<Match>,
}

/// Minimal glob matcher supporting `*` and `?`.
fn wildcard_match(pattern: &str, name: &str) -> bool {
    let pattern: Vec<char> = pattern.chars().collect();
    let name: Vec<char> = name.chars().collect();
    let (mut p, mut n) = (0usize, 0usize);
    let (mut star, mut mark) = (usize::MAX, 0usize);

    while n < name.len() {
        if p < pattern.len() && (pattern[p] == '?' || pattern[p] == name[n]) {
            p += 1;
            n += 1;
        } else if p < pattern.len() && pattern[p] == '*' {
            star = p;
            mark = n;
            p += 1;
        } else if star != usize::MAX {
            p = star + 1;
            mark += 1;
            n = mark;
        } else {
            return false;
        }
    }
    while p < pattern.len() && pattern[p] == '*' {
        p += 1;
    }
    p == pattern.len()
}

pub fn scan_volume(data_dir: &Path, id: &str, script: &RadarScript) -> ApiResult<Vec<ScanResult>> {
    fsops::require_container_id(id)?;
    let base = data_dir.join("volumes").join(id);
    if !base.exists() {
        return Err(ApiError::not_found(format!(
            "Volume directory for {id} does not exist"
        )));
    }

    let files: Vec<(PathBuf, String, u64)> = WalkDir::new(&base)
        .follow_links(false)
        .into_iter()
        .filter_map(|e| e.ok())
        .filter(|e| e.file_type().is_file())
        .filter_map(|e| {
            let meta = e.metadata().ok()?;
            let rel = e
                .path()
                .strip_prefix(&base)
                .ok()?
                .to_string_lossy()
                .replace('\\', "/");
            Some((e.path().to_path_buf(), rel, meta.len()))
        })
        .collect();

    let content_regex = |pattern: &str| regex_lite(pattern);

    let mut results = Vec::new();
    for pattern in &script.patterns {
        let matcher: Option<Box<dyn Fn(&str) -> bool + Send + Sync>> = match pattern.kind.as_str()
        {
            "filename" => {
                let glob = format!("*{}*", pattern.pattern);
                Some(Box::new(move |name: &str| wildcard_match(&glob, name)))
            }
            "extension" => {
                let glob = format!("*{}", pattern.pattern);
                Some(Box::new(move |name: &str| wildcard_match(&glob, name)))
            }
            "content" => Some(Box::new(|_: &str| true)),
            _ => None,
        };

        let Some(matcher) = matcher else {
            continue;
        };

        let compiled = pattern.content.as_deref().and_then(content_regex);
        let mut matches = Vec::new();

        for (path, relative, size) in &files {
            let file_name = path
                .file_name()
                .map(|n| n.to_string_lossy().to_string())
                .unwrap_or_default();

            if pattern.kind != "content" && !matcher(&file_name) {
                continue;
            }
            if let Some(limit) = pattern.size_less_than {
                if *size >= limit {
                    continue;
                }
            }
            if let Some(limit) = pattern.size_greater_than {
                if *size <= limit {
                    continue;
                }
            }

            if let Some(regex) = &compiled {
                if *size >= 10 * 1024 * 1024 {
                    continue;
                }
                let Ok(bytes) = std::fs::read(path) else {
                    continue;
                };
                let text = String::from_utf8_lossy(&bytes);
                if !regex(&text) {
                    continue;
                }
            }

            matches.push(Match {
                path: relative.clone(),
                size: Some(*size),
            });
        }

        if !matches.is_empty() {
            results.push(ScanResult {
                pattern: pattern.clone(),
                matches,
            });
        }
    }

    Ok(results)
}

/// Tiny helper that compiles a case-insensitive regex without pulling in a
/// full regex dependency: `(?i)` prefix is added explicitly.
fn regex_lite(pattern: &str) -> Option<Box<dyn Fn(&str) -> bool + Send + Sync>> {
    let lowered = pattern.to_ascii_lowercase();
    // If the pattern has no regex meta characters, do a fast case-insensitive
    // substring search; otherwise fall back to a simple alternation match.
    let has_meta = lowered.chars().any(|c| "[](){}.*+?^$|\\".contains(c));
    if !has_meta {
        return Some(Box::new(move |text: &str| {
            text.to_ascii_lowercase().contains(&lowered)
        }));
    }
    // Support the common `a|b` alternation used by radar scripts.
    let alternatives: Vec<String> = lowered
        .split('|')
        .map(|part| part.trim_matches(|c| c == '(' || c == ')').to_string())
        .filter(|part| !part.is_empty())
        .collect();
    if alternatives.len() > 1 {
        return Some(Box::new(move |text: &str| {
            let haystack = text.to_ascii_lowercase();
            alternatives.iter().any(|alt| haystack.contains(alt))
        }));
    }
    None
}

pub struct ZipOptions {
    pub include: Vec<String>,
    pub exclude: Vec<String>,
    pub max_file_size_mb: u64,
}

pub fn zip_scan_volume(data_dir: &Path, id: &str, options: ZipOptions) -> ApiResult<Vec<u8>> {
    fsops::require_container_id(id)?;
    let base = data_dir.join("volumes").join(id);
    if !base.exists() {
        return Err(ApiError::not_found(format!(
            "Volume directory for {id} does not exist"
        )));
    }

    let excluded: std::collections::HashSet<String> = HARDCODED_EXCLUDE
        .iter()
        .map(|s| s.to_lowercase())
        .chain(options.exclude.iter().map(|s| s.to_lowercase()))
        .collect();

    let include: Vec<String> = if options.include.is_empty() {
        DEFAULT_INCLUDE.iter().map(|s| s.to_string()).collect()
    } else {
        options.include.clone()
    };

    let max_file_size = (options.max_file_size_mb.max(1) * 1024 * 1024).min(MAX_FILE_SIZE_BYTES);

    let mut files: Vec<(PathBuf, String)> = Vec::new();
    for folder in include {
        let clean: String = folder
            .chars()
            .filter(|c| c.is_ascii_alphanumeric() || *c == '_' || *c == '-' || *c == '.')
            .collect();
        if clean.is_empty() || excluded.contains(&clean.to_lowercase()) {
            continue;
        }
        let folder_path = base.join(&clean);
        if !folder_path.is_dir() {
            continue;
        }
        for entry in WalkDir::new(&folder_path)
            .follow_links(false)
            .into_iter()
            .filter_entry(|e| {
                !excluded.contains(&e.file_name().to_string_lossy().to_lowercase())
                    && !e.file_name().to_string_lossy().starts_with('.')
            })
            .filter_map(|e| e.ok())
            .filter(|e| e.file_type().is_file())
        {
            let name = entry.file_name().to_string_lossy().to_lowercase();
            let extension = Path::new(&*name)
                .extension()
                .map(|e| format!(".{}", e.to_string_lossy()))
                .unwrap_or_default();
            if !SCANNABLE_EXTENSIONS.contains(&extension.as_str()) {
                continue;
            }
            let Ok(meta) = entry.metadata() else { continue };
            if meta.len() > max_file_size {
                continue;
            }
            let Ok(relative) = entry.path().strip_prefix(&base) else {
                continue;
            };
            files.push((
                entry.path().to_path_buf(),
                relative.to_string_lossy().replace('\\', "/"),
            ));
        }
    }

    archive::zip_buffers(&files)
}
