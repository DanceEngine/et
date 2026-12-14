//! 根据样式和解析区间输出终端行或 ANSI 文本。
// 本文件由 Aelita 从上游终端组件移植并修改，来源与许可见工作区 NOTICE。

use std::borrow::Cow;
use std::collections::BTreeSet;
use std::ops::Range;

use anstyle::{Effects, Reset, Style};
use ratatui::text::{Line, Span};
use syntect::highlighting::Style as SyntectStyle;

use crate::buffers::{
    InlineCodeBacktickSpan, LinkTarget, MarkdownBuffers, RenderEvent, RenderEventKind,
    TableCopyMeta, Transform, unicode_display_width,
};
use crate::checkpoint::Checkpoint;
use crate::colors::adapt_style;
use crate::hyperlinks::{ChunkLinkRange, chunk_link_offsets, emit_segment_hyperlinks};
use crate::output::{HyperlinkTarget, MarkdownRenderOutput};
use crate::parse::ParsedMarkdown;
use crate::source_map::SourceMap;
use crate::style::{StyleInto, all_hidden, merge_styles};

#[derive(Clone, Copy)]
struct PendingBacktick {
    target_idx: usize,
    line_idx: usize,
    byte_start: Option<usize>,
    byte_end: Option<usize>,
    open_hidden_end: usize,
    close_hidden_end: usize,
    multi_line: bool,
}

fn is_pure_blockquote_prefix(text: &str, pos: usize) -> bool {
    let line_start = text
        .get(..pos)
        .and_then(|s| s.rfind('\n'))
        .map_or(0, |p| p + 1);
    let Some(prefix) = text.get(line_start..pos) else {
        return false;
    };
    prefix.contains('>') && prefix.bytes().all(|b| b" \t>".contains(&b))
}

fn push_blockquote_prefix(
    spans: &mut Vec<Span<'static>>,
    col: &mut usize,
    bytes: &mut usize,
    bq_depth: usize,
    bq_style: ratatui::style::Style,
    pretty: bool,
) {
    let marker = if pretty { "│" } else { ">" };
    for _ in 0..bq_depth {
        spans.push(Span::styled(marker, bq_style));
        spans.push(Span::raw(" "));
        *col += 2;
        *bytes += marker.len() + 1;
    }
}

fn prefix_line_with_bq(
    styled_line: &Line<'static>,
    bq_depth: usize,
    bq_style: ratatui::style::Style,
    pretty: bool,
) -> Line<'static> {
    if bq_depth == 0 {
        return styled_line.clone();
    }
    let mut spans = Vec::with_capacity(bq_depth * 2 + styled_line.spans.len());
    let mut dummy_col = 0usize;
    let mut dummy_bytes = 0usize;
    push_blockquote_prefix(
        &mut spans,
        &mut dummy_col,
        &mut dummy_bytes,
        bq_depth,
        bq_style,
        pretty,
    );
    spans.extend(styled_line.spans.iter().cloned());
    let mut line = Line::from(spans);
    line.style = styled_line.style;
    line.alignment = styled_line.alignment;
    line
}

fn collect_chunk_targets(
    targets: &[LinkTarget],
    cursor: &mut usize,
    chunk_src_start: usize,
    chunk_src_end: usize,
    pretty: bool,
    transforms: &[Transform],
) -> Vec<ChunkLinkRange> {
    while targets
        .get(*cursor)
        .is_some_and(|t| t.source_range.end <= chunk_src_start)
    {
        *cursor += 1;
    }
    if targets
        .get(*cursor)
        .is_some_and(|t| t.source_range.start < chunk_src_end)
    {
        chunk_link_offsets(
            targets,
            *cursor,
            chunk_src_start,
            chunk_src_end,
            pretty,
            transforms,
        )
    } else {
        Vec::new()
    }
}

fn format_ansi_bq_prefix(
    bq_depth: usize,
    bq_style: Style,
    pretty: bool,
) -> (Cow<'static, str>, usize) {
    if bq_depth == 0 {
        return (Cow::Borrowed(""), 0);
    }
    let unit: Cow<'static, str> = if pretty {
        if bq_style != Style::new() {
            Cow::Owned(format!("{bq_style}│\x1b[0m "))
        } else {
            Cow::Borrowed("│ ")
        }
    } else {
        Cow::Borrowed("> ")
    };
    let visible_unit_len = if pretty { "│ ".len() } else { "> ".len() };
    let prefix = if bq_depth == 1 {
        unit
    } else {
        Cow::Owned(unit.repeat(bq_depth))
    };
    (prefix, visible_unit_len * bq_depth)
}

/// Render raw highlighted spans to an ANSI string, returning `(ansi, visible_prefix_bytes)`.
fn render_replace_ansi(
    level: crate::ColorLevel,
    highlighted: &[Vec<(SyntectStyle, String)>],
    bq_depth: usize,
    bq_style: Style,
    pretty: bool,
) -> (String, usize) {
    let mut out = String::new();
    if bq_depth == 0 {
        for line_spans in highlighted {
            for (style, text) in line_spans {
                if text.is_empty() {
                    continue;
                }
                let full_style = anstyle_syntect::to_anstyle(*style);
                let fg_only = full_style.bg_color(None);
                let adapted = adapt_style(fg_only, level);
                if adapted != Style::new() {
                    out.push_str(&adapted.to_string());
                    out.push_str(text);
                    out.push_str("\x1b[0m");
                } else {
                    out.push_str(text);
                }
            }
        }
        return (out, 0);
    }
    let (bq_prefix, bq_visible_len) = format_ansi_bq_prefix(bq_depth, bq_style, pretty);
    let mut extra_visible = 0usize;
    for (line_idx, line_spans) in highlighted.iter().enumerate() {
        let mut need_bq_prefix = line_idx > 0;
        for (style, text) in line_spans {
            if text.is_empty() {
                continue;
            }
            let full_style = anstyle_syntect::to_anstyle(*style);
            let fg_only = full_style.bg_color(None);
            let adapted = adapt_style(fg_only, level);
            for (idx, segment) in text.split('\n').enumerate() {
                if idx > 0 {
                    if need_bq_prefix {
                        out.push_str(&bq_prefix);
                        extra_visible += bq_visible_len;
                    }
                    out.push('\n');
                    need_bq_prefix = true;
                }
                if !segment.is_empty() {
                    if need_bq_prefix {
                        out.push_str(&bq_prefix);
                        extra_visible += bq_visible_len;
                        need_bq_prefix = false;
                    }
                    if adapted != Style::new() {
                        out.push_str(&adapted.to_string());
                        out.push_str(segment);
                        out.push_str("\x1b[0m");
                    } else {
                        out.push_str(segment);
                    }
                }
            }
        }
    }
    (out, extra_visible)
}

/// Stylize trait for ANSI rendering.
trait Stylize {
    fn astyle(&self, style: Style) -> StyledStr<'_>;
}

impl Stylize for str {
    fn astyle(&self, style: Style) -> StyledStr<'_> {
        StyledStr { text: self, style }
    }
}

struct StyledStr<'a> {
    text: &'a str,
    style: Style,
}

impl<'a> std::fmt::Display for StyledStr<'a> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        if self.style.is_plain() {
            write!(f, "{}", self.text)
        } else {
            write!(f, "{}{}\x1b[0m", self.style, self.text)
        }
    }
}

impl<'a, 'b> ParsedMarkdown<'a, 'b> {
    fn apply_transforms<'t>(&self, text: &'t str, start: usize, pretty: bool) -> Cow<'t, str> {
        if self.buffers.transforms.is_empty() {
            return Cow::Borrowed(text);
        }
        // Raw mode applies only `force` transforms (e.g. soft-break collapse).
        if !pretty && !self.buffers.transforms.iter().any(|t| t.force) {
            return Cow::Borrowed(text);
        }

        let end = start + text.len();
        let mut result = String::new();
        let mut pos = start;
        let mut applied = false;

        for transform in &self.buffers.transforms {
            if transform.range.end <= start || transform.range.start >= end {
                continue;
            }
            if !pretty && !transform.force {
                continue;
            }
            applied = true;
            // Clamp transform range to our text range
            let t_start = transform.range.start.max(start);
            let t_end = transform.range.end.min(end);

            // Copy text before transform
            if t_start > pos {
                result.extend(text.get((pos - start)..(t_start - start)));
            }

            // Apply transform
            result.push_str(&transform.to);

            pos = t_end;
        }

        if !applied {
            Cow::Borrowed(text)
        } else {
            // Copy remaining text
            if pos < end {
                result.extend(text.get(pos - start..));
            }
            Cow::Owned(result)
        }
    }

    /// Build sorted render events into the provided Vec.
    fn build_render_events_into(&self, events: &mut Vec<RenderEvent>) {
        events.clear();
        let capacity = self.buffers.highlights.len() * 2
            + self.buffers.replaces.len() * 2
            + self.buffers.table_replaces.len() * 2
            + self.buffers.mermaid_replaces.len() * 2;
        events.reserve(capacity);

        for (i, hl) in self.buffers.highlights.iter().enumerate() {
            events.push(RenderEvent {
                pos: hl.range.start,
                kind: RenderEventKind::Highlight,
                index: i,
                is_end: false,
            });
            events.push(RenderEvent {
                pos: hl.range.end,
                kind: RenderEventKind::Highlight,
                index: i,
                is_end: true,
            });
        }
        for (i, r) in self.buffers.replaces.iter().enumerate() {
            events.push(RenderEvent {
                pos: r.range.start,
                kind: RenderEventKind::Replace,
                index: i,
                is_end: false,
            });
            events.push(RenderEvent {
                pos: r.range.end,
                kind: RenderEventKind::Replace,
                index: i,
                is_end: true,
            });
        }
        for (i, t) in self.buffers.table_replaces.iter().enumerate() {
            events.push(RenderEvent {
                pos: t.range.start,
                kind: RenderEventKind::Table,
                index: i,
                is_end: false,
            });
            events.push(RenderEvent {
                pos: t.range.end,
                kind: RenderEventKind::Table,
                index: i,
                is_end: true,
            });
        }
        for (i, m) in self.buffers.mermaid_replaces.iter().enumerate() {
            events.push(RenderEvent {
                pos: m.range.start,
                kind: RenderEventKind::Mermaid,
                index: i,
                is_end: false,
            });
            events.push(RenderEvent {
                pos: m.range.end,
                kind: RenderEventKind::Mermaid,
                index: i,
                is_end: true,
            });
        }
        events.sort_unstable();
    }

    /// Build sorted render events into a new Vec.
    fn build_render_events(&self) -> Vec<RenderEvent> {
        let mut events = Vec::new();
        self.build_render_events_into(&mut events);
        events
    }

    /// Render to ANSI-styled string.
    /// If `pretty` is true, syntax markers are hidden.
    /// Returns the rendered string and a source map for copy-paste support.
    pub fn render_ansi(&mut self, pretty: bool) -> (String, SourceMap) {
        let events = self.build_render_events();

        // Apply force transforms in place over a copy of `self.text` so the ANSI path picks them up without restructuring `push`
        // See `Transform::force` for the byte-length invariant
        let text_owned: Option<String> = if self.buffers.transforms.iter().any(|t| t.force) {
            let mut text = self.text.to_owned();
            for t in &self.buffers.transforms {
                if !t.force {
                    continue;
                }
                debug_assert_eq!(
                    t.to.len(),
                    t.range.end - t.range.start,
                    "force transforms must preserve byte length",
                );
                debug_assert!(
                    self.text.is_char_boundary(t.range.start)
                        && self.text.is_char_boundary(t.range.end),
                    "force transform range must align with char boundaries",
                );
                text.replace_range(t.range.clone(), &t.to);
            }
            Some(text)
        } else {
            None
        };
        let view_text: &str = text_owned.as_deref().unwrap_or(self.text);

        let mut out = String::with_capacity(view_text.len() * 2);
        let mut source_map = SourceMap::new();
        let mut rendered_offset = 0;
        let mut hl_ids = BTreeSet::<usize>::new();
        let mut last_pos = 0;
        let mut replace: Option<usize> = None;
        let mut table_replace: Option<usize> = None;
        let mut mermaid_replace: Option<usize> = None;
        let mut current = (0..0, Style::new());

        fn push(
            out: &mut String,
            current: &mut (Range<usize>, Style),
            text: &str,
            range: Range<usize>,
            style: Style,
            source_map: &mut SourceMap,
            rendered_offset: &mut usize,
        ) {
            let (crange, cstyle) = current;
            let Some(ctext) = text.get(crange.clone()) else {
                return;
            };
            if !range.is_empty() && style == *cstyle {
                if !ctext.is_empty() {
                    debug_assert_eq!(crange.end, range.start);
                }
                crange.end = range.end;
                return;
            }
            if !ctext.is_empty() {
                source_map.add(*rendered_offset, crange.clone());
                *rendered_offset += ctext.len();

                if cstyle.is_plain() {
                    out.push_str(ctext);
                } else {
                    out.push_str(&ctext.astyle(*cstyle).to_string());
                }
            }
            *crange = range;
            *cstyle = style;
        }

        for ev in &events {
            if replace.is_none()
                && table_replace.is_none()
                && mermaid_replace.is_none()
                && ev.pos > last_pos
            {
                let should_skip = pretty
                    && all_hidden(
                        hl_ids
                            .iter()
                            .filter_map(|&i| self.buffers.highlights.get(i).map(|h| h.style)),
                    );

                if should_skip {
                    push(
                        &mut out,
                        &mut current,
                        view_text,
                        ev.pos..ev.pos,
                        Style::new(),
                        &mut source_map,
                        &mut rendered_offset,
                    );
                } else {
                    let mut style = merge_styles(
                        hl_ids
                            .iter()
                            .filter_map(|&i| self.buffers.highlights.get(i).map(|h| h.style)),
                    );
                    let Some(text) = view_text.get(last_pos..ev.pos) else {
                        continue;
                    };
                    let is_invert = style.get_effects().contains(Effects::INVERT);
                    if text.as_bytes().iter().all(|&ch| ch == b'\n')
                        || (text.as_bytes().iter().all(u8::is_ascii_whitespace)
                            && ((!is_invert && style.get_bg_color().is_none())
                                || (is_invert && style.get_fg_color().is_none())))
                    {
                        style = Style::new();
                    }
                    push(
                        &mut out,
                        &mut current,
                        view_text,
                        last_pos..ev.pos,
                        style,
                        &mut source_map,
                        &mut rendered_offset,
                    );
                }
                last_pos = ev.pos;
            }

            match ev.kind {
                RenderEventKind::Replace => {
                    if ev.is_end && replace == Some(ev.index) {
                        replace = None;
                        out.push_str(&Reset.to_string());
                    } else if !ev.is_end && replace.is_none() && table_replace.is_none() {
                        let Some(repl) = self.buffers.replaces.get(ev.index) else {
                            continue;
                        };
                        replace = Some(ev.index);
                        push(
                            &mut out,
                            &mut current,
                            view_text,
                            ev.pos..ev.pos,
                            Style::new(),
                            &mut source_map,
                            &mut rendered_offset,
                        );
                        out.push_str(&Reset.to_string());

                        let (ansi_content, extra_bq_len) = render_replace_ansi(
                            self.ms.color_level,
                            &repl.highlighted,
                            repl.bq_depth,
                            self.ms.blockquote_outer,
                            pretty,
                        );

                        let replace_text_len: usize = repl
                            .highlighted
                            .iter()
                            .flat_map(|line| line.iter().map(|(_, t)| t.len()))
                            .sum();
                        source_map.add(rendered_offset, repl.range.clone());
                        rendered_offset += replace_text_len + extra_bq_len;

                        out.push_str(&ansi_content);
                        last_pos = repl.range.end;
                    }
                }
                RenderEventKind::Table => {
                    if ev.is_end && table_replace == Some(ev.index) {
                        table_replace = None;
                    } else if !ev.is_end && table_replace.is_none() && pretty {
                        let Some(trepl) = self.buffers.table_replaces.get(ev.index) else {
                            continue;
                        };
                        table_replace = Some(ev.index);
                        push(
                            &mut out,
                            &mut current,
                            view_text,
                            ev.pos..ev.pos,
                            Style::new(),
                            &mut source_map,
                            &mut rendered_offset,
                        );
                        // Block lines must start at a line boundary; a display-math replacement can occur mid-paragraph
                        // Styled chunks end with a reset sequence after the newline, so check both forms
                        let has_line0_bq_prefix = trepl.bq_depth > 0
                            && is_pure_blockquote_prefix(view_text, trepl.range.start);
                        let (bq_prefix, bq_visible_len) =
                            format_ansi_bq_prefix(trepl.bq_depth, self.ms.blockquote_outer, pretty);
                        let at_line_start =
                            out.is_empty() || out.ends_with('\n') || out.ends_with("\n\x1b[0m");
                        if !at_line_start && !has_line0_bq_prefix {
                            out.push('\n');
                            rendered_offset += 1;
                        }
                        for (line_idx, line) in trepl.lines.iter().enumerate() {
                            if trepl.bq_depth > 0 && (line_idx > 0 || !has_line0_bq_prefix) {
                                out.push_str(&bq_prefix);
                                rendered_offset += bq_visible_len;
                            }
                            out.push_str(line);
                            out.push('\n');
                            rendered_offset += line.len() + 1;
                        }
                        last_pos = trepl.range.end;
                        // Advance `current` past the table so trailing text doesn't merge back to the pre-table position
                        current.0 = trepl.range.end..trepl.range.end;
                    }
                }
                RenderEventKind::Mermaid => {
                    if ev.is_end && mermaid_replace == Some(ev.index) {
                        mermaid_replace = None;
                    } else if !ev.is_end && mermaid_replace.is_none() && pretty {
                        let Some(mrepl) = self.buffers.mermaid_replaces.get(ev.index) else {
                            continue;
                        };
                        mermaid_replace = Some(ev.index);
                        push(
                            &mut out,
                            &mut current,
                            view_text,
                            ev.pos..ev.pos,
                            Style::new(),
                            &mut source_map,
                            &mut rendered_offset,
                        );

                        let has_line0_bq_prefix = mrepl.bq_depth > 0
                            && is_pure_blockquote_prefix(view_text, mrepl.range.start);
                        let (bq_prefix, bq_visible_len) =
                            format_ansi_bq_prefix(mrepl.bq_depth, self.ms.blockquote_outer, pretty);
                        for (line_idx, line) in mrepl.lines.iter().enumerate() {
                            if mrepl.bq_depth > 0 && (line_idx > 0 || !has_line0_bq_prefix) {
                                out.push_str(&bq_prefix);
                                rendered_offset += bq_visible_len;
                            }
                            out.push_str(line);
                            out.push('\n');
                            rendered_offset += line.len() + 1;
                        }
                        last_pos = mrepl.range.end;
                        current.0 = mrepl.range.end..mrepl.range.end;
                    }
                }
                RenderEventKind::Highlight => {
                    if ev.is_end {
                        hl_ids.remove(&ev.index);
                    } else {
                        hl_ids.insert(ev.index);
                    }
                }
            }
        }

        let len = view_text.len();
        if last_pos < len {
            push(
                &mut out,
                &mut current,
                view_text,
                last_pos..len,
                Style::new(),
                &mut source_map,
                &mut rendered_offset,
            );
        }
        push(
            &mut out,
            &mut current,
            view_text,
            len..len,
            Style::new(),
            &mut source_map,
            &mut rendered_offset,
        );
        (out, source_map)
    }

    /// Render to ratatui Lines.
    /// If `pretty` is true, syntax markers are hidden.
    /// Returns rendered lines, line source map, and optional checkpoint.
    pub fn render_ratatui(&mut self, pretty: bool) -> (MarkdownRenderOutput, Option<Checkpoint>) {
        let render_events = self.build_render_events();

        let mut current_spans: Vec<Span<'static>> = Vec::new();
        self.buffers.active_highlights.clear();

        let mut lines: Vec<Line<'static>> = Vec::new();
        let mut line_source_map: Vec<usize> = Vec::new();
        let mut hyperlinks: Vec<HyperlinkTarget> = Vec::new();
        let mut inline_code_spans: Vec<HyperlinkTarget> = Vec::new();
        let mut inline_code_backticks: Vec<InlineCodeBacktickSpan> = Vec::new();
        let mut tables: Vec<TableCopyMeta> = Vec::new();

        let mut last_pos = 0;
        let mut replace: Option<usize> = None;
        let mut table_replace: Option<usize> = None;
        let mut mermaid_replace: Option<usize> = None;
        let mut skip_leading_newline = false;
        let mut in_hidden_code_block = false;
        let mut next_link_idx: usize = 0;
        let mut next_inline_code_idx: usize = 0;
        let mut next_backtick_idx: usize = 0;
        let mut pending_backtick: Option<PendingBacktick> = None;
        // Running display-column and UTF-8 byte trackers for the in-progress line.
        let mut cur_col_in_line: usize = 0;
        let mut cur_bytes_in_line: usize = 0;

        let checkpoint_info = self.last_checkpoint;
        let mut checkpoint_output_lines: Option<usize> = None;

        // Style already adapted, no need to call adapt_style again
        let code_bg_style: ratatui::style::Style = self.ms.code_background.style_into();
        let bq_ratatui_style: ratatui::style::Style = self.ms.blockquote_outer.style_into();

        let in_untagged_code = |pos: usize, buffers: &MarkdownBuffers| -> bool {
            buffers
                .untagged_code_ranges
                .iter()
                .any(|range| pos >= range.start && pos < range.end)
        };

        let mut current_source_line = 0usize;
        let mut last_line_count_pos = 0usize;
        let mut pending_line_is_code = false;

        let count_newlines_in_range = |from: usize, to: usize, text: &str| -> usize {
            if to <= from {
                return 0;
            }
            let to = to.min(text.len());
            let from = from.min(to);
            // Use as_bytes() to avoid panicking on non-char-boundary offsets.
            // This is safe because '\n' (0x0A) is a single-byte ASCII value that can never appear as a UTF-8 continuation byte (0x80..0xBF)
            text.as_bytes()
                .get(from..to)
                .map(|s| s.iter().filter(|&&b| b == b'\n').count())
                .unwrap_or(0)
        };

        for ev in &render_events {
            if replace.is_none()
                && table_replace.is_none()
                && mermaid_replace.is_none()
                && ev.pos > last_pos
            {
                // Split text processing at the checkpoint boundary when last_pos < cp_byte <= ev.pos:
                // process [last_pos..cp_byte], capture lines.len(), then process [cp_byte..ev.pos]
                let split_at_checkpoint = checkpoint_output_lines.is_none()
                    && checkpoint_info
                        .map(|(_, cp_byte)| last_pos < cp_byte && cp_byte <= ev.pos)
                        .unwrap_or(false);

                let cp_byte = checkpoint_info.map(|(_, cp)| cp).unwrap_or(0);

                // Snap cp_byte to the nearest char boundary
                // Checkpoint byte offsets come from pulldown-cmark event ranges, which should always be char-aligned
                // Snapping forward is safe: it only affects where we split the text for line counting
                let cp_byte = {
                    let mut b = cp_byte;
                    while b < self.text.len() && !self.text.is_char_boundary(b) {
                        b += 1;
                    }
                    b
                };

                let ranges: &[(usize, usize)] = if split_at_checkpoint {
                    // Process in two parts, capturing checkpoint between them
                    &[(last_pos, cp_byte), (cp_byte, ev.pos)]
                } else {
                    // Process as single range
                    &[(last_pos, ev.pos)]
                };

                for (range_idx, &(range_start, range_end)) in ranges.iter().enumerate() {
                    // After processing the first range when splitting, capture checkpoint.
                    // Without this flush, the checkpoint's `output_lines` count would be too low, causing the line to vanish on re-render
                    if split_at_checkpoint && range_idx == 1 {
                        if !current_spans.is_empty() {
                            line_source_map.push(current_source_line);
                            let line = Line::from(current_spans);
                            current_spans = Vec::new();
                            lines.push(line);
                            cur_col_in_line = 0;
                            cur_bytes_in_line = 0;
                        }
                        checkpoint_output_lines = Some(lines.len());
                    }

                    if range_end <= range_start {
                        continue;
                    }

                    // Update source line counter
                    if range_start > last_line_count_pos {
                        current_source_line +=
                            count_newlines_in_range(last_line_count_pos, range_start, self.text);
                        last_line_count_pos = range_start;
                    }

                    let is_hidden = pretty
                        && all_hidden(
                            self.buffers
                                .active_highlights
                                .iter()
                                .filter_map(|&i| self.buffers.highlights.get(i).map(|h| h.style)),
                        );

                    let mut track_inner_backtick = false;
                    if pretty && !self.buffers.inline_code_backtick_targets.is_empty() {
                        while self
                            .buffers
                            .inline_code_backtick_targets
                            .get(next_backtick_idx)
                            .is_some_and(|t| t.outer_range.end <= range_start)
                        {
                            if pending_backtick.is_some_and(|pb| pb.target_idx == next_backtick_idx)
                            {
                                pending_backtick = None;
                            }
                            next_backtick_idx += 1;
                        }
                        match pending_backtick.as_mut() {
                            Some(pb) => {
                                match self.buffers.inline_code_backtick_targets.get(pb.target_idx) {
                                    Some(target) => {
                                        if range_end <= target.inner_range.start {
                                            if is_hidden && range_start == pb.open_hidden_end {
                                                pb.open_hidden_end = range_end;
                                            } else {
                                                pending_backtick = None;
                                            }
                                        } else if range_start >= target.inner_range.start
                                            && range_end <= target.inner_range.end
                                        {
                                            if !is_hidden
                                                && pb.open_hidden_end == target.inner_range.start
                                            {
                                                track_inner_backtick = true;
                                            } else {
                                                pending_backtick = None;
                                            }
                                        } else if range_start >= target.inner_range.end
                                            && range_end <= target.outer_range.end
                                        {
                                            if is_hidden
                                                && !pb.multi_line
                                                && pb.open_hidden_end == target.inner_range.start
                                                && range_start == pb.close_hidden_end
                                            {
                                                pb.close_hidden_end = range_end;
                                                if pb.close_hidden_end == target.outer_range.end {
                                                    let byte_start = pb.byte_start;
                                                    let byte_end = pb.byte_end;
                                                    let line_idx = pb.line_idx;
                                                    match (byte_start, byte_end) {
                                                        (Some(bs), Some(be))
                                                            if bs < be
                                                                && lines.len() == line_idx =>
                                                        {
                                                            match (
                                                                self.text.get(
                                                                    target.outer_range.start
                                                                        ..target.inner_range.start,
                                                                ),
                                                                self.text.get(
                                                                    target.inner_range.end
                                                                        ..target.outer_range.end,
                                                                ),
                                                            ) {
                                                                (Some(open), Some(close)) => {
                                                                    inline_code_backticks.push(
                                                                        InlineCodeBacktickSpan {
                                                                            line_idx,
                                                                            byte_range: bs..be,
                                                                            open: open.to_string(),
                                                                            close: close
                                                                                .to_string(),
                                                                        },
                                                                    );
                                                                }
                                                                (None, _) | (Some(_), None) => { /* 仅为完整的行内代码记录分隔符。 */
                                                                }
                                                            }
                                                        }
                                                        (None, _)
                                                        | (Some(_), None)
                                                        | (Some(_), Some(_)) => { /* 仅为完整的行内代码记录分隔符。 */
                                                        }
                                                    }
                                                    next_backtick_idx += 1;
                                                    pending_backtick = None;
                                                }
                                            } else {
                                                pending_backtick = None;
                                            }
                                        } else {
                                            pending_backtick = None;
                                        }
                                    }
                                    None => {
                                        pending_backtick = None;
                                    }
                                }
                            }
                            None => {
                                if is_hidden {
                                    match self
                                        .buffers
                                        .inline_code_backtick_targets
                                        .get(next_backtick_idx)
                                    {
                                        Some(target)
                                            if range_start == target.outer_range.start
                                                && range_end <= target.inner_range.start =>
                                        {
                                            pending_backtick = Some(PendingBacktick {
                                                target_idx: next_backtick_idx,
                                                line_idx: lines.len(),
                                                byte_start: None,
                                                byte_end: None,
                                                open_hidden_end: range_end,
                                                close_hidden_end: target.inner_range.end,
                                                multi_line: false,
                                            });
                                        }
                                        Some(_) | None => { /* 仅为完整的行内代码记录分隔符。 */
                                        }
                                    }
                                }
                            }
                        }
                    }

                    if is_hidden {
                        let Some(hidden) = self.text.get(range_start..range_end) else {
                            continue;
                        };
                        let hidden = hidden.trim_start();
                        let is_code_fence = hidden.starts_with("```") || hidden.starts_with("~~~");
                        let at_line_start = range_start == 0
                            || self.text.as_bytes().get(range_start - 1) == Some(&b'\n');
                        if at_line_start {
                            // Check if this hidden block is a code fence (``` or ~~~).
                            // Only code fences need separator handling; heading markers (#) are also hidden at line start but are unpaired

                            if is_code_fence {
                                // Emit a blank separator before an OPENING fence (not closing)
                                // Otherwise adjacent blocks (a list then a code block) collapse together once pretty mode hides the fence markers
                                if !in_hidden_code_block
                                    && lines.last().is_some_and(|l| l.width() > 0)
                                {
                                    line_source_map.push(current_source_line);
                                    lines.push(Line::default());
                                    cur_col_in_line = 0;
                                }
                                in_hidden_code_block = !in_hidden_code_block;
                            }
                            skip_leading_newline = true;
                        } else if is_code_fence && is_pure_blockquote_prefix(self.text, range_start)
                        {
                            // Drop the blockquote prefix accumulated for this hidden fence line so it neither doubles onto the first code line nor leaves an orphan trailing bar.
                            current_spans.clear();
                            cur_col_in_line = 0;
                            cur_bytes_in_line = 0;
                            in_hidden_code_block = !in_hidden_code_block;
                            if self.text.as_bytes().get(range_end.saturating_sub(1)) != Some(&b'\n')
                                && self.text.as_bytes().get(range_end) == Some(&b'\n')
                            {
                                skip_leading_newline = true;
                            }
                        }
                    } else {
                        let Some(mut text) = self.text.get(range_start..range_end) else {
                            continue;
                        };
                        let mut text_start = range_start;

                        if skip_leading_newline {
                            match text.strip_prefix('\n') {
                                Some(rest) => {
                                    text = rest;
                                    text_start += 1;
                                }
                                None => { /* 此处没有需要单独处理的文本范围。 */ }
                            }
                        }
                        skip_leading_newline = false;

                        if !text.is_empty() {
                            let style =
                                merge_styles(self.buffers.active_highlights.iter().filter_map(
                                    |&i| self.buffers.highlights.get(i).map(|h| h.style),
                                ));

                            let transformed = self.apply_transforms(text, range_start, pretty);
                            let ratatui_style: ratatui::style::Style = style.style_into();

                            let chunk_src_start = text_start;
                            let chunk_src_end = text_start + text.len();

                            // Advance the cursor past links that ended before this chunk starts, then check if any remaining link overlaps it
                            // When none does, skip all hyperlink bookkeeping so the common no-link chunk does no extra work
                            let chunk_links = collect_chunk_targets(
                                &self.buffers.link_targets,
                                &mut next_link_idx,
                                chunk_src_start,
                                chunk_src_end,
                                pretty,
                                &self.buffers.transforms,
                            );
                            let chunk_inline_codes = collect_chunk_targets(
                                &self.buffers.inline_code_targets,
                                &mut next_inline_code_idx,
                                chunk_src_start,
                                chunk_src_end,
                                pretty,
                                &self.buffers.transforms,
                            );

                            let mut byte_offset = text_start;
                            let mut seg_x_offset: usize = 0;
                            let is_in_code = in_untagged_code(text_start, self.buffers);
                            pending_line_is_code = is_in_code;
                            if track_inner_backtick {
                                match pending_backtick.as_mut() {
                                    Some(pb) if pb.byte_start.is_none() => {
                                        pb.line_idx = lines.len();
                                        pb.byte_start = Some(cur_bytes_in_line);
                                    }
                                    Some(_) | None => { /* 仅为完整的行内代码记录分隔符。 */
                                    }
                                }
                            }
                            for (idx, segment) in transformed.split('\n').enumerate() {
                                if idx > 0 {
                                    line_source_map.push(current_source_line);
                                    let line = Line::from(current_spans);
                                    current_spans = Vec::new();
                                    lines.push(if is_in_code {
                                        line.style(code_bg_style)
                                    } else {
                                        line
                                    });
                                    if byte_offset > last_line_count_pos {
                                        current_source_line += count_newlines_in_range(
                                            last_line_count_pos,
                                            byte_offset,
                                            self.text,
                                        );
                                        last_line_count_pos = byte_offset;
                                    }
                                    cur_col_in_line = 0;
                                    cur_bytes_in_line = 0;
                                }

                                if !chunk_links.is_empty() {
                                    emit_segment_hyperlinks(
                                        &chunk_links,
                                        &self.buffers.link_targets,
                                        segment,
                                        seg_x_offset,
                                        cur_col_in_line,
                                        lines.len(),
                                        &mut hyperlinks,
                                    );
                                }
                                if !chunk_inline_codes.is_empty() {
                                    emit_segment_hyperlinks(
                                        &chunk_inline_codes,
                                        &self.buffers.inline_code_targets,
                                        segment,
                                        seg_x_offset,
                                        cur_col_in_line,
                                        lines.len(),
                                        &mut inline_code_spans,
                                    );
                                }

                                if !segment.is_empty() {
                                    current_spans
                                        .push(Span::styled(segment.to_string(), ratatui_style));
                                    cur_col_in_line += unicode_display_width(segment);
                                    cur_bytes_in_line += segment.len();
                                }
                                byte_offset += segment.len() + 1;
                                seg_x_offset += segment.len() + 1;
                            }
                            if track_inner_backtick {
                                match pending_backtick.as_mut() {
                                    Some(pb) => {
                                        if lines.len() != pb.line_idx {
                                            pb.multi_line = true;
                                        } else {
                                            pb.byte_end = Some(cur_bytes_in_line);
                                        }
                                    }
                                    None => { /* 仅为完整的行内代码记录分隔符。 */ }
                                }
                            }
                        }
                    }
                }
                last_pos = ev.pos;
            }

            match ev.kind {
                RenderEventKind::Replace => {
                    if ev.is_end && replace == Some(ev.index) {
                        replace = None;
                    } else if !ev.is_end && replace.is_none() && table_replace.is_none() {
                        let Some(repl) = self.buffers.replaces.get(ev.index) else {
                            continue;
                        };
                        replace = Some(ev.index);

                        // Update source line to code start
                        if repl.range.start > last_line_count_pos {
                            current_source_line += count_newlines_in_range(
                                last_line_count_pos,
                                repl.range.start,
                                self.text,
                            );
                        }
                        let code_start_source_line = current_source_line;

                        let bq_depth = repl.bq_depth;
                        for (line_idx, line_spans) in repl.highlighted.iter().enumerate() {
                            current_source_line = code_start_source_line + line_idx;
                            let mut need_bq_prefix = bq_depth > 0 && line_idx > 0;

                            for (syn_style, text) in line_spans {
                                let full_style = anstyle_syntect::to_anstyle(*syn_style);
                                let with_bg =
                                    full_style.bg_color(self.ms.code_background.get_bg_color());
                                // This is the only legitimate inline adapt_style call for a dynamically created syntect+background combo
                                let adapted = adapt_style(with_bg, self.ms.color_level);
                                let ratatui_style: ratatui::style::Style = adapted.style_into();

                                for (idx, segment) in text.split('\n').enumerate() {
                                    if idx > 0 {
                                        if need_bq_prefix {
                                            push_blockquote_prefix(
                                                &mut current_spans,
                                                &mut cur_col_in_line,
                                                &mut cur_bytes_in_line,
                                                bq_depth,
                                                bq_ratatui_style,
                                                pretty,
                                            );
                                        }
                                        line_source_map.push(current_source_line);
                                        let line = Line::from(current_spans).style(code_bg_style);
                                        current_spans = Vec::new();
                                        lines.push(line);
                                        current_source_line += 1;
                                        cur_col_in_line = 0;
                                        cur_bytes_in_line = 0;
                                        need_bq_prefix = bq_depth > 0;
                                    }
                                    if !segment.is_empty() {
                                        if need_bq_prefix {
                                            push_blockquote_prefix(
                                                &mut current_spans,
                                                &mut cur_col_in_line,
                                                &mut cur_bytes_in_line,
                                                bq_depth,
                                                bq_ratatui_style,
                                                pretty,
                                            );
                                            need_bq_prefix = false;
                                        }
                                        current_spans
                                            .push(Span::styled(segment.to_string(), ratatui_style));
                                        cur_col_in_line += unicode_display_width(segment);
                                        cur_bytes_in_line += segment.len();
                                    }
                                }
                            }

                            if !current_spans.is_empty() {
                                line_source_map.push(current_source_line);
                                let line = Line::from(current_spans).style(code_bg_style);
                                current_spans = Vec::new();
                                lines.push(line);
                                cur_col_in_line = 0;
                                cur_bytes_in_line = 0;
                            }
                        }

                        last_pos = repl.range.end;
                        let newlines_in_code =
                            count_newlines_in_range(repl.range.start, repl.range.end, self.text);
                        current_source_line = code_start_source_line + newlines_in_code;
                        last_line_count_pos = repl.range.end;

                        if checkpoint_output_lines.is_none()
                            && checkpoint_info.is_some_and(|(_, cp_byte)| last_pos >= cp_byte)
                        {
                            checkpoint_output_lines = Some(lines.len());
                        }
                    }
                }
                RenderEventKind::Table => {
                    if ev.is_end && table_replace == Some(ev.index) {
                        table_replace = None;
                    } else if !ev.is_end && table_replace.is_none() && pretty {
                        let Some(trepl) = self.buffers.table_replaces.get_mut(ev.index) else {
                            continue;
                        };
                        let line_count = trepl.styled_lines.len();
                        table_replace = Some(ev.index);

                        // Tables always start at a line boundary, so for them this is a no-op
                        // A display-math block replacement can occur mid-paragraph (`text $$x$$ more`)
                        // Without the flush, the pending "text " spans would be emitted AFTER the block lines
                        if trepl.bq_depth > 0
                            && is_pure_blockquote_prefix(self.text, trepl.range.start)
                        {
                            current_spans.clear();
                        } else if !current_spans.is_empty() {
                            line_source_map.push(current_source_line);
                            lines.push(Line::from(current_spans));
                            current_spans = Vec::new();
                            // cur_col_in_line is reset unconditionally after the block lines are emitted below
                        }

                        // Update source line to table start
                        if trepl.range.start > last_line_count_pos {
                            current_source_line += count_newlines_in_range(
                                last_line_count_pos,
                                trepl.range.start,
                                self.text,
                            );
                        }
                        let table_start_source_line = current_source_line;
                        let table_base_line = lines.len();
                        let bq_col_offset = trepl.bq_depth * 2;

                        for (line_idx, styled_line) in trepl.styled_lines.iter().enumerate() {
                            let offset = trepl
                                .line_source_offsets
                                .get(line_idx)
                                .copied()
                                .unwrap_or(0);
                            current_source_line = table_start_source_line + offset;
                            line_source_map.push(current_source_line);
                            lines.push(prefix_line_with_bq(
                                styled_line,
                                trepl.bq_depth,
                                bq_ratatui_style,
                                pretty,
                            ));
                        }
                        // Translate table-local hyperlink coordinates into absolute line indices and append to the global list
                        for link in &trepl.hyperlinks {
                            hyperlinks.push(HyperlinkTarget {
                                line_index: table_base_line + link.line_offset,
                                column_range: (link.column_range.start + bq_col_offset)
                                    ..(link.column_range.end + bq_col_offset),
                                url: link.url.clone(),
                                id: link.id,
                            });
                        }
                        for span in trepl.inline_code_spans.drain(..) {
                            inline_code_spans.push(HyperlinkTarget {
                                line_index: table_base_line + span.line_offset,
                                column_range: (span.column_range.start + bq_col_offset)
                                    ..(span.column_range.end + bq_col_offset),
                                url: span.url,
                                id: span.id,
                            });
                        }
                        let bq_byte_offset = trepl.bq_depth * "│ ".len();
                        for mut span in trepl.inline_code_backticks.drain(..) {
                            span.line_idx += table_base_line;
                            span.byte_range.start += bq_byte_offset;
                            span.byte_range.end += bq_byte_offset;
                            inline_code_backticks.push(span);
                        }
                        pending_backtick = None;
                        if trepl.n_cols > 0 {
                            tables.push(TableCopyMeta {
                                line_index: table_base_line,
                                line_count,
                                n_cols: trepl.n_cols,
                                cells: trepl.cell_copies.clone(),
                            });
                        }
                        // Table emits whole pre-rendered lines; reset col/bytes so any subsequent inline content starts at 0
                        cur_col_in_line = 0;
                        cur_bytes_in_line = 0;

                        last_pos = trepl.range.end;
                        let newlines_in_table =
                            count_newlines_in_range(trepl.range.start, trepl.range.end, self.text);
                        current_source_line = table_start_source_line + newlines_in_table;
                        last_line_count_pos = trepl.range.end;

                        if checkpoint_output_lines.is_none()
                            && checkpoint_info.is_some_and(|(_, cp_byte)| last_pos >= cp_byte)
                        {
                            checkpoint_output_lines = Some(lines.len());
                        }
                    }
                }
                RenderEventKind::Mermaid => {
                    if ev.is_end && mermaid_replace == Some(ev.index) {
                        mermaid_replace = None;
                    } else if !ev.is_end && mermaid_replace.is_none() && pretty {
                        let Some(mrepl) = self.buffers.mermaid_replaces.get(ev.index) else {
                            continue;
                        };
                        mermaid_replace = Some(ev.index);

                        if mrepl.bq_depth > 0
                            && is_pure_blockquote_prefix(self.text, mrepl.range.start)
                        {
                            current_spans.clear();
                            cur_bytes_in_line = 0;
                        }
                        if mrepl.range.start > last_line_count_pos {
                            current_source_line += count_newlines_in_range(
                                last_line_count_pos,
                                mrepl.range.start,
                                self.text,
                            );
                        }
                        let start_source_line = current_source_line;

                        for styled_line in &mrepl.styled_lines {
                            line_source_map.push(start_source_line);
                            lines.push(prefix_line_with_bq(
                                styled_line,
                                mrepl.bq_depth,
                                bq_ratatui_style,
                                pretty,
                            ));
                        }
                        cur_col_in_line = 0;

                        last_pos = mrepl.range.end;
                        let newlines =
                            count_newlines_in_range(mrepl.range.start, mrepl.range.end, self.text);
                        current_source_line = start_source_line + newlines;
                        last_line_count_pos = mrepl.range.end;

                        if checkpoint_output_lines.is_none()
                            && checkpoint_info.is_some_and(|(_, cp_byte)| last_pos >= cp_byte)
                        {
                            checkpoint_output_lines = Some(lines.len());
                        }
                    }
                }
                RenderEventKind::Highlight => {
                    if ev.is_end {
                        self.buffers.active_highlights.retain(|&x| x != ev.index);
                    } else {
                        self.buffers.active_highlights.push(ev.index);
                    }
                }
            }
        }

        // 末尾未被其他区间覆盖的原文只执行保留字节长度的转换。
        match self.text.get(last_pos..) {
            Some(raw) if !raw.is_empty() => {
                let transformed = self.apply_transforms(raw, last_pos, false);
                debug_assert_eq!(transformed.len(), raw.len());
                let text: &str = &transformed;
                let is_only_whitespace = text.as_bytes().iter().all(u8::is_ascii_whitespace);

                if !(pretty && is_only_whitespace) {
                    if last_pos > last_line_count_pos {
                        current_source_line +=
                            count_newlines_in_range(last_line_count_pos, last_pos, self.text);
                        last_line_count_pos = last_pos;
                    }
                    let chunk_src_start = last_pos;
                    let chunk_src_end = last_pos + text.len();

                    // Same cursor-skip pattern as the main path: a no-link chunk skips all hyperlink bookkeeping
                    // Trailing text bypasses apply_transforms (it's emitted raw), so transformed offsets equal source offsets within the chunk
                    let chunk_links = collect_chunk_targets(
                        &self.buffers.link_targets,
                        &mut next_link_idx,
                        chunk_src_start,
                        chunk_src_end,
                        false,
                        &[],
                    );
                    let chunk_inline_codes = collect_chunk_targets(
                        &self.buffers.inline_code_targets,
                        &mut next_inline_code_idx,
                        chunk_src_start,
                        chunk_src_end,
                        false,
                        &[],
                    );

                    let mut byte_offset = last_pos;
                    let mut seg_x_offset: usize = 0;
                    let is_in_code = in_untagged_code(last_pos, self.buffers);
                    pending_line_is_code = is_in_code;

                    for (idx, segment) in text.split('\n').enumerate() {
                        if idx > 0 {
                            line_source_map.push(current_source_line);
                            let line = Line::from(current_spans);
                            current_spans = Vec::new();
                            lines.push(if is_in_code {
                                line.style(code_bg_style)
                            } else {
                                line
                            });
                            if byte_offset > last_line_count_pos {
                                current_source_line += count_newlines_in_range(
                                    last_line_count_pos,
                                    byte_offset,
                                    self.text,
                                );
                                last_line_count_pos = byte_offset;
                            }
                            cur_col_in_line = 0;
                        }

                        if !chunk_links.is_empty() {
                            emit_segment_hyperlinks(
                                &chunk_links,
                                &self.buffers.link_targets,
                                segment,
                                seg_x_offset,
                                cur_col_in_line,
                                lines.len(),
                                &mut hyperlinks,
                            );
                        }
                        if !chunk_inline_codes.is_empty() {
                            emit_segment_hyperlinks(
                                &chunk_inline_codes,
                                &self.buffers.inline_code_targets,
                                segment,
                                seg_x_offset,
                                cur_col_in_line,
                                lines.len(),
                                &mut inline_code_spans,
                            );
                        }

                        if !segment.is_empty() {
                            current_spans.push(Span::raw(segment.to_string()));
                            cur_col_in_line += unicode_display_width(segment);
                        }
                        byte_offset += segment.len() + 1;
                        seg_x_offset += segment.len() + 1;
                    }
                }
            }
            Some(_) | None => { /* 所有正文区间均已输出。 */ }
        }

        // Emit final line. Use the code-block membership of the chunk that produced these spans, not a recomputed one.
        // An unterminated bare fence ends its range exactly at last_pos (EOF); the end-exclusive range check there would drop the code bg
        if !current_spans.is_empty() {
            line_source_map.push(current_source_line);
            let final_is_code = pending_line_is_code;
            let line = Line::from(current_spans);
            lines.push(if final_is_code {
                line.style(code_bg_style)
            } else {
                line
            });
        }

        // If checkpoint wasn't captured during event processing, compute it based on the number of newlines in the text up to checkpoint byte
        // This handles cases where there are no events past the checkpoint (e.g., incomplete list items).
        if checkpoint_output_lines.is_none() {
            match checkpoint_info {
                Some((_, cp_byte)) => {
                    // The checkpoint is at the start of the NEXT block, so the frozen content must not include anything at or after cp_byte
                    // line_source_map[i] is the source line at which output line i was created; source_line_at_cp is the source line containing cp_byte

                    let source_line_at_cp = count_newlines_in_range(0, cp_byte, self.text);

                    // When the checkpoint is at or past the end of the text, ALL output lines are frozen (the checkpointed block consumed the entire input)
                    // Otherwise, output lines created at source lines strictly before the checkpoint source line are frozen
                    let complete_lines = if cp_byte >= self.text.len() {
                        lines.len()
                    } else {
                        line_source_map
                            .iter()
                            .take_while(|&&src_line| src_line < source_line_at_cp)
                            .count()
                    };

                    checkpoint_output_lines = Some(complete_lines.min(lines.len()));
                }
                None => { /* 检查点尚未到达，继续排版。 */ }
            }
        }

        let checkpoint = match (checkpoint_info, checkpoint_output_lines) {
            (Some((kind, source_bytes)), Some(output_lines)) => Some(Checkpoint {
                source_bytes,
                output_lines,
                kind,
            }),
            _ => None,
        };

        // Now that `line_source_map` is final, map each parsed code block's body onto its rendered (pre-wrap) line range
        let text = self.text;
        let code_blocks = crate::output::build_code_block_spans(
            text,
            &line_source_map,
            &mut self.buffers.code_blocks,
        );
        let blockquotes = crate::output::build_blockquote_copy_metas(
            text,
            &line_source_map,
            &mut self.buffers.blockquotes,
        );

        inline_code_spans.sort_by_key(|s| (s.line_index, s.column_range.start));
        inline_code_backticks.sort_by_key(|s| (s.line_idx, s.byte_range.start));

        (
            MarkdownRenderOutput {
                lines,
                line_source_map,
                hyperlinks,
                inline_code_spans,
                inline_code_backticks,
                code_blocks,
                tables,
                blockquotes,
            },
            checkpoint,
        )
    }
}
