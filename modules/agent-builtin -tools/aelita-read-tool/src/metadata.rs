//! Magic-byte metadata inspection shared by read tools.

use std::path::Path;
use std::str;

use aelita_tool_runtime::ToolError;

/// Metadata extracted from file bytes via magic-byte inspection.
#[derive(Debug, Clone)]
pub struct FileMetadata {
    pub size: usize,
    pub mime_type: String,
}

impl FileMetadata {
    pub fn is_image(&self) -> bool {
        self.mime_type.starts_with("image/")
    }

    pub fn is_pdf(&self) -> bool {
        self.mime_type == "application/pdf"
    }
}

const PDF_MAGIC: &[u8; 5] = b"%PDF-";
const EMPTY_BYTES: &[u8] = &[];

pub fn is_pdf_magic(bytes: &[u8]) -> bool {
    bytes.get(..5) == Some(PDF_MAGIC.as_slice())
}

/// Infer file metadata (MIME type, size) from raw bytes using magic-byte inspection.
pub fn bytes_to_metadata(file_bytes: &[u8]) -> Result<FileMetadata, ToolError> {
    let size = file_bytes.len();
    let data = infer::get(file_bytes).ok_or_else(|| {
        ToolError::invalid_arguments("failed to infer file type from magic bytes")
    })?;

    Ok(FileMetadata {
        size,
        mime_type: data.mime_type().to_owned(),
    })
}

/// Whether `read_file` may embed `bytes` as a conversation image.
///
/// `.svg` / `image/svg+xml`, and an incomplete PNG prefix followed by SVG markup,
/// stay on the text path. GIF, JPEG, and a complete PNG still embed.
pub fn should_embed_as_conversation_image(path: &Path, bytes: &[u8], mime: &str) -> bool {
    if !mime.starts_with("image/") {
        return false;
    }
    if is_svg_path_or_mime(path, mime) || looks_like_truncated_png_with_svg_suffix(bytes) {
        return false;
    }
    true
}

fn is_svg_path_or_mime(path: &Path, mime: &str) -> bool {
    mime.eq_ignore_ascii_case("image/svg+xml")
        || path
            .extension()
            .and_then(|e| e.to_str())
            .is_some_and(|ext| ext.eq_ignore_ascii_case("svg"))
}

fn looks_like_truncated_png_with_svg_suffix(bytes: &[u8]) -> bool {
    if !bytes.starts_with(PNG_SIGNATURE) {
        return false;
    }
    let suffix = skip_complete_png_chunks(bytes);
    !suffix.is_empty() && extract_svg_text(bytes).is_some()
}

const PNG_SIGNATURE: &[u8] = b"\x89PNG\r\n\x1a\n";

/// Bytes after every complete PNG chunk.
fn skip_complete_png_chunks(bytes: &[u8]) -> &[u8] {
    if !bytes.starts_with(PNG_SIGNATURE) {
        return bytes;
    }
    let mut i = PNG_SIGNATURE.len();
    while let Some(header_end) = i.checked_add(8) {
        let Some(&[l0, l1, l2, l3, t0, t1, t2, t3]) = bytes.get(i..header_end) else {
            break;
        };
        let len = u32::from_be_bytes([l0, l1, l2, l3]) as usize;
        let is_iend = [t0, t1, t2, t3] == *b"IEND";
        let Some(chunk_end) = header_end.checked_add(4).and_then(|n| n.checked_add(len)) else {
            break;
        };
        if chunk_end > bytes.len() {
            break;
        }
        i = chunk_end;
        if is_iend {
            break;
        }
    }
    bytes.get(i..).map_or(EMPTY_BYTES, |tail| tail)
}

/// SVG markup, including after a leading PNG thumbnail.
pub fn extract_svg_text(bytes: &[u8]) -> Option<String> {
    let suffix = skip_complete_png_chunks(bytes);
    if let Some(xml) = find_ignore_ascii_case(suffix, b"<?xml") {
        let text = str::from_utf8(suffix.get(xml..)?).ok()?;
        if text.contains("<svg") || text.contains("<SVG") {
            return Some(text.to_owned());
        }
    }
    let svg = find_ignore_ascii_case(suffix, b"<svg")?;
    str::from_utf8(suffix.get(svg..)?).ok().map(str::to_owned)
}

fn find_ignore_ascii_case(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    haystack
        .windows(needle.len())
        .position(|window| window.eq_ignore_ascii_case(needle))
}
