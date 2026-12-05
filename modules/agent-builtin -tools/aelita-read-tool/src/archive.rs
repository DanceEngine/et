//! Archive inspection and `<archive_path>!/<inner_path>` member reading.
//!
//! Supports `.zip`/`.jar`/`.war`/`.whl`, `.tar`, `.tar.gz`/`.tgz`, `.tar.zst`/`.tzst`,
//! and single-file `.gz`/`.zst` streams with strict decompression size caps and
//! Zip-Slip (`..`) rejection.

use std::fmt::Write as _;
use std::fs::File;
use std::io::{Cursor, ErrorKind, Read, Seek, Take};
use std::path::{Path, PathBuf};
use std::time::Duration;

pub use aelita_absolute_path::path_filename;
pub use aelita_path_uri::{
    ArchiveMemberTarget, archive_member_split_candidates, split_archive_member_syntax,
};
use aelita_path_uri::canonicalize_archive_member_name as canonicalize_member_name;
use flate2::read::GzDecoder;
use tar::Archive as TarArchive;
use zip::ZipArchive;
use zip::result::ZipError;
use zstd::stream::read::Decoder as ZstdDecoder;

use super::pdf::run_blocking_result;

const ARCHIVE_TIMEOUT: Duration = Duration::from_secs(30);
const MAX_ARCHIVE_LIST_ENTRIES: usize = 5_000;
const MAX_TAR_STREAM_SCAN_BYTES: u64 = 128 * 1024 * 1024;
const MAX_OVERSIZED_COMPRESSED_READ_BYTES: u64 = 4 * 1024 * 1024;
const MAX_OVERSIZED_DECOMPRESSED_PREVIEW_BYTES: usize = 256 * 1024;
const MAX_OVERSIZED_TAR_DECOMPRESSED_SCAN_BYTES: u64 = 16 * 1024 * 1024;
const MAX_ZIP_BOMB_RATIO: u64 = 200;
const MIN_ZIP_BOMB_DECOMPRESSED_BYTES: u64 = 1024 * 1024;

/// Supported archive or compressed stream kinds.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ArchiveKind {
    Zip,
    Tar,
    Gzip,
    Zstd,
}

/// Result of inspecting an archive or compressed file.
#[derive(Debug, Clone)]
pub enum ArchiveInspectOutcome {
    /// Formatted member listing (ZIP / TAR / TAR.GZ / TAR.ZST).
    Listing(String),
    /// Single-file compressed stream (`.gz` / `.zst`) decompressed into raw bytes
    /// with its inner virtual filename and factual note.
    DecompressedStream {
        bytes: Vec<u8>,
        inner_filename: String,
        note: String,
    },
}

/// Typed failure from extracting an archive member, preserving distinction between
/// missing entries, directory entries, and I/O / size-limit / corruption errors.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ArchiveMemberError {
    NotFound(String),
    IsADirectory(String),
    ReadError(String),
}

impl ArchiveMemberError {
    pub fn into_message(self) -> String {
        match self {
            Self::NotFound(msg) | Self::IsADirectory(msg) | Self::ReadError(msg) => msg,
        }
    }
}

/// Validate and normalize an archive member path, rejecting empty paths and `..` traversal.
pub fn normalize_archive_inner_path(raw: &str) -> Result<String, String> {
    aelita_path_uri::normalize_archive_inner_path(raw).map_err(|err| err.to_string())
}

/// Detect whether `bytes` / `extension` represent a supported archive or compressed stream.
///
/// Call this AFTER `detect_anydoc_format` so Office/ODF/EPUB ZIP packages go to `anydoc`.
#[must_use]
pub fn detect_archive_kind(bytes: &[u8], extension: &str, filename: &str) -> Option<ArchiveKind> {
    if bytes.starts_with(b"PK\x03\x04") || bytes.starts_with(b"PK\x05\x06") {
        return Some(ArchiveKind::Zip);
    }
    if bytes.starts_with(&[0x1F, 0x8B]) {
        return Some(ArchiveKind::Gzip);
    }
    if bytes.starts_with(&[0x28, 0xB5, 0x2F, 0xFD]) {
        return Some(ArchiveKind::Zstd);
    }
    if bytes.len() >= 263 && bytes.get(257..262) == Some(b"ustar") {
        return Some(ArchiveKind::Tar);
    }

    let lower_name = filename.to_ascii_lowercase();
    if lower_name.ends_with(".tar.gz") || lower_name.ends_with(".tgz") {
        return Some(ArchiveKind::Gzip);
    }
    if lower_name.ends_with(".tar.zst") || lower_name.ends_with(".tzst") {
        return Some(ArchiveKind::Zstd);
    }

    match extension {
        "zip" | "jar" | "war" | "whl" => Some(ArchiveKind::Zip),
        "tar" => Some(ArchiveKind::Tar),
        "gz" | "gzip" => Some(ArchiveKind::Gzip),
        "zst" | "zstd" => Some(ArchiveKind::Zstd),
        _ => None,
    }
}

/// Inspect an archive (listing members) or decompress a single-file `.gz`/`.zst` stream.
pub async fn inspect_archive(
    bytes: Vec<u8>,
    display_archive_path: String,
    filename: String,
    kind: ArchiveKind,
    max_decompressed_bytes: usize,
) -> Result<ArchiveInspectOutcome, String> {
    run_blocking_result(ARCHIVE_TIMEOUT, "Archive", move || {
        inspect_archive_sync(
            &bytes,
            &display_archive_path,
            &filename,
            kind,
            max_decompressed_bytes,
        )
    })
    .await
}

/// Extract a single member from an archive using bounded decompression.
pub async fn extract_archive_member(
    bytes: Vec<u8>,
    filename: String,
    kind: ArchiveKind,
    inner_path: String,
    max_decompressed_bytes: usize,
) -> Result<Vec<u8>, String> {
    extract_archive_member_typed(bytes, filename, kind, inner_path, max_decompressed_bytes)
        .await
        .map_err(ArchiveMemberError::into_message)
}

/// Extract a single member from an archive, returning a typed error variant.
pub async fn extract_archive_member_typed(
    bytes: Vec<u8>,
    filename: String,
    kind: ArchiveKind,
    inner_path: String,
    max_decompressed_bytes: usize,
) -> Result<Vec<u8>, ArchiveMemberError> {
    let outcome = run_blocking_result(ARCHIVE_TIMEOUT, "Archive", move || {
        Ok(extract_archive_member_sync(
            &bytes,
            &filename,
            kind,
            &inner_path,
            max_decompressed_bytes,
        ))
    })
    .await;
    match outcome {
        Ok(inner_res) => inner_res,
        Err(worker_err) => Err(ArchiveMemberError::ReadError(worker_err)),
    }
}

/// Inspect an oversized on-disk ZIP archive via seekable Central Directory reads (O(CD) RAM).
pub async fn inspect_zip_file_on_disk(
    path: PathBuf,
    compressed_bytes: u64,
    display_archive_path: String,
) -> Result<String, String> {
    run_blocking_result(ARCHIVE_TIMEOUT, "Archive", move || {
        let file = File::open(&path)
            .map_err(|err| format!("Failed to open ZIP archive {}: {err}", path.display()))?;
        match inspect_zip_reader(file, compressed_bytes, &display_archive_path)? {
            ArchiveInspectOutcome::Listing(listing) => Ok(listing),
            ArchiveInspectOutcome::DecompressedStream { .. } => {
                Err("Unexpected stream outcome while inspecting ZIP archive.".to_owned())
            }
        }
    })
    .await
}

/// Extract a single member from an oversized on-disk ZIP archive without loading the archive into RAM.
pub async fn extract_zip_member_from_disk(
    path: PathBuf,
    inner_path: String,
    max_decompressed_bytes: usize,
) -> Result<Vec<u8>, ArchiveMemberError> {
    let outcome = run_blocking_result(ARCHIVE_TIMEOUT, "Archive", move || {
        let file = match File::open(&path) {
            Ok(file) => file,
            Err(err) => {
                return Ok(Err(ArchiveMemberError::ReadError(format!(
                    "Failed to open ZIP archive {}: {err}",
                    path.display()
                ))));
            }
        };
        Ok(extract_zip_member_reader(
            file,
            &inner_path,
            max_decompressed_bytes,
        ))
    })
    .await;
    match outcome {
        Ok(inner_res) => inner_res,
        Err(worker_err) => Err(ArchiveMemberError::ReadError(worker_err)),
    }
}

/// Inspect an oversized on-disk `.gz` or `.zst` file via strictly bounded streaming decompression.
pub async fn inspect_oversized_compressed_file_on_disk(
    path: PathBuf,
    compressed_bytes: u64,
    display_archive_path: String,
    filename: String,
    kind: ArchiveKind,
) -> Result<ArchiveInspectOutcome, String> {
    run_blocking_result(ARCHIVE_TIMEOUT, "Archive", move || {
        inspect_oversized_compressed_file_sync(
            &path,
            compressed_bytes,
            &display_archive_path,
            &filename,
            kind,
        )
    })
    .await
}

fn inspect_archive_sync(
    bytes: &[u8],
    display_archive_path: &str,
    filename: &str,
    kind: ArchiveKind,
    max_decompressed_bytes: usize,
) -> Result<ArchiveInspectOutcome, String> {
    match kind {
        ArchiveKind::Zip => inspect_zip(bytes, display_archive_path),
        ArchiveKind::Tar => {
            let reader = Cursor::new(bytes).take(MAX_TAR_STREAM_SCAN_BYTES);
            inspect_tar(reader, "TAR", bytes.len(), display_archive_path)
        }
        ArchiveKind::Gzip => {
            let is_tar = stream_looks_like_tar(
                GzDecoder::new(Cursor::new(bytes)),
                filename,
                ".tar.gz",
                ".tgz",
            )?;
            if is_tar {
                inspect_tar(
                    GzDecoder::new(Cursor::new(bytes)).take(MAX_TAR_STREAM_SCAN_BYTES),
                    "TAR.GZIP",
                    bytes.len(),
                    display_archive_path,
                )
            } else {
                decompress_single_stream(
                    GzDecoder::new(Cursor::new(bytes)),
                    bytes.len(),
                    filename,
                    "GZIP",
                    &[".gz", ".gzip"],
                    max_decompressed_bytes,
                )
            }
        }
        ArchiveKind::Zstd => {
            let probe_decoder = ZstdDecoder::new(Cursor::new(bytes))
                .map_err(|err| format!("Failed to open ZSTD stream: {err}"))?;
            let is_tar = stream_looks_like_tar(probe_decoder, filename, ".tar.zst", ".tzst")?;
            if is_tar {
                let decoder = ZstdDecoder::new(Cursor::new(bytes))
                    .map_err(|err| format!("Failed to open ZSTD stream: {err}"))?;
                inspect_tar(
                    decoder.take(MAX_TAR_STREAM_SCAN_BYTES),
                    "TAR.ZST",
                    bytes.len(),
                    display_archive_path,
                )
            } else {
                let decoder = ZstdDecoder::new(Cursor::new(bytes))
                    .map_err(|err| format!("Failed to open ZSTD stream: {err}"))?;
                decompress_single_stream(
                    decoder,
                    bytes.len(),
                    filename,
                    "ZSTD",
                    &[".zst", ".zstd"],
                    max_decompressed_bytes,
                )
            }
        }
    }
}

fn stream_looks_like_tar<R: Read>(
    reader: R,
    filename: &str,
    tar_suffix: &str,
    short_tar_suffix: &str,
) -> Result<bool, String> {
    let lower = filename.to_ascii_lowercase();
    if lower.ends_with(tar_suffix) || lower.ends_with(short_tar_suffix) {
        return Ok(true);
    }
    let mut header = Vec::new();
    reader
        .take(512)
        .read_to_end(&mut header)
        .map_err(|err| format!("Failed to inspect compressed header: {err}"))?;
    Ok(header.len() >= 263 && header.get(257..262) == Some(b"ustar"))
}

fn decompress_single_stream<R: Read>(
    reader: R,
    compressed_bytes: usize,
    filename: &str,
    label: &str,
    suffixes: &[&str],
    max_decompressed_bytes: usize,
) -> Result<ArchiveInspectOutcome, String> {
    let limit = max_decompressed_bytes as u64;
    let mut decompressed = Vec::new();
    reader
        .take(limit.saturating_add(1))
        .read_to_end(&mut decompressed)
        .map_err(|err| format!("Failed to decompress {label} stream: {err}"))?;
    if decompressed.len() > max_decompressed_bytes {
        return Err(format!(
            "{label} stream decompressed size exceeds the {max_decompressed_bytes}-byte read limit."
        ));
    }
    let inner_filename = strip_known_suffix(filename, suffixes);
    let note = format!(
        "Decompressed {label} stream ({compressed_bytes} bytes -> {} bytes).",
        decompressed.len()
    );
    Ok(ArchiveInspectOutcome::DecompressedStream {
        bytes: decompressed,
        inner_filename,
        note,
    })
}

fn strip_known_suffix(filename: &str, suffixes: &[&str]) -> String {
    let lower = filename.to_ascii_lowercase();
    for suffix in suffixes {
        if lower.ends_with(suffix) && filename.len() > suffix.len() {
            let cut = filename.len() - suffix.len();
            if let Some(prefix) = filename.get(..cut) {
                return prefix.to_owned();
            }
        }
    }
    filename.to_owned()
}

fn inspect_zip(bytes: &[u8], display_archive_path: &str) -> Result<ArchiveInspectOutcome, String> {
    inspect_zip_reader(Cursor::new(bytes), bytes.len() as u64, display_archive_path)
}

fn inspect_zip_reader<R: Read + Seek>(
    reader: R,
    compressed_bytes: u64,
    display_archive_path: &str,
) -> Result<ArchiveInspectOutcome, String> {
    let mut archive =
        ZipArchive::new(reader).map_err(|err| format!("Failed to open ZIP archive: {err}"))?;
    let total_entries = archive.len();
    let scan_limit = total_entries.min(MAX_ARCHIVE_LIST_ENTRIES);
    let mut file_count = 0_usize;
    let mut dir_count = 0_usize;
    let mut total_uncompressed = 0_u64;
    let mut rows: Vec<(String, u64, bool)> = Vec::with_capacity(scan_limit);

    for idx in 0..scan_limit {
        let entry = archive
            .by_index(idx)
            .map_err(|err| format!("Failed to read ZIP entry #{idx}: {err}"))?;
        let name = entry.name().replace('\\', "/");
        let is_dir = entry.is_dir() || name.ends_with('/');
        let size = entry.size();
        if is_dir {
            dir_count += 1;
        } else {
            file_count += 1;
            total_uncompressed = total_uncompressed.saturating_add(size);
        }
        rows.push((name, size, is_dir));
    }

    rows.sort_by(|a, b| a.0.cmp(&b.0));

    let mut out = String::new();
    if total_entries > scan_limit {
        writeln!(
            &mut out,
            "[Archive (ZIP): {total_entries} total entries (scanned first {scan_limit}: {file_count} file(s), {dir_count} dir(s), {total_uncompressed} bytes uncompressed in scanned entries; {compressed_bytes} bytes compressed); member path syntax: \"{display_archive_path}!/<member_path>\"]"
        )
        .ok();
    } else {
        writeln!(
            &mut out,
            "[Archive (ZIP): {file_count} file(s), {dir_count} dir(s), {total_uncompressed} bytes uncompressed ({compressed_bytes} bytes compressed); member path syntax: \"{display_archive_path}!/<member_path>\"]"
        )
        .ok();
    }
    for (name, size, is_dir) in &rows {
        if *is_dir {
            let clean = name.trim_end_matches('/');
            writeln!(&mut out, "{clean}/").ok();
        } else {
            writeln!(&mut out, "{name}\t{size} bytes").ok();
        }
    }
    if total_entries > rows.len() {
        writeln!(
            &mut out,
            "[Archive listing capped at {} of {total_entries} entries]",
            rows.len()
        )
        .ok();
    }

    Ok(ArchiveInspectOutcome::Listing(out.trim_end().to_owned()))
}

fn inspect_oversized_compressed_file_sync(
    path: &Path,
    compressed_bytes: u64,
    display_archive_path: &str,
    filename: &str,
    kind: ArchiveKind,
) -> Result<ArchiveInspectOutcome, String> {
    let open_capped = || -> Result<Take<File>, String> {
        let file = File::open(path)
            .map_err(|err| format!("Failed to open compressed file {}: {err}", path.display()))?;
        Ok(file.take(MAX_OVERSIZED_COMPRESSED_READ_BYTES))
    };

    match kind {
        ArchiveKind::Gzip => {
            let is_tar =
                stream_looks_like_tar(GzDecoder::new(open_capped()?), filename, ".tar.gz", ".tgz")?;
            if is_tar {
                inspect_tar_bounded(
                    GzDecoder::new(open_capped()?).take(MAX_OVERSIZED_TAR_DECOMPRESSED_SCAN_BYTES),
                    "TAR.GZIP",
                    compressed_bytes,
                    display_archive_path,
                )
            } else {
                preview_single_compressed_stream(
                    GzDecoder::new(open_capped()?),
                    compressed_bytes,
                    filename,
                    "GZIP",
                    &[".gz", ".gzip"],
                    MAX_OVERSIZED_DECOMPRESSED_PREVIEW_BYTES,
                )
            }
        }
        ArchiveKind::Zstd => {
            let probe_decoder = ZstdDecoder::new(open_capped()?)
                .map_err(|err| format!("Failed to open ZSTD stream: {err}"))?;
            let is_tar = stream_looks_like_tar(probe_decoder, filename, ".tar.zst", ".tzst")?;
            if is_tar {
                let decoder = ZstdDecoder::new(open_capped()?)
                    .map_err(|err| format!("Failed to open ZSTD stream: {err}"))?;
                inspect_tar_bounded(
                    decoder.take(MAX_OVERSIZED_TAR_DECOMPRESSED_SCAN_BYTES),
                    "TAR.ZST",
                    compressed_bytes,
                    display_archive_path,
                )
            } else {
                let decoder = ZstdDecoder::new(open_capped()?)
                    .map_err(|err| format!("Failed to open ZSTD stream: {err}"))?;
                preview_single_compressed_stream(
                    decoder,
                    compressed_bytes,
                    filename,
                    "ZSTD",
                    &[".zst", ".zstd"],
                    MAX_OVERSIZED_DECOMPRESSED_PREVIEW_BYTES,
                )
            }
        }
        ArchiveKind::Zip | ArchiveKind::Tar => Err(
            "inspect_oversized_compressed_file_on_disk only handles GZIP and ZSTD streams."
                .to_owned(),
        ),
    }
}

fn preview_single_compressed_stream<R: Read>(
    mut reader: R,
    compressed_bytes: u64,
    filename: &str,
    label: &str,
    suffixes: &[&str],
    max_preview_bytes: usize,
) -> Result<ArchiveInspectOutcome, String> {
    let target_len = max_preview_bytes.saturating_add(1);
    let mut decompressed = Vec::with_capacity(max_preview_bytes.min(64 * 1024));
    let mut chunk = [0_u8; 8192];
    let mut truncated = false;

    while decompressed.len() < target_len {
        let want = (target_len - decompressed.len()).min(chunk.len());
        let Some(buf_slice) = chunk.get_mut(..want) else {
            break;
        };
        match reader.read(buf_slice) {
            Ok(0) => break,
            Ok(n) => {
                if let Some(read_bytes) = buf_slice.get(..n) {
                    decompressed.extend_from_slice(read_bytes);
                }
            }
            Err(err) if err.kind() == ErrorKind::Interrupted => continue,
            Err(err)
                if !decompressed.is_empty()
                    && matches!(err.kind(), ErrorKind::UnexpectedEof | ErrorKind::Other) =>
            {
                // Underlying compressed input hit MAX_OVERSIZED_COMPRESSED_READ_BYTES cap mid-stream.
                truncated = true;
                break;
            }
            Err(err) => {
                return Err(format!("Failed to stream-decompress {label} file: {err}"));
            }
        }
    }

    if decompressed.len() > max_preview_bytes {
        decompressed.truncate(max_preview_bytes);
        truncated = true;
    }
    if truncated {
        trim_incomplete_utf8_end(&mut decompressed);
    }

    let inner_filename = strip_known_suffix(filename, suffixes);
    let note = if truncated {
        format!(
            "Large {label} stream ({compressed_bytes} bytes compressed) previewed via bounded streaming decompression (first {} decompressed bytes; remaining compressed data was not read).",
            decompressed.len()
        )
    } else {
        format!(
            "Large {label} stream ({compressed_bytes} bytes compressed -> {} decompressed bytes) read via bounded streaming decompression.",
            decompressed.len()
        )
    };
    Ok(ArchiveInspectOutcome::DecompressedStream {
        bytes: decompressed,
        inner_filename,
        note,
    })
}

fn trim_incomplete_utf8_end(bytes: &mut Vec<u8>) {
    let mut end = bytes.len();
    let min_end = end.saturating_sub(3);
    while end > min_end {
        let Some(&last) = bytes.get(end - 1) else {
            break;
        };
        if last & 0xC0 == 0x80 {
            end -= 1;
        } else if last >= 0xC0 {
            end -= 1;
            break;
        } else {
            break;
        }
    }
    bytes.truncate(end);
}

fn inspect_tar_bounded<R: Read>(
    reader: R,
    label: &str,
    archive_bytes: u64,
    display_archive_path: &str,
) -> Result<ArchiveInspectOutcome, String> {
    let mut archive = TarArchive::new(reader);
    let entries = archive
        .entries()
        .map_err(|err| format!("Failed to iterate {label} entries: {err}"))?;

    let mut file_count = 0_usize;
    let mut dir_count = 0_usize;
    let mut total_bytes = 0_u64;
    let mut rows: Vec<(String, u64, bool)> = Vec::new();
    let mut stopped_early = false;

    for entry_res in entries {
        if rows.len() >= MAX_ARCHIVE_LIST_ENTRIES {
            stopped_early = true;
            break;
        }
        let entry = match entry_res {
            Ok(e) => e,
            Err(_) if !rows.is_empty() => {
                stopped_early = true;
                break;
            }
            Err(err) => return Err(format!("Failed to read {label} entry: {err}")),
        };
        let path = entry
            .path()
            .map_err(|err| format!("Failed to decode {label} entry path: {err}"))?;
        let name = path.to_string_lossy().replace('\\', "/");
        let is_dir = entry.header().entry_type().is_dir() || name.ends_with('/');
        let size = entry.size();
        if is_dir {
            dir_count += 1;
        } else {
            file_count += 1;
            total_bytes = total_bytes.saturating_add(size);
        }
        rows.push((name, size, is_dir));
    }

    rows.sort_by(|a, b| a.0.cmp(&b.0));
    let mut out = String::new();
    if stopped_early {
        writeln!(
            &mut out,
            "[Archive ({label}): bounded streaming scan stopped after first {} entries ({file_count} file(s), {dir_count} dir(s), {total_bytes} bytes uncompressed in scanned entries; {archive_bytes} bytes compressed); member path syntax: \"{display_archive_path}!/<member_path>\"]",
            rows.len()
        )
        .ok();
    } else {
        writeln!(
            &mut out,
            "[Archive ({label}): {file_count} file(s), {dir_count} dir(s), {total_bytes} bytes uncompressed ({archive_bytes} bytes compressed); member path syntax: \"{display_archive_path}!/<member_path>\"]"
        )
        .ok();
    }
    for (name, size, is_dir) in &rows {
        if *is_dir {
            let clean = name.trim_end_matches('/');
            writeln!(&mut out, "{clean}/").ok();
        } else {
            writeln!(&mut out, "{name}\t{size} bytes").ok();
        }
    }
    if stopped_early {
        writeln!(
            &mut out,
            "[Archive listing stopped at {} entries due to bounded streaming scan cap; additional entries may remain]",
            rows.len()
        )
        .ok();
    }
    Ok(ArchiveInspectOutcome::Listing(out.trim_end().to_owned()))
}

fn inspect_tar<R: Read>(
    reader: R,
    label: &str,
    archive_bytes: usize,
    display_archive_path: &str,
) -> Result<ArchiveInspectOutcome, String> {
    let mut archive = TarArchive::new(reader);
    let entries = archive
        .entries()
        .map_err(|err| format!("Failed to iterate {label} entries: {err}"))?;

    let mut file_count = 0_usize;
    let mut dir_count = 0_usize;
    let mut total_bytes = 0_u64;
    let mut rows: Vec<(String, u64, bool)> = Vec::new();
    let mut stopped_early = false;

    for entry_res in entries {
        if rows.len() >= MAX_ARCHIVE_LIST_ENTRIES {
            // Stop scanning immediately once we know at least one additional entry exists.
            stopped_early = true;
            break;
        }
        let entry = entry_res.map_err(|err| format!("Failed to read {label} entry: {err}"))?;
        let path = entry
            .path()
            .map_err(|err| format!("Failed to decode {label} entry path: {err}"))?;
        let name = path.to_string_lossy().replace('\\', "/");
        let is_dir = entry.header().entry_type().is_dir() || name.ends_with('/');
        let size = entry.size();
        if is_dir {
            dir_count += 1;
        } else {
            file_count += 1;
            total_bytes = total_bytes.saturating_add(size);
        }
        rows.push((name, size, is_dir));
    }

    rows.sort_by(|a, b| a.0.cmp(&b.0));

    let mut out = String::new();
    if stopped_early {
        writeln!(
            &mut out,
            "[Archive ({label}): stopped after first {} entries ({file_count} file(s), {dir_count} dir(s), {total_bytes} bytes uncompressed in scanned entries; {archive_bytes} bytes archive); member path syntax: \"{display_archive_path}!/<member_path>\"]",
            rows.len()
        )
        .ok();
    } else {
        writeln!(
            &mut out,
            "[Archive ({label}): {file_count} file(s), {dir_count} dir(s), {total_bytes} bytes uncompressed ({archive_bytes} bytes archive); member path syntax: \"{display_archive_path}!/<member_path>\"]"
        )
        .ok();
    }
    for (name, size, is_dir) in &rows {
        if *is_dir {
            let clean = name.trim_end_matches('/');
            writeln!(&mut out, "{clean}/").ok();
        } else {
            writeln!(&mut out, "{name}\t{size} bytes").ok();
        }
    }
    if stopped_early {
        writeln!(
            &mut out,
            "[Archive listing stopped at {} entries; additional entries remain in archive]",
            rows.len()
        )
        .ok();
    }

    Ok(ArchiveInspectOutcome::Listing(out.trim_end().to_owned()))
}

fn extract_archive_member_sync(
    bytes: &[u8],
    filename: &str,
    kind: ArchiveKind,
    inner_path: &str,
    max_decompressed_bytes: usize,
) -> Result<Vec<u8>, ArchiveMemberError> {
    match kind {
        ArchiveKind::Zip => extract_zip_member(bytes, inner_path, max_decompressed_bytes),
        ArchiveKind::Tar => extract_tar_member(
            Cursor::new(bytes).take(MAX_TAR_STREAM_SCAN_BYTES),
            "TAR",
            inner_path,
            max_decompressed_bytes,
        ),
        ArchiveKind::Gzip => {
            let is_tar = stream_looks_like_tar(
                GzDecoder::new(Cursor::new(bytes)),
                filename,
                ".tar.gz",
                ".tgz",
            )
            .map_err(ArchiveMemberError::ReadError)?;
            if !is_tar {
                return Err(ArchiveMemberError::ReadError(format!(
                    "'{filename}' is a single-file GZIP stream, not a multi-entry archive; member syntax '!/' does not apply."
                )));
            }
            extract_tar_member(
                GzDecoder::new(Cursor::new(bytes)).take(MAX_TAR_STREAM_SCAN_BYTES),
                "TAR.GZ",
                inner_path,
                max_decompressed_bytes,
            )
        }
        ArchiveKind::Zstd => {
            let probe = ZstdDecoder::new(Cursor::new(bytes)).map_err(|err| {
                ArchiveMemberError::ReadError(format!("Failed to open ZSTD stream: {err}"))
            })?;
            let is_tar = stream_looks_like_tar(probe, filename, ".tar.zst", ".tzst")
                .map_err(ArchiveMemberError::ReadError)?;
            if !is_tar {
                return Err(ArchiveMemberError::ReadError(format!(
                    "'{filename}' is a single-file ZSTD stream, not a multi-entry archive; member syntax '!/' does not apply."
                )));
            }
            let decoder = ZstdDecoder::new(Cursor::new(bytes)).map_err(|err| {
                ArchiveMemberError::ReadError(format!("Failed to open ZSTD stream: {err}"))
            })?;
            extract_tar_member(
                decoder.take(MAX_TAR_STREAM_SCAN_BYTES),
                "TAR.ZST",
                inner_path,
                max_decompressed_bytes,
            )
        }
    }
}

fn extract_zip_member(
    bytes: &[u8],
    inner_path: &str,
    max_decompressed_bytes: usize,
) -> Result<Vec<u8>, ArchiveMemberError> {
    extract_zip_member_reader(Cursor::new(bytes), inner_path, max_decompressed_bytes)
}

fn check_zip_entry_bounds(
    compressed_size: u64,
    uncompressed_size: u64,
    inner_path: &str,
    max_decompressed_bytes: usize,
) -> Result<(), ArchiveMemberError> {
    if uncompressed_size > max_decompressed_bytes as u64 {
        return Err(ArchiveMemberError::ReadError(format!(
            "Archive member '{inner_path}' ({uncompressed_size} bytes uncompressed) exceeds the {max_decompressed_bytes}-byte decompressed read limit."
        )));
    }
    if uncompressed_size >= MIN_ZIP_BOMB_DECOMPRESSED_BYTES
        && compressed_size > 0
        && uncompressed_size / compressed_size > MAX_ZIP_BOMB_RATIO
    {
        return Err(ArchiveMemberError::ReadError(format!(
            "Archive member '{inner_path}' exceeds the {MAX_ZIP_BOMB_RATIO}:1 decompression ratio safety bound ({compressed_size} -> {uncompressed_size} bytes)."
        )));
    }
    Ok(())
}

fn extract_zip_member_reader<R: Read + Seek>(
    reader: R,
    inner_path: &str,
    max_decompressed_bytes: usize,
) -> Result<Vec<u8>, ArchiveMemberError> {
    let mut archive = ZipArchive::new(reader).map_err(|err| {
        ArchiveMemberError::ReadError(format!("Failed to open ZIP archive: {err}"))
    })?;

    {
        match archive.by_name(inner_path) {
            Ok(entry) => {
                if entry.is_dir() {
                    return Err(ArchiveMemberError::IsADirectory(format!(
                        "Archive member '{inner_path}' is a directory, not a file."
                    )));
                }
                check_zip_entry_bounds(
                    entry.compressed_size(),
                    entry.size(),
                    inner_path,
                    max_decompressed_bytes,
                )?;
                return read_bounded_entry(entry, inner_path, max_decompressed_bytes);
            }
            Err(ZipError::FileNotFound) => {}
            Err(err) => {
                return Err(ArchiveMemberError::ReadError(format!(
                    "Failed to open ZIP member '{inner_path}': {err}"
                )));
            }
        }
    }

    let (matched_index, has_children_under_prefix) =
        find_zip_entry_index(&mut archive, inner_path)?;

    let Some(idx) = matched_index else {
        if has_children_under_prefix {
            return Err(ArchiveMemberError::IsADirectory(format!(
                "Archive member '{inner_path}' is a directory, not a file."
            )));
        }
        return Err(ArchiveMemberError::NotFound(format!(
            "Archive member '{inner_path}' not found in ZIP archive."
        )));
    };
    let entry = archive.by_index(idx).map_err(|err| {
        ArchiveMemberError::ReadError(format!("Failed to open ZIP member '{inner_path}': {err}"))
    })?;
    if entry.is_dir() {
        return Err(ArchiveMemberError::IsADirectory(format!(
            "Archive member '{inner_path}' is a directory, not a file."
        )));
    }
    check_zip_entry_bounds(
        entry.compressed_size(),
        entry.size(),
        inner_path,
        max_decompressed_bytes,
    )?;
    read_bounded_entry(entry, inner_path, max_decompressed_bytes)
}

fn find_zip_entry_index<R: Read + Seek>(
    archive: &mut ZipArchive<R>,
    target: &str,
) -> Result<(Option<usize>, bool), ArchiveMemberError> {
    let dir_prefix = format!("{target}/");
    let mut has_children = false;
    for idx in 0..archive.len() {
        let entry = archive.by_index(idx).map_err(|err| {
            ArchiveMemberError::ReadError(format!("Failed to scan ZIP entry #{idx}: {err}"))
        })?;
        let candidate = canonicalize_member_name(entry.name());
        if candidate == target {
            return Ok((Some(idx), has_children));
        }
        if candidate.starts_with(&dir_prefix) {
            has_children = true;
        }
    }
    Ok((None, has_children))
}

fn extract_tar_member<R: Read>(
    reader: R,
    label: &str,
    inner_path: &str,
    max_decompressed_bytes: usize,
) -> Result<Vec<u8>, ArchiveMemberError> {
    let mut archive = TarArchive::new(reader);
    let entries = archive.entries().map_err(|err| {
        ArchiveMemberError::ReadError(format!("Failed to iterate {label} entries: {err}"))
    })?;
    let dir_prefix = format!("{inner_path}/");
    let mut has_children = false;

    for entry_res in entries {
        let entry = entry_res.map_err(|err| {
            ArchiveMemberError::ReadError(format!("Failed to read {label} entry: {err}"))
        })?;
        let path = entry.path().map_err(|err| {
            ArchiveMemberError::ReadError(format!("Failed to decode {label} entry path: {err}"))
        })?;
        let candidate = canonicalize_member_name(&path.to_string_lossy());
        if candidate == inner_path {
            if entry.header().entry_type().is_dir() {
                return Err(ArchiveMemberError::IsADirectory(format!(
                    "Archive member '{inner_path}' is a directory, not a file."
                )));
            }
            return read_bounded_entry(entry, inner_path, max_decompressed_bytes);
        }
        if candidate.starts_with(&dir_prefix) {
            has_children = true;
        }
    }

    if has_children {
        return Err(ArchiveMemberError::IsADirectory(format!(
            "Archive member '{inner_path}' is a directory, not a file."
        )));
    }
    Err(ArchiveMemberError::NotFound(format!(
        "Archive member '{inner_path}' not found in {label} archive."
    )))
}

fn read_bounded_entry<R: Read>(
    reader: R,
    inner_path: &str,
    max_bytes: usize,
) -> Result<Vec<u8>, ArchiveMemberError> {
    let limit = max_bytes as u64;
    let mut buf = Vec::new();
    reader
        .take(limit.saturating_add(1))
        .read_to_end(&mut buf)
        .map_err(|err| {
            ArchiveMemberError::ReadError(format!(
                "Failed to read archive member '{inner_path}': {err}"
            ))
        })?;
    if buf.len() > max_bytes {
        return Err(ArchiveMemberError::ReadError(format!(
            "Archive member '{inner_path}' exceeds the {max_bytes}-byte decompressed read limit."
        )));
    }
    Ok(buf)
}
