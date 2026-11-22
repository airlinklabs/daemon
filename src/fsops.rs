//! Sandboxed filesystem helpers.
//!
//! Replaces the two native Node addons (`secure_open.cc`, `rename_at.cc`) with
//! portable logic: every path is resolved component-by-component, symlinks are
//! refused, and on unix the optional leaf open uses `O_NOFOLLOW` so the final
//! path component cannot be swapped between the check and the open.

use std::fs;
use std::path::{Component, Path, PathBuf};

use crate::error::{ApiError, ApiResult};

pub const MAX_LIST_ENTRIES: usize = 256;

pub fn validate_container_id(id: &str) -> bool {
    if id.is_empty() || id.len() > 64 {
        return false;
    }
    id.chars()
        .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-')
}

pub fn require_container_id(id: &str) -> ApiResult<()> {
    if validate_container_id(id) {
        Ok(())
    } else {
        Err(ApiError::bad("Invalid container ID format."))
    }
}

/// Create the daemon's data directories and seed the file-category map from
/// the tables that shipped with the Node daemon.
pub fn ensure_dirs(cfg: &crate::config::Config) -> Result<(), String> {
    for path in [
        cfg.data_dir.clone(),
        cfg.volumes_dir(),
        cfg.backups_dir(),
        cfg.storage_dir(),
        cfg.logs_dir(),
        cfg.storage_dir().join("alc").join("files"),
    ] {
        std::fs::create_dir_all(&path)
            .map_err(|e| format!("failed to create {}: {e}", path.display()))?;
    }

    let specifier = cfg.storage_dir().join("fileSpecifier.json");
    if !specifier.exists() {
        let default = serde_json::json!({
            "Web Development": ["html", "css", "js", "ts", "jsx", "vue", "scss", "php"],
            "Documents": ["pdf", "docx", "txt", "xlsx", "pptx", "md", "odt"],
            "Images": ["jpg", "png", "gif", "bmp", "svg", "tiff", "webp"],
            "Videos": ["mp4", "mkv", "avi", "mov", "wmv", "flv", "webm"],
            "Audio": ["mp3", "wav", "aac", "flac", "ogg", "m4a"],
            "Archives": ["zip", "rar", "7z", "tar", "gz", "bz2"],
            "Code": ["c", "cpp", "java", "py", "rb", "go", "rs", "cs", "sh", "bat"],
            "System Files": ["dll", "exe", "sys", "so", "bin", "deb", "rpm"],
            "Configuration Files": ["json", "yaml", "xml", "ini", "env", "conf", "properties"],
            "Database Files": ["db", "sqlite", "sql", "csv"]
        });
        let data = serde_json::to_vec_pretty(&default).unwrap_or_default();
        let _ = write_file_atomic(&specifier, &data);
    }

    let meta = cfg.storage_dir().join("config.json");
    if !meta.exists() {
        let default = serde_json::json!({
            "meta": { "version": env!("CARGO_PKG_VERSION"), "codename": "Glazzer Fridge" }
        });
        let data = serde_json::to_vec_pretty(&default).unwrap_or_default();
        let _ = write_file_atomic(&meta, &data);
    }

    Ok(())
}

pub fn validate_file_name(name: &str) -> bool {
    if name.is_empty() || name.len() > 255 {
        return false;
    }
    if name.contains("..") || name.contains('/') || name.contains('\\') {
        return false;
    }
    let reserved = ["CON", "PRN", "AUX", "NUL"];
    let upper = name.to_ascii_uppercase();
    if reserved.contains(&upper.as_str()) {
        return false;
    }
    if (upper.starts_with("COM") || upper.starts_with("LPT"))
        && upper.len() == 4
        && upper.as_bytes()[3].is_ascii_digit()
    {
        return false;
    }
    !name
        .chars()
        .any(|c| matches!(c, '<' | '>' | ':' | '"' | '|' | '?' | '*'))
}

/// Split a daemon-relative path into safe components.
///
/// Accepts both `/` and `\` separators (the panel sends POSIX-style paths even
/// on Windows nodes) and rejects traversal, drive letters and NTFS streams.
pub fn safe_components(relative: &str) -> ApiResult<Vec<String>> {
    let trimmed = relative.trim_start_matches(['/', '\\']);
    let mut out = Vec::new();
    for raw in trimmed.split(['/', '\\']) {
        if raw.is_empty() || raw == "." {
            continue;
        }
        if raw == ".." {
            return Err(ApiError::bad(
                "Invalid path: Directory traversal is not allowed.",
            ));
        }
        if raw.contains(':') {
            return Err(ApiError::bad(
                "Invalid path: drive letters and stream names are not allowed.",
            ));
        }
        if raw.len() > 255 {
            return Err(ApiError::bad("Invalid path: component too long."));
        }
        out.push(raw.to_string());
    }
    Ok(out)
}

/// Resolve `relative` inside the container volume `id`, refusing symlinks.
pub fn resolve_in_volume(
    data_dir: &Path,
    id: &str,
    relative: &str,
    must_exist: bool,
) -> ApiResult<PathBuf> {
    require_container_id(id)?;
    let root = data_dir.join("volumes").join(id);
    resolve_in_base(&root, relative, must_exist)
}

/// Windows `fs::canonicalize` returns verbatim (`\\?\C:\...`) paths. Strip the
/// prefix so canonical and synthetically built paths compare correctly.
pub fn normalize_path(path: &Path) -> PathBuf {
    let text = path.to_string_lossy().to_string();
    if let Some(rest) = text.strip_prefix(r"\\?\") {
        // `\\?\UNC\server\share` maps back to `\\server\share`.
        if let Some(unc) = rest.strip_prefix("UNC\\") {
            return PathBuf::from(format!(r"\\{unc}"));
        }
        return PathBuf::from(rest);
    }
    if let Some(rest) = text.strip_prefix("//?/") {
        return PathBuf::from(rest);
    }
    path.to_path_buf()
}

fn canonical(path: &Path) -> PathBuf {
    normalize_path(&fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf()))
}

pub fn resolve_in_base(base: &Path, relative: &str, must_exist: bool) -> ApiResult<PathBuf> {
    let components = safe_components(relative)?;

    if !base.exists() {
        if must_exist {
            return Err(ApiError::not_found("Volume directory does not exist."));
        }
        fs::create_dir_all(base)?;
    }

    let root = canonical(base);
    let mut current = root.clone();

    for (index, component) in components.iter().enumerate() {
        current.push(component);
        let is_last = index + 1 == components.len();

        match fs::symlink_metadata(&current) {
            Ok(meta) => {
                if meta.file_type().is_symlink() {
                    return Err(ApiError::bad(format!(
                        "Invalid path: Symlinks are not allowed ({}).",
                        current.display()
                    )));
                }
                if !is_last && !meta.is_dir() {
                    return Err(ApiError::bad("Invalid path: not a directory."));
                }
            }
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
                if must_exist {
                    return Err(ApiError::not_found(format!(
                        "Path not found: {}",
                        current.display()
                    )));
                }
            }
            Err(err) => return Err(ApiError::from(err)),
        }
    }

    if current.exists() {
        let resolved = canonical(&current);
        if !resolved.starts_with(&root) {
            return Err(ApiError::bad("Invalid path: escapes base directory"));
        }
        return Ok(resolved);
    }

    if !current.starts_with(&root) {
        return Err(ApiError::bad("Invalid path: escapes base directory"));
    }

    let _ = Component::RootDir; // keep the import meaningful across cfgs
    Ok(current)
}

/// Open a file for reading without following a symlink at the leaf (unix).
pub fn open_read(path: &Path, portable: bool) -> std::io::Result<fs::File> {
    let mut options = fs::OpenOptions::new();
    options.read(true);
    #[cfg(unix)]
    {
        if !portable {
            use std::os::unix::fs::OpenOptionsExt;
            options.custom_flags(libc::O_NOFOLLOW);
        }
    }
    let _ = portable;
    options.open(path)
}

/// Recursive directory size, skipping `node_modules` and symlinks, like the
/// Node implementation but iterative (no deep recursion on huge trees).
pub fn directory_size(root: &Path, max_depth: usize) -> u64 {
    let mut total: u64 = 0;
    let walker = walkdir::WalkDir::new(root)
        .max_depth(max_depth)
        .follow_links(false)
        .into_iter()
        .filter_entry(|e| e.file_name() != "node_modules");

    for entry in walker.flatten() {
        if entry.depth() == 0 {
            continue;
        }
        let Ok(meta) = entry.metadata() else { continue };
        if meta.file_type().is_symlink() {
            continue;
        }
        if meta.is_file() {
            total += meta.len();
        }
    }
    total
}

#[derive(serde::Serialize)]
pub struct Entry {
    pub name: String,
    #[serde(rename = "type")]
    pub kind: String,
    pub extension: Option<String>,
    pub category: Option<String>,
    pub size: u64,
}

/// Load the extension -> category map once; the Node daemon re-read the JSON
/// file for *every* directory entry, which dominated listing latency.
pub fn load_category_map(storage_dir: &Path) -> std::collections::HashMap<String, String> {
    let mut map = std::collections::HashMap::new();
    let path = storage_dir.join("fileSpecifier.json");
    let Ok(raw) = fs::read_to_string(&path) else {
        return map;
    };
    let Ok(value) = serde_json::from_str::<serde_json::Value>(&raw) else {
        return map;
    };
    if let Some(obj) = value.as_object() {
        for (category, extensions) in obj {
            if let Some(list) = extensions.as_array() {
                for ext in list.iter().filter_map(|v| v.as_str()) {
                    map.entry(ext.to_string())
                        .or_insert_with(|| category.clone());
                }
            }
        }
    }
    map
}

pub fn write_file_atomic(path: &Path, data: &[u8]) -> std::io::Result<()> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    let tmp = path.with_extension(format!(
        "{}.tmp",
        path.extension().and_then(|e| e.to_str()).unwrap_or("")
    ));
    fs::write(&tmp, data)?;
    match fs::rename(&tmp, path) {
        Ok(()) => Ok(()),
        Err(err) => {
            let _ = fs::remove_file(&tmp);
            Err(err)
        }
    }
}
