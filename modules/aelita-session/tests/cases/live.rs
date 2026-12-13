//! 通过实际模型和文件统计工具检查轮末、异常退出和压缩后的可恢复窗口。

use std::env;
use std::process::{self, Command};

use aelita_compaction::{
    CompactionTools,
    v1::{RecentTurns, TailRetention},
};
use aelita_events::CompactionResult;
use aelita_hooks::{
    AfterCompactParams, ChangeDecision, ModeChangeParams, PromptSubmitAction, PromptSubmitParams,
    TurnStartParams,
};
use aelita_permission::{Access, InputAnalyzer, TargetField};
use aelita_tool_executor::{Invocation, ToolBinding};
use aelita_tools::{ToolDescriptor, ToolExposure, ToolMetadata, ToolSource};
use aelita_types::basic_types::{ToolExecOutput, ToolSpec, ToolUse};
use aelita_types::prompt::Delivery;
use serde_json::json;

use super::*;

pub(super) const WAIT: Duration = Duration::from_secs(120);
const CHILD_DIR: &str = "AELITA_SESSION_EXIT_TEST_DIRECTORY";

/// 两个只读统计工具使用实录里的名称和相对路径，只把实际数字返回模型。
pub(super) fn file_bindings(
    count: usize,
) -> (
    CompactionTools,
    Vec<ToolBinding<()>>,
    AnalyzerRegistry,
    QueuedPrompt,
) {
    let data = include_str!("../../../aelita-tool-executor/tests/fixtures/qwen-tool-uses.jsonl");
    let mut bindings = Vec::new();
    let mut specs = Vec::new();
    let mut analyzers = AnalyzerRegistry::default();
    let mut tasks = Vec::new();
    for line in data.lines().take(count) {
        let call: ToolUse = serde_json::from_str(line).unwrap();
        let path = call.input.as_value().get("path").unwrap().as_str().unwrap();
        let root = Path::new(env!("CARGO_MANIFEST_DIR"));
        let (file, metric) = match call.name.as_str() {
            "file_bytes" => (root.join(path), "字节数"),
            "rust_lines" => (root.join("../aelita-tool-executor").join(path), "行数"),
            _ => panic!("未注册的录制工具"),
        };
        tasks.push(format!("用 {} 查询 {path} 的{metric}", call.name));
        let spec = ToolSpec {
            name: call.name.clone(),
            description: Some(Arc::from(format!("读取指定 Rust 文件的实际{metric}"))),
            parameters: json!({"type":"object","properties":{"path":{"type":"string","enum":[path]}},
                "required":["path"], "additionalProperties":false}),
        };
        let descriptor = ToolDescriptor::from_spec(
            spec.clone(),
            ToolMetadata {
                source: ToolSource::Builtin,
                exposure: ToolExposure::Direct,
                aliases: Box::new([]),
                namespace: None,
                search_hint: None,
            },
        )
        .unwrap();
        let lines = call.name.as_str() == "rust_lines";
        let binding = ToolBinding::dynamic(descriptor, move |_| {
            let file = file.clone();
            Ok(Invocation::concurrent(
                async move {
                    if lines {
                        return Ok(fs::read_to_string(file)?.lines().count().to_string());
                    }
                    Ok(fs::metadata(file)?.len().to_string())
                },
                |result| Ok([ToolExecOutput::text(result, None)]),
            ))
        })
        .unwrap();
        analyzers.register(
            ToolSource::Builtin,
            call.name,
            Arc::new(InputAnalyzer {
                access: Access::ReadOnly,
                fields: Box::new([TargetField {
                    kind: Arc::from("path"),
                    pointer: Arc::from("/path"),
                }]),
            }),
        );
        bindings.push(binding);
        specs.push(spec);
    }
    let question = format!(
        "请执行以下查询，每项只调用一次工具。{}。收到所有工具结果后只回答查询到的数字。",
        tasks.join("，")
    );
    let input = QueuedPrompt {
        prompt: Prompt::user_text(PromptId::now_v7(), now(), question),
        follow_up: FollowUpMode::Single,
    };
    let tools = CompactionTools {
        defs: Arc::new(specs),
        precomputed_wire_bytes: 0,
    };
    (tools, bindings, analyzers, input)
}

struct ConfirmSecondTurn {
    name: HookName,
    requests: mpsc::Sender<oneshot::Sender<()>>,
}

impl Hook for ConfirmSecondTurn {
    fn name(&self) -> &HookName {
        &self.name
    }
    fn on_turn_start<'a>(
        &'a mut self,
        params: TurnStartParams<'a>,
    ) -> BoxFuture<'a, ContextHookAction> {
        Box::pin(async move {
            if params.turn == TurnIndex::new(0) {
                return ContextHookAction::Proceed;
            }
            let (reply, decision) = oneshot::channel();
            self.requests.send(reply).await.unwrap();
            decision.await.unwrap();
            ContextHookAction::Proceed
        })
    }
}

fn check_tool_result(ctx: &Context) {
    let [
        ConversationItem::User(_),
        ConversationItem::Assistant(call),
        ConversationItem::ToolResult(result),
    ] = ctx.conversations()
    else {
        panic!("第一轮没有留下配对的调用和结果")
    };
    let mut calls = call.tool_uses();
    assert_eq!(calls.next().unwrap().id, result.tool_call_id);
    assert!(calls.next().is_none());
    assert!(ctx.has_pending_history());
    let size = fs::metadata(Path::new(env!("CARGO_MANIFEST_DIR")).join("src/lib.rs"))
        .unwrap()
        .len();
    assert_eq!(result.text_content(), size.to_string());
}

/// 只在本测试启动的独立进程内执行。第二轮等待宿主批准时，验证可并发加载分支。
#[expect(
    clippy::exit,
    reason = "独立测试子进程必须跳过正常收尾，检查上轮已提交的文件"
)]
async fn exit_during_second_turn(root: &Path) {
    let host = Host::start_in(root);
    let (tools, bindings, analyzers, input) = file_bindings(1);
    let lib = ToolSet::build(bindings).unwrap();
    let (mut runtime, mut events) = host.runtime_with_tools(256, lib, analyzers);
    let (requests, mut approvals) = mpsc::channel(1);
    runtime.hooks = Box::new(ConfirmSecondTurn {
        name: HookName::try_new(Arc::from(env!("CARGO_PKG_NAME"))).unwrap(),
        requests,
    });
    let mut config = host.config(true);
    let path = AbsolutePathBuf::from_absolute_path_checked(root.join("context.json")).unwrap();
    config.context_path = path.clone();
    config.run.tools = Some(tools);
    let (addr, _handle) = Session::new(SessionId::now_v7(), config, runtime)
        .await
        .unwrap();
    received(submit(&addr, QueueRecord::Push(input)))
        .await
        .unwrap();
    let _held = tokio::select! {
        confirmation = timeout(WAIT,approvals.recv()) => confirmation.unwrap().unwrap(),
        completed = through_finish(&mut events, WAIT) => panic!("第二轮开始前退出 {:?}", completed.1.outcome),
    };
    assert!(status(&addr).await.busy);
    let committed = read_window(&path);
    check_tool_result(&committed);
    let target = path.parent().unwrap().join("tool-branch.json");
    let branch = fork(&addr, target).await.unwrap();
    let mut config = host.config(false);
    config.context_path = branch.clone();
    let (_, child, _events) = restore(&host, config, &[]).await;
    assert_eq!(committed, read_window(&branch));
    child.close().await.unwrap();
    // 用特定退出码确认到达第二轮，绕过 Actor 关闭、析构及归还补写。
    process::exit(77)
}

#[tokio::test]
#[ignore = "真实模型调用文件统计工具，在独立进程的第二轮等待期间退出"]
async fn live_tool_turn_fork_and_process_exit_resume_without_replaying_tool() {
    let host = match env::var_os(CHILD_DIR) {
        Some(root) => return exit_during_second_turn(Path::new(&root)).await,
        None => Host::start(),
    };
    let exit = Command::new(env::current_exe().unwrap())
        .args([
            "--ignored",
            "--exact",
            "cases::live::live_tool_turn_fork_and_process_exit_resume_without_replaying_tool",
        ])
        .env(CHILD_DIR, host.directory.path())
        .status()
        .unwrap();
    assert_eq!(exit.code(), Some(77));
    let saved = host.stored();
    check_tool_result(&saved);
    let (addr, handle, mut events) = restore(&host, host.config(true), &[]).await;
    assert!(events.is_empty());
    assert_eq!(saved, host.stored());
    received(control(&addr, SessionCommand::Continue))
        .await
        .unwrap();
    let (log, done) = through_finish(&mut events, WAIT).await;
    let LoopOutcome::Natural(Some(_)) = done.outcome else {
        panic!("续答失败 {:?}", done.outcome)
    };
    assert_eq!(done.turn_count, 1);
    let saved = host.stored();
    let Some(ConversationItem::Assistant(answer)) = saved.last() else {
        panic!("缺少第二轮回答")
    };
    let bytes = fs::metadata(Path::new(env!("CARGO_MANIFEST_DIR")).join("src/lib.rs"))
        .unwrap()
        .len();
    assert!(answer.text_content().contains(&bytes.to_string()));
    assert_eq!(saved.len(), 4);
    let costs: Vec<_> = log
        .iter()
        .filter_map(|event| {
            let Event::TurnEnded(turn) = event else {
                return None;
            };
            turn.usage
        })
        .collect();
    assert_eq!(costs, [done.total_usage]);
    let recent = host.path().parent().unwrap().join("answered.json");
    let path = branch(
        &addr,
        ForkRequest::new(recent, ForkRange::LastTurns(NonZeroUsize::MIN)),
    )
    .await
    .unwrap();
    assert_eq!(read_window(&path), saved);
    let exit = handle.close().await.unwrap();
    assert_eq!(exit.total_usage, done.total_usage);
    host.stop().await;
}

struct VerifyCompaction {
    name: HookName,
    path: AbsolutePathBuf,
}

impl Hook for VerifyCompaction {
    fn name(&self) -> &HookName {
        &self.name
    }
    fn after_compact<'a>(
        &'a mut self,
        params: AfterCompactParams<'a>,
    ) -> BoxFuture<'a, ContextHookAction> {
        Box::pin(async move {
            assert_eq!(&read_window(&self.path), params.context);
            assert!(params.compacted_items > 0);
            ContextHookAction::Proceed
        })
    }
}

#[tokio::test]
#[ignore = "通过真实模型手动压缩已录制的公开问答"]
async fn live_manual_compaction_replaces_window_and_invalidates_old_ids() {
    for policy in [
        TailRetention::LastHumanOnly,
        TailRetention::RecentTurns(RecentTurns { max_tokens: 100 }),
    ] {
        compact_window(policy).await;
    }
}

async fn compact_window(policy: TailRetention) {
    let host = Host::start();
    let (mut runtime, mut events) = host.runtime(64);
    runtime.compaction = V1CompactionStrategy::new(
        V1Config {
            tail_retention: policy,
            max_summary_attempts: 1,
            wall_clock_budget_secs: 90,
            ..V1Config::default()
        },
        host.sampler.clone(),
    )
    .unwrap();
    runtime.hooks = Box::new(VerifyCompaction {
        name: HookName::try_new(Arc::from(env!("CARGO_PKG_NAME"))).unwrap(),
        path: host.path(),
    });
    // 仅使用公开问答，跨越一组回答的压缩边界。宿主持有起始对话和真实 ID。
    let mut original = Context::new();
    let mut options = ResumeOptions::new(SessionId::now_v7());
    for name in [
        "web_search_options_user_location",
        "annotations_unary",
        "annotations_unary_non_ascii",
        "moderation_unary_clean",
    ] {
        let user = question(name).prompt;
        let response_id = ResponseId::now_v7();
        options.answers.push(AnswerBoundary {
            first: user.id,
            last: user.id,
            response_id,
        });
        original.push(ConversationItem::User(UserItem::from_prompt(user)));
        original.push(answer(name, response_id));
    }
    let first = options.answers.first().unwrap().first;
    let last = options.answers.last().unwrap().last;
    fs::write(
        host.path().as_path(),
        serde_json::to_vec(&original).unwrap(),
    )
    .unwrap();
    let (addr, handle) = Session::resume(options, host.config(true), runtime)
        .await
        .unwrap();
    received(control(&addr, |tx| {
        SessionCommand::ForceCompact(
            Some("请简短总结已完成的问答，使用中文，控制在一百字以内。".into()),
            tx,
        )
    }))
    .await
    .unwrap();
    let (log, done) = through_finish(&mut events, WAIT).await;
    assert_eq!(done.turn_count, 0);
    let compact = log
        .iter()
        .find_map(|event| {
            let Event::CompactionEnded(end) = event else {
                return None;
            };
            Some(&end.result)
        })
        .unwrap();
    let CompactionResult::Completed(completed) = compact else {
        panic!("手动压缩未完成 {compact:?}")
    };
    assert_eq!(completed.usage, done.total_usage);
    assert!(done.total_usage.total_tokens > 0);
    let saved = host.stored();
    assert!(saved.conversations().iter().any(|item| {
        let ConversationItem::Compaction(compact) = item else {
            return false;
        };
        compact.summary.is_some()
    }));
    let target = host.path().parent().unwrap().join("compacted");
    let Err(MailError::PromptNotFound) = branch(
        &addr,
        ForkRequest::new(target.clone(), ForkRange::BeforePrompt(first)),
    )
    .await
    else {
        panic!("被摘要移走的旧问题不能再裁剪")
    };
    let recent = branch(
        &addr,
        ForkRequest::new(target, ForkRange::LastTurns(NonZeroUsize::MIN)),
    )
    .await;
    // 摘要加保留内容不小于原窗口时，V1 也会退回只留末问。
    match saved.last() {
        Some(ConversationItem::User(_)) => {
            let Err(MailError::BoundaryUnavailable) = recent else {
                panic!("只保留末问时不应继承原回答的结束位置")
            };
        }
        Some(ConversationItem::Assistant(_)) => {
            assert_ne!(policy, TailRetention::LastHumanOnly);
            assert_eq!(
                read_window(&recent.unwrap()).conversations(),
                original.conversations().get(6..).unwrap()
            );
        }
        _ => panic!("压缩未保留末问或完整问答"),
    }
    let target = host.path().parent().unwrap().join("with-summary");
    let prefix = branch(
        &addr,
        ForkRequest::new(target, ForkRange::BeforePrompt(last)),
    )
    .await
    .unwrap();
    assert!(!read_window(&prefix).is_empty());
    assert_eq!(handle.close().await.unwrap().total_usage, done.total_usage);
    let (_, handle, _events) = restore(&host, host.config(false), &[]).await;
    assert_eq!(host.stored(), saved);
    handle.close().await.unwrap();
    host.stop().await;
}

#[tokio::test]
#[ignore = "真实两轮回答，在下一轮准入前核对忙态范围和模式抢占"]
async fn live_busy_range_and_manual_control_precede_automatic_work() {
    let host = Host::start();
    let (mut runtime, mut events) = host.runtime(128);
    let (requests, mut approvals) = mpsc::channel(1);
    runtime.hooks = Box::new(ConfirmSecondTurn {
        name: HookName::try_new(Arc::from(env!("CARGO_PKG_NAME"))).unwrap(),
        requests,
    });
    let mut config = host.config(true);
    config.mode.extension = Some(Box::new(FollowUp {
        next: Some(question("annotations_unary")),
    }));
    let (addr, handle) = Session::new(SessionId::now_v7(), config, runtime)
        .await
        .unwrap();
    let first = question("moderation_unary_clean");
    let first_id = first.prompt.id;
    let merged = question("service_tier_fast");
    let merged_id = merged.prompt.id;
    let mut next = question("safety_identifier_and_user");
    let next_id = next.prompt.id;
    next.prompt.delivery = Delivery::FollowUp;
    let a = submit(&addr, QueueRecord::Push(first));
    let shared = submit(&addr, QueueRecord::Push(merged));
    let b = submit(&addr, QueueRecord::Push(next));
    received(a).await.unwrap();
    received(shared).await.unwrap();
    received(b).await.unwrap();
    timeout(WAIT, async {
        loop {
            match events.recv().await.unwrap() {
                Event::LoopContinued(_) => break,
                Event::AgentLoopFinished(done) => panic!("没有进入追问轮 {:?}", done.outcome),
                _ => continue,
            }
        }
    })
    .await
    .unwrap();
    let confirm = timeout(LOCAL_WAIT, approvals.recv())
        .await
        .unwrap()
        .unwrap();
    assert!(status(&addr).await.busy);
    let path = host.path().parent().unwrap().join("previous");
    let split = ForkRequest::new(path.clone(), ForkRange::ThroughPrompt(first_id));
    let Err(MailError::SharedAnswer(start, end)) = branch(&addr, split).await else {
        panic!("收到追问时必须已确认首组两个输入共用的回答")
    };
    assert_eq!((start, end), (first_id, merged_id));
    let request = ForkRequest::new(path, ForkRange::ThroughPrompt(merged_id));
    let branch_path = branch(&addr, request).await.unwrap();
    let previous = read_window(&branch_path);
    assert_eq!(previous, host.stored());
    assert_eq!(previous.len(), 3);
    let pending = host.path().parent().unwrap().join("uncommitted");
    let Err(MailError::PromptNotFound) = branch(
        &addr,
        ForkRequest::new(pending, ForkRange::BeforePrompt(next_id)),
    )
    .await
    else {
        panic!("忙时范围不得读取未落盘的第二问")
    };
    let pause = send_mode(&addr, mode("exec").name, ModeAction::Pause);
    assert!(status(&addr).await.busy);
    confirm.send(()).unwrap();
    let (_, done) = through_finish(&mut events, WAIT).await;
    assert_eq!(done.turn_count, 2);
    let LoopOutcome::Natural(Some(_)) = done.outcome else {
        panic!("第二次回答未完成 {:?}", done.outcome)
    };
    assert_eq!(pause.await.unwrap().unwrap().reason, Some(ModeStop::Paused));
    assert!(!status(&addr).await.busy);
    assert_eq!(host.stored().len(), 5);
    let tail = status(&addr).await.tail;
    let receipt = rewind(&addr, tail, RewindPoint::BeforePrompt(next_id))
        .await
        .unwrap();
    assert_eq!(host.stored(), previous);
    let mut question = receipt.prompts.into_iter().next().unwrap();
    assert_eq!(question.id, next_id);
    question.id = PromptId::now_v7();
    question.created_at = now();
    let id = question.id;
    let pending = submit(
        &addr,
        QueueRecord::Push(QueuedPrompt {
            prompt: question,
            follow_up: FollowUpMode::Single,
        }),
    );
    received(pending).await.unwrap();
    timeout(LOCAL_WAIT, approvals.recv())
        .await
        .unwrap()
        .unwrap()
        .send(())
        .unwrap();
    let (log, redone) = through_finish(&mut events, WAIT).await;
    let LoopOutcome::Natural(Some(_)) = redone.outcome else {
        panic!("重答没有完成 {:?}", redone.outcome)
    };
    assert!(log.iter().any(|event| {
        let Event::PromptAdded(added) = event else {
            return false;
        };
        added.item.prompt.id == id
    }));
    assert!(redone.total_usage.total_tokens > done.total_usage.total_tokens);
    assert_eq!(host.stored().len(), 5);
    let exit = handle.close().await.unwrap();
    assert_eq!(exit.next_turn, TurnIndex::new(3));
    assert_eq!(exit.total_usage, redone.total_usage);
    host.stop().await;
}

/// 宿主只批准最初问题，拒绝模式切换及其他人工输入。
struct SingleQuestion {
    name: HookName,
    allowed: PromptId,
}

impl Hook for SingleQuestion {
    fn name(&self) -> &HookName {
        &self.name
    }

    fn on_mode_change<'a>(
        &'a mut self,
        _params: ModeChangeParams<'a>,
    ) -> BoxFuture<'a, ChangeDecision> {
        Box::pin(async { ChangeDecision::Reject("本次只批准原模式".into()) })
    }

    fn on_prompt_submit<'a>(
        &'a mut self,
        params: PromptSubmitParams<'a>,
    ) -> BoxFuture<'a, PromptSubmitAction> {
        Box::pin(async move {
            if params.prompt.id == self.allowed {
                return PromptSubmitAction::Proceed;
            }
            PromptSubmitAction::Block("本次只批准首问".into())
        })
    }
}

#[tokio::test]
#[ignore = "真实回答触发模式续跑，准入门禁拒绝追问"]
async fn live_rejected_mode_input_cannot_claim_an_answer_or_retry() {
    let host = Host::start();
    let (mut runtime, mut events) = host.runtime(64);
    let first = question("moderation_unary_clean");
    let next = question("annotations_unary");
    let rejected = next.prompt.id;
    runtime.hooks = Box::new(SingleQuestion {
        name: HookName::try_new(Arc::from(env!("CARGO_PKG_NAME"))).unwrap(),
        allowed: first.prompt.id,
    });
    let mut config = host.config(true);
    config.mode.extension = Some(Box::new(FollowUp { next: Some(next) }));
    let (addr, handle) = Session::new(SessionId::now_v7(), config, runtime)
        .await
        .unwrap();
    let denied = control(&addr, |tx| {
        SessionCommand::SwitchMode(
            ModeChange {
                next: mode("plan"),
                reason: None,
            },
            tx,
        )
    });
    let Err(MailError::ModeRejected(_)) = received(denied).await else {
        panic!("不能绕过宿主模式门禁")
    };
    received(submit(&addr, QueueRecord::Push(first)))
        .await
        .unwrap();
    let (log, done) = through_finish(&mut events, WAIT).await;
    assert!(log.iter().any(|event| {
        let Event::ChangeRejected(_) = event else {
            return false;
        };
        true
    }));
    let LoopOutcome::Natural(Some(_)) = done.outcome else {
        panic!("首问失败 {:?}", done.outcome)
    };
    let (log, refused) = through_finish(&mut events, LOCAL_WAIT).await;
    assert_eq!(refused.turn_count, 0);
    assert!(log.iter().any(|event| {
        let Event::PromptRejected(item) = event else {
            return false;
        };
        item.prompt_id == rejected
    }));
    let state = extension(&addr, ModeAction::Query).await.unwrap();
    assert_eq!(state.reason, Some(ModeStop::Rejected));
    assert_eq!(state.detail, Some(serde_json::to_value(rejected).unwrap()));
    assert_eq!(host.stored().len(), 2);
    assert!(!status(&addr).await.busy);
    assert_eq!(handle.close().await.unwrap().next_turn, TurnIndex::new(1));
    host.stop().await;
}

#[cfg(windows)]
#[tokio::test]
#[ignore = "真实工具轮末替换失败后禁止进入下一轮"]
async fn live_turn_write_error_prevents_second_request() {
    use std::os::windows::fs::OpenOptionsExt;
    let host = Host::start();
    let (tools, bindings, analyzers, input) = file_bindings(1);
    let lib = ToolSet::build(bindings).unwrap();
    let (runtime, mut events) = host.runtime_with_tools(256, lib, analyzers);
    let mut config = host.config(true);
    config.run.tools = Some(tools);
    let (addr, handle) = Session::new(SessionId::now_v7(), config, runtime)
        .await
        .unwrap();
    let file = fs::OpenOptions::new()
        .read(true)
        .share_mode(1)
        .open(host.path().as_path())
        .unwrap();
    received(submit(&addr, QueueRecord::Push(input)))
        .await
        .unwrap();
    let mut requests = 0;
    let mut completed = false;
    timeout(WAIT, async {
        while let Some(event) = events.recv().await {
            match event {
                Event::ModelRequestStarted(_) => requests += 1,
                Event::TurnEnded(turn) => {
                    assert!(turn.usage.is_some());
                    completed = true;
                }
                _ => {}
            }
        }
    })
    .await
    .unwrap();
    assert!(completed);
    assert_eq!(requests, 1);
    let Err(SessionError::Storage(StorageError::Io(path, _))) = handle.join().await else {
        panic!("轮末保存失败应保留原始错误")
    };
    assert_eq!(path, host.path());
    drop(file);
    assert!(host.stored().is_empty());
    let (_, handle, _events) = restore(&host, host.config(false), &[]).await;
    handle.close().await.unwrap();
    host.stop().await;
}

#[tokio::test]
#[ignore = "真实模型调用两个只读工具，分支和回退保留同一组完整结果"]
async fn live_multiple_tools_form_one_answer() {
    let host = Host::start();
    let (tools, bindings, analyzers, input) = file_bindings(2);
    let library = ToolSet::build(bindings).unwrap();
    let (runtime, mut events) = host.runtime_with_tools(64, library, analyzers);
    let mut config = host.config(true);
    config.run.tools = Some(tools);
    let id = input.prompt.id;
    let (addr, handle) = Session::new(SessionId::now_v7(), config, runtime)
        .await
        .unwrap();
    received(submit(&addr, QueueRecord::Push(input)))
        .await
        .unwrap();
    let (_, done) = through_finish(&mut events, WAIT).await;
    let LoopOutcome::Natural(Some(_)) = done.outcome else {
        panic!("未完成工具查询 {:?}", done.outcome)
    };
    let original = host.stored();
    let mut results: Vec<_> = original
        .conversations()
        .iter()
        .filter_map(|item| {
            let ConversationItem::ToolResult(result) = item else {
                return None;
            };
            assert!(!result.is_error);
            Some(result.text_content())
        })
        .collect();
    let root = Path::new(env!("CARGO_MANIFEST_DIR"));
    let mut expected = [
        fs::metadata(root.join("src/lib.rs"))
            .unwrap()
            .len()
            .to_string(),
        fs::read_to_string(root.join("../aelita-tool-executor/src/executor.rs"))
            .unwrap()
            .lines()
            .count()
            .to_string(),
    ];
    results.sort();
    expected.sort();
    assert_eq!(results, expected);
    let target = host.path().parent().unwrap().join("two-tools.json");
    let path = branch(
        &addr,
        ForkRequest::new(target, ForkRange::LastTurns(NonZeroUsize::MIN)),
    )
    .await
    .unwrap();
    assert_eq!(read_window(&path), original);
    let mut config = host.config(false);
    config.context_path = path.clone();
    let (_, child, _events) = restore(&host, config, &[]).await;
    assert_eq!(read_window(&path), original);
    child.close().await.unwrap();
    let tail = status(&addr).await.tail;
    let receipt = rewind(&addr, tail, RewindPoint::BeforePrompt(id))
        .await
        .unwrap();
    assert_eq!(receipt.removed, original.len());
    let [prompt] = receipt.prompts.as_slice() else {
        panic!("回执只能包含原始提问")
    };
    assert_eq!(prompt.id, id);
    assert!(host.stored().is_empty());
    assert_eq!(handle.close().await.unwrap().total_usage, done.total_usage);
    host.stop().await;
}
