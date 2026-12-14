//! 全屏终端入口。宿主事件和终端输入共享同一个 Ui 所有者，空闲时挂起等待。

use crate::{
    EventError, Ui,
    inline::Terminal,
    protocol::{Command, Event},
};
use crossterm::{
    cursor::Show,
    event::{
        DisableBracketedPaste, DisableMouseCapture, EnableBracketedPaste, EnableMouseCapture,
        EventStream,
    },
    execute,
    terminal::{
        EnterAlternateScreen, LeaveAlternateScreen, disable_raw_mode, enable_raw_mode,
        is_raw_mode_enabled,
    },
};
use futures_util::StreamExt;
use ratatui::backend::CrosstermBackend;
use std::{io, time::Duration};
use tokio::sync::mpsc::{Receiver, Sender};

#[derive(Debug, thiserror::Error)]
pub enum RunError {
    #[error("终端操作失败，{0}")]
    Terminal(#[from] io::Error),
    #[error(transparent)]
    Event(#[from] EventError),
    #[error("宿主已关闭命令通道")]
    Disconnected,
}

struct Screen {
    raw_enabled_here: bool,
    active: bool,
}

impl Screen {
    fn enter() -> io::Result<Self> {
        let raw_enabled_here = !is_raw_mode_enabled()?;
        if raw_enabled_here {
            enable_raw_mode()?;
        }
        let screen = Self {
            raw_enabled_here,
            active: true,
        };
        execute!(
            io::stdout(),
            EnterAlternateScreen,
            EnableMouseCapture,
            EnableBracketedPaste
        )?;
        Ok(screen)
    }

    fn close(&mut self) -> io::Result<()> {
        self.active = false;
        let restore = execute!(
            io::stdout(),
            Show,
            DisableBracketedPaste,
            DisableMouseCapture,
            LeaveAlternateScreen
        );
        let raw = if self.raw_enabled_here {
            disable_raw_mode()
        } else {
            Ok(())
        };
        restore.and(raw)
    }
}

impl Drop for Screen {
    fn drop(&mut self) {
        if !self.active {
            return;
        }
        // 任务被取消或进入终端时部分失败，也要恢复原始输入模式。
        let Err(error) = self.close() else { return };
        tracing::error!(%error, "恢复终端失败");
    }
}

/// 使用当前进程的终端。用户退出时先发送 Exit，宿主关闭事件通道也会结束循环。
/// 嵌入已有终端程序时可单独使用 Ui 的同步入口。
pub async fn run(
    ui: &mut Ui,
    events: Receiver<Event>,
    commands: Sender<Command>,
) -> Result<(), RunError> {
    let mut screen = Screen::enter()?;
    let result = drive(ui, events, commands).await;
    match (result, screen.close()) {
        (Ok(()), restored) => Ok(restored?),
        (Err(error), Ok(())) => Err(error),
        (Err(error), Err(restore)) => {
            tracing::error!(%restore, "恢复终端失败");
            Err(error)
        }
    }
}

const EVENT_BATCH: usize = 64;

async fn drive(
    ui: &mut Ui,
    mut events: Receiver<Event>,
    commands: Sender<Command>,
) -> Result<(), RunError> {
    let mut terminal = Terminal::new(CrosstermBackend::new(io::stdout()))?;
    let mut input = EventStream::new();
    let mut pending = None;
    let mut batch = Vec::with_capacity(EVENT_BATCH);
    let mut redraw = true;
    let origin = tokio::time::Instant::now();
    let offset = ui.now;
    loop {
        ui.advance(offset + origin.elapsed());
        if redraw {
            terminal.draw(|frame| {
                frame.cursor_position = ui.render(frame.area, frame.buffer);
            })?;
        }
        redraw = true;
        let timeout = ui.editor().and_then(|input| input.editor.poll_timeout_ms());
        // 宿主整体退出时先读完队列中的事件，两个通道同时关闭也视为正常结束。
        let receiving = !events.is_closed();
        tokio::select! {
            count = events.recv_many(&mut batch, EVENT_BATCH) => {
                if count == 0 { return Ok(()) }
                ui.advance(offset+origin.elapsed());
                for event in batch.drain(..) { ui.apply(event)?; }
            }
            event = input.next(), if receiving && pending.is_none() => {
                let Some(event) = event else { return Ok(()) };
                ui.advance(offset+origin.elapsed());
                pending = ui.handle(event?);
            }
            // 等待发送空间时继续接收宿主事件，避免两个有界通道互相等待。
            permit = commands.reserve(), if receiving && pending.is_some() => {
                let permit = match permit {
                    Ok(permit) => permit,
                    Err(_) if events.is_closed() => continue,
                    Err(_) => return Err(RunError::Disconnected),
                };
                let Some(command) = pending.take() else { continue };
                let exit = command == Command::Exit;
                permit.send(command);
                if exit { return Ok(()) }
                redraw = false;
            }
            () = commands.closed(), if receiving => {
                if !events.is_closed() {
                    return Err(RunError::Disconnected);
                }
            }
            // 只在回合或后台任务存活时唤醒。耗时按单调时钟计算，不依赖绘制次数。
            () = tokio::time::sleep(Duration::from_millis(100)), if ui.animate() => {
                redraw = true;
            }
            () = wait_for_drag(timeout) => {
                let area = ui.editor_area;
                let Some(input) = ui.editor() else { continue };
                input.editor.tick(area, input.state);
            }
        }
    }
}

/// 仅拖动选区离开输入框时需要定时滚动。
async fn wait_for_drag(timeout: Option<u64>) {
    match timeout {
        Some(ms) => tokio::time::sleep(Duration::from_millis(ms)).await,
        None => std::future::pending().await,
    }
}
