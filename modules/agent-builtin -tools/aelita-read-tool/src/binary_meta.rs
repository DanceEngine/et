//! Factual metadata summary for unreadable binary files (RF-05 / H2-2).

use std::fmt::Write as _;
use std::path::Path;

/// Format a factual binary-file error message containing exact byte size,
/// detected MIME type, container/executable magic family, and first-16-byte hex prefix.
#[must_use]
pub fn format_binary_file_metadata(display_path: &Path, extension: &str, bytes: &[u8]) -> String {
    format_binary_file_metadata_with_size(display_path, extension, bytes, bytes.len() as u64)
}

/// Format a factual binary-file error message using a sampled header slice and an explicit total file size.
#[must_use]
pub fn format_binary_file_metadata_with_size(
    display_path: &Path,
    extension: &str,
    head_bytes: &[u8],
    total_size: u64,
) -> String {
    let mime = infer::get(head_bytes).map(|kind| kind.mime_type());
    let magic = detect_magic_family(head_bytes);

    let type_desc = match (mime, magic) {
        (Some(m), Some(family)) => format!("{m} ({family})"),
        (Some(m), None) => m.to_owned(),
        (None, Some(family)) => family.to_owned(),
        (None, None) if !extension.is_empty() => format!("binary (.{extension})"),
        (None, None) => "application/octet-stream".to_owned(),
    };

    let head_prefix = head_bytes
        .get(..head_bytes.len().min(16))
        .unwrap_or(head_bytes);
    let mut hex = String::with_capacity(head_prefix.len() * 3);
    for (idx, b) in head_prefix.iter().enumerate() {
        if idx > 0 {
            hex.push(' ');
        }
        write!(&mut hex, "{b:02x}").ok();
    }

    if hex.is_empty() {
        format!(
            "Binary file cannot be displayed as text: {} ({total_size} bytes, detected type: {type_desc}).",
            display_path.display()
        )
    } else {
        format!(
            "Binary file cannot be displayed as text: {} ({total_size} bytes, detected type: {type_desc}, head hex: {hex}).",
            display_path.display()
        )
    }
}

fn detect_magic_family(bytes: &[u8]) -> Option<&'static str> {
    if bytes.starts_with(b"\x7FELF") {
        return Some("ELF executable/object");
    }
    if bytes.starts_with(b"MZ") {
        return Some("Windows PE/DOS executable");
    }
    if bytes.starts_with(&[0xFE, 0xED, 0xFA, 0xCE])
        || bytes.starts_with(&[0xFE, 0xED, 0xFA, 0xCF])
        || bytes.starts_with(&[0xCE, 0xFA, 0xED, 0xFE])
        || bytes.starts_with(&[0xCF, 0xFA, 0xED, 0xFE])
        || bytes.starts_with(&[0xCA, 0xFE, 0xBA, 0xBE])
    {
        return Some("Mach-O / Java class binary");
    }
    if bytes.starts_with(b"\x00asm") {
        return Some("WebAssembly (WASM)");
    }
    if bytes.starts_with(b"Rar!\x1A\x07") {
        return Some("RAR archive");
    }
    if bytes.starts_with(b"7z\xBC\xAF\x27\x1C") {
        return Some("7-Zip archive");
    }
    if bytes.starts_with(b"BZh") {
        return Some("bzip2 stream");
    }
    if bytes.starts_with(&[0xFD, 0x37, 0x7A, 0x58, 0x5A, 0x00]) {
        return Some("XZ stream");
    }
    None
}
