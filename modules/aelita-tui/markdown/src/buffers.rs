//! 跨帧复用解析缓冲，保存原文范围、表格、代码块和链接。
// 本文件由 Aelita 从上游终端组件移植并修改，来源与许可见工作区 NOTICE。

use std::ops::Range;
use std::sync::Arc;

use anstyle::Style as AnsiStyle;
use ratatui::text::Line;
use syntect::highlighting::Style as SyntectStyle;

/// A range of text with optional styling.
#[derive(Debug, Clone)]
pub struct Highlight {
    pub style: Option<AnsiStyle>,
    pub range: Range<usize>,
}

/// Syntax-highlighted code block replacement.
///
/// The raw spans render to either ANSI strings or ratatui Lines on demand.
#[derive(Debug, Clone)]
pub struct Replace {
    /// Raw highlighted spans; each inner Vec is one line of the code block.
    pub highlighted: Vec<Vec<(SyntectStyle, String)>>,
    /// Source byte range this replaces.
    pub range: Range<usize>,
    /// Enclosing blockquote nesting depth so continuation lines keep their `│ ` (or `> `) prefix.
    pub bq_depth: usize,
}

/// Internal representation of a hyperlink target discovered during parsing.
/// Populated in the `Tag::Link` / `Tag::Image` arm of `MarkdownParser::on_start`.
/// Consumed during rendering to produce public `HyperlinkTarget`s in the output.
#[derive(Debug, Clone)]
pub struct LinkTarget {
    /// Source byte range of the *link text* (not the full `[text](url)` span).
    pub source_range: Range<usize>,
    /// Destination URL.
    pub url: String,
    /// Monotonically increasing identifier assigned during parsing.
    pub id: u32,
}

/// Parse-time record of a closed fenced code block.
/// Only **closed** fences are recorded; an unterminated trailing fence yields no entry.
#[derive(Debug, Clone)]
pub struct CodeBlockMeta {
    /// Fence info string (e.g. `"mermaid"`), verbatim from pulldown-cmark.
    pub info: String,
    /// De-prefixed body content (container markers stripped, CRLF normalized): pulldown's merged body text, the clean code/diagram source.
    pub body: String,
    /// Source byte range of the fence body (delimiter lines excluded).
    pub body_source_range: Range<usize>,
}

/// Parse-time record of a top-level blockquote block.
#[derive(Debug, Clone)]
pub(crate) struct RawBlockQuoteMeta {
    /// Source byte range of the raw top-level blockquote in the normalized document text.
    pub(crate) source_byte_range: Range<usize>,
}

/// Rendered line span and copy-ready Markdown body for a top-level blockquote.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BlockQuoteCopyMeta {
    /// Half-open range of **pre-wrap** rendered lines for this blockquote (`start..end`),
    /// indexing into `MarkdownRenderOutput::lines` / `MarkdownRenderView::lines`.
    pub output_line_range: Range<usize>,
    /// Byte range of the raw blockquote block in the normalized source text.
    pub source_byte_range: Range<usize>,
    /// Markdown text stripped of one outermost leading `>` (and up to one immediately following
    /// space or CommonMark tab column expansion) per line, with resolvable reference links
    /// inlined and raw `&` preserved without HTML entity rewriting.
    pub markdown: Arc<str>,
}

impl BlockQuoteCopyMeta {
    /// Inclusive index of the final pre-wrap rendered line belonging to this blockquote,
    /// or `None` if `output_line_range` is empty.
    pub fn end_line_index(&self) -> Option<usize> {
        self.output_line_range
            .end
            .checked_sub(1)
            .filter(|&end| end >= self.output_line_range.start)
    }
}

/// Strip one outermost CommonMark blockquote marker (up to 3 leading spaces, `>`, and one
/// optional following space or 4-column tab expansion) from each line, normalize CRLF to LF,
/// and drop a single trailing line terminator.
pub fn strip_one_blockquote_level(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    for line in raw.split_inclusive('\n') {
        let (body, has_newline) = match line.strip_suffix('\n') {
            Some(without_lf) => (without_lf.strip_suffix('\r').unwrap_or(without_lf), true),
            None => (line, false),
        };
        let trimmed = body.trim_start_matches(' ');
        let spaces = body.len() - trimmed.len();
        match trimmed.strip_prefix('>').filter(|_| spaces <= 3) {
            Some(after_gt) => match after_gt.strip_prefix(' ') {
                Some(rest) => {
                    out.push_str(rest);
                }
                None => match after_gt.strip_prefix('\t') {
                    Some(rest) => {
                        let col_after_gt = spaces + 1;
                        let tab_spaces = 4 - (col_after_gt % 4);
                        for _ in 0..tab_spaces.saturating_sub(1) {
                            out.push(' ');
                        }
                        out.push_str(rest);
                    }
                    None => {
                        out.push_str(after_gt);
                    }
                },
            },
            None => {
                out.push_str(body);
            }
        }
        if has_newline {
            out.push('\n');
        }
    }
    if out.ends_with('\n') {
        out.pop();
    }
    out
}

/// Text transformation for substituting characters (e.g., bullets).
#[derive(Debug, Clone)]
pub struct Transform {
    /// Source byte range to transform.
    pub(crate) range: Range<usize>,
    /// Replacement text.
    pub(crate) to: String,
    /// Apply this transform even in raw (non-pretty) mode.
    /// Invariant: `to.len() == range.end - range.start` and the substitution must stay valid UTF-8 at the same byte offsets.
    /// Violating the invariant panics at `copy_from_slice` or `String::from_utf8` before any bytes escape the renderer.
    pub(crate) force: bool,
}

/// Rendered inline-code span paired with its original outer backtick delimiters (plus any stripped
/// CommonMark boundary padding space) so pretty-mode copy paths can restore backticks verbatim.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InlineCodeBacktickSpan {
    pub line_idx: usize,
    pub byte_range: Range<usize>,
    pub open: String,
    pub close: String,
}

/// Parse-time record of a non-table `Event::Code` span whose outer delimiters were styled with
/// `inline_code_outer`. Projected into [`InlineCodeBacktickSpan`] during ratatui rendering only
/// when both delimiters are actually hidden.
#[derive(Debug, Clone)]
pub struct InlineCodeBacktickTarget {
    pub outer_range: Range<usize>,
    pub inner_range: Range<usize>,
}

/// A styled segment within a table cell.
#[derive(Debug, Clone)]
pub struct CellSpan {
    pub text: String,
    pub bold: bool,
    pub italic: bool,
    pub code: bool,
    pub strike: bool,
    /// Hyperlink (url, id) when this span is inside a `[label](url)` link or autolink inside a table cell.
    /// `None` for plain text.
    pub link: Option<(String, u32)>,
    /// Candidate local file path `(trimmed_text, id)` when this span is inline code outside a link.
    pub inline_code_path: Option<(String, u32)>,
    /// Exact `(open, close)` backtick delimiters for `Event::Code` spans (`None` for plain text and inline-math fallbacks).
    pub code_delims: Option<(String, String)>,
}

impl CellSpan {
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        text: String,
        bold: bool,
        italic: bool,
        code: bool,
        strike: bool,
        link: Option<(String, u32)>,
        inline_code_path: Option<(String, u32)>,
        code_delims: Option<(String, String)>,
    ) -> Self {
        Self {
            text,
            bold,
            italic,
            code,
            strike,
            link,
            inline_code_path,
            code_delims,
        }
    }
}

/// A table cell with styled content.
#[derive(Debug, Clone, Default)]
pub struct StyledCell {
    pub spans: Vec<CellSpan>,
}

impl StyledCell {
    pub fn new() -> Self {
        Self { spans: Vec::new() }
    }

    /// Get plain text content (for width calculation).
    pub fn plain_text(&self) -> String {
        self.spans.iter().map(|s| s.text.as_str()).collect()
    }

    /// Collect cell-local inline-code backtick spans aligned with [`Self::plain_text`].
    pub fn inline_code_backticks(&self) -> Vec<InlineCodeBacktickSpan> {
        let mut out = Vec::new();
        let mut offset = 0usize;
        for span in &self.spans {
            let start = offset;
            let end = offset + span.text.len();
            offset = end;
            if end > start {
                for (open, close) in span.code_delims.iter() {
                    out.push(InlineCodeBacktickSpan {
                        line_idx: 0,
                        byte_range: start..end,
                        open: open.clone(),
                        close: close.clone(),
                    });
                }
            }
        }
        out
    }
}

/// State for buffering table content during parsing.
#[derive(Debug, Clone)]
pub struct TableState {
    /// Column alignments from the table header.
    pub alignments: Vec<pulldown_cmark::Alignment>,
    /// Header row cells.
    pub header: Vec<StyledCell>,
    /// Body rows.
    pub rows: Vec<Vec<StyledCell>>,
    /// Current style state for the cell.
    pub cell_bold: bool,
    pub cell_italic: bool,
    pub cell_code: bool,
    pub cell_strike: bool,
    /// Current link state: `Some((url, id))` while inside a `Tag::Link` / `Tag::Image` inside a table cell.
    /// Text events while this is set produce link-tagged `CellSpan`s so the table renderer can apply link styling and emit `HyperlinkTarget`s.
    pub cell_link: Option<(String, u32)>,
    /// Whether we're in the header section.
    pub in_header: bool,
    /// Source byte range of the entire table.
    pub range: Range<usize>,
}

impl TableState {
    pub fn new(alignments: Vec<pulldown_cmark::Alignment>, start: usize) -> Self {
        Self {
            alignments,
            header: Vec::new(),
            rows: Vec::new(),
            cell_bold: false,
            cell_italic: false,
            cell_code: false,
            cell_strike: false,
            cell_link: None,
            in_header: false,
            range: start..start,
        }
    }

    /// 表头和表体各自持有已开始的行，单元格结束后不再搬移整行。
    fn active_row(&mut self) -> Option<&mut Vec<StyledCell>> {
        if self.in_header {
            Some(&mut self.header)
        } else {
            self.rows.last_mut()
        }
    }

    pub(crate) fn start_cell(&mut self) {
        let Some(row) = self.active_row() else { return };
        row.push(StyledCell::new());
    }

    fn push_span(&mut self, span: CellSpan) {
        let Some(cell) = self.active_row().and_then(|row| row.last_mut()) else {
            return;
        };
        cell.spans.push(span);
    }

    /// Push text with current styling to the cell.
    pub fn push_text(&mut self, text: &str) {
        self.push_span(CellSpan::new(
            text.to_string(),
            self.cell_bold,
            self.cell_italic,
            self.cell_code,
            self.cell_strike,
            self.cell_link.clone(),
            None,
            None,
        ));
    }

    /// Push an inline-code span with current styling (forcing `code = true`) to the cell.
    pub fn push_code(
        &mut self,
        text: &str,
        inline_code_path: Option<(String, u32)>,
        code_delims: (String, String),
    ) {
        self.push_span(CellSpan::new(
            text.to_string(),
            self.cell_bold,
            self.cell_italic,
            true,
            self.cell_strike,
            self.cell_link.clone(),
            inline_code_path,
            Some(code_delims),
        ));
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CellJoin {
    Tight,
    /// Exact source substring omitted between fragments (usually `" "`).
    Gap(String),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TableCellCopy {
    pub text: String,
    pub joins: Vec<CellJoin>,
    pub code_spans: Vec<InlineCodeBacktickSpan>,
}

impl TableCellCopy {
    /// Slice `self.text` over `slice_bytes`, restoring `open`/`close` backtick delimiters around
    /// inline-code spans fully enclosed within `slice_bytes`.
    pub fn slice_with_backticks(&self, slice_bytes: Range<usize>) -> String {
        slice_with_inline_code(&self.text, slice_bytes, &self.code_spans)
    }
}

pub(crate) fn slice_with_inline_code_refs<'a>(
    line_plain: &str,
    slice_bytes: Range<usize>,
    spans: impl IntoIterator<Item = (Range<usize>, &'a str, &'a str)>,
) -> String {
    let start = floor_char_boundary(line_plain, slice_bytes.start);
    let end = ceil_char_boundary(line_plain, slice_bytes.end);
    if start >= end {
        return String::new();
    }
    let Some(base) = line_plain.get(start..end) else {
        return String::new();
    };
    let mut enclosed: Vec<(Range<usize>, &'a str, &'a str)> = spans
        .into_iter()
        .filter(|(r, _, _)| {
            r.start < r.end
                && start <= r.start
                && r.end <= end
                && line_plain.is_char_boundary(r.start)
                && line_plain.is_char_boundary(r.end)
        })
        .collect();
    if enclosed.is_empty() {
        return base.to_string();
    }
    enclosed.sort_by_key(|(r, _, _)| (r.start, r.end));
    let extra: usize = enclosed.iter().map(|(_, o, c)| o.len() + c.len()).sum();
    let mut out = String::with_capacity(base.len() + extra);
    let mut cursor = start;
    for (range, open, close) in enclosed {
        if range.start < cursor {
            continue;
        }
        out.extend(line_plain.get(cursor..range.start));
        let Some(code) = line_plain.get(range.start..range.end) else {
            continue;
        };

        out.push_str(open);
        out.push_str(code);
        out.push_str(close);
        cursor = range.end;
    }
    out.extend(line_plain.get(cursor..end));
    out
}

/// Slice `line_plain` over `slice_bytes`, inserting `span.open` before `span.byte_range.start` and
/// `span.close` after `span.byte_range.end` only when `span.byte_range` is fully enclosed in
/// `slice_bytes`. Partial selections inside an inline-code span are returned without backticks.
pub fn slice_with_inline_code(
    line_plain: &str,
    slice_bytes: Range<usize>,
    spans: &[InlineCodeBacktickSpan],
) -> String {
    slice_with_inline_code_refs(
        line_plain,
        slice_bytes,
        spans
            .iter()
            .map(|s| (s.byte_range.clone(), s.open.as_str(), s.close.as_str())),
    )
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TableCopyMeta {
    pub line_index: usize,
    pub line_count: usize,
    pub n_cols: usize,
    pub cells: Vec<TableCellCopy>,
}

/// One hyperlink target inside a formatted table.
///
/// Coordinates are local to the table's `styled_lines`; the renderer adds the current absolute line count to produce a public `HyperlinkTarget`.
#[derive(Debug, Clone)]
pub struct TableHyperlink {
    /// Index within `TableReplace::styled_lines`.
    pub line_offset: usize,
    /// Column range (display cells) on that line.
    pub column_range: Range<usize>,
    /// Destination URL.
    pub url: String,
    /// Stable identifier shared with the paragraph link path.
    pub id: u32,
}

/// Formatted table replacement for pretty mode rendering.
#[derive(Debug, Clone)]
pub struct TableReplace {
    /// Formatted table lines (plain strings for ANSI rendering).
    pub lines: Vec<String>,
    /// Styled table lines for ratatui rendering.
    pub styled_lines: Vec<Line<'static>>,
    /// Source byte range this replaces.
    pub range: Range<usize>,
    /// Per-rendered-line source offset from the table start.
    /// The renderer uses this to produce correct `line_source_map` entries instead of the naive `table_start + line_idx`.
    pub line_source_offsets: Vec<usize>,
    /// Hyperlinks for `[label](url)` / autolinks inside table cells.
    /// The paragraph link path (`LinkTarget` then `chunk_link_offsets`) cannot project links onto a rendered table.
    /// The parser instead emits `TableHyperlink`s during table formatting, with positions in table-local coordinates.
    pub hyperlinks: Vec<TableHyperlink>,
    /// Candidate local file-path spans inside inline code within table cells (table-local coordinates).
    pub inline_code_spans: Vec<TableHyperlink>,
    /// Inline-code backtick spans for single-line code segments inside rendered table lines (table-local line indices and UTF-8 byte ranges).
    pub inline_code_backticks: Vec<InlineCodeBacktickSpan>,
    pub cell_copies: Vec<TableCellCopy>,
    pub n_cols: usize,
    /// Enclosing blockquote nesting depth.
    pub bq_depth: usize,
}

/// Rendered Mermaid diagram replacement for pretty mode rendering.
#[derive(Debug, Clone)]
pub struct MermaidReplace {
    /// Plain lines for ANSI rendering.
    pub lines: Vec<String>,
    /// Styled lines for ratatui rendering.
    pub styled_lines: Vec<Line<'static>>,
    /// Source byte range this replaces.
    pub range: Range<usize>,
    /// Enclosing blockquote nesting depth.
    pub bq_depth: usize,
}

/// Markdown 将源文档中的制表符算作一列。
pub fn unicode_display_width(s: &str) -> usize {
    aelita_tui_text::display_width_with_tab(s, 1)
}

/// Polyfill for `str::floor_char_boundary` (stable in Rust 1.91+).
/// Replace with the std method once the workspace toolchain is bumped to 1.91+.
pub(crate) fn floor_char_boundary(s: &str, index: usize) -> usize {
    let mut i = index.min(s.len());
    while i > 0 && !s.is_char_boundary(i) {
        i -= 1;
    }
    i
}

/// Polyfill for `str::ceil_char_boundary` (stable in Rust 1.91+).
/// Replace with the std method once the workspace toolchain is bumped to 1.91+.
pub(crate) fn ceil_char_boundary(s: &str, index: usize) -> usize {
    let mut i = index.min(s.len());
    while i < s.len() && !s.is_char_boundary(i) {
        i += 1;
    }
    i
}

/// Event kind for the render loop.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
#[repr(u8)]
pub enum RenderEventKind {
    Highlight = 0,
    Replace = 1,
    Table = 2,
    Mermaid = 3,
}

/// Render event: marks where a highlight/replace/table starts or ends.
/// Derives Ord for sorting by (pos, kind, index, is_end).
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub struct RenderEvent {
    pub pos: usize,
    pub kind: RenderEventKind,
    pub index: usize,
    pub is_end: bool,
}

/// Reusable buffers for markdown highlighting and rendering.
///
/// All vectors are cleared (keeping capacity) between renders, eliminating allocation overhead in the streaming hot path.
pub struct MarkdownBuffers {
    // Parse output buffers (written by run(), read by render())
    pub highlights: Vec<Highlight>,
    pub replaces: Vec<Replace>,
    pub transforms: Vec<Transform>,
    pub untagged_code_ranges: Vec<Range<usize>>,
    pub table_replaces: Vec<TableReplace>,
    pub mermaid_replaces: Vec<MermaidReplace>,
    pub link_targets: Vec<LinkTarget>,
    /// Candidate local file-path spans extracted from inline code (`Event::Code`), excluding backticks.
    pub inline_code_targets: Vec<LinkTarget>,
    /// Non-table `Event::Code` spans paired with their original outer backtick delimiters for pretty-mode copy reconstruction.
    pub inline_code_backtick_targets: Vec<InlineCodeBacktickTarget>,
    /// Closed fenced code blocks, in document order (see `CodeBlockMeta`).
    pub code_blocks: Vec<CodeBlockMeta>,
    /// Top-level blockquotes, in document order (see [`RawBlockQuoteMeta`]).
    pub(crate) blockquotes: Vec<RawBlockQuoteMeta>,

    // Render scratch buffers (used only during render())
    pub render_events: Vec<RenderEvent>,
    pub active_highlights: Vec<usize>,
}

impl MarkdownBuffers {
    pub fn new() -> Self {
        Self {
            highlights: Vec::new(),
            replaces: Vec::new(),
            transforms: Vec::new(),
            untagged_code_ranges: Vec::new(),
            table_replaces: Vec::new(),
            mermaid_replaces: Vec::new(),
            link_targets: Vec::new(),
            inline_code_targets: Vec::new(),
            inline_code_backtick_targets: Vec::new(),
            code_blocks: Vec::new(),
            blockquotes: Vec::new(),
            render_events: Vec::new(),
            active_highlights: Vec::new(),
        }
    }

    /// Clear all buffers, keeping allocated capacity.
    pub fn clear(&mut self) {
        self.highlights.clear();
        self.replaces.clear();
        self.transforms.clear();
        self.untagged_code_ranges.clear();
        self.table_replaces.clear();
        self.mermaid_replaces.clear();
        self.link_targets.clear();
        self.inline_code_targets.clear();
        self.inline_code_backtick_targets.clear();
        self.code_blocks.clear();
        self.blockquotes.clear();
        self.render_events.clear();
        self.active_highlights.clear();
    }
}

impl Default for MarkdownBuffers {
    fn default() -> Self {
        Self::new()
    }
}
