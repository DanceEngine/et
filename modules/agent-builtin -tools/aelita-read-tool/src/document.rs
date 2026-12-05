//! Office, OpenDocument, RTF, and EPUB extraction via `anydoc`.
//!
//! CSV is intentionally excluded so `.csv` files remain editable plain text
//! handled by the standard line-window reader. PDF is handled directly via
//! `pdf-inspector` in `pdf.rs` to preserve per-page mixed/scanned reporting.

use std::path::Path;
use std::time::Duration;

use anydoc::{ConvertError, Format, to_markdown_bytes};

use super::pdf::run_text_extraction;

pub const MAX_DOCUMENT_BYTES: usize = 50 * 1024 * 1024;
pub const DOCUMENT_PROCESS_TIMEOUT: Duration = Duration::from_secs(60);

/// Detect an Office / ODF / RTF / EPUB document format suitable for `anydoc`.
///
/// Returns `None` for plain text, CSV, PDF, plain ZIP archives, and unknown binary formats.
#[must_use]
pub fn detect_anydoc_format(bytes: &[u8], extension: &str) -> Option<Format> {
    if let Some(format) = Format::from_bytes(bytes).filter(|fmt| is_routed_format(*fmt)) {
        return Some(format);
    }
    Format::from_extension(extension).filter(|fmt| is_routed_format(*fmt))
}

fn is_routed_format(format: Format) -> bool {
    !matches!(format, Format::Csv | Format::Pdf)
}

#[must_use]
pub fn format_label(format: Format) -> &'static str {
    match format {
        Format::Doc => "DOC",
        Format::Docx => "DOCX",
        Format::Odt => "ODT",
        Format::Ppt => "PPT",
        Format::Pptx => "PPTX",
        Format::Rtf => "RTF",
        Format::Epub => "EPUB",
        Format::Excel => "Excel",
        Format::Ods => "ODS",
        Format::Odp => "ODP",
        Format::Pdf => "PDF",
        Format::Csv => "CSV",
    }
}

/// Extract GitHub-Flavored Markdown text from a supported document format off the async runtime.
pub async fn extract_office_document(
    file_bytes: Vec<u8>,
    path: &Path,
    format: Format,
) -> Result<String, String> {
    let label = format_label(format);
    let size_bytes = file_bytes.len();
    run_text_extraction(
        file_bytes,
        path,
        label,
        MAX_DOCUMENT_BYTES,
        DOCUMENT_PROCESS_TIMEOUT,
        move |bytes| extract_anydoc_sync(&bytes, format, label, size_bytes),
    )
    .await
}

fn extract_anydoc_sync(
    bytes: &[u8],
    format: Format,
    label: &str,
    size_bytes: usize,
) -> Result<String, String> {
    match to_markdown_bytes(bytes, Some(format)) {
        Ok(markdown) => {
            if markdown.trim().is_empty() {
                let size_kb = size_bytes as f64 / 1024.0;
                Ok(format!(
                    "[{label} document ({size_kb:.1} KB): no extractable text content.]"
                ))
            } else {
                Ok(markdown)
            }
        }
        Err(ConvertError::Encrypted) => Err(format!(
            "{label} document is encrypted or password-protected and cannot be read without decryption."
        )),
        Err(ConvertError::ResourceLimit { limit, detail }) => Err(format!(
            "{label} document exceeded safety limit ({limit}): {detail}"
        )),
        Err(ConvertError::Malformed {
            part: Some(part),
            detail,
        }) => Err(format!(
            "Failed to parse {label} document ({part}): {detail}"
        )),
        Err(ConvertError::Malformed { part: None, detail }) => {
            Err(format!("Failed to parse {label} document: {detail}"))
        }
        Err(ConvertError::MissingPart { part }) => Err(format!(
            "{label} document is missing required part '{part}'."
        )),
        Err(other) => Err(format!("Failed to extract text from {label}: {other}")),
    }
}
