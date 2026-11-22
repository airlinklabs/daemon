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
use crate::fsops;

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
                    format!(
                        "{}/{}",
                        name.trim_end_matches('/'),
                        rel.to_string_lossy().replace('\\', "/")
                    )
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

/// Extract an archive. zip/tar/tar.gz/7z are handled natively; only rar
/// relies on an external unrar/7-Zip/unar binary.
pub fn extract_any(path: &Path, target: &Path) -> ApiResult<()> {
    match detect(path) {
        Some("zip") => extract_zip(path, target),
        Some("tar") => extract_tar(path, target, false),
        Some("gzip") => extract_tar(path, target, true),
        Some("7z") => extract_7z(path, target),
        Some("rar") => extract_external(path, target),
        _ => Err(ApiError::bad("The archive type is not supported.")),
    }
}

/// Native 7z extraction (pure Rust). Entry names go through the same sandbox
/// resolver as the filesystem API, so a hostile archive cannot write outside
/// the destination directory.
fn extract_7z(path: &Path, target: &Path) -> ApiResult<()> {
    fs::create_dir_all(target)?;
    let mut reader = sevenz_rust2::ArchiveReader::open(path, sevenz_rust2::Password::empty())
        .map_err(|e| ApiError::bad(format!("Invalid 7z archive: {e}")))?;

    let base = target.to_path_buf();
    let mut failure: Option<String> = None;
    reader
        .for_each_entries(|entry, input| {
            if failure.is_some() {
                return Ok(false);
            }
            let name = entry.name().to_string();
            let destination = match fsops::resolve_in_base(&base, &name, false) {
                Ok(destination) => destination,
                Err(_) => {
                    failure = Some(format!("Refusing unsafe 7z entry: {name}"));
                    return Ok(false);
                }
            };
            let result = (|| -> std::io::Result<()> {
                if entry.is_directory() {
                    fs::create_dir_all(&destination)
                } else {
                    if let Some(parent) = destination.parent() {
                        fs::create_dir_all(parent)?;
                    }
                    let mut output = File::create(&destination)?;
                    std::io::copy(input, &mut output)?;
                    Ok(())
                }
            })();
            match result {
                Ok(()) => Ok(true),
                Err(err) => {
                    failure = Some(format!("Failed to extract {name}: {err}"));
                    Ok(false)
                }
            }
        })
        .map_err(|e| ApiError::bad(format!("Failed to extract 7z archive: {e}")))?;

    if let Some(message) = failure {
        return Err(ApiError::bad(message));
    }
    Ok(())
}

#[derive(Clone, Copy)]
enum ToolStyle {
    /// `7z x -y -o<dest> <archive>`
    SevenZip,
    /// `unar -o <dest> -f <archive>`
    Unar,
    /// `unrar x -o+ -y <archive> <dest>/`
    Unrar,
    /// `unrar-free -x <archive> <dest>`
    UnrarFree,
}

/// Candidate extractors: PATH names first, then the usual install locations
/// for Windows, macOS and Linux so a stock 7-Zip/WinRAR install is found even
/// when the daemon does not inherit an updated PATH.
fn external_tools() -> Vec<(PathBuf, ToolStyle)> {
    let mut tools: Vec<(PathBuf, ToolStyle)> = [
        ("7z", ToolStyle::SevenZip),
        ("7zz", ToolStyle::SevenZip),
        ("7za", ToolStyle::SevenZip),
        ("unar", ToolStyle::Unar),
        ("unrar", ToolStyle::Unrar),
        ("unrar-free", ToolStyle::UnrarFree),
    ]
    .iter()
    .map(|(name, style)| (PathBuf::from(name), *style))
    .collect();

    #[cfg(windows)]
    {
        for path in [
            r"C:\Program Files\7-Zip\7z.exe",
            r"C:\Program Files (x86)\7-Zip\7z.exe",
            r"C:\Program Files\WinRAR\UnRAR.exe",
            r"C:\Program Files (x86)\WinRAR\UnRAR.exe",
        ] {
            let style = if path.contains("UnRAR") {
                ToolStyle::Unrar
            } else {
                ToolStyle::SevenZip
            };
            if Path::new(path).exists() {
                tools.push((PathBuf::from(path), style));
            }
        }
    }

    #[cfg(target_os = "macos")]
    {
        for (path, style) in [
            ("/opt/homebrew/bin/7zz", ToolStyle::SevenZip),
            ("/usr/local/bin/7zz", ToolStyle::SevenZip),
            ("/opt/homebrew/bin/unar", ToolStyle::Unar),
            ("/usr/local/bin/unar", ToolStyle::Unar),
            ("/opt/homebrew/bin/unrar", ToolStyle::Unrar),
            ("/usr/local/bin/unrar", ToolStyle::Unrar),
            ("/usr/bin/unar", ToolStyle::Unar),
        ] {
            if Path::new(path).exists() {
                tools.push((PathBuf::from(path), style));
            }
        }
    }

    #[cfg(all(unix, not(target_os = "macos")))]
    {
        for (path, style) in [
            ("/usr/bin/7z", ToolStyle::SevenZip),
            ("/usr/bin/7zz", ToolStyle::SevenZip),
            ("/usr/local/bin/7z", ToolStyle::SevenZip),
            ("/usr/bin/unar", ToolStyle::Unar),
            ("/usr/bin/unrar", ToolStyle::Unrar),
        ] {
            if Path::new(path).exists() {
                tools.push((PathBuf::from(path), style));
            }
        }
    }

    tools
}

fn extract_external(path: &Path, target: &Path) -> ApiResult<()> {
    fs::create_dir_all(target)?;
    let target_str = target.to_string_lossy().to_string();

    for (binary, style) in external_tools() {
        let args: Vec<String> = match style {
            ToolStyle::SevenZip => vec![
                "x".to_string(),
                "-y".to_string(),
                format!("-o{target_str}"),
                path.to_string_lossy().to_string(),
            ],
            ToolStyle::Unar => vec![
                "-o".to_string(),
                target_str.clone(),
                "-f".to_string(),
                path.to_string_lossy().to_string(),
            ],
            ToolStyle::Unrar => vec![
                "x".to_string(),
                "-o+".to_string(),
                "-y".to_string(),
                path.to_string_lossy().to_string(),
                format!("{}/", target_str.trim_end_matches(['/', '\\'])),
            ],
            ToolStyle::UnrarFree => vec![
                "-x".to_string(),
                path.to_string_lossy().to_string(),
                target_str.clone(),
            ],
        };
        if std::process::Command::new(&binary)
            .args(&args)
            .output()
            .map(|o| o.status.success())
            .unwrap_or(false)
        {
            return Ok(());
        }
    }

    Err(ApiError::bad(
        "The archive type is not supported: rar extraction needs UnRAR, 7-Zip or unar installed on the host.",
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
