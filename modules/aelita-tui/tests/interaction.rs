//! 从真实文档和已录制的工具调用进入公开接口，检查用户可读的终端帧和宿主收到的命令。

use aelita_tui::{
    EventError, Options, Ui,
    crossterm::event::{
        Event as Input, KeyCode, KeyEvent, KeyEventKind, KeyModifiers, MouseButton, MouseEvent,
        MouseEventKind,
    },
    inline::Terminal,
    markdown::Syntect,
    protocol::{
        Action, Activity, Answer, AnswerKind, CallId, ChildEvent, Choice, Command, CommandOutput,
        Event, Execution, Invocation, Message, MessageDelta, MessageId, MessageState, OutputStream,
        Request, RequestId, Response, Role, Subagent, SubagentEvent, ToolCall, ToolOutcome,
        ToolOutput, ToolResult, WorkFinished, WorkId, WorkKind, WorkStarted,
    },
    ratatui::{TerminalOptions, Viewport, backend::CrosstermBackend, layout::Rect},
};
use serde::Deserialize;
use std::{error::Error, fs, io, path::Path};

type Result<T> = std::result::Result<T, Box<dyn Error>>;
const ROOT: &str = env!("CARGO_MANIFEST_DIR");

/// 固定视口用于保存终端输出。Crossterm 直接写文件，读取同一帧的排版内容做断言。
fn draw(ui: &mut Ui, width: u16, height: u16) -> Result<String> {
    let output = tempfile::tempfile_in(ROOT)?;
    let backend = CrosstermBackend::new(output.try_clone()?);
    let area = Rect::new(0, 0, width, height);
    let options = TerminalOptions {
        viewport: Viewport::Fixed(area),
    };
    let mut terminal = Terminal::with_options(backend, options)?;
    let frame = terminal.draw(|frame| {
        frame.cursor_position = ui.render(frame.area, frame.buffer);
    })?;
    assert!(output.metadata()?.len() > 0);
    let mut text = String::new();
    for row in frame.buffer.content.chunks(usize::from(width)) {
        for cell in row {
            text.push_str(cell.symbol());
        }
        text.push('\n');
    }
    Ok(text)
}

fn key(code: KeyCode) -> Input {
    Input::Key(KeyEvent::new(code, KeyModifiers::NONE))
}

fn control(ch: char) -> Input {
    Input::Key(KeyEvent::new(KeyCode::Char(ch), KeyModifiers::CONTROL))
}

#[derive(Deserialize)]
struct RecordedCall {
    id: String,
    name: String,
    raw_arguments: String,
    input: FileInput,
}

#[derive(Deserialize)]
struct FileInput {
    path: String,
}

fn recorded_calls() -> Result<Vec<RecordedCall>> {
    let path = Path::new(ROOT).join("../aelita-tool-executor/tests/fixtures/qwen-tool-uses.jsonl");
    let data = fs::read_to_string(path)?;
    let calls = data
        .lines()
        .map(serde_json::from_str)
        .collect::<serde_json::Result<Vec<_>>>()?;
    assert!(calls.len() >= 2);
    Ok(calls)
}

/// 同一个文档分别以完整消息和逐行事件送达，缩放及最终回填后的显示应一致。
#[test]
fn markdown_stream_resize_and_final_replacement() -> Result<()> {
    let path = Path::new(ROOT).join("../README.md");
    let content = fs::read_to_string(&path)?;
    let id = || MessageId(path.display().to_string());
    let mut stream = Ui::new(Options {
        syntax: Some(Syntect::tokyo_night()?),
        ..Options::default()
    });
    let mut complete = Ui::new(Options::default());
    let mut chunks = content.split_inclusive('\n').take(16);
    let first = chunks
        .next()
        .ok_or_else(|| io::Error::other("模块清单为空"))?;
    stream.apply(Event::Message(Message {
        id: id(),
        role: Role::Assistant,
        text: first.to_owned(),
        state: MessageState::Streaming,
    }))?;
    let mut full = first.to_owned();
    for chunk in chunks {
        let event = Event::Append(MessageDelta {
            id: id(),
            text: chunk.to_owned(),
        });
        let bytes = serde_json::to_vec(&event)?;
        stream.apply(serde_json::from_slice(&bytes)?)?;
        full.push_str(chunk);
        draw(&mut stream, 108, 25)?;
    }
    stream.apply(Event::Finish(id()))?;
    let message = || {
        Event::Message(Message {
            id: id(),
            role: Role::Assistant,
            text: full.clone(),
            state: MessageState::Complete,
        })
    };
    complete.apply(message())?;
    for width in [108, 54, 1, 2, 148] {
        assert_eq!(
            draw(&mut stream, width, 38)?,
            draw(&mut complete, width, 38)?
        );
    }
    stream.apply(message())?;
    let frame = draw(&mut stream, 148, 60)?;
    assert_eq!(frame, draw(&mut complete, 148, 60)?);
    assert!(frame.contains("aelita-types"));
    assert_eq!(
        stream.apply(Event::Append(MessageDelta {
            id: id(),
            text: first.to_owned()
        })),
        Err(EventError::ClosedMessage(id()))
    );
    Ok(())
}

#[test]
fn tool_output_follows_recorded_call_id_across_reverse_completion() -> Result<()> {
    let calls = recorded_calls()?;
    let mut ui = Ui::new(Options::default());
    for call in calls.iter().take(2) {
        ui.apply(Event::ToolStarted(ToolCall {
            id: CallId(call.id.clone()),
            title: call.name.clone(),
            input: Some(call.raw_arguments.clone()),
        }))?;
    }
    // 使用录制路径读取本地文件，按调用名计算真实的文件长度和行数。
    let mut results = Vec::new();
    for call in calls.iter().take(2).rev() {
        let path = Path::new(ROOT)
            .join("../aelita-tool-executor")
            .join(&call.input.path);
        let count = match call.name.as_str() {
            "file_bytes" => fs::metadata(path)?.len(),
            "rust_lines" => fs::read_to_string(path)?.lines().count() as u64,
            other => {
                return Err(io::Error::other(format!("没有对应的文件统计操作，{other}")).into());
            }
        };
        let output = count.to_string();
        for ch in output.chars() {
            ui.apply(Event::ToolOutput(ToolOutput {
                id: CallId(call.id.clone()),
                stream: OutputStream::Stdout,
                text: ch.to_string(),
            }))?;
        }
        ui.apply(Event::ToolFinished(ToolResult {
            id: CallId(call.id.clone()),
            outcome: ToolOutcome::Succeeded,
            output: None,
        }))?;
        results.push(output);
    }
    let frame = draw(&mut ui, 110, 24)?;
    let (first, second) = frame
        .split_once(&calls[1].name)
        .ok_or_else(|| io::Error::other("缺少第二项工具输出"))?;
    assert!(first.contains(&calls[0].name) && first.contains(&results[1]));
    assert!(second.contains(&results[0]));
    Ok(())
}

#[test]
fn withdraw_and_answer_preserve_the_multiline_draft() -> Result<()> {
    let calls = recorded_calls()?;
    let mut ui = Ui::new(Options::default());
    let draft = fs::read_to_string(Path::new(ROOT).join("../README.md"))?
        .lines()
        .take(3)
        .collect::<Vec<_>>()
        .join("\n");
    assert_eq!(ui.handle(Input::Paste(draft.clone())), None);
    for call in calls.iter().take(2) {
        // 选项内容和身份来自同一批真实录制，宿主要求用户选择其中一项。
        let choices = calls
            .iter()
            .map(|entry| Choice {
                id: entry.id.clone(),
                label: entry.name.clone(),
            })
            .collect();
        ui.apply(Event::Request(Request {
            id: RequestId(call.id.clone()),
            title: call.name.clone(),
            detail: Some(call.raw_arguments.clone()),
            answer: AnswerKind::Select(choices),
        }))?;
    }
    draw(&mut ui, 90, 24)?;
    ui.apply(Event::Withdraw(RequestId(calls[0].id.clone())))?;
    let frame = draw(&mut ui, 90, 24)?;
    assert!(frame.contains(&calls[1].raw_arguments));
    assert_eq!(ui.handle(key(KeyCode::Down)), None);
    let command = ui
        .handle(key(KeyCode::Enter))
        .ok_or_else(|| io::Error::other("缺少选择答复"))?;
    let encoded = serde_json::to_vec(&command)?;
    assert_eq!(
        serde_json::from_slice::<Command>(&encoded)?,
        Command::Respond(Response {
            id: RequestId(calls[1].id.clone()),
            answer: Answer::Selected(calls[1].id.clone()),
        })
    );
    assert_eq!(ui.handle(key(KeyCode::Enter)), Some(Command::Submit(draft)));
    ui.apply(Event::Activity(Activity::Running(calls[0].name.clone())))?;
    assert_eq!(ui.handle(key(KeyCode::Esc)), Some(Command::Interrupt));
    assert_eq!(ui.handle(control('q')), Some(Command::Exit));
    Ok(())
}

/// 从多行历史回到草稿，继续用录制的工具名和参数完成宿主命令。
#[test]
fn history_restores_draft_and_completes_host_actions() -> Result<()> {
    let calls = recorded_calls()?;
    let first = &calls[0];
    let mut ui = Ui::new(Options::default());
    let draft = fs::read_to_string(Path::new(ROOT).join("../README.md"))?
        .lines()
        .take(3)
        .collect::<Vec<_>>()
        .join("\n");
    assert_eq!(ui.handle(Input::Paste(draft.clone())), None);
    assert_eq!(ui.handle(key(KeyCode::Enter)), Some(Command::Submit(draft)));
    assert_eq!(ui.handle(Input::Paste(first.input.path.clone())), None);
    draw(&mut ui, 84, 20)?;
    assert_eq!(ui.handle(key(KeyCode::Up)), None);
    let history = draw(&mut ui, 84, 20)?;
    assert!(history.contains("# Modules"));
    assert_eq!(ui.handle(key(KeyCode::Down)), None);
    assert_eq!(
        ui.handle(key(KeyCode::Enter)),
        Some(Command::Submit(first.input.path.clone()))
    );

    ui.apply(Event::Actions(
        calls
            .iter()
            .map(|call| Action {
                name: call.name.clone(),
                description: call.raw_arguments.clone(),
            })
            .collect(),
    ))?;
    assert_eq!(ui.handle(key(KeyCode::Char('/'))), None);
    let actions = draw(&mut ui, 84, 20)?;
    assert!(actions.contains(&first.name));
    assert_eq!(ui.handle(key(KeyCode::Tab)), None);
    assert_eq!(ui.handle(Input::Paste(first.raw_arguments.clone())), None);
    assert_eq!(
        ui.handle(key(KeyCode::Enter)),
        Some(Command::Invoke(Invocation {
            name: first.name.clone(),
            argument: Some(first.raw_arguments.clone()),
        }))
    );
    Ok(())
}

/// 连续到达的文本请求各有自己的答复，长按取消不会越过一个请求。
#[test]
fn held_escape_does_not_dismiss_the_next_question() -> Result<()> {
    let calls = recorded_calls()?;
    let mut ui = Ui::new(Options::default());
    for call in calls.iter().take(2) {
        ui.apply(Event::Request(Request {
            id: RequestId(call.id.clone()),
            title: call.name.clone(),
            detail: None,
            answer: AnswerKind::Text,
        }))?;
    }
    assert_eq!(
        ui.handle(key(KeyCode::Esc)),
        Some(Command::Respond(Response {
            id: RequestId(calls[0].id.clone()),
            answer: Answer::Cancelled,
        }))
    );
    let repeat = KeyEvent::new_with_kind(KeyCode::Esc, KeyModifiers::NONE, KeyEventKind::Repeat);
    assert_eq!(ui.handle(Input::Key(repeat)), None);
    let frame = draw(&mut ui, 60, 2)?;
    assert!(frame.contains(&calls[1].name));
    assert_eq!(ui.handle(Input::Paste(calls[1].input.path.clone())), None);
    assert_eq!(
        ui.handle(key(KeyCode::Enter)),
        Some(Command::Respond(Response {
            id: RequestId(calls[1].id.clone()),
            answer: Answer::Text(calls[1].input.path.clone()),
        }))
    );
    Ok(())
}

/// 真实中文文档在一列窗口中仍须保留整字，自动换行不能增加或吃掉文档中的换行。
#[test]
fn inline_scrollback_preserves_document_at_narrow_widths() -> Result<()> {
    let document = fs::read_to_string(Path::new(ROOT).join("../README.md"))?;
    for width in [1, 2, 37, 128] {
        let mut restored = String::new();
        for row in aelita_tui::inline::split_into_line_segments(&document, width) {
            let columns = aelita_tui::text::display_width(row.content);
            assert!(columns <= width || row.content.chars().count() == 1);
            restored.push_str(row.content);
            if row.ends_with_crlf {
                restored.push('\n');
            }
        }
        assert_eq!(restored, document.replace("\r\n", "\n"));
    }
    Ok(())
}

/// 用户从草稿末尾向左上方拖出输入框，松手时应复制选区并停止自动滚动。
#[test]
fn drag_outside_the_prompt_keeps_the_selection() -> Result<()> {
    let document = fs::read_to_string(Path::new(ROOT).join("../README.md"))?;
    let title = document
        .lines()
        .next()
        .ok_or_else(|| io::Error::other("模块清单缺少标题"))?;
    let mut ui = Ui::new(Options::default());
    assert_eq!(ui.handle(Input::Paste(title.to_owned())), None);
    let frame = draw(&mut ui, 60, 10)?;
    let (row, prefix) = frame
        .lines()
        .enumerate()
        .find_map(|(row, line)| line.split_once(title).map(|(prefix, _)| (row, prefix)))
        .ok_or_else(|| io::Error::other("输入区未显示文档标题"))?;
    let left = u16::try_from(aelita_tui::text::display_width(prefix))?;
    let right = left + u16::try_from(aelita_tui::text::display_width(title))?;
    let row = u16::try_from(row)?;
    let pointer = |kind, column, row| {
        Input::Mouse(MouseEvent {
            kind,
            column,
            row,
            modifiers: KeyModifiers::NONE,
        })
    };
    let button = MouseButton::Left;
    assert_eq!(
        ui.handle(pointer(MouseEventKind::Down(button), right, row)),
        None
    );
    assert_eq!(
        ui.handle(pointer(MouseEventKind::Drag(button), left, row - 1)),
        None
    );
    assert_eq!(ui.prompt_mut().selected_text().as_deref(), Some(title));
    assert_eq!(
        ui.handle(pointer(MouseEventKind::Up(button), left, row - 1)),
        None
    );
    assert_eq!(ui.prompt_mut().take_clipboard().as_deref(), Some(title));
    assert_eq!(ui.prompt_mut().poll_timeout_ms(), None);
    Ok(())
}

/// 模拟的是嵌入方传入的单调时钟。用实际输入文档检查发送后尚无任何后端事件的第一帧。
#[test]
fn waiting_starts_at_submit_and_phase_changes_keep_the_total() -> Result<()> {
    use std::time::Duration;
    let mut ui = Ui::new(Options::default());
    let path = recorded_calls()?.remove(0).input.path;
    ui.advance(Duration::from_secs(62));
    ui.handle(Input::Paste(path.clone()));
    assert_eq!(ui.handle(key(KeyCode::Enter)), Some(Command::Submit(path)));
    ui.advance(Duration::from_millis(63500));
    let waiting = draw(&mut ui, 96, 18)?;
    assert!(waiting.contains("Waiting for response… 1.5s"));
    assert!(waiting.contains("1.5s [stop]"));
    ui.apply(Event::Activity(Activity::Waiting))?;
    ui.advance(Duration::from_secs(65));
    assert!(draw(&mut ui, 96, 18)?.contains("Waiting for response… 3.0s"));
    ui.apply(Event::Activity(Activity::Thinking))?;
    ui.advance(Duration::from_millis(65900));
    let thinking = draw(&mut ui, 96, 18)?;
    assert!(thinking.contains("Thinking… 0.9s"));
    assert!(thinking.contains("3.9s [stop]"));
    let narrow = draw(&mut ui, 44, 12)?;
    assert!(narrow.contains("3.9s [stop]") && !narrow.contains("0.9s"));
    ui.apply(Event::Activity(Activity::Idle))?;
    let idle = draw(&mut ui, 96, 18)?;
    assert!(idle.contains("Worked for 3.9s") && !idle.contains("[stop]"));
    Ok(())
}

/// 真实 rustc 命令经宿主执行，输出的一部分在前台送达，其余内容在转入后台后送达。
#[test]
fn shell_output_follows_the_same_job_into_the_background() -> Result<()> {
    let mut ui = Ui::new(Options::default());
    let program = std::env::var("RUSTC").unwrap_or_else(|_| "rustc".to_owned());
    let command = format!("{program} -vV");
    ui.handle(key(KeyCode::Char('!')));
    ui.handle(Input::Paste(command.clone()));
    let prompt = draw(&mut ui, 110, 24)?;
    assert!(prompt.contains(&format!("! {command}")));
    assert_eq!(
        ui.handle(key(KeyCode::Enter)),
        Some(Command::Execute(command.clone()))
    );
    let id = || WorkId(command.clone());
    ui.apply(Event::WorkStarted(WorkStarted {
        id: id(),
        description: command.clone(),
        kind: WorkKind::Command(Execution {
            command: command.clone(),
            user_initiated: true,
        }),
        background: false,
        elapsed_ms: 0,
    }))?;
    let started = std::time::Instant::now();
    let process = std::process::Command::new(program).arg("-vV").output()?;
    assert!(process.status.success());
    let output = String::from_utf8(process.stdout)?;
    let (first, rest) = output
        .split_once('\n')
        .ok_or_else(|| io::Error::other("rustc 未输出版本详情"))?;
    ui.apply(Event::CommandOutput(CommandOutput {
        id: id(),
        text: format!("{first}\n"),
    }))?;
    let foreground = draw(&mut ui, 110, 24)?;
    assert!(foreground.contains(first.trim()) && foreground.contains("[↓][stop]"));
    assert_eq!(ui.handle(control('b')), Some(Command::Background(id())));
    ui.apply(Event::WorkBackgrounded(id()))?;
    ui.apply(Event::CommandOutput(CommandOutput {
        id: id(),
        text: rest.to_owned(),
    }))?;
    let background = draw(&mut ui, 110, 24)?;
    assert!(background.contains("Tasks 1") && background.contains("1 command still running"));
    ui.handle(control('g'));
    draw(&mut ui, 110, 24)?;
    ui.handle(key(KeyCode::Enter));
    let opened = draw(&mut ui, 110, 24)?;
    assert!(opened.contains("Task · Run") && opened.contains("host: "));
    ui.apply(Event::WorkFinished(WorkFinished {
        id: id(),
        outcome: ToolOutcome::Succeeded,
        exit_code: process.status.code(),
        elapsed_ms: started.elapsed().as_millis() as u64,
        summary: None,
    }))?;
    let completed = draw(&mut ui, 110, 24)?;
    assert!(completed.contains("exit 0") && completed.contains("host: "));
    assert_eq!(ui.handle(key(KeyCode::Char('x'))), None);
    ui.handle(key(KeyCode::Esc));
    ui.handle(key(KeyCode::Esc));
    assert!(!draw(&mut ui, 110, 24)?.contains("still running"));
    // 用户粘贴以感叹号开头的内容时，保留其原始用途。
    let pasted = format!("!{command}");
    ui.handle(Input::Paste(pasted.clone()));
    assert_eq!(
        ui.handle(key(KeyCode::Enter)),
        Some(Command::Submit(pasted))
    );
    Ok(())
}

/// 将同一条实际录制调用分别恢复到父会话和子会话，确认详情页与停止目标都按工作标识隔离。
#[test]
fn child_tools_have_their_own_ids_and_viewport() -> Result<()> {
    let mut ui = Ui::new(Options::default());
    let mut calls = recorded_calls()?;
    let call = calls.remove(0);
    let other = calls.remove(0);
    let work = || WorkId(call.id.clone());
    let tool = || ToolCall {
        id: CallId(call.id.clone()),
        title: call.name.clone(),
        input: Some(call.raw_arguments.clone()),
    };
    ui.apply(Event::ToolStarted(tool()))?;
    ui.apply(Event::WorkStarted(WorkStarted {
        id: work(),
        description: call.input.path.clone(),
        kind: WorkKind::Subagent(Subagent {
            role: call.name.clone(),
            model: None,
        }),
        background: true,
        elapsed_ms: 3400,
    }))?;
    let child = |event| Event::SubagentEvent(SubagentEvent { id: work(), event });
    ui.apply(child(ChildEvent::ToolStarted(tool())))?;
    ui.apply(child(ChildEvent::ToolOutput(ToolOutput {
        id: CallId(call.id.clone()),
        stream: OutputStream::Stdout,
        text: other.raw_arguments.clone(),
    })))?;
    let overview = draw(&mut ui, 180, 22)?;
    assert!(overview.contains("Subagents 1") && !overview.contains(&other.raw_arguments));
    ui.handle(control('g'));
    draw(&mut ui, 180, 22)?;
    ui.handle(key(KeyCode::Enter));
    let viewer = draw(&mut ui, 180, 22)?;
    assert!(viewer.contains("Subagent · ") && viewer.contains(&other.raw_arguments));
    assert_eq!(
        ui.handle(key(KeyCode::Char('x'))),
        Some(Command::Stop(work()))
    );
    ui.handle(key(KeyCode::Esc));
    ui.handle(key(KeyCode::Esc));
    assert!(!draw(&mut ui, 180, 22)?.contains(&other.raw_arguments));
    Ok(())
}

/// Windows 终端实测的单独松键与正常成对按键混输，回车松开不能触发第二次提交。
#[cfg(windows)]
#[test]
fn windows_unicode_release_is_inserted_once() {
    let mut ui = Ui::new(Options::default());
    let release = |code| {
        Input::Key(KeyEvent::new_with_kind(
            code,
            KeyModifiers::NONE,
            KeyEventKind::Release,
        ))
    };
    ui.handle(key(KeyCode::Char('甲')));
    ui.handle(release(KeyCode::Char('甲')));
    ui.handle(release(KeyCode::Char('·')));
    ui.handle(key(KeyCode::Char('乙')));
    ui.handle(release(KeyCode::Char('乙')));
    assert_eq!(
        ui.handle(key(KeyCode::Enter)),
        Some(Command::Submit("甲·乙".into()))
    );
    assert_eq!(ui.handle(release(KeyCode::Enter)), None);
    ui.handle(key(KeyCode::Char('·')));
    ui.handle(release(KeyCode::Char('·')));
    assert_eq!(
        ui.handle(key(KeyCode::Enter)),
        Some(Command::Submit("·".into()))
    );
}
