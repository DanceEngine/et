//! 回合行。左侧显示阶段和计时，右侧显示总耗时、用量及转后台、停止按钮。
// 由 Aelita 从上游终端组件移植并修改，来源与许可见工作区 NOTICE。
use crate::{
    Theme,
    line_utils::{display_width, truncate_line, truncate_str},
};
use ratatui::{
    buffer::Buffer,
    layout::Rect,
    style::{Color, Modifier, Style},
    text::{Line, Span},
};
use std::time::Duration;
use unicode_width::UnicodeWidthStr;

const BRAILLE: [&str; 8] = ["⠋", "⠙", "⠹", "⠸", "⠼", "⠴", "⠦", "⠧"];
const DOTS: [&str; 4] = ["⋅", ":", "⸬", "⁙"];
const MONITOR: [&str; 4] = ["○", "◎", "◉", "◎"];

pub fn dot_spinner(tick: u64) -> &'static str {
    DOTS[(tick / SPINNER_DIVISOR) as usize % DOTS.len()]
}
/// 原版转圈动画每四个 30 Hz 时钟单位前进一步，后台监视指示器减半速。
const SPINNER_DIVISOR: u64 = 4;
const MONITOR_PULSE_DIVISOR: u64 = 8;
/// 窄窗口隐藏阶段计时，避免与右边的总计时挤在一起。
const PHASE_TIMER_MIN_WIDTH: u16 = 60;
const USER_WAITING_PULSE_SPEED: f32 = 0.08;

fn pending_diamond_color(theme: &Theme, accent: Color, tick: u64) -> Color {
    let brightness = crate::theme::pulse_brightness(tick, USER_WAITING_PULSE_SPEED);
    crate::color::blend_color(theme.bg_base, accent, 0.3 + brightness * 0.7).unwrap_or(accent)
}

#[derive(Debug, Default)]
pub struct TurnStatusOutput {
    /// 仅返回本帧实际绘制的按钮位置，终端缩放时同步收缩命中区域。
    pub cancel_button: Option<Rect>,
    pub bg_button: Option<Rect>,
    pub watching_cue: Option<Rect>,
}

/// 本帧绘制需要的时钟和鼠标状态均由界面持有者提供。
pub struct TurnStatusArgs<'a> {
    pub label: &'a str,
    pub activity_style: Style,
    pub turn_elapsed: Duration,
    pub phase_elapsed: Duration,
    pub tick: u64,
    pub total_tokens: Option<u64>,
    pub show_bg: bool,
    pub is_pending_user_input: bool,
    pub cancel_hovered: bool,
    pub bg_hovered: bool,
}

pub fn render_turn_status(
    buf: &mut Buffer,
    area: Rect,
    theme: &Theme,
    args: TurnStatusArgs<'_>,
) -> TurnStatusOutput {
    let TurnStatusArgs {
        label,
        activity_style,
        turn_elapsed,
        phase_elapsed,
        tick,
        total_tokens,
        show_bg,
        is_pending_user_input,
        cancel_hovered,
        bg_hovered,
    } = args;
    let mut turn_timer_str = format_duration(turn_elapsed);
    for tokens in total_tokens.iter().copied().filter(|n| *n > 0) {
        turn_timer_str.push_str(&format!(" ⇣{}", format_tokens_short(tokens)));
    }
    let mut bg_str = if show_bg {
        if bg_hovered {
            " [send to bg]"
        } else {
            " [\u{2193}]"
        }
    } else {
        ""
    };
    let mut cancel_str = if show_bg { "[stop]" } else { " [stop]" };
    let avail = usize::from(area.width);
    let mut turn_timer_width = display_width(&turn_timer_str);
    let mut bg_width = display_width(bg_str);
    let mut cancel_width = display_width(cancel_str);
    if turn_timer_width + bg_width + cancel_width > avail && show_bg && bg_hovered {
        bg_str = " [\u{2193}]";
        bg_width = display_width(bg_str);
    }
    if turn_timer_width + bg_width + cancel_width > avail {
        turn_timer_str.clear();
        turn_timer_width = 0;
    }
    if turn_timer_width + bg_width + cancel_width > avail && show_bg {
        bg_str = "";
        bg_width = 0;
    }
    if turn_timer_width + bg_width + cancel_width > avail {
        cancel_str = "[stop]";
        cancel_width = display_width(cancel_str);
    }
    if turn_timer_width + bg_width + cancel_width > avail {
        cancel_str = "";
        cancel_width = 0;
    }

    let right_width = turn_timer_width + bg_width + cancel_width;
    let icon = if is_pending_user_input {
        "◆"
    } else {
        BRAILLE[(tick / SPINNER_DIVISOR) as usize % BRAILLE.len()]
    };
    let spinner_str = format!("{icon} ");
    let spinner_width = spinner_str.width();
    let phase_timer_str = if is_pending_user_input || area.width < PHASE_TIMER_MIN_WIDTH {
        String::new()
    } else {
        format!(" {}", format_duration(phase_elapsed))
    };
    let phase_timer_width = phase_timer_str.width();
    let timer_bg = theme.bg_base;
    let timer_style = Style::default()
        .fg(theme.gray)
        .bg(timer_bg)
        .remove_modifier(Modifier::all());
    let min_gap = 1;
    let available_for_label = (area.width as usize)
        .saturating_sub(spinner_width)
        .saturating_sub(phase_timer_width)
        .saturating_sub(min_gap)
        .saturating_sub(right_width)
        .saturating_sub(2);
    let mut left_spans: Vec<Span<'static>> = Vec::with_capacity(5);
    let spinner_style = if is_pending_user_input {
        let diamond_color = pending_diamond_color(theme, theme.accent_user, tick);
        Style::default().fg(diamond_color)
    } else {
        activity_style
    };
    left_spans.push(Span::styled(spinner_str, spinner_style));

    if available_for_label > 0 {
        left_spans.push(Span::styled(
            truncate_str(label, available_for_label),
            activity_style,
        ));
    }
    if !phase_timer_str.is_empty() {
        left_spans.push(Span::styled(phase_timer_str, timer_style));
    }
    let right_start_x = area
        .x
        .saturating_add(area.width.saturating_sub(right_width as u16));
    let left_limit = right_start_x
        .saturating_sub(area.x)
        .saturating_sub(u16::from(right_width > 0));
    if left_limit > 0 {
        let left_line = truncate_line(Line::from(left_spans), usize::from(left_limit));
        buf.set_line(area.x, area.y, &left_line, left_limit);
    }
    let right_style = |fg| {
        Style::default()
            .fg(fg)
            .bg(timer_bg)
            .remove_modifier(Modifier::all())
    };
    let mut x = right_start_x;
    if !turn_timer_str.is_empty() {
        let span = Span::styled(turn_timer_str, timer_style);
        buf.set_span(x, area.y, &span, turn_timer_width as u16);
        x += turn_timer_width as u16;
    }
    let bg_button_rect = if show_bg && !bg_str.is_empty() {
        let bg_x = x;
        let bg_style = if bg_hovered {
            right_style(theme.accent_running)
        } else {
            right_style(theme.gray)
        };
        let span = Span::styled(bg_str, bg_style);
        buf.set_span(x, area.y, &span, bg_width as u16);
        x += bg_width as u16;
        Some(Rect::new(bg_x, area.y, bg_width as u16, 1))
    } else {
        None
    };
    let cancel_button_rect = if !cancel_str.is_empty() {
        let cancel_x = x;
        let cancel_style = if cancel_hovered {
            right_style(theme.accent_error)
        } else {
            right_style(theme.gray)
        };
        let span = Span::styled(cancel_str, cancel_style);
        buf.set_span(x, area.y, &span, cancel_width as u16);
        Some(Rect::new(cancel_x, area.y, cancel_width as u16, 1))
    } else {
        None
    };
    TurnStatusOutput {
        cancel_button: cancel_button_rect,
        bg_button: bg_button_rect,
        watching_cue: None,
    }
}
fn format_tokens_short(tokens: u64) -> String {
    if tokens < 1000 {
        format!("{tokens}")
    } else if tokens < 100_000 {
        let k = tokens as f64 / 1000.0;
        if tokens < 10_000 {
            format!("{k:.2}k")
        } else {
            format!("{k:.1}k")
        }
    } else if tokens < 1_000_000 {
        let k = tokens / 1000;
        format!("{k}k")
    } else {
        let m = tokens as f64 / 1_000_000.0;
        if tokens < 10_000_000 {
            format!("{m:.2}m")
        } else {
            format!("{m:.1}m")
        }
    }
}
pub fn format_duration(d: Duration) -> String {
    let total_secs = d.as_secs();
    if total_secs < 10 {
        return format!("{:.1}s", d.as_secs_f64());
    }
    if total_secs < 60 {
        return format!("{total_secs}s");
    }
    let mins = total_secs / 60;
    let secs = total_secs % 60;
    if mins < 60 {
        return format!("{mins}m{secs}s");
    }
    let hours = mins / 60;
    let remaining_mins = mins % 60;
    format!("{hours}h{remaining_mins}m")
}

/// 前台空闲时继续显示后台工作数量，点击这行可回到任务列表。
pub fn render_watchers(
    buf: &mut Buffer,
    area: Rect,
    theme: &Theme,
    tick: u64,
    commands: usize,
    agents: usize,
) -> TurnStatusOutput {
    let counts = [(commands, "command"), (agents, "subagent")]
        .into_iter()
        .filter(|(n, _)| *n > 0)
        .map(|(n, noun)| format!("{n} {noun}{}", if n == 1 { "" } else { "s" }))
        .collect::<Vec<_>>()
        .join(" · ");
    let icon = MONITOR[(tick / MONITOR_PULSE_DIVISOR) as usize % MONITOR.len()];
    let line = truncate_line(
        Line::from(vec![
            Span::styled(format!("{icon} "), theme.fg(theme.accent_system)),
            Span::styled(format!("{counts} still running"), theme.muted()),
        ]),
        usize::from(area.width),
    );
    buf.set_line(area.x, area.y, &line, area.width);
    TurnStatusOutput {
        watching_cue: Some(Rect::new(area.x, area.y, line.width() as u16, 1)),
        ..TurnStatusOutput::default()
    }
}
