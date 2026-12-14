//! 回合计时从提交时开始，阶段时钟在状态变化时重置。后台工作使用各自的起点。

use std::{borrow::Cow, time::Duration};

use crate::render::{
    dock::Section,
    turn_status::{self, TurnStatusArgs, TurnStatusOutput, format_duration},
};
use crate::{
    EventError, Ui,
    content::label,
    protocol::{Activity, Command, CompactionFinished, CompactionResult, CompactionStarted},
    work::Work,
};
use ratatui::{buffer::Buffer, layout::Rect};

pub(crate) struct Turn {
    phase: Activity,
    start: Duration,
    phase_start: Duration,
    compact: Option<(CompactionStarted, Duration)>,
    pub tokens: Option<u64>,
    pub request_since: Duration,
    pub hits: TurnStatusOutput,
}

impl Turn {
    pub fn new() -> Self {
        Self {
            phase: Activity::Idle,
            start: Duration::ZERO,
            phase_start: Duration::ZERO,
            compact: None,
            tokens: None,
            request_since: Duration::ZERO,
            hits: TurnStatusOutput::default(),
        }
    }
}

impl Ui {
    /// 同步嵌入时传入自会话启动起的单调时间。终端循环会在处理输入和绘制前推进它。
    pub fn advance(&mut self, elapsed: Duration) {
        self.now = self.now.max(elapsed);
    }

    pub(crate) fn tick(&self) -> u64 {
        (self.now.as_millis() * 30 / 1000) as u64
    }

    pub(crate) fn foreground(&self) -> Option<&Work> {
        self.transcript.work.iter().rev().find(|w| w.foreground())
    }

    pub(crate) fn interruptible(&self) -> bool {
        self.turn.phase != Activity::Idle
            || self.turn.compact.is_some()
            || self.foreground().is_some()
    }

    pub(crate) fn stop_foreground(&self) -> Command {
        match self.foreground() {
            Some(work) => Command::Stop(work.id.clone()),
            None => Command::Interrupt,
        }
    }

    pub(crate) fn animate(&self) -> bool {
        self.turn.phase != Activity::Idle
            || self.turn.compact.is_some()
            || !self.requests.is_empty()
            || self.transcript.work.iter().any(|w| w.result.is_none())
    }

    /// 提交新一轮时立即计时，宿主重复通知 Waiting 不会重置已等待的时长。
    pub(crate) fn submit_turn(&mut self) {
        self.turn.phase = Activity::Waiting;
        self.turn.phase_start = self.now;
        self.turn.start = self.now;
        self.turn.tokens = None;
    }

    pub(crate) fn set_phase(&mut self, phase: Activity) {
        if phase == self.turn.phase {
            return;
        }
        if self.turn.phase == Activity::Idle {
            self.turn.start = self.now;
            self.turn.tokens = None;
        }
        if phase == Activity::Idle {
            let elapsed = self.now.saturating_sub(self.turn.start);
            if elapsed >= Duration::from_secs(1) {
                self.transcript.notice(
                    format!("Worked for {}", format_duration(elapsed)),
                    self.options.theme.gray,
                );
            }
            self.turn.tokens = None;
        }
        self.turn.phase_start = self.now;
        self.turn.phase = phase;
    }

    pub(crate) fn begin_compaction(&mut self, start: CompactionStarted) -> Result<(), EventError> {
        if self.turn.compact.is_some() {
            return Err(EventError::CompactionActive);
        }
        let text = match start.percent {
            Some(percent) => format!("Context {percent}% full. Compacting…"),
            None => "Compacting conversation…".to_owned(),
        };
        self.transcript
            .notice(text, self.options.theme.accent_running);
        self.turn.compact = Some((start, self.now));
        Ok(())
    }

    pub(crate) fn end_compaction(&mut self, end: CompactionFinished) -> Result<(), EventError> {
        let Some((start, _)) = self.turn.compact.take() else {
            return Err(EventError::NoCompaction);
        };
        let theme = &self.options.theme;
        let secs = end.elapsed_ms as f64 / 1000.0;
        let (text, accent) = match end.result {
            CompactionResult::Completed(after) => {
                for usage in self.usage.iter_mut() {
                    usage.used = after
                }
                let text = match start.percent {
                    Some(_) => format!(
                        "Context compacted: {} → {after} tokens ({secs:.1}s)",
                        start.before
                    ),
                    None => format!(
                        "Compaction completed in {secs:.1}s · {} → {after} tokens",
                        start.before
                    ),
                };
                (text, theme.accent_success)
            }
            CompactionResult::Failed(reason) => (
                format!("Compaction failed: {}", label(&reason)),
                theme.accent_error,
            ),
            CompactionResult::Cancelled => ("Compaction cancelled".to_owned(), theme.warning),
        };
        self.transcript.notice(text, accent);
        self.turn.phase_start = self.now;
        Ok(())
    }

    pub(crate) fn draw_turn(&mut self, area: Rect, buf: &mut Buffer) {
        if area.is_empty() {
            self.turn.hits = TurnStatusOutput::default();
            return;
        }
        let theme = &self.options.theme;
        let foreground = self.foreground();
        let pending = !self.requests.is_empty();
        let mut phase_elapsed = self.now.saturating_sub(self.turn.phase_start);
        let (text, color): (Cow<'_, str>, _) = match (pending, &self.turn.compact, foreground) {
            (true, _, _) => {
                phase_elapsed = self.now.saturating_sub(self.turn.request_since);
                ("Waiting for you…".into(), theme.accent_user)
            }
            (_, Some((_, since)), _) => {
                phase_elapsed = self.now.saturating_sub(*since);
                ("Compacting…".into(), theme.accent_running)
            }
            (_, _, Some(work)) => {
                phase_elapsed = work.elapsed(self.now);
                (
                    format!("Run {}", label(&work.description)).into(),
                    theme.accent_running,
                )
            }
            _ => match &self.turn.phase {
                Activity::Waiting => ("Waiting for response…".into(), theme.accent_running),
                Activity::Thinking => ("Thinking…".into(), theme.accent_thinking),
                Activity::Responding => ("Responding…".into(), theme.accent_assistant),
                Activity::Running(text) => (label(text), theme.accent_running),
                Activity::Idle => {
                    let mut commands = 0;
                    let mut agents = 0;
                    for work in self.transcript.work.iter().filter(|w| w.result.is_none()) {
                        if work.section() == Section::Tasks {
                            commands += 1
                        } else {
                            agents += 1
                        }
                    }
                    self.turn.hits = turn_status::render_watchers(
                        buf,
                        area,
                        theme,
                        self.tick(),
                        commands,
                        agents,
                    );
                    return;
                }
            },
        };
        let hovered =
            |rect: Option<Rect>| rect.zip(self.pointer).is_some_and(|(r, p)| r.contains(p));
        let turn_elapsed = if self.turn.phase == Activity::Idle {
            phase_elapsed
        } else {
            self.now.saturating_sub(self.turn.start)
        };
        let args = TurnStatusArgs {
            label: &text,
            activity_style: theme.fg(color),
            turn_elapsed,
            phase_elapsed,
            tick: self.tick(),
            total_tokens: self.turn.tokens,
            show_bg: foreground.is_some() && !pending,
            is_pending_user_input: pending,
            cancel_hovered: hovered(self.turn.hits.cancel_button),
            bg_hovered: hovered(self.turn.hits.bg_button),
        };
        self.turn.hits = turn_status::render_turn_status(buf, area, theme, args);
    }
}
