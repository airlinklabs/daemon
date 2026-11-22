//! Archive handling: backups (tar.gz), zip/unzip and radar scan bundles.
//!
//! Everything that the Node daemon shelled out to (`unzip`, `tar`, `7z`,
//! `WinRAR`, `explorer.exe`) is replaced with pure-Rust implementations so the
//! same binary behaves identically on Linux, macOS and Windows.

use std::fs::{self, File};
use std::io::{Cursor, Read, Write};
use std::path::{Path, PathBuf};

use flate2::read::GzDecoder;
use flate2::write::GzEncoder;
use flate2::Compression;
use walkdir::WalkDir;
use zip::write::SimpleFileOptions;
use zip::{CompressionMethod, ZipArchive, ZipWriter};

use crate::error::{ApiError, ApiResult};

const SKIP_DIRS: [&str; 1] = ["node_modules"];

fn should_skip(entry: &walkdir::DirEntry) -> bool {
    entry.file_name().to_string_lossy() == SKIP_DIRS[0]
}

/// Create a gzipped tarball of `source` at `target`.
pub fn create_tar_gz(source: &Path, target: &Path) -> ApiResult<u64> {
    if let Some(parent) = target.parent() {
        fs::create_dir_all(parent)?;
    }
    let file = File::create(target)?;
    let encoder = GzEncoder::new(file, Compression::default());
    let mut builder = tar::Builder::new(encoder);
    builder.follow_symlinks(false);

    for entry in WalkDir::new(source)
        .follow_links(false)
        .into_iter()
        .filter_entry(|e| !should_skip(e))
        .flatten()
    {
        let Ok(relative) = entry.path().strip_prefix(source) else {
            continue;
        };
        if relative.as_os_str().is_empty() {
            continue;
        }
        let meta = match entry.metadata() {
            Ok(m) => m,
            Err(_) => continue,
        };
        if meta.file_type().is_symlink() {
            continue;
        }
        if meta.is_dir() {
            builder.append_dir(relative, entry.path())?;
        } else if meta.is_file() {
            builder.append_path_with_name(entry.path(), relative)?;
        }
    }

    let encoder = builder.into_inner()?;
    encoder.finish()?;
    Ok(fs::metadata(target).map(|m| m.len()).unwrap_or(0))
}

/// Extract a tar / tar.gz archive into `target`, refusing path traversal.
pub fn extract_tar(path: &Path, target: &Path, gzipped: bool) -> ApiResult<()> {
    fs::create_dir_all(target)?;
    let file = File::open(path)?;
    let reader: Box<dyn Read> = if gzipped {
        Box::new(GzDecoder::new(file))
    } else {
        Box::new(file)
    };
    let mut archive = tar::Archive::new(reader);
    archive.set_preserve_permissions(false);
    for entry in archive.entries()? {
        let mut entry = entry?;
        // `unpack_in` refuses entries that would escape the destination.
        entry.unpack_in(target)?;
    }
    Ok(())
}

fn zip_options(level: i64) -> SimpleFileOptions {
    SimpleFileOptions::default()
        .compression_method(CompressionMethod::Deflated)
        .compression_level(Some(level))
        .large_file(true)
}

/// Build a zip archive from the given paths (files and/or directories).
pub fn create_zip(archive_path: &Path, sources: &[(PathBuf, String)]) -> ApiResult<u64> {
    if let Some(parent) = archive_path.parent() {
        fs::create_dir_all(parent)?;
    }
    let file = File::create(archive_path)?;
    let mut writer = ZipWriter::new(file);

    for (path, name) in sources {
        if path.is_dir() {
            for entry in WalkDir::new(path).follow_links(false).into_iter().flatten() {
                let Ok(rel) = entry.path().strip_prefix(path) else {
                    continue;
                };
                let inner = if rel.as_os_str().is_empty() {
                    name.clone()
                } else {
                    format!("{}/{}", name.trim_end_matches('/'), rel.to_string_lossy().replace('\\', "/"))
                };
                if entry.file_type().is_dir() {
                    writer.add_directory(inner, zip_options(9))?;
                } else if entry.file_type().is_file() {
                    writer.start_file(inner, zip_options(9))?;
                    let mut f = File::open(entry.path())?;
                    std::io::copy(&mut f, &mut writer)?;
                }
            }
        } else if path.is_file() {
            writer.start_file(name.replace('\\', "/"), zip_options(9))?;
            let mut f = File::open(path)?;
            std::io::copy(&mut f, &mut writer)?;
        }
    }

    writer.finish()?;
    Ok(fs::metadata(archive_path).map(|m| m.len()).unwrap_or(0))
}

pub fn extract_zip(path: &Path, target: &Path) -> ApiResult<()> {
    fs::create_dir_all(target)?;
    let file = File::open(path)?;
    let mut archive = ZipArchive::new(file)
        .map_err(|e| ApiError::internal(format!("Invalid zip archive: {e}")))?;

    for index in 0..archive.len() {
        let mut entry = archive
            .by_index(index)
            .map_err(|e| ApiError::internal(format!("Corrupt zip entry: {e}")))?;
        let Some(enclosed) = entry.enclosed_name().map(|p| p.to_path_buf()) else {
            continue;
        };
        let out_path = target.join(enclosed);
        if entry.is_dir() {
            fs::create_dir_all(&out_path)?;
            continue;
        }
        if let Some(parent) = out_path.parent() {
            fs::create_dir_all(parent)?;
        }
        let mut out = File::create(&out_path)?;
        std::io::copy(&mut entry, &mut out)?;
    }
    Ok(())
}

/// In-memory zip, used by the radar scanner.
pub fn zip_buffers(files: &[(PathBuf, String)]) -> ApiResult<Vec<u8>> {
    let cursor = Cursor::new(Vec::<u8>::new());
    let mut writer = ZipWriter::new(cursor);
    for (path, name) in files {
        writer.start_file(name.replace('\\', "/"), zip_options(6))?;
        let mut f = File::open(path)?;
        std::io::copy(&mut f, &mut writer)?;
    }
    let cursor = writer.finish()?;
    Ok(cursor.into_inner())
}

/// Detect an archive by extension; returns (kind, gzipped flag).
pub fn detect(path: &Path) -> Option<&'static str> {
    match path
        .extension()
        .and_then(|e| e.to_str())
        .unwrap_or("")
        .to_ascii_lowercase()
        .as_str()
    {
        "zip" => Some("zip"),
        "tar" => Some("tar"),
        "gz" | "tgz" => Some("gzip"),
        "rar" => Some("rar"),
        "7z" => Some("7z"),
        _ => None,
    }
}

/// Extract an archive, falling back to an external tool for rar/7z only.
pub fn extract_any(path: &Path, target: &Path) -> ApiResult<()> {
    match detect(path) {
        Some("zip") => extract_zip(path, target),
        Some("tar") => extract_tar(path, target, false),
        Some("gzip") => extract_tar(path, target, true),
        Some("rar") | Some("7z") => extract_external(path, target),
        _ => Err(ApiError::bad("The archive type is not supported.")),
    }
}

fn extract_external(path: &Path, target: &Path) -> ApiResult<()> {
    let candidates: &[(&str, &[&str])] = &[
        ("7z", &["x", "-y", "-o"]),
        ("7zz", &["x", "-y", "-o"]),
        ("unar", &["-o"]),
    ];
    for (bin, prefix) in candidates {
        let mut args: Vec<String> = prefix.iter().map(|s| s.to_string()).collect();
        if let Some(last) = args.last_mut() {
            if last.ends_with("-o") {
                last.push_str(&target.to_string_lossy());
                args.push(path.to_string_lossy().to_string());
            } else {
                args.push(target.to_string_lossy().to_string());
                args.push(path.to_string_lossy().to_string());
            }
        }
        if std::process::Command::new(bin)
            .args(&args)
            .output()
            .map(|o| o.status.success())
            .unwrap_or(false)
        {
            return Ok(());
        }
    }
    Err(ApiError::bad(
        "The archive type is not supported: install 7-Zip to extract rar/7z archives.",
    ))
}

pub fn write_bytes(path: &Path, data: &[u8]) -> ApiResult<()> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    let mut f = File::create(path)?;
    f.write_all(data)?;
    Ok(())
}
