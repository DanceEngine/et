//! 同一个会话多次进入公开循环，在宿主实际观察到指定阶段时取消。

use aelita_permission::{PermissionAnswer, PermissionRequest};
use aelita_sampler::{ResponseMode, SamplerMailAddr};
use serde_json::Value;
use std::time::Instant;

use super::*;

#[derive(Debug, Copy, Clone, Eq, PartialEq)]
enum CancelAt {
    Headers,
    Stream,
    Approval,
    Tool,
    Compaction,
    Backoff,
}

struct Session<'a> {
    id: SessionId,
    state: LoopState,
    config: LoopConfig<'a>,
    library: &'a Arc<ToolSet<()>>,
    permission: PermissionSession,
    hooks: NoopHook,
    send: mpsc::Sender<LoopCommand<'a>>,
    commands: mpsc::Receiver<LoopCommand<'a>>,
    sampler: SamplerMailAddr,
    strategy: V1CompactionStrategy,
    proxy: &'a chaos::Proxy,
    file: Arc<FileRead>,
}

/// 每次用户输入使用新的取消令牌。会话、队列、配置、权限、压缩策略和邮箱跨调用复用。
async fn submit(session: &mut Session<'_>, text: &str, cancel_at: Option<CancelAt>) -> Vec<Event> {
    let id = PromptId::now_v7();
    session
        .send
        .send(queued(Prompt::user_text(id, timestamp(), text)))
        .await
        .unwrap();
    let cancel = CancellationToken::new();
    let (events, mut receiver) = observation_channel(ChannelCapacity::try_new(1).unwrap());
    let (approvals, mut approval_rx) = mpsc::channel::<PermissionRequest>(1);
    let start = session.state.next_turn;
    let agent = AgentLoop {
        session_id: session.id,
        trigger_prompt_id: Some(id),
        state: &mut session.state,
        config: &mut session.config,
        commands: &mut session.commands,
        hooks: &mut session.hooks,
        observation: &events,
        cancel: &cancel,
        now: timestamp,
        next_prompt_id: PromptId::now_v7,
        next_request_id: RequestId::now_v7,
    };
    let tools = LoopTools {
        execution: |_: &LoopConfig<'_>, token| execution(session.library, token),
        permission: &mut session.permission,
        approvals: Some(&approvals),
        reviewer: None,
    };
    let run = run_agent_loop(&session.sampler, agent, &session.strategy, tools);
    let observe = async {
        let mut log = Vec::new();
        let mut pending = None;
        let mut stop = cancel_at;
        let mut cancelled_at = None;
        loop {
            let interrupted_at = tokio::select! {
                () = session.proxy.injected.notified(),
                    if [Some(CancelAt::Headers), Some(CancelAt::Stream), Some(CancelAt::Compaction)].contains(&stop) => Instant::now(),
                () = session.file.opened.notified(), if stop == Some(CancelAt::Tool) => Instant::now(),
                Some(approval) = approval_rx.recv() => {
                    if stop != Some(CancelAt::Approval) {
                        approval.respond_to.send(PermissionAnswer::AllowOnce).unwrap();
                        continue;
                    }
                    // 保持审批端在线，确认取消来自用户而非审批通道被关闭。
                    pending = Some(approval);
                    Instant::now()
                }
                Some(event) = receiver.recv() => {
                    log.push(event);
                    let Some(event) = log.last() else { break };
                    let Event::ModelRequestRetrying(retry) = event else {
                        let Event::AgentLoopFinished(_) = event else { continue };
                        break;
                    };
                    if stop != Some(CancelAt::Backoff) {
                        continue;
                    }
                    assert!(Duration::from(retry.delay_ms) >= Duration::from_secs(10));
                    Instant::now()
                }
            };
            cancelled_at = Some(interrupted_at);
            stop = None;
            cancel.cancel();
        }
        assert!(stop.is_none(), "未到达指定阶段 {stop:?}");
        assert!(pending.is_none_or(|request| request.respond_to.is_closed()));
        assert!(
            cancelled_at.is_none_or(|at| at.elapsed() < Duration::from_secs(5)),
            "取消后仍在等待工具或网络超时"
        );
        log
    };
    let (result, log) = timeout(Duration::from_secs(120), async {
        tokio::join!(run, observe)
    })
    .await
    .unwrap();
    result.unwrap();
    let [
        Event::AgentLoopStarted(first),
        ..,
        Event::AgentLoopFinished(last),
    ] = log.as_slice()
    else {
        panic!("缺少循环起止事件")
    };
    assert_eq!(first.trigger_prompt_id, Some(id));
    assert_eq!(first.start_turn, start);
    assert_eq!(
        start.into_inner() + last.turn_count,
        session.state.next_turn.into_inner()
    );
    assert_eq!(last.total_usage, session.state.total_usage);
    assert_eq!(
        session
            .state
            .context
            .conversations()
            .iter()
            .filter(|item| {
                let ConversationItem::User(user) = item else {
                    return false;
                };
                user.prompt.id == id
            })
            .count(),
        1,
        "用户输入应且仅应提交一次"
    );
    assert!(session.state.prompts.pending().next().is_none());
    log
}

fn finished(log: &[Event]) -> &LoopOutcome {
    let Some(Event::AgentLoopFinished(end)) = log.last() else {
        panic!("缺少循环结束事件")
    };
    &end.outcome
}

fn answered(session: &Session<'_>, log: &[Event], expected: &str) {
    let LoopOutcome::Natural(Some(_)) = finished(log) else {
        panic!("未正常完成，{:?}", finished(log))
    };
    let answer = session.state.context.last().unwrap().text_content();
    assert!(
        answer.contains(expected),
        "回复为 {answer}，预期包含 {expected}"
    );
}

fn tool_results(log: &[Event]) -> usize {
    log.iter()
        .filter_map(|event| {
            let Event::ToolCallCompleted(completed) = event else {
                return None;
            };
            Some(completed)
        })
        .count()
}

/// 首轮发出真实请求。压缩用例先完成一轮，再在摘要已返回响应头和首字节时中断。
#[allow(clippy::print_stdout)]
async fn interrupt(session: &mut Session<'_>, stage: CancelAt) {
    let tool = [CancelAt::Approval, CancelAt::Tool].contains(&stage);
    let prompt = if tool {
        "调用 file_bytes 查询 src/lib.rs 的字节数，得到结果后只回复字节数。"
    } else if stage == CancelAt::Compaction {
        let first = submit(session, "测试项目代号是晨桥8537。请原样复述代号。", None).await;
        answered(session, &first, "8537");
        session
            .send
            .send(LoopCommand::ForceCompact(None))
            .await
            .unwrap();
        "请回忆测试项目的代号。"
    } else {
        "测试项目代号是晨桥8537。请原样复述代号。"
    };
    let first = session.state.next_turn;
    let previous = session.state.context.conversations().to_vec();
    let interrupted = submit(session, prompt, Some(stage)).await;
    let LoopOutcome::Interrupted(TurnInterruptReason::Cancelled) = finished(&interrupted) else {
        panic!("{stage:?} 中断结果错误，{:?}", finished(&interrupted))
    };
    if stage == CancelAt::Compaction {
        let [
            ..,
            Event::CompactionStarted(_),
            Event::CompactionEnded(end),
            Event::AgentLoopFinished(_),
        ] = interrupted.as_slice()
        else {
            panic!("取消压缩后不应开始主采样")
        };
        let CompactionResult::Cancelled = end.result else {
            panic!("压缩取消未上报")
        };
        assert_eq!(session.state.compaction.compaction_count, 0);
        assert_eq!(session.state.next_turn, first);
        assert_eq!(
            session
                .state
                .context
                .conversations()
                .split_at(previous.len())
                .0,
            previous
        );
        session
            .send
            .send(LoopCommand::ForceCompact(None))
            .await
            .unwrap();
    } else {
        assert_eq!(session.state.next_turn.into_inner(), first.into_inner() + 1);
    }
    if stage == CancelAt::Tool {
        assert_eq!(tool_results(&interrupted), 1);
        let completed = interrupted
            .iter()
            .find_map(|event| {
                let Event::ToolCallCompleted(done) = event else {
                    return None;
                };
                Some(done)
            })
            .unwrap();
        assert!(completed.result.is_error);
        session.file.proceed.notify_one();
    } else {
        assert_eq!(tool_results(&interrupted), 0);
        assert_eq!(session.state.context.len(), previous.len() + 1);
    }
    let Event::AgentLoopStarted(started) = interrupted.first().unwrap() else {
        panic!("会话未开始")
    };
    let original_id = started.trigger_prompt_id.unwrap();
    let next = session.state.next_turn;
    let follow = if tool {
        "继续刚才的任务。请重新调用一次 file_bytes 读取 src/lib.rs，得到结果后只回答字节数。"
    } else {
        "继续刚才的任务。只回复先前提到的项目代号。"
    };
    let resumed = submit(session, follow, None).await;
    assert_eq!(tool_results(&resumed), usize::from(tool));
    let original = session.state.context.conversations().iter().filter(|item| {
        let ConversationItem::User(user) = item else {
            return false;
        };
        user.prompt.id == original_id
    });
    assert_eq!(original.count(), 1, "恢复后原输入丢失或重复");
    let bytes = fs::metadata(Path::new(env!("CARGO_MANIFEST_DIR")).join("src/lib.rs"))
        .unwrap()
        .len();
    if tool {
        answered(session, &resumed, &bytes.to_string());
    } else {
        answered(session, &resumed, "8537");
    }
    if stage == CancelAt::Compaction {
        assert_eq!(session.state.compaction.compaction_count, 1);
    }
    assert!(session.state.next_turn > next);
    // 历史中的每条工具调用都应紧跟自己的结果，中断时尚未提交的调用不得孤立出现。
    for (index, item) in session.state.context.conversations().iter().enumerate() {
        let ConversationItem::Assistant(assistant) = item else {
            continue;
        };
        for (order, call) in assistant.tool_uses().enumerate() {
            let Some(ConversationItem::ToolResult(output)) =
                session.state.context.conversations().get(index + 1 + order)
            else {
                panic!("恢复后有未配对的工具调用")
            };
            assert_eq!(call.id, output.tool_call_id);
        }
    }
    println!(
        "{stage:?} 在第 {} 轮中断，从第 {} 轮继续，累计 {} tokens",
        first.into_inner(),
        next.into_inner(),
        session.state.total_usage.total_tokens
    );
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Scenario {
    Interrupt(CancelAt),
    Faults,
    Unauthorized,
    Exhausted,
    SummaryUnavailable,
    Seeded,
}

async fn exercise(scenario: Scenario, faults: &[Value], expected: &[Option<&str>]) {
    let proxy = chaos::start(faults, scenario == Scenario::Seeded).await;
    let (mut endpoint, model) = endpoint(&Case::Execute);
    assert!(endpoint.base_url.as_str().starts_with("http://"));
    Arc::make_mut(&mut endpoint).proxy = Some(proxy.address.clone());
    let file = Arc::new(FileRead::default());
    let paused = scenario == Scenario::Interrupt(CancelAt::Tool);
    let ask = scenario == Scenario::Interrupt(CancelAt::Approval);
    let (library, call, analyzers) = file_tool(false, paused.then(|| Arc::clone(&file)));
    let tools: Vec<_> = library
        .registry()
        .direct()
        .map(|tool| ToolDefinition::from_spec(tool.spec()))
        .collect();
    let rules = if ask {
        vec![PermissionRule {
            action: RuleAction::Ask,
            layer: RuleLayer::Project,
            tool: ToolSelector::Exact(call.name),
            target: None,
            reason: None,
        }]
    } else {
        vec![]
    };
    let permission =
        PermissionSession::try_new(PermissionConfig::default(), rules, analyzers, None).unwrap();
    let max_tokens = MaxOutputTokens::try_new(4096).unwrap();
    let protocol = ApiProtocol::OpenAiChatCompletions;
    let mut inference = InferenceConfig::new(&model, max_tokens);
    let choice = ToolChoice::Auto;
    if ask || paused {
        inference = inference.with_tools(
            ToolsConfig::try_new(Some(&tools), &[], Some(&choice), Some(false)).unwrap(),
        );
    }
    let window = ModelWindowSpec::new(
        model.clone(),
        protocol,
        ModelUrl::try_new(Arc::from(endpoint.base_url.as_str())).unwrap(),
        ContextWindow::try_new(128_000).unwrap(),
        max_tokens,
    );
    // 关闭采样器的传输重试，代理记录的额外请求必须来自外层循环。
    let mut options = RequestOptions::for_protocol(ProtocolDecodeContext::new(
        protocol,
        model.clone(),
        ReasoningEffort::None,
    ));
    options.retry_policy = Some(RetryPolicy {
        max_attempts: MaxAttempts::try_new(1).unwrap(),
        rate_limit_max_attempts: RateLimitMaxAttempts::try_new(1).unwrap(),
        rebuild_http1_on_first_transport_retry: false,
    });
    let request = TurnRequest {
        inference: &inference,
        endpoint,
        path: "/v1/chat/completions".into(),
        headers: vec![],
        options,
        channel_capacity: ChannelCapacity::try_new(1).unwrap(),
    };
    let mut budgets = limits(5);
    budgets.max_stream_retries = 1;
    if scenario == Scenario::Seeded {
        budgets = limits(7);
        budgets.max_stream_retries = 6;
    }
    budgets.max_overload_retries = 1;
    budgets.unary_fallback = scenario == Scenario::Faults;
    let (send, commands) = mpsc::channel(8);
    let (sampler, actor) = SamplerActor::spawn(SamplerActorConfig::default());
    let strategy = V1CompactionStrategy::new(
        V1Config {
            tail_retention: TailRetention::LastHumanOnly,
            max_summary_attempts: 1,
            ..V1Config::default()
        },
        sampler.clone(),
    )
    .unwrap();
    let mut session = Session {
        id: SessionId::now_v7(),
        state: LoopState {
            next_turn: TurnIndex::new(1),
            total_usage: Usage::default(),
            context: Context::new(),
            compaction: CompactionState::default(),
            prompts: PromptQueue::default(),
            injection_keys: HashSet::new(),
        },
        config: LoopConfig {
            request,
            window,
            limits: budgets,
            length_continuation: &[],
            compaction_tools: None,
            carryover: None,
            reconstruction: None,
        },
        hooks: NoopHook {
            name: HookName::try_new(Arc::from(env!("CARGO_PKG_NAME"))).unwrap(),
        },
        sampler,
        strategy,
        file,
        proxy: &proxy,
        library: &library,
        permission,
        send,
        commands,
    };
    let mut expected = expected.to_vec();
    match scenario {
        Scenario::Seeded => expected = mixed_faults(&mut session).await,
        Scenario::Interrupt(stage) => interrupt(&mut session, stage).await,
        Scenario::Faults | Scenario::Unauthorized | Scenario::Exhausted => {
            faults_and_retry(&mut session, scenario).await
        }
        Scenario::SummaryUnavailable => {
            let first = submit(&mut session, "测试项目代号为雪松5813，请复述。", None).await;
            answered(&session, &first, "5813");
            session
                .send
                .send(LoopCommand::ForceCompact(None))
                .await
                .unwrap();
            let events = submit(&mut session, "继续，只回答先前提到的项目代号。", None).await;
            answered(&session, &events, "5813");
            assert_eq!(session.state.compaction.compaction_count, 0);
            let result = events.iter().find_map(|event| {
                let Event::CompactionEnded(end) = event else {
                    return None;
                };
                Some(&end.result)
            });
            let Some(CompactionResult::Failed(failure)) = result else {
                panic!("应报告压缩服务故障，{result:?}")
            };
            let TurnFailure::Model(error) = failure.as_ref() else {
                panic!("压缩请求应保留上游错误")
            };
            assert_eq!(error.http_status.unwrap().into_inner(), 503);
        }
    }
    session.sampler.shutdown().await.unwrap();
    actor.await.unwrap();
    drop(session);
    chaos::finish(proxy, &expected).await;
}

async fn faults_and_retry(session: &mut Session<'_>, scenario: Scenario) {
    let log = submit(session, "只回复数字 6381。", None).await;
    let retries: Vec<_> = log
        .iter()
        .filter_map(|event| {
            let Event::ModelRequestRetrying(retry) = event else {
                return None;
            };
            assert_eq!(retry.attempt, 1);
            Some(retry.reason)
        })
        .collect();
    if scenario == Scenario::Faults {
        answered(session, &log, "6381");
        assert_eq!(
            retries,
            [
                RecoveryReason::Overloaded,
                RecoveryReason::Backoff,
                RecoveryReason::UnaryFallback
            ]
        );
        let modes: Vec<_> = log
            .iter()
            .filter_map(|event| {
                let Event::ModelRequestStarted(request) = event else {
                    return None;
                };
                Some(request.mode)
            })
            .collect();
        assert_eq!(
            modes,
            [
                ResponseMode::SseStream,
                ResponseMode::SseStream,
                ResponseMode::SseStream,
                ResponseMode::UnaryBytes
            ]
        );
        assert_eq!(
            session.config.request.options.response_mode,
            ResponseMode::SseStream
        );
        assert_eq!(session.state.context.len(), 2);
        return;
    }
    let LoopOutcome::Failed(failure) = finished(&log) else {
        panic!("应停止重试")
    };
    let TurnFailure::Model(error) = failure.as_ref() else {
        panic!("HTTP 失败应归入模型结果")
    };
    if scenario == Scenario::Unauthorized {
        assert_eq!(error.kind, CanonicalErrorKind::AuthError);
        assert!(retries.is_empty());
    } else {
        assert_eq!(retries, [RecoveryReason::Backoff]);
        assert_eq!(error.http_status.unwrap().into_inner(), 503);
    }
    assert_eq!(session.state.context.len(), 1);
    let next = submit(session, "现在继续回答上一条消息。", None).await;
    answered(session, &next, "6381");
}

#[tokio::test]
#[ignore = "真实模型和混沌代理，在响应头、响应流和退避阶段分别取消后继续"]
async fn live_cancel_sampling_and_resume() {
    for (stage, fault, name) in [
        (
            CancelAt::Headers,
            json!({"type":"delay_headers","ms":30000}),
            "delay_headers",
        ),
        (
            CancelAt::Stream,
            json!({"type":"stall","after_bytes":512,"ms":30000}),
            "stall",
        ),
        (
            CancelAt::Backoff,
            json!({"type":"reject","code":503,"retry_after_secs":15}),
            "reject",
        ),
    ] {
        exercise(Scenario::Interrupt(stage), &[fault], &[Some(name), None]).await;
    }
}

#[tokio::test]
#[ignore = "真实模型调用文件工具，人工审批中和工具打开文件后分别取消再继续"]
async fn live_cancel_tool_and_resume() {
    for stage in [CancelAt::Approval, CancelAt::Tool] {
        exercise(Scenario::Interrupt(stage), &[], &[None, None, None]).await;
    }
}

#[tokio::test]
#[ignore = "真实压缩摘要已开始传输，取消后重新压缩并回答新提示"]
async fn live_cancel_compaction_and_resume() {
    exercise(
        Scenario::Interrupt(CancelAt::Compaction),
        &[
            Value::Null,
            json!({"type":"stall","after_bytes":1,"ms":30000}),
        ],
        &[None, Some("stall"), None, None],
    )
    .await;
}

#[tokio::test]
#[ignore = "真实上游连续过载、断流和截断，外层限次重试后切换非流式请求"]
async fn live_chaos_stream_recovery() {
    exercise(
        Scenario::Faults,
        &[
            json!({"type":"reject","code":529,"retry_after_secs":0}),
            json!({"type":"disconnect","after_bytes":512}),
            json!({"type":"truncate","after_bytes":1}),
        ],
        &[Some("reject"), Some("disconnect"), Some("truncate"), None],
    )
    .await;
}

#[tokio::test]
#[ignore = "混沌代理拒绝请求，验证鉴权停止、重试耗尽及下一次真实输入"]
async fn live_chaos_retry_bounds() {
    exercise(
        Scenario::Unauthorized,
        &[json!({"type":"reject","code":401})],
        &[Some("reject"), None],
    )
    .await;
    let unavailable = json!({"type":"reject","code":503,"retry_after_secs":0});
    exercise(
        Scenario::Exhausted,
        &[unavailable.clone(), unavailable],
        &[Some("reject"), Some("reject"), None],
    )
    .await;
}

#[tokio::test]
#[ignore = "混沌代理中断摘要服务，原历史仍可用于真实主请求"]
async fn live_chaos_compaction_failure() {
    exercise(
        Scenario::SummaryUnavailable,
        &[
            Value::Null,
            json!({"type":"reject","code":503,"retry_after_secs":0}),
        ],
        &[None, Some("reject"), None],
    )
    .await;
}

/// 根据循环的实际终态还原请求序列，和代理独立记录的故障顺序逐条比对。
#[allow(clippy::print_stdout)]
async fn mixed_faults(session: &mut Session<'_>) -> Vec<Option<&'static str>> {
    let mut observed = vec![];
    for code in 6101..=6106 {
        let text = format!("本轮校验码为 {code}，只回复当前这一个数字。");
        let log = submit(session, &text, None).await;
        answered(session, &log, &code.to_string());
        for event in &log {
            let Event::TurnEnded(turn) = event else {
                continue;
            };
            match &turn.outcome {
                TurnOutcome::Finished(Some(StopReason::EndTurn)) => observed.push(None),
                TurnOutcome::Failed(error) => {
                    let TurnFailure::Model(model) = error.as_ref() else {
                        panic!("混沌故障被当作流程错误")
                    };
                    match model.http_status {
                        Some(status) => {
                            assert_eq!(status.into_inner(), 503);
                            observed.push(Some("reject"));
                        }
                        None => {
                            assert_eq!(model.kind, CanonicalErrorKind::ServerError);
                            observed.push(Some("disconnect"));
                        }
                    }
                }
                TurnOutcome::Interrupted(_) | TurnOutcome::Finished(_) => {
                    panic!("非预期的中断或停止")
                }
            }
        }
    }
    assert_eq!(session.state.context.len(), 12);
    assert!(
        observed.contains(&Some("reject")) && observed.contains(&Some("disconnect")),
        "{observed:?}"
    );
    println!("混合故障和成功请求的实际顺序 {observed:?}");
    observed
}

#[tokio::test]
#[ignore = "同一真实会话连续六次输入，用固定种子注入随机故障并核对每次请求"]
async fn live_chaos_seeded() {
    exercise(Scenario::Seeded, &[], &[]).await;
}
