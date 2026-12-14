//! 会话块的强调条、内边距和内容列采用同一套布局计算。
// 本文件由 Aelita 从上游终端组件移植并修改，来源与许可见工作区 NOTICE。

use ratatui::layout::Rect;

/// 终端列数，窄视口优先保留正文。
#[derive(Debug, Clone, Copy)]
pub struct LayoutConfig {
    pub block_pad_left: u16,
    pub block_pad_right: u16,
}

/// Horizontal layout columns for scrollback entries. Selection borders are drawn INTO the outer viewport padding,
/// not as part of this layout. Scrollbar is handled separately.
#[derive(Debug, Clone)]
pub struct HorizontalLayout {
    pub accent: Rect,
    pub left_padding: Rect,
    pub content: Rect,
    pub right_padding: Rect,
}

impl HorizontalLayout {
    /// Accent width is always 1.
    pub const ACCENT: u16 = 1;

    /// Resolve `(accent_w, left_pad, content_w, right_pad)` for `total_width`.
    /// When `total_width >= 1`, shrinks `right_pad`, then `left_pad`, then `accent_w` so `content_w >= 1`
    /// and height measurement agrees cell-for-cell with rendering.
    pub fn resolve_widths(
        total_width: u16,
        hide_accent: bool,
        config: &LayoutConfig,
    ) -> (u16, u16, u16, u16) {
        if total_width == 0 {
            return (0, 0, 0, 0);
        }
        let mut accent_w = if hide_accent { 0 } else { Self::ACCENT };
        let mut left_pad = config.block_pad_left;
        let mut right_pad = config.block_pad_right;
        // 先留出一列正文，再分配强调条和两侧缩进，避免大缩进相加越界。
        let room = total_width - 1;
        accent_w = accent_w.min(room);
        left_pad = left_pad.min(room - accent_w);
        right_pad = right_pad.min(room - accent_w - left_pad);
        let content_w = total_width - accent_w - left_pad - right_pad;
        (accent_w, left_pad, content_w, right_pad)
    }

    /// Split `area` into `[accent, left_padding, content, right_padding]` using [`Self::resolve_widths`].
    pub fn split_area(area: Rect, hide_accent: bool, config: &LayoutConfig) -> [Rect; 4] {
        let (accent_w, left_w, content_w, right_w) =
            Self::resolve_widths(area.width, hide_accent, config);
        let x0 = area.x;
        let x1 = x0.saturating_add(accent_w);
        let x2 = x1.saturating_add(left_w);
        let x3 = x2.saturating_add(content_w);
        [
            Rect::new(x0, area.y, accent_w, area.height),
            Rect::new(x1, area.y, left_w, area.height),
            Rect::new(x2, area.y, content_w, area.height),
            Rect::new(x3, area.y, right_w, area.height),
        ]
    }

    /// Subtract `ts_reserved` from `content_w` only when space remains for at least one text column.
    pub fn apply_timestamp_reserve(content_w: u16, ts_reserved: u16) -> u16 {
        if ts_reserved > 0 && content_w > ts_reserved {
            content_w - ts_reserved
        } else {
            content_w
        }
    }

    pub fn new(area: Rect, config: &LayoutConfig) -> Self {
        let [accent, left_padding, content, right_padding] = Self::split_area(area, false, config);

        Self {
            accent,
            left_padding,
            content,
            right_padding,
        }
    }
}
