//! PDF text extraction and shared off-runtime extraction wrappers for read tools.

use std::fmt::Write as _;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::path::{Path, PathBuf};
use std::time::Duration;

use aelita_tool_runtime::ToolError;
use pdf_inspector::{
    PageMarkdown, PagesExtractionResult, PdfError, detect_pdf_mem, extract_pages_markdown_mem,
};
use tokio::task::spawn_blocking;
use tokio::time::timeout;

use super::metadata::{bytes_to_metadata, is_pdf_magic};
use aelita_tools_core::types::output::{FileContent, ReadFileOutput};

pub const MAX_PDF_BYTES: usize = 50 * 1024 * 1024;
pub const PDF_PROCESS_TIMEOUT: Duration = Duration::from_secs(60);

/// Maximum pages per legacy page-range parse.
pub const PDF_MAX_PAGES_PER_READ: usize = 20;
/// Maximum pages extracted up front on initial window reads (`offset <= 1`) of large PDFs.
const PDF_INITIAL_PAGE_EXTRACT_CAP: u32 = 50;

/// Run a blocking extraction closure with panic isolation and timeout protection.
pub async fn run_blocking_result<T, F>(
    timeout_dur: Duration,
    format_label: &str,
    work: F,
) -> Result<T, String>
where
    T: Send + 'static,
    F: FnOnce() -> Result<T, String> + Send + 'static,
{
    let task = spawn_blocking(move || catch_unwind(AssertUnwindSafe(work)));
    match timeout(timeout_dur, task).await {
        Ok(Ok(Ok(Ok(value)))) => Ok(value),
        Ok(Ok(Ok(Err(err)))) => Err(err),
        Ok(Ok(Err(_panic))) => Err(format!(
            "{format_label} processing failed (internal error)."
        )),
        Ok(Err(err)) => Err(format!("{format_label} processing failed: {err}")),
        Err(_elapsed) => {
            let secs = timeout_dur.as_secs();
            Err(format!(
                "{format_label} processing timed out after {secs}s."
            ))
        }
    }
}

/// Shared async wrapper for document-to-text extraction with size cap, panic isolation, and timeout.
pub async fn run_text_extraction<F>(
    file_bytes: Vec<u8>,
    path: &Path,
    format_label: &str,
    max_bytes: usize,
    timeout_dur: Duration,
    extract_fn: F,
) -> Result<String, String>
where
    F: FnOnce(Vec<u8>) -> Result<String, String> + Send + 'static,
{
    if file_bytes.len() > max_bytes {
        let size_mb = file_bytes.len() as f64 / 1_048_576.0;
        let limit_mb = max_bytes as f64 / 1_048_576.0;
        return Err(format!(
            "{format_label} file is {size_mb:.1} MB, exceeds the {limit_mb:.0} MB limit."
        ));
    }

    tracing::info!(
        size_bytes = file_bytes.len(),
        format_label,
        "processing document"
    );

    let display = path.display().to_string();
    let label = format_label.to_owned();
    let task = spawn_blocking(move || catch_unwind(AssertUnwindSafe(|| extract_fn(file_bytes))));
    match timeout(timeout_dur, task).await {
        Ok(Ok(Ok(Ok(text)))) => Ok(text),
        Err(_elapsed) => {
            let secs = timeout_dur.as_secs();
            Err(format!(
                "{label} processing timed out after {secs}s: {display}"
            ))
        }
        Ok(Ok(Ok(Err(e)))) => Err(e),
        Ok(Ok(Err(_panic))) => Err(format!(
            "{label} processing failed (internal error): {display}"
        )),
        Ok(Err(e)) => Err(format!("{label} processing failed: {e}")),
    }
}

/// Shared async wrapper for document extraction returning [`ReadFileOutput`].
pub async fn run_document_extraction<F>(
    file_bytes: Vec<u8>,
    path: &Path,
    format_label: &str,
    max_bytes: usize,
    timeout_dur: Duration,
    extract_fn: F,
) -> Result<ReadFileOutput, ToolError>
where
    F: FnOnce(Vec<u8>) -> Result<ReadFileOutput, String> + Send + 'static,
{
    if file_bytes.len() > max_bytes {
        let size_mb = file_bytes.len() as f64 / 1_048_576.0;
        let limit_mb = max_bytes as f64 / 1_048_576.0;
        return Ok(ReadFileOutput::FileReadError(format!(
            "{format_label} file is {size_mb:.1} MB, exceeds the {limit_mb:.0} MB limit."
        )));
    }

    tracing::info!(
        size_bytes = file_bytes.len(),
        format_label,
        "processing document"
    );

    let extract_task =
        spawn_blocking(move || catch_unwind(AssertUnwindSafe(|| extract_fn(file_bytes))));
    let result = timeout(timeout_dur, extract_task).await;

    let display = path.display();
    match result {
        Ok(Ok(Ok(Ok(mut output)))) => {
            if let ReadFileOutput::FileContent(ref mut fc) = output {
                fc.absolute_path = path.to_path_buf();
            }
            Ok(output)
        }
        Err(_elapsed) => {
            let secs = timeout_dur.as_secs();
            Ok(ReadFileOutput::FileReadError(format!(
                "{format_label} processing timed out after {secs}s: {display}"
            )))
        }
        Ok(Ok(Ok(Err(e)))) => Ok(ReadFileOutput::FileReadError(e)),
        Ok(Ok(Err(_panic))) => Ok(ReadFileOutput::FileReadError(format!(
            "{format_label} processing failed (internal error): {display}"
        ))),
        Ok(Err(e)) => Ok(ReadFileOutput::FileReadError(format!(
            "{format_label} processing failed: {e}"
        ))),
    }
}

/// Extract Markdown text from PDF bytes using `pdf-inspector`.
///
/// Text-bearing PDFs return per-page Markdown delimited by `--- Page K of N ---`.
/// Mixed PDFs retain all text-bearing pages and explicitly mark pages without a
/// reliable text layer. Scanned/image-only PDFs return a factual summary stating
/// page count, size, and absence of an extractable text layer.
pub async fn extract_pdf_markdown(file_bytes: Vec<u8>, path: &Path) -> Result<String, String> {
    extract_pdf_markdown_windowed(file_bytes, path, None, None).await
}

/// Extract Markdown text from PDF bytes, bounding initial window extraction (`offset <= 1`) on
/// very large PDFs to the first [`PDF_INITIAL_PAGE_EXTRACT_CAP`] pages while surfacing title and
/// OCR/encoding gap metadata.
pub async fn extract_pdf_markdown_windowed(
    file_bytes: Vec<u8>,
    path: &Path,
    offset: Option<i64>,
    limit: Option<usize>,
) -> Result<String, String> {
    let size_bytes = file_bytes.len();
    run_text_extraction(
        file_bytes,
        path,
        "PDF",
        MAX_PDF_BYTES,
        PDF_PROCESS_TIMEOUT,
        move |bytes| extract_pdf_markdown_sync(&bytes, size_bytes, offset, limit),
    )
    .await
}

fn extract_pdf_markdown_sync(
    bytes: &[u8],
    size_bytes: usize,
    offset: Option<i64>,
    limit: Option<usize>,
) -> Result<String, String> {
    let detected = detect_pdf_mem(bytes).ok();
    let title = detected
        .as_ref()
        .and_then(|d| d.title.as_deref())
        .map(str::trim)
        .filter(|t| !t.is_empty());
    let total_doc_pages = detected
        .as_ref()
        .map(|d| d.page_count as usize)
        .filter(|&n| n > 0);

    let use_initial_cap = total_doc_pages
        .is_some_and(|total| total > PDF_INITIAL_PAGE_EXTRACT_CAP as usize)
        && offset.is_none_or(|o| (0..=1).contains(&o))
        && limit.is_none_or(|l| l <= 1_000);

    let page_filter: Option<Vec<u32>> = if use_initial_cap {
        Some((0..PDF_INITIAL_PAGE_EXTRACT_CAP).collect())
    } else {
        None
    };

    let extraction =
        extract_pages_markdown_mem(bytes, page_filter.as_deref()).map_err(format_pdf_error)?;
    let full_page_count = total_doc_pages.unwrap_or(extraction.pages.len());
    render_pdf_pages(
        &extraction,
        size_bytes,
        full_page_count,
        title,
        use_initial_cap,
    )
}

fn format_pdf_error(err: PdfError) -> String {
    match err {
        PdfError::Encrypted => {
            "PDF document is encrypted or password-protected and cannot be read without decryption."
                .to_owned()
        }
        PdfError::NotAPdf(detail) => format!("Invalid PDF file: {detail}"),
        PdfError::InvalidStructure => {
            "PDF document has invalid or corrupted internal structure.".to_owned()
        }
        PdfError::Parse(detail) => format!("Failed to parse PDF: {detail}"),
        PdfError::Io(io_err) => format!("Failed to read PDF: {io_err}"),
    }
}

fn render_pdf_pages(
    extraction: &PagesExtractionResult,
    size_bytes: usize,
    full_page_count: usize,
    title: Option<&str>,
    was_page_capped: bool,
) -> Result<String, String> {
    let rendered_pages = extraction.pages.len();
    if rendered_pages == 0 {
        return Err("PDF has no pages.".to_owned());
    }
    let total_pages = full_page_count.max(rendered_pages);

    let size_kb = size_bytes as f64 / 1024.0;
    let has_any_text = extraction
        .pages
        .iter()
        .any(|page| !page.markdown.trim().is_empty());

    let mut doc_prefix = String::from("[PDF document: ");
    if let Some(t) = title {
        write!(&mut doc_prefix, "\"{t}\", ").ok();
    }
    write!(&mut doc_prefix, "{total_pages} page(s), {size_kb:.1} KB").ok();

    if !has_any_text {
        let reasons = collect_unique_ocr_reasons(&extraction.pages);
        if reasons.is_empty() {
            return Ok(format!(
                "{doc_prefix} — no extractable text layer (scanned or image-only PDF; OCR required).]"
            ));
        }
        return Ok(format!(
            "{doc_prefix} — no extractable text layer (scanned or image-only PDF; detected: {}; OCR required).]",
            reasons.join(", ")
        ));
    }

    let mut out = String::new();
    // Always emit the metadata header for large (>50 page) PDFs regardless of whether
    // `was_page_capped` was active on this read so initial (`offset <= 1`) and continuation
    // (`offset > 1`) reads have identical line numbering without a 2-line shift.
    if title.is_some()
        || !extraction.pages_needing_ocr.is_empty()
        || was_page_capped
        || total_pages > PDF_INITIAL_PAGE_EXTRACT_CAP as usize
    {
        let mut details: Vec<String> = Vec::new();
        if !extraction.pages_needing_ocr.is_empty() {
            let ranges = format_compact_page_ranges(&extraction.pages_needing_ocr);
            details.push(format!(
                "pages without a reliable text layer (OCR required): {ranges}"
            ));
        }
        if was_page_capped && rendered_pages < total_pages {
            details.push(format!(
                "extracted initial pages 1-{rendered_pages} of {total_pages}"
            ));
        }
        if details.is_empty() {
            writeln!(&mut out, "{doc_prefix}]").ok();
        } else {
            writeln!(&mut out, "{doc_prefix} — {}]", details.join("; ")).ok();
        }
    }

    for page in &extraction.pages {
        if !out.is_empty() {
            out.push('\n');
        }
        let page_num = page.page + 1;
        writeln!(&mut out, "--- Page {page_num} of {total_pages} ---").ok();
        let trimmed = page.markdown.trim();
        if trimmed.is_empty() {
            let reason = page
                .ocr_reason
                .as_deref()
                .unwrap_or("scanned / no text layer");
            writeln!(
                &mut out,
                "[Page {page_num}: no extractable text layer ({reason})]"
            )
            .ok();
        } else {
            if page.needs_ocr {
                let reason = page
                    .ocr_reason
                    .as_deref()
                    .unwrap_or("unreliable font encoding");
                writeln!(
                    &mut out,
                    "[Note: page {page_num} text layer flagged as unreliable ({reason})]"
                )
                .ok();
            }
            out.push_str(trimmed);
            out.push('\n');
        }
    }

    if was_page_capped && rendered_pages < total_pages {
        writeln!(
            &mut out,
            "\n[Note: extracted initial pages 1-{rendered_pages} of {total_pages} pages; request a later offset to extract remaining pages.]"
        )
        .ok();
    }

    Ok(out.trim_end().to_owned())
}

fn collect_unique_ocr_reasons(pages: &[PageMarkdown]) -> Vec<&str> {
    let mut reasons: Vec<&str> = Vec::new();
    for page in pages {
        if let Some(reason) = page.ocr_reason.as_deref()
            && !reasons.contains(&reason)
        {
            reasons.push(reason);
        }
    }
    reasons
}

fn format_compact_page_ranges(pages: &[u32]) -> String {
    let mut sorted = pages.to_vec();
    sorted.sort_unstable();
    sorted.dedup();
    let mut ranges: Vec<String> = Vec::new();
    let mut iter = sorted.into_iter().peekable();
    while let Some(start) = iter.next() {
        let mut end = start;
        while iter.next_if_eq(&(end + 1)).is_some() {
            end += 1;
        }
        if end > start {
            ranges.push(format!("{start}-{end}"));
        } else {
            ranges.push(start.to_string());
        }
    }
    ranges.join(", ")
}

/// Legacy baseline `B0` PDF handler retained only when `native_format_extractors` is disabled.
pub async fn handle_pdf_legacy(
    file_bytes: Vec<u8>,
    path: &Path,
) -> Result<ReadFileOutput, ToolError> {
    run_document_extraction(
        file_bytes,
        path,
        "PDF",
        MAX_PDF_BYTES,
        PDF_PROCESS_TIMEOUT,
        move |bytes| {
            let extraction = extract_pages_markdown_mem(&bytes, None).map_err(format_pdf_error)?;
            let page_count = extraction.pages.len();
            if page_count == 0 {
                return Err("PDF has no pages".to_owned());
            }
            if page_count > 10 {
                return Err(format!(
                    "PDF has {page_count} pages which exceeds the 10 page auto-read limit."
                ));
            }
            let mut text = String::new();
            for (i, page) in extraction.pages.iter().enumerate() {
                if i > 0 {
                    text.push('\n');
                }
                let page_num = page.page + 1;
                writeln!(&mut text, "--- Page {page_num} ---").ok();
                text.push_str(page.markdown.trim_end());
            }
            Ok(raw_text_to_file_content(text))
        },
    )
    .await
}

/// Parse a page range specification into sorted, deduplicated 0-based page indices.
pub fn parse_page_range(spec: &str, page_count: usize) -> Result<Vec<usize>, String> {
    let mut pages = Vec::new();
    for part in spec.split(',') {
        let part = part.trim();
        if part.is_empty() {
            continue;
        }
        if let Some((start_raw, end_raw)) = part.split_once('-') {
            let start_trimmed = start_raw.trim();
            let start: usize = start_trimmed
                .parse()
                .map_err(|_err| format!("invalid page number: '{start_trimmed}'"))?;
            let end_trimmed = end_raw.trim();
            let end = if end_trimmed.is_empty() {
                page_count
            } else {
                end_trimmed
                    .parse()
                    .map_err(|_err| format!("invalid page number: '{end_trimmed}'"))?
            };
            if start < 1 || start > page_count {
                return Err(format!(
                    "page {start} out of range (document has {page_count} pages)"
                ));
            }
            if start > end {
                return Err(format!(
                    "invalid page range: {start}-{end} (start must be ≤ end)"
                ));
            }
            let end = end.min(page_count);
            for p in start..=end {
                pages.push(p - 1);
            }
        } else {
            let p: usize = part
                .parse()
                .map_err(|_err| format!("invalid page number: '{part}'"))?;
            if p < 1 || p > page_count {
                return Err(format!(
                    "page {p} out of range (document has {page_count} pages)"
                ));
            }
            pages.push(p - 1);
        }
    }
    pages.sort_unstable();
    pages.dedup();
    let count = pages.len();
    if count > PDF_MAX_PAGES_PER_READ {
        return Err(format!(
            "requested {count} pages, maximum is {PDF_MAX_PAGES_PER_READ} per call"
        ));
    }
    if pages.is_empty() {
        return Err("no pages specified".to_owned());
    }
    Ok(pages)
}

pub fn raw_text_to_file_content(text: String) -> ReadFileOutput {
    let total_lines = text.matches('\n').count() + 1;
    let mut content = String::new();
    for (i, line) in text.split('\n').enumerate() {
        if i > 0 {
            content.push('\n');
        }
        let line_num = i + 1;
        write!(&mut content, "{line_num}\u{2192}{line}").ok();
    }

    ReadFileOutput::FileContent(FileContent {
        content,
        content_concise: None,
        absolute_path: PathBuf::new(),
        offset: None,
        limit: None,
        raw_output: text,
        total_lines,
        extracted_images: Vec::new(),
    })
}

/// Plain text from all PDF pages in the `Read` format.
pub fn extract_pdf_plain_text_cursor(bytes: Vec<u8>) -> Result<String, String> {
    let extraction = extract_pages_markdown_mem(&bytes, None).map_err(format_pdf_error)?;
    let total_pages = extraction.pages.len();
    if total_pages == 0 {
        return Err("PDF has no pages".to_owned());
    }
    let mut text = String::new();
    for (i, page) in extraction.pages.iter().enumerate() {
        if i > 0 {
            text.push('\n');
        }
        let page_num = page.page + 1;
        text.push_str(page.markdown.trim_end());
        text.push_str("\n\n");
        writeln!(&mut text, "-- {page_num} of {total_pages} --").ok();
        if i + 1 < total_pages {
            text.push('\n');
        }
    }
    Ok(text)
}

/// Three-tier PDF detection: infer metadata, magic bytes, or extension.
pub fn is_pdf_file(file_bytes: &[u8], extension: &str) -> bool {
    bytes_to_metadata(file_bytes).is_ok_and(|m| m.is_pdf())
        || is_pdf_magic(file_bytes)
        || extension == "pdf"
}

/// Minimal multi-page PDF fixture.
pub fn make_test_pdf(page_texts: &[&str]) -> Vec<u8> {
    let mut pdf = Vec::new();
    pdf.extend_from_slice(b"%PDF-1.4\n");

    let mut offsets = Vec::new();

    offsets.push(pdf.len());
    pdf.extend_from_slice(b"1 0 obj\n<< /Type /Catalog /Pages 2 0 R >>\nendobj\n");

    let page_count = page_texts.len();
    let kids: Vec<String> = (0..page_count)
        .map(|i| {
            let obj_num = 3 + i * 3;
            format!("{obj_num} 0 R")
        })
        .collect();
    offsets.push(pdf.len());
    let joined_kids = kids.join(" ");
    let pages_obj =
        format!("2 0 obj\n<< /Type /Pages /Kids [{joined_kids}] /Count {page_count} >>\nendobj\n");
    pdf.extend_from_slice(pages_obj.as_bytes());

    for (i, text) in page_texts.iter().enumerate() {
        let page_obj = 3 + i * 3;
        let content_obj = 4 + i * 3;
        let font_obj = 5 + i * 3;

        let stream_content = format!("BT /F1 12 Tf 72 720 Td ({text}) Tj ET");
        let stream_len = stream_content.len();

        offsets.push(pdf.len());
        pdf.extend_from_slice(
            format!(
                "{page_obj} 0 obj\n<< /Type /Page /Parent 2 0 R /MediaBox [0 0 612 792] \
                 /Contents {content_obj} 0 R /Resources << /Font << /F1 {font_obj} 0 R >> >> >>\nendobj\n"
            )
            .as_bytes(),
        );

        offsets.push(pdf.len());
        pdf.extend_from_slice(
            format!(
                "{content_obj} 0 obj\n<< /Length {stream_len} >>\nstream\n{stream_content}\nendstream\nendobj\n"
            )
            .as_bytes(),
        );

        offsets.push(pdf.len());
        pdf.extend_from_slice(
            format!(
                "{font_obj} 0 obj\n<< /Type /Font /Subtype /Type1 /BaseFont /Helvetica >>\nendobj\n"
            )
            .as_bytes(),
        );
    }

    let xref_offset = pdf.len();
    let total_objects = 2 + page_count * 3 + 1;
    pdf.extend_from_slice(format!("xref\n0 {total_objects}\n").as_bytes());
    pdf.extend_from_slice(b"0000000000 65535 f \n");
    for offset in &offsets {
        pdf.extend_from_slice(format!("{offset:010} 00000 n \n").as_bytes());
    }

    pdf.extend_from_slice(
        format!(
            "trailer\n<< /Size {total_objects} /Root 1 0 R >>\nstartxref\n{xref_offset}\n%%EOF\n"
        )
        .as_bytes(),
    );

    pdf
}
