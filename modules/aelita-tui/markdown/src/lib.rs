//! 终端 Markdown 渲染入口，支持增量追加、源位置和可复制的表格与代码块。
// 本文件由 Aelita 从上游终端组件移植并修改，来源与许可见工作区 NOTICE。

#![deny(clippy::indexing_slicing)]

mod buffers;
pub mod checkpoint;
mod colors;
mod commonmark;
mod hyperlinks;
mod latex;
mod latex_delimiters;
mod mermaid;
mod open_code_highlighter;
mod output;
mod parse;
mod render;
mod source_map;
pub mod streaming;
pub mod style;
mod syntax;
mod url_scan;

pub use crate::commonmark::inline_reference_links;
pub use aelita_tui_text::{grapheme_display_width, is_keycap_sequence};
pub use buffers::{
    BlockQuoteCopyMeta, CellJoin, MarkdownBuffers, TableCellCopy, TableCopyMeta,
    strip_one_blockquote_level,
};
pub use checkpoint::{Checkpoint, CheckpointKind};
pub use colors::{ColorLevel, adapt_color, adapt_style, polarity_safe_syntax_ansi};
pub use latex_delimiters::{LatexDelimiterNormalizer, normalize_latex_delimiters};
pub use output::{CodeBlockSpan, HyperlinkTarget, MarkdownRenderOutput, MarkdownRenderView};
pub use parse::{MarkdownParser, ParsedMarkdown};
pub use source_map::SourceMap;
pub use streaming::StreamingMarkdownRenderer;
pub use style::{MarkdownStyle, TableBorders};
pub use syntax::{SyntaxError, Syntect};

/// Render markdown to ratatui Lines with full output including checkpoint.
/// Runs the `url_scan` pass after parsing so the output's `hyperlinks` matches what `StreamingMarkdownRenderer::finish()` produces for the same input.
/// The scan detects plain URLs: the pretty-mode `(url)` suffix and bare URLs in prose.
pub fn render_markdown_ratatui_full(
    text: &str,
    ms: MarkdownStyle,
    pretty: bool,
    syntect: Option<&Syntect>,
) -> (MarkdownRenderOutput, Option<Checkpoint>) {
    let mut buffers = MarkdownBuffers::new();
    render_markdown_ratatui_with_buffers(text, ms, pretty, &mut buffers, syntect)
}

/// Render markdown to ratatui Lines, reusing the provided buffers.
pub fn render_markdown_ratatui_with_buffers(
    text: &str,
    ms: MarkdownStyle,
    pretty: bool,
    buffers: &mut MarkdownBuffers,
    syntect: Option<&Syntect>,
) -> (MarkdownRenderOutput, Option<Checkpoint>) {
    render_markdown_ratatui_with_buffers_width(text, ms, pretty, buffers, syntect, None)
}

/// Render markdown to ratatui Lines, reusing the provided buffers, with an optional maximum table width.
pub fn render_markdown_ratatui_with_buffers_width(
    text: &str,
    ms: MarkdownStyle,
    pretty: bool,
    buffers: &mut MarkdownBuffers,
    syntect: Option<&Syntect>,
    max_table_width: Option<usize>,
) -> (MarkdownRenderOutput, Option<Checkpoint>) {
    // Normalize `\(…\)`/`\[…\]`/`\begin{equation}` to `$`/`$$` before parsing, so the math handlers see one form, table cells included
    // All offsets are in normalized space; `StreamingMarkdownRenderer` normalizes as input arrives, so its stored source matches
    // Streaming tail renders (`render_markdown_ratatui_with_link_id`) do not re-normalize; they receive already-normalized source
    let (normalized, normalizer) =
        latex_delimiters::LatexDelimiterNormalizer::normalize_one_shot(text);
    let mut parsed = MarkdownParser::new(&normalized, ms, buffers, syntect)
        .max_table_width(max_table_width)
        .parse();
    let next_link_id = parsed.next_link_id;
    let (mut output, checkpoint) = parsed.render_ratatui(pretty);
    // Remap line_source_map from normalized coordinates back to raw source lines after `build_code_block_spans` finishes
    if normalizer.has_line_drops() {
        for src_line in &mut output.line_source_map {
            *src_line = normalizer.raw_line_for(*src_line);
        }
    }
    // Mirror `StreamingMarkdownRenderer::finish()` so a one-shot render gets the same hyperlinks a `push_and_render` + `finish()` sequence would
    let (extra_links, _post_scan_next_id) =
        url_scan::detect_plain_urls(&output.lines, &output.hyperlinks, next_link_id);
    output.hyperlinks.extend(extra_links);
    output
        .hyperlinks
        .sort_by_key(|h| (h.line_index, h.column_range.start));
    (output, checkpoint)
}

/// Render markdown to ratatui Lines and provide `next_link_id` so the streaming renderer can resume link ID assignment across tail re-renders.
/// Only the streaming tail re-render passes `Some(cache)`; `finish()` and non-streaming callers pass `None`.
#[allow(clippy::too_many_arguments)]
pub(crate) fn render_markdown_ratatui_with_link_id(
    text: &str,
    ms: MarkdownStyle,
    pretty: bool,
    buffers: &mut MarkdownBuffers,
    syntect: Option<&Syntect>,
    max_table_width: Option<usize>,
    link_id_start: u32,
    collapse_soft_breaks: bool,
    open_code: Option<&mut open_code_highlighter::OpenCodeHighlighter>,
) -> (MarkdownRenderOutput, Option<Checkpoint>, u32) {
    let mut parsed = MarkdownParser::new(text, ms, buffers, syntect)
        .max_table_width(max_table_width)
        .link_id_start(link_id_start)
        .collapse_soft_breaks(collapse_soft_breaks)
        .open_code(open_code)
        .parse();

    // There can be multiple links in a tail, so next_link_id is returned
    let next_link_id = parsed.next_link_id;
    let (output, checkpoint) = parsed.render_ratatui(pretty);
    (output, checkpoint, next_link_id)
}

/// Render markdown to an ANSI-styled string.
pub fn render_markdown(
    text: &str,
    ms: MarkdownStyle,
    pretty: bool,
    syntect: Option<&Syntect>,
) -> (String, SourceMap) {
    let mut buffers = MarkdownBuffers::new();
    let normalized = latex_delimiters::normalize_latex_delimiters(text);
    MarkdownParser::new(&normalized, ms, &mut buffers, syntect)
        .parse()
        .render_ansi(pretty)
}

/// Render markdown to ratatui Lines (simple API).
pub fn render_markdown_ratatui(
    text: &str,
    ms: MarkdownStyle,
    pretty: bool,
    syntect: Option<&Syntect>,
) -> (Vec<ratatui::text::Line<'static>>, Vec<usize>) {
    let (out, _checkpoint) = render_markdown_ratatui_full(text, ms, pretty, syntect);
    (out.lines, out.line_source_map)
}
