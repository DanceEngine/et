//! 解析 ANSI 转义序列，按可见宽度拆分终端输出。
// 本文件由 Aelita 从上游终端组件移植并修改，来源与许可见工作区 NOTICE。

use std::fmt;

use anstyle_parse::{DefaultCharAccumulator, Params, Parser, Perform};
use unicode_segmentation::UnicodeSegmentation;

/// Represents a line segment (physical row) with its content and ANSI state
#[derive(Debug, Clone)]
pub struct LineSegment<'a> {
    /// Contiguous string content
    pub content: &'a str,
    /// Has a trailing crlf at the end of it
    pub ends_with_crlf: bool,
}

impl fmt::Display for LineSegment<'_> {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        // To write without crlf, can simply write segment.content
        write!(f, "{}", self.content)?;
        if self.ends_with_crlf {
            write!(f, "\r\n")?;
        }
        Ok(())
    }
}

/// The parse events `split_into_line_segments` distinguishes. Everything the splitter cares about: printable characters
/// (visual width), CR, LF; every other action (SGR colors, cursor moves, OSC, …) merely extends the current segment byte
/// range.
enum SegmentEvent {
    Print(char),
    CarriageReturn,
    LineFeed,
    /// Any other complete escape/control action.
    Other,
}

/// `anstyle_parse::Perform` implementor that records the single event (if any) produced by the byte just fed to the
/// parser. The VTE state machine dispatches at most one action per input byte, so a one-slot buffer is sufficient. Print
/// events are dispatched on the *final* byte of a UTF-8 sequence; the char itself tells us how many bytes it spans.
#[derive(Default)]
struct EventCollector {
    event: Option<SegmentEvent>,
}

impl Perform for EventCollector {
    fn print(&mut self, c: char) {
        self.event = Some(SegmentEvent::Print(c));
    }

    fn execute(&mut self, byte: u8) {
        self.event = Some(match byte {
            b'\r' => SegmentEvent::CarriageReturn,
            b'\n' => SegmentEvent::LineFeed,
            _ => SegmentEvent::Other,
        });
    }

    fn csi_dispatch(&mut self, _: &Params, _: &[u8], _: bool, _: u8) {
        self.event = Some(SegmentEvent::Other);
    }

    fn esc_dispatch(&mut self, _: &[u8], _: bool, _: u8) {
        self.event = Some(SegmentEvent::Other);
    }

    fn osc_dispatch(&mut self, _: &[&[u8]], _: bool) {
        self.event = Some(SegmentEvent::Other);
    }

    fn hook(&mut self, _: &Params, _: &[u8], _: bool, _: u8) {
        self.event = Some(SegmentEvent::Other);
    }

    fn put(&mut self, _: u8) {
        self.event = Some(SegmentEvent::Other);
    }

    fn unhook(&mut self) {
        self.event = Some(SegmentEvent::Other);
    }
}

/// 当前行在原文中的起点与已经占用的列数。ANSI 控制序列只改变字节位置。
struct Row {
    start: usize,
    columns: usize,
}

/// 在完整字素前换行。即使终端窄到放不下一个字素，也让它单独占一行。
fn wrap_run<'a>(
    input: &'a str,
    range: std::ops::Range<usize>,
    term_width: usize,
    row: &mut Row,
    segments: &mut Vec<LineSegment<'a>>,
) {
    let start = range.start;
    let Some(run) = input.get(range) else { return };
    for (offset, cluster) in run.grapheme_indices(true) {
        let width = aelita_tui_text::grapheme_display_width(cluster);
        if row.columns > 0 && width > 0 && row.columns + width > term_width {
            let boundary = start + offset;
            let Some(content) = input.get(row.start..boundary) else {
                return;
            };
            segments.push(LineSegment {
                content,
                ends_with_crlf: false,
            });
            row.start = boundary;
            row.columns = 0;
        }
        row.columns += width;
    }
}

/// 按物理终端行拆分，保留完整控制序列并借用原文。未结束的转义序列留在输入端。
pub fn split_into_line_segments(input: &str, term_width: usize) -> Vec<LineSegment<'_>> {
    let mut parser = Parser::<DefaultCharAccumulator>::new();
    let mut performer = EventCollector::default();
    let mut segments = Vec::new();
    let mut row = Row {
        start: 0,
        columns: 0,
    };
    let mut end = 0;
    let mut prev_is_cr = false;
    let mut run_start = None;

    for (index, byte) in input.bytes().enumerate() {
        parser.advance(&mut performer, byte);
        let Some(event) = performer.event.take() else {
            // 解析器仅在 UTF-8 字符或控制序列结束时发出事件。
            continue;
        };

        let start = match event {
            SegmentEvent::Print(ch) => index + 1 - ch.len_utf8(),
            SegmentEvent::LineFeed | SegmentEvent::CarriageReturn | SegmentEvent::Other => {
                index + 1
            }
        };
        if start != end {
            // 控制序列隔开两个可打印片段，分别计算各自的字素边界。
            for first in run_start.take().iter() {
                wrap_run(input, *first..end, term_width, &mut row, &mut segments);
            }
        }
        match event {
            SegmentEvent::Print(_) => {
                run_start.get_or_insert(start);
                prev_is_cr = false;
            }
            SegmentEvent::CarriageReturn => {
                row.columns = 0;
                prev_is_cr = true;
            }
            SegmentEvent::LineFeed => {
                // 换行可能打断一个未完成的转义序列，只收取上一个已解析事件的字节。
                let line_end = end - usize::from(prev_is_cr);
                segments.extend(input.get(row.start..line_end).map(|content| LineSegment {
                    content,
                    ends_with_crlf: true,
                }));
                row.start = index + 1;
                row.columns = 0;
                prev_is_cr = false;
            }
            SegmentEvent::Other => prev_is_cr = false,
        }
        end = index + 1;
    }

    for first in run_start.iter() {
        wrap_run(input, *first..end, term_width, &mut row, &mut segments);
    }
    if end > row.start {
        segments.extend(input.get(row.start..end).map(|content| LineSegment {
            content,
            ends_with_crlf: false,
        }));
    }
    segments
}
