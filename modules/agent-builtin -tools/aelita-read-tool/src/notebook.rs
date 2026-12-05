//! Jupyter Notebook (`.ipynb`) structured text extraction.
//!
//! Renders cell types, execution counts, source code, and text/error outputs
//! (with ANSI escape sequences stripped) while folding noisy notebook metadata
//! and inline base64 image blobs.

use std::fmt::Write as _;

use serde_json::{Map, Value};
use strip_ansi_escapes::strip_str;

const MAX_CELL_OUTPUT_BYTES: usize = 16 * 1024;

/// Try to parse `bytes` as a Jupyter Notebook and render structured text.
///
/// Returns `None` if `bytes` is not valid `.ipynb` JSON with a `cells` array,
/// allowing callers to fall back to regular text reading so malformed JSON can
/// still be inspected and repaired.
#[must_use]
pub fn try_extract_notebook_markdown(bytes: &[u8]) -> Option<String> {
    let json_bytes = bytes.strip_prefix(&[0xEF, 0xBB, 0xBF]).unwrap_or(bytes);
    let root: Value = serde_json::from_slice(json_bytes).ok()?;
    let cells = root.get("cells")?.as_array()?;

    let language = root.get("metadata").and_then(|m| {
        m.get("kernelspec")
            .and_then(|k| k.get("language"))
            .and_then(Value::as_str)
            .or_else(|| {
                m.get("language_info")
                    .and_then(|l| l.get("name"))
                    .and_then(Value::as_str)
            })
    });

    let mut out = String::new();
    match language {
        Some(lang) if !lang.is_empty() => {
            writeln!(
                &mut out,
                "[Jupyter Notebook: {} cell(s), language: {lang}]",
                cells.len()
            )
            .ok();
        }
        _ => {
            writeln!(&mut out, "[Jupyter Notebook: {} cell(s)]", cells.len()).ok();
        }
    }

    for (idx, cell) in cells.iter().enumerate() {
        let cell_num = idx + 1;
        let cell_type = cell
            .get("cell_type")
            .and_then(Value::as_str)
            .unwrap_or("unknown");

        out.push('\n');
        match cell.get("execution_count").and_then(Value::as_i64) {
            Some(exec) => {
                writeln!(
                    &mut out,
                    "--- Cell {cell_num} [{cell_type}, exec={exec}] ---"
                )
                .ok();
            }
            None => {
                writeln!(&mut out, "--- Cell {cell_num} [{cell_type}] ---").ok();
            }
        }

        if let Some(source) = cell.get("source").and_then(extract_json_string_or_lines) {
            out.push_str(source.trim_end_matches('\n'));
            out.push('\n');
        }

        if let Some(attachments) = cell.get("attachments").and_then(Value::as_object) {
            render_cell_attachments(&mut out, attachments);
        }

        if let Some(outputs) = cell.get("outputs").and_then(Value::as_array) {
            for output in outputs {
                render_cell_output(&mut out, output);
            }
        }
    }

    Some(out.trim_end().to_owned())
}

fn render_cell_attachments(out: &mut String, attachments: &Map<String, Value>) {
    for (name, mime_map) in attachments {
        if let Some(obj) = mime_map.as_object() {
            for (mime, payload) in obj {
                let raw_len = extract_json_string_or_lines(payload).map_or(0, |s| s.len());
                let approx_kb = (raw_len * 3 / 4) as f64 / 1024.0;
                writeln!(
                    out,
                    "[attachment: {name} ({mime}, ~{approx_kb:.1} KB data omitted)]"
                )
                .ok();
            }
        } else {
            writeln!(out, "[attachment: {name}]").ok();
        }
    }
}

fn is_weak_text_plain_stub(text: &str) -> bool {
    let trimmed = text.trim();
    if trimmed.is_empty() {
        return true;
    }
    trimmed.starts_with('<')
        && trimmed.ends_with('>')
        && (trimmed.contains(" object")
            || trimmed.contains("Figure ")
            || trimmed.contains("Styler"))
}

fn render_cell_output(out: &mut String, output: &Value) {
    let output_type = output
        .get("output_type")
        .and_then(Value::as_str)
        .unwrap_or("unknown");

    match output_type {
        "stream" => {
            let stream_name = output
                .get("name")
                .and_then(Value::as_str)
                .unwrap_or("stdout");
            if let Some(raw) = output.get("text").and_then(extract_json_string_or_lines) {
                let clean = strip_str(&raw);
                writeln!(out, "[output: stream/{stream_name}]").ok();
                push_capped_output(out, clean.trim_end_matches('\n'));
            }
        }
        "execute_result" | "display_data" => {
            let Some(data) = output.get("data").and_then(Value::as_object) else {
                return;
            };
            let mut emitted_text = false;
            let plain_raw = data
                .get("text/plain")
                .and_then(extract_json_string_or_lines);
            let md_raw = data
                .get("text/markdown")
                .and_then(extract_json_string_or_lines)
                .filter(|s| !s.trim().is_empty());
            let html_raw = data
                .get("text/html")
                .and_then(extract_json_string_or_lines)
                .filter(|s| !s.trim().is_empty());

            let chosen: Option<(&str, String)> = match plain_raw {
                Some(plain) if !is_weak_text_plain_stub(&plain) => Some(("text/plain", plain)),
                plain_opt => {
                    if let Some(md) = md_raw {
                        Some(("text/markdown", md))
                    } else if let Some(html) = html_raw {
                        Some(("text/html", html))
                    } else {
                        plain_opt.map(|p| ("text/plain", p))
                    }
                }
            };
            if let Some((key, raw)) = chosen {
                let clean = strip_str(&raw);
                writeln!(out, "[output: {output_type} ({key})]").ok();
                push_capped_output(out, clean.trim_end_matches('\n'));
                emitted_text = true;
            }
            for (mime, payload) in data {
                if mime.starts_with("image/") {
                    let b64_len = extract_json_string_or_lines(payload).map_or(0, |s| s.len());
                    let approx_kb = (b64_len * 3 / 4) as f64 / 1024.0;
                    writeln!(
                        out,
                        "[output: {output_type} ({mime}, ~{approx_kb:.1} KB image data omitted)]"
                    )
                    .ok();
                    emitted_text = true;
                }
            }
            if !emitted_text && !data.is_empty() {
                let keys: Vec<&str> = data.keys().map(String::as_str).collect();
                writeln!(
                    out,
                    "[output: {output_type} (MIME types: {})]",
                    keys.join(", ")
                )
                .ok();
            }
        }
        "error" => {
            let ename = output
                .get("ename")
                .and_then(Value::as_str)
                .unwrap_or("Error");
            let evalue = output
                .get("evalue")
                .and_then(Value::as_str)
                .unwrap_or("(no error message)");
            writeln!(out, "[output: error {ename}: {evalue}]").ok();
            if let Some(tb) = output.get("traceback").and_then(Value::as_array) {
                let mut joined = String::new();
                for line in tb {
                    if let Some(s) = line.as_str() {
                        if !joined.is_empty() {
                            joined.push('\n');
                        }
                        joined.push_str(&strip_str(s));
                    }
                }
                if !joined.is_empty() {
                    push_capped_output(out, &joined);
                }
            }
        }
        other => {
            writeln!(out, "[output: {other}]").ok();
        }
    }
}

fn push_capped_output(out: &mut String, text: &str) {
    if text.len() <= MAX_CELL_OUTPUT_BYTES {
        out.push_str(text);
        out.push('\n');
        return;
    }
    let mut cut = MAX_CELL_OUTPUT_BYTES;
    while cut > 0 && !text.is_char_boundary(cut) {
        cut -= 1;
    }
    if let Some(head) = text.get(..cut) {
        out.push_str(head);
    }
    writeln!(out, "\n[cell output truncated: {} bytes total]", text.len()).ok();
}

fn extract_json_string_or_lines(value: &Value) -> Option<String> {
    if let Some(s) = value.as_str() {
        return Some(s.to_owned());
    }
    let arr = value.as_array()?;
    let mut joined = String::new();
    for item in arr {
        if let Some(part) = item.as_str() {
            joined.push_str(part);
        }
    }
    Some(joined)
}
