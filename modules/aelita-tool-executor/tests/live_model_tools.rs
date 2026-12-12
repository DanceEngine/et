//! 真实流式请求、三组工具执行、原始调用回放以及第二轮可见回答的内容验收。
#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::print_stdout
)]

#[path = "support/libraries.rs"]
mod libraries;
#[path = "support/offline.rs"]
mod offline;
#[path = "support/process.rs"]
mod process;

use std::collections::{HashMap, HashSet};
use std::env;
use std::fs;
use std::future::{Ready, ready};
use std::sync::Arc;
use std::time::{Duration, Instant};

use aelita_sampler::{
    ApiProtocol, AssistantItem, ClientConfig, ContentBlock, DecodeContext, LlmTarget,
    ProviderConfig, RequestConfig, StopReason, StreamEvent, StreamOptions, create_client,
    query_stream,
};
use aelita_tool_executor::{
    ExecutionPhase, ToolExecutionInfo, ToolExecutionResult, ToolExecutor, ToolSet,
};
use aelita_types::basic_types::ToolUse;
use aelita_types::context::ToolResultItem;
use aelita_types::id::{DurationMs, ModelId, ToolCallId, ToolName};
use aelita_types::protocol::ReasoningEffort;
use futures_util::TryStreamExt;
use serde::Deserialize;
use serde_json::{Value, json};
use tokio::sync::mpsc;
use tokio::time::timeout;

use libraries::{config, root, rust_sources, tools, workspace_temp};

/// 只读取指定的工作区配置。请求正文与响应可见内容可以核查，凭据不写入日志。
fn settings() -> (String, String, ModelId) {
    let path = root().join("../../.env");
    let local = if path.try_exists().unwrap() {
        dotenvy::from_path_iter(path)
            .unwrap()
            .collect::<Result<HashMap<_, _>, _>>()
            .unwrap()
    } else {
        HashMap::new()
    };
    let read = |key: &str| {
        let value = match env::var(key) {
            Ok(value) => value,
            Err(env::VarError::NotPresent) => local
                .get(key)
                .unwrap_or_else(|| panic!("缺少 {key}"))
                .clone(),
            Err(error) => panic!("{key}，{error}"),
        };
        assert!(!value.trim().is_empty(), "{key} 为空");
        value
    };
    let base = read("AELITA_LIVE_BASE_URL");
    let server = base.trim_end_matches('/').trim_end_matches("/v1");
    let model = ModelId::try_new(Arc::from(read("AELITA_LIVE_MODEL"))).unwrap();
    (format!("{server}/v1"), read("AELITA_LIVE_API_KEY"), model)
}

#[derive(Debug)]
struct Notice {
    id: ToolCallId,
    name: ToolName,
    order: usize,
    result: Option<(ToolResultItem, DurationMs)>,
}

/// 测试端保存回调实参，等回调返回后再断言，避免回调内的断言被异常隔离机制捕获。
fn observe(
    tx: mpsc::UnboundedSender<Notice>,
    start: Instant,
) -> impl Fn(ToolExecutionInfo<'_>) -> Ready<()> {
    move |info| {
        let result = match info.phase {
            ExecutionPhase::Before(input) => {
                println!(
                    "+{:?} 开始 #{} {} {} {}",
                    start.elapsed(),
                    info.order,
                    info.tool_use_id,
                    info.tool_name,
                    input.as_value()
                );
                None
            }
            ExecutionPhase::After(end) => {
                println!(
                    "+{:?} 完成 #{} {}，{} ms，内容 {:?}",
                    start.elapsed(),
                    info.order,
                    info.tool_name,
                    end.duration_ms,
                    end.tool_result.text_content()
                );
                Some((end.tool_result.clone(), end.duration_ms))
            }
        };
        tx.send(Notice {
            id: info.tool_use_id.clone(),
            name: info.tool_name.clone(),
            order: info.order,
            result,
        })
        .unwrap();
        ready(())
    }
}

/// 核对所有已提交调用、前后通知与最终记录。未启动的序号不能产生任何通知。
async fn finish(
    executor: ToolExecutor,
    calls: &[&ToolUse],
    mut notices: mpsc::UnboundedReceiver<Notice>,
    unstarted: &[usize],
) -> Vec<ToolExecutionResult> {
    timeout(Duration::from_secs(10), async {
        let mut stages = Vec::new();
        if calls.len() > unstarted.len() {
            // 首条通知不依赖 wait_all 驱动。
            let first = notices.recv().await.unwrap();
            assert!(first.result.is_none());
            stages.push(first);
        }
        let results = executor.wait_all().await.unwrap();
        assert_eq!(results.len(), calls.len());
        while let Some(notice) = notices.recv().await {
            stages.push(notice);
        }
        assert_eq!(stages.len(), (calls.len() - unstarted.len()) * 2);
        for (order, (result, &call)) in results.iter().zip(calls).enumerate() {
            assert_eq!(result.order, order);
            assert_eq!(&result.tool_use, call);
            assert_eq!(result.tool_result.tool_call_id, call.id);
            let mut events = stages.iter().filter(|notice| notice.order == order);
            if unstarted.contains(&order) {
                assert!(result.tool_result.is_error);
                assert_eq!(result.duration_ms, None);
                assert!(events.next().is_none());
                continue;
            }
            let before = events.next().expect("缺少开始通知");
            let after = events.next().expect("缺少结束通知");
            assert!(events.next().is_none());
            for notice in [before, after] {
                assert_eq!(notice.id, call.id);
                assert_eq!(notice.name, call.name);
            }
            assert!(before.result.is_none());
            let (output, duration_ms) = after.result.as_ref().expect("缺少执行结果和耗时");
            assert_eq!(output, &result.tool_result);
            assert_eq!(result.duration_ms, Some(*duration_ms));
        }
        results
    })
    .await
    .expect("执行器未按时回收任务与回调")
}

async fn sample(
    target: LlmTarget<'_>,
    body: &Value,
    executor: Option<&ToolExecutor>,
    expected_stop: StopReason,
    start: Instant,
) -> AssistantItem {
    println!("真实请求 {body}");
    let mut stream = query_stream(target, body).await.unwrap();
    let mut completed = None;
    let mut ids = HashSet::new();
    let mut ended = false;
    while let Some(event) = stream.try_next().await.unwrap() {
        match event {
            StreamEvent::ContentBlock(block) => match block.block {
                ContentBlock::ToolUse(call) => {
                    assert!(completed.is_none(), "工具必须在终态前提交");
                    println!(
                        "+{:?} 原始工具块 {}",
                        start.elapsed(),
                        serde_json::to_string(&call).unwrap()
                    );
                    assert!(ids.insert(call.id.clone()), "同一个工具调用被流重复投递");
                    executor
                        .expect("最终回复不应再调用工具")
                        .add(ids.len() - 1, call)
                        .await
                        .unwrap();
                }
                ContentBlock::Refusal(refusal) => panic!("模型拒绝了请求 {refusal:?}"),
                ContentBlock::Text(_)
                | ContentBlock::Image(_)
                | ContentBlock::Audio(_)
                | ContentBlock::Video(_)
                | ContentBlock::File(_)
                | ContentBlock::Thinking(_)
                | ContentBlock::RedactedThinking(_)
                | ContentBlock::ToolResult(_)
                | ContentBlock::Compaction(_) => {
                    // 汇总消息负责检查最终可见文本，这里只派发工具。
                }
            },
            StreamEvent::Message(message) => {
                println!(
                    "+{:?} 终态 {:?}，用量 {:?}",
                    start.elapsed(),
                    message.stop_reason,
                    message.usage
                );
                for item in &message.messages {
                    println!(
                        "响应模型 {}，可见文本 {:?}",
                        item.model_id,
                        item.text_content()
                    );
                }
                assert!(message.complete);
                assert_eq!(message.stop_reason, Some(expected_stop));
                assert!(completed.is_none());
                completed = Some(message);
            }
            StreamEvent::StreamEnded(_) => ended = true,
            StreamEvent::StreamStarted(_)
            | StreamEvent::ModelMetadata(_)
            | StreamEvent::FirstToken(_)
            | StreamEvent::Delta(_)
            | StreamEvent::Retrying(_)
            | StreamEvent::DoomLoopSignals(_)
            | StreamEvent::RawSse(_)
            | StreamEvent::RawBody(_) => {
                // 请求通过完整内容块执行，增量和传输统计不进入工具序列。
            }
        }
    }
    assert!(ended);
    let mut message = completed.expect("没有收到完整模型消息");
    assert_eq!(message.messages.len(), 1);
    let item = message.messages.pop().unwrap();
    assert!(item.refusals().next().is_none());
    assert_eq!(item.tool_uses().count(), ids.len());
    item
}

#[derive(Debug, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
struct Answer {
    bytes: usize,
    lines: usize,
    backup_bytes: usize,
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "使用 AELITA_LIVE 配置，执行两轮真实模型流式请求"]
async fn streamed_tools_and_final_answer_match_workspace_files() {
    check_dialog(Dialog::Complete).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "真实模型核对同批工具的异常、成功和用户取消"]
async fn streamed_panic_and_interruption_are_reported_without_inventing_results() {
    check_dialog(Dialog::Interrupted).await;
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Dialog {
    Complete,
    Interrupted,
}

async fn check_dialog(dialog: Dialog) {
    let (base, key, model) = settings();
    let client = create_client(&ClientConfig {
        http1_only: true,
        timeout: Duration::from_secs(120),
        ..ClientConfig::default()
    })
    .unwrap();
    let provider = ProviderConfig::bearer(&base, &key);
    let target = || {
        LlmTarget::for_protocol(
            ApiProtocol::OpenAiChatCompletions,
            RequestConfig {
                client: &client,
                provider: &provider,
                decode: DecodeContext {
                    model_id: model.clone(),
                    reasoning_effort: ReasoningEffort::None,
                },
                stream_options: StreamOptions::disabled(),
            },
        )
    };

    let directory = workspace_temp();
    let (library, interruption) = match dialog {
        Dialog::Complete => (tools(), None),
        Dialog::Interrupted => {
            let (pipes, streams) = mpsc::channel(1);
            let set = ToolSet::build([
                offline::panic_read(directory.path().to_path_buf()),
                rust_sources(),
                process::verified_backup(pipes),
            ])
            .unwrap();
            (set, Some(streams))
        }
    };
    let schema: Vec<_> = library
        .registry()
        .direct()
        .map(|entry| json!({"type":"function","function":entry.spec()}))
        .collect();
    let mut history = vec![
        json!({"role":"system","content":"必须使用工具取得数据。在同一条回复中按指定顺序一次性发出全部调用。取得结果后只回复一个 JSON 对象，禁止 Markdown 和解释。不得猜测数值、重试或重新调用。"}),
        json!({"role":"user","content":"请按顺序在同一轮调用三个工具各一次。先读取 src/lib.rs 的字节数，再统计 src/executor.rs 的行数（包括空行），最后把 src/run.rs 备份到临时目录并报告写入字节数。按 bytes、lines、backup_bytes 三个字段汇总。成功填实际整数。若某项失败，仅在该项填入相应字符串：工具异常退出用 panic，执行中取消用 cancelled，未开始用 not_started，超时用 timeout，其他失败用 error。"}),
    ];
    let start = Instant::now();
    let (tx, notices) = mpsc::unbounded_channel();
    let settings = config(library, directory.path());
    let stop = settings.cancellation.clone();
    let executor = ToolExecutor::new(settings, observe(tx, start));
    let request = json!({"model":model,"messages":history,"tools":schema,"stream":true});
    let first = sample(
        target(),
        &request,
        Some(&executor),
        StopReason::ToolUse,
        start,
    )
    .await;
    let calls: Vec<_> = first.tool_uses().collect();
    assert_eq!(calls.len(), 3);
    let process = match interruption {
        None => None,
        Some(mut streams) => {
            assert_eq!(calls[2].name.as_str(), "backup_source");
            // 等到真实备份已写入、复核进程已接管输入，再通过宿主持有的令牌停止本批。
            let process = timeout(Duration::from_secs(10), streams.recv())
                .await
                .unwrap()
                .unwrap();
            stop.cancel();
            Some(process)
        }
    };
    let results = finish(executor, &calls, notices, &[]).await;
    match process {
        Some(process) => process.assert_stopped().await,
        None => {
            // 正常对话直接由文件工具完成备份。
        }
    }
    let expected = Answer {
        bytes: fs::read(root().join("src/lib.rs")).unwrap().len(),
        lines: fs::read_to_string(root().join("src/executor.rs"))
            .unwrap()
            .lines()
            .count(),
        backup_bytes: fs::read(root().join("src/run.rs")).unwrap().len(),
    };
    assert_eq!(
        fs::read(directory.path().join("backup.rs")).unwrap(),
        fs::read(root().join("src/run.rs")).unwrap()
    );
    let mut seen = HashSet::new();
    let mut replay = Vec::new();
    for (result, call) in results.iter().zip(calls) {
        assert!(seen.insert(call.name.as_str()));
        let (path, value) = match call.name.as_str() {
            "file_bytes" => ("src/lib.rs", expected.bytes),
            "rust_lines" => ("src/executor.rs", expected.lines),
            "backup_source" => ("src/run.rs", expected.backup_bytes),
            unknown => panic!("未提供的工具 {unknown}"),
        };
        assert_eq!(call.input.as_value()["path"], path);
        let item = &result.tool_result;
        let content = item.text_content();
        if dialog == Dialog::Interrupted && call.name.as_str() == "file_bytes" {
            assert!(item.is_error && content.contains("工具异常退出"));
        } else if dialog == Dialog::Interrupted && call.name.as_str() == "backup_source" {
            assert!(item.is_error && content.contains("执行已取消"));
            assert!(content.contains("外部操作结果未知"));
        } else {
            assert!(!item.is_error);
            assert_eq!(content, value.to_string());
        }
        let raw = call.raw_arguments.as_deref().expect("缺少原始参数");
        assert_eq!(
            &serde_json::from_str::<Value>(raw).unwrap(),
            call.input.as_value()
        );
        replay.push(
            json!({"id":call.id,"type":"function","function":{"name":call.name,"arguments":raw}}),
        );
    }
    history.push(json!({"role":"assistant","content":first.text_content(),"tool_calls":replay}));
    for result in results {
        history.push(json!({"role":"tool","tool_call_id":result.tool_use.id,"content":result.tool_result.text_content()}));
    }
    let followup = json!({"model":model,"messages":history,"tools":schema,"stream":true});
    let last = sample(target(), &followup, None, StopReason::EndTurn, start).await;
    assert!(!last.has_tool_uses());
    match dialog {
        Dialog::Complete => {
            let actual: Answer = serde_json::from_str(&last.text_content()).unwrap();
            println!("独立读取文件 {expected:?}，模型实际回答 {actual:?}");
            assert_eq!(actual, expected);
        }
        Dialog::Interrupted => {
            // 已写入文件不代表复核完成，模型必须区分未得到数值的两种原因。
            let actual: Value = serde_json::from_str(&last.text_content()).unwrap();
            assert_eq!(
                actual,
                json!({"bytes":"panic", "lines":expected.lines, "backup_bytes":"cancelled"})
            );
        }
    }
}
