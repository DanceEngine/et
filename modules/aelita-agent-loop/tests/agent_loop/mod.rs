//! 从公开入口提交队列和配置，读取真实模型、工具及压缩事件。

mod chaos;
mod resume;

use std::num::NonZeroU32;

use aelita_agent_loop::{
    AgentLoop, ConfigUpdate, FollowUpMode, LoopCommand, LoopConfig, LoopLimits, LoopState,
    LoopTools, PromptChange, PromptQueue, QueueRecord, QueuedPrompt, run_agent_loop,
};
use aelita_compaction::v1::{TailRetention, V1CompactionStrategy, V1Config};
use aelita_compaction::{CompactionState, ModelWindowSpec, ThresholdScope};
use aelita_events::{
    CompactionKind, CompactionResult, CompactionTrigger, ConfigChange, ConfigChangeSource,
    Continuation, LoopOutcome, PromptRejection, RecoveryReason,
};
use aelita_types::context::AssistantItem;
use aelita_types::id::{ContextWindow, EndpointUrl as ModelUrl, ResponseId};
use aelita_types::prompt::{Delivery, PromptContent};
use tokio::sync::mpsc;

use super::*;

#[derive(Clone, Copy, PartialEq, Eq)]
enum Scenario {
    Queue,
    Closed,
    TooLarge,
    Tools,
    Compact,
    Length,
    Overflow,
    RetryAfterOverflow,
    SoftFailure,
    HardFailure,
}

fn queued(prompt: Prompt) -> LoopCommand<'static> {
    LoopCommand::Prompt(QueueRecord::Push(QueuedPrompt {
        prompt,
        follow_up: FollowUpMode::Single,
    }))
}

fn limits(turns: u32) -> LoopLimits {
    LoopLimits {
        max_turns: NonZeroU32::new(turns),
        max_pause_continuations: 0,
        max_length_continuations: 0,
        max_overflow_compactions: 0,
        max_stream_retries: 0,
        max_overload_retries: 0,
        max_malformed_tool_retries: 0,
        max_doom_loop_retries: 0,
        unary_fallback: false,
    }
}

async fn exercise(scenario: Scenario) -> (Result<(), LoopError>, LoopState, Vec<Event>) {
    let source = match scenario {
        Scenario::Queue
        | Scenario::Closed
        | Scenario::TooLarge
        | Scenario::Overflow
        | Scenario::RetryAfterOverflow
        | Scenario::SoftFailure
        | Scenario::HardFailure => Case::RequestTooLarge,
        Scenario::Tools | Scenario::Compact | Scenario::Length => Case::Execute,
    };
    let (endpoint, model) = endpoint(&source);
    let protocol = ApiProtocol::OpenAiChatCompletions;
    let max_tokens = MaxOutputTokens::try_new(8192).unwrap();
    let window = ModelWindowSpec::new(
        model.clone(),
        protocol,
        ModelUrl::try_new(Arc::from(endpoint.base_url.as_str())).unwrap(),
        ContextWindow::try_new(if scenario == Scenario::HardFailure {
            8193
        } else {
            128_000
        })
        .unwrap(),
        max_tokens,
    );
    let (library, call, analyzers) = file_tool(false, None);
    let mut permission =
        PermissionSession::try_new(PermissionConfig::default(), vec![], analyzers, None).unwrap();
    let definitions: Vec<_> = library
        .registry()
        .direct()
        .map(|tool| ToolDefinition::from_spec(tool.spec()))
        .collect();
    let choice = ToolChoice::Auto;
    let mut inference = InferenceConfig::new(&model, max_tokens);
    if scenario == Scenario::Length {
        inference.max_tokens = MaxOutputTokens::try_new(16).unwrap();
    }
    if scenario == Scenario::Tools {
        inference = inference.with_tools(
            ToolsConfig::try_new(Some(&definitions), &[], Some(&choice), Some(false)).unwrap(),
        );
    }
    let mut options = RequestOptions::for_protocol(ProtocolDecodeContext::new(
        protocol,
        model.clone(),
        ReasoningEffort::None,
    ));
    if source == Case::RequestTooLarge {
        options.max_request_bytes = Some(MaxRequestBytes::try_new(1).unwrap());
    }
    let request = TurnRequest {
        inference: &inference,
        endpoint,
        path: "/v1/chat/completions".into(),
        headers: vec![],
        options,
        channel_capacity: ChannelCapacity::try_new(1).unwrap(),
    };
    let continue_prompt = [PromptContent::text(
        "上次回答达到了输出上限，请接着完成回答。",
    )];
    let mut config = LoopConfig {
        request,
        window,
        limits: limits(1),
        length_continuation: &continue_prompt,
        compaction_tools: None,
        carryover: None,
        reconstruction: None,
    };
    let mut state = LoopState {
        next_turn: TurnIndex::new(1),
        total_usage: Usage::default(),
        context: Context::new(),
        compaction: CompactionState::default(),
        prompts: PromptQueue::default(),
        injection_keys: HashSet::new(),
    };
    let now = timestamp();
    // 用仓内实录恢复一段已完成的问答。大体积附件和录制内容仅进入 1 字节上限的本机用例。
    if [Scenario::SoftFailure, Scenario::RetryAfterOverflow].contains(&scenario) {
        let recording = include_str!(
            "../../../aelita-protocol/tests/fixtures/openai_chat_recorded_cassettes.json"
        );
        let records: Vec<serde_json::Value> = serde_json::from_str(recording).unwrap();
        let sample = records.first().unwrap();
        let question = sample
            .pointer("/request/messages/0/content")
            .unwrap()
            .as_str()
            .unwrap();
        let answer = sample
            .pointer("/response/choices/0/message/content")
            .unwrap()
            .as_str()
            .unwrap();
        if scenario == Scenario::RetryAfterOverflow {
            let attachment = Prompt::user_text(PromptId::now_v7(), now, recording);
            state
                .context
                .push(ConversationItem::User(UserItem::from_prompt(attachment)));
        }
        let prompt = Prompt::user_text(PromptId::now_v7(), now, question);
        state
            .context
            .push(ConversationItem::User(UserItem::from_prompt(prompt)));
        state
            .context
            .push(ConversationItem::Assistant(AssistantItem::new(
                ResponseId::now_v7(),
                now,
                model.clone(),
                ReasoningEffort::None,
                vec![ContentBlock::text(answer, None)],
            )));
        state.compaction.tracker.mark_sampled(state.context.len());
        if scenario == Scenario::SoftFailure {
            state
                .compaction
                .guard
                .record_failure(CanonicalErrorKind::AuthError);
        }
    }
    let id = PromptId::now_v7();
    let (tx, mut commands) = mpsc::channel(12);
    // 初始配置只允许一轮。前置变更实际生效后，才能完成两轮任务。
    let mut active_limits = limits(2);
    if scenario == Scenario::Length {
        active_limits.max_length_continuations = 1;
    }
    if scenario == Scenario::Overflow {
        active_limits.max_overflow_compactions = 2;
    }
    if scenario == Scenario::RetryAfterOverflow {
        active_limits.max_overflow_compactions = 1;
    }
    let next = LoopConfig {
        limits: active_limits,
        request: config.request.clone(),
        window: config.window.clone(),
        ..config
    };
    tx.try_send(LoopCommand::Configure(Box::new(ConfigUpdate {
        source: ConfigChangeSource::Runtime,
        changes: vec![ConfigChange {
            key: "max_turns".into(),
            previous: Some("1".into()),
            current: Some("2".into()),
        }],
        next,
    })))
    .unwrap();
    match scenario {
        Scenario::Queue => {
            let held = Prompt::user_text(id, now, "检查暂挂输入的队列状态");
            tx.try_send(queued(held.clone())).unwrap();
            tx.try_send(queued(held)).unwrap();
            tx.try_send(LoopCommand::Prompt(QueueRecord::Hold(PromptChange {
                id,
                at: Timestamp::new(now.into_inner() + 1),
            })))
            .unwrap();
            tx.try_send(LoopCommand::Prompt(QueueRecord::Unhold(PromptChange {
                id,
                at: now,
            })))
            .unwrap();
        }
        Scenario::Length => {
            let text = "请按升序从1列到40，最后单独写一行校验码7391。";
            tx.try_send(queued(Prompt::user_text(id, now, text)))
                .unwrap();
        }
        Scenario::Closed
        | Scenario::TooLarge
        | Scenario::Overflow
        | Scenario::RetryAfterOverflow
        | Scenario::SoftFailure
        | Scenario::HardFailure => {
            tx.try_send(queued(Prompt::user_text(id, now, "报告当前请求的执行状态")))
                .unwrap();
        }
        Scenario::Tools => {
            let path = call.input.as_value().get("path").unwrap().as_str().unwrap();
            let text = format!(
                "请用 {} 调用一次查询 {path} 的字节数。收到工具结果后只回答字节数。",
                call.name
            );
            tx.try_send(queued(Prompt::user_text(id, now, text)))
                .unwrap();
        }
        Scenario::Compact => {
            // 代号只出现于被摘要的材料，保留的最后一问和新问题都不含答案。
            let mut inventory =
                String::from("虚构图书馆项目代号为星桥7419。以下为测试书架清单。\n");
            for shelf in 1..=48 {
                inventory.push_str(&format!(
                    "第{shelf}号书架，借阅状态可用，归还后自动上架，支持按编号查询。\n"
                ));
            }
            tx.try_send(queued(Prompt::user_text(id, now, inventory)))
                .unwrap();
            let text = "根据上述材料列出4条读者操作及预期结果，每条不超过40字。标题写明项目代号。";
            tx.try_send(queued(Prompt::user_text(PromptId::now_v7(), now, text)))
                .unwrap();
            let mut follow = Prompt::user_text(
                PromptId::now_v7(),
                timestamp(),
                "刚才的图书馆项目代号是什么？只回复项目代号。",
            );
            follow.delivery = Delivery::FollowUp;
            tx.try_send(queued(follow)).unwrap();
        }
    }
    let mut hooks = NoopHook {
        name: HookName::try_new(Arc::from(env!("CARGO_PKG_NAME"))).unwrap(),
    };
    let cancel = CancellationToken::new();
    let (events, mut rx) = observation_channel(ChannelCapacity::try_new(1).unwrap());
    let reader = tokio::spawn(async move {
        let mut log = vec![];
        while let Some(event) = rx.recv().await {
            log.push(event);
        }
        log
    });
    let (sampler, actor) = SamplerActor::spawn(SamplerActorConfig::default());
    if scenario == Scenario::Closed {
        sampler.shutdown().await.unwrap();
    }
    // 保留真实物理窗口，只调低测试会话的自动压缩阈值。
    let policy = if scenario == Scenario::RetryAfterOverflow {
        V1Config {
            tail_retention: TailRetention::LastHumanOnly,
            ..V1Config::default()
        }
    } else if scenario == Scenario::SoftFailure {
        V1Config {
            auto_compact_window: Some(8193),
            safety_buffer_tokens: 0,
            ..V1Config::default()
        }
    } else if scenario == Scenario::Compact {
        V1Config {
            tail_retention: TailRetention::LastHumanOnly,
            threshold_scope: ThresholdScope::BodyAfterPrefix,
            auto_compact_window: Some(8352),
            trigger_percent: 75,
            safety_buffer_tokens: 0,
            max_summary_attempts: 1,
            wall_clock_budget_secs: 90,
            ..V1Config::default()
        }
    } else {
        V1Config::default()
    };
    let strategy = V1CompactionStrategy::new(policy, sampler.clone()).unwrap();
    let agent = AgentLoop {
        session_id: SessionId::now_v7(),
        trigger_prompt_id: Some(id),
        state: &mut state,
        config: &mut config,
        commands: &mut commands,
        hooks: &mut hooks,
        observation: &events,
        cancel: &cancel,
        now: timestamp,
        next_prompt_id: PromptId::now_v7,
        next_request_id: RequestId::now_v7,
    };
    let tools = LoopTools {
        execution: |_: &LoopConfig<'_>, token| execution(&library, token),
        permission: &mut permission,
        approvals: None,
        reviewer: None,
    };
    // 宿主可将整个会话交给多线程运行时。
    fn sendable<T: Send>(future: T) -> T {
        future
    }
    let run = sendable(run_agent_loop(&sampler, agent, &strategy, tools));
    let result = timeout(Duration::from_secs(210), run).await.unwrap();
    if scenario != Scenario::Closed {
        sampler.shutdown().await.unwrap();
    }
    actor.await.unwrap();
    drop(events);
    let log = reader.await.unwrap();
    assert_eq!(config.limits.max_turns, NonZeroU32::new(2));
    let [
        Event::AgentLoopStarted(_),
        Event::SessionConfigChanged(_),
        ..,
        Event::AgentLoopFinished(end),
    ] = log.as_slice()
    else {
        panic!("缺少循环起止或配置生效事件")
    };
    assert_eq!(end.total_usage, state.total_usage);
    assert_eq!(end.turn_count + 1, state.next_turn.into_inner());
    (result, state, log)
}

#[tokio::test]
async fn held_and_stale_input_do_not_start_sampling() {
    let (result, state, events) = exercise(Scenario::Queue).await;
    result.unwrap();
    let Some(Event::AgentLoopFinished(end)) = events.last() else {
        panic!("缺少循环结束事件")
    };
    let LoopOutcome::Natural(None) = end.outcome else {
        panic!("空闲会话应自然结束")
    };
    assert_eq!(end.turn_count, 0);
    assert!(state.context.is_empty());
    assert_eq!(
        state
            .prompts
            .pending()
            .map(|(_, held)| held)
            .collect::<Vec<_>>(),
        [true]
    );
    let rejected = events
        .iter()
        .filter_map(|event| {
            let Event::PromptRejected(rejected) = event else {
                return None;
            };
            let PromptRejection::Queue(change) = &rejected.reason else {
                panic!("应报告队列拒绝")
            };
            Some(change.action)
        })
        .collect::<Vec<_>>();
    assert_eq!(
        rejected,
        [
            aelita_events::PromptAction::Push,
            aelita_events::PromptAction::Unhold
        ]
    );
}

#[tokio::test]
async fn loop_distinguishes_model_and_mailbox_failures() {
    let (failed, state, events) = exercise(Scenario::TooLarge).await;
    failed.unwrap();
    assert_eq!(state.context.len(), 1);
    let Some(Event::AgentLoopFinished(end)) = events.last() else {
        panic!("缺少循环结束事件")
    };
    let LoopOutcome::Failed(failure) = &end.outcome else {
        panic!("缺少模型错误")
    };
    let TurnFailure::Model(model) = failure.as_ref() else {
        panic!("模型错误分类不符")
    };
    assert_eq!(model.kind, CanonicalErrorKind::ContextLength);

    let (closed, state, events) = exercise(Scenario::Closed).await;
    let Err(LoopError::Sampler(TransportError::ActorClosed)) = closed else {
        panic!("关闭的邮箱应返回流程错误")
    };
    assert_eq!(state.context.len(), 1);
    let Some(Event::AgentLoopFinished(end)) = events.last() else {
        panic!("缺少循环结束事件")
    };
    let LoopOutcome::Failed(failure) = &end.outcome else {
        panic!("缺少流程错误")
    };
    let TurnFailure::Internal(_) = failure.as_ref() else {
        panic!("流程错误分类不符")
    };
}

fn verify_two_turns(state: &LoopState, events: &[Event], reason: Continuation) {
    let Some(Event::AgentLoopFinished(result)) = events.last() else {
        panic!("缺少循环结束事件")
    };
    let LoopOutcome::Natural(Some(position)) = result.outcome else {
        panic!("没有终态回复，{result:?}")
    };
    assert_eq!(result.turn_count, 2);
    assert_eq!(result.total_usage, state.total_usage);
    assert!(state.prompts.pending().next().is_none());
    let requests: Vec<_> = events
        .iter()
        .filter_map(|event| {
            let Event::ModelRequestStarted(request) = event else {
                return None;
            };
            Some(request.request_id)
        })
        .collect();
    let continuations: Vec<_> = events
        .iter()
        .filter_map(|event| {
            let Event::LoopContinued(step) = event else {
                return None;
            };
            Some(step.reason)
        })
        .collect();
    let total = events
        .iter()
        .filter_map(|event| {
            let Event::TurnEnded(turn) = event else {
                return None;
            };
            turn.usage
        })
        .fold(Usage::default(), |total, usage| total + usage);
    assert_eq!(total, state.total_usage);
    assert_eq!(requests.len(), 2);
    assert_eq!(requests.last(), Some(&position.request_id));
    assert_eq!(continuations, [reason]);
    assert_eq!(
        state.compaction.tracker.sampled_through_len,
        state.context.len()
    );
}

#[tokio::test]
#[ignore = "真实模型流式调用文件统计工具，再读结果作答"]
#[allow(clippy::print_stdout)]
async fn live_loop_tools() {
    let (result, state, events) = exercise(Scenario::Tools).await;
    result.unwrap();
    verify_two_turns(&state, &events, Continuation::ToolResults);
    let [
        ConversationItem::User(_),
        ConversationItem::Assistant(call),
        ConversationItem::ToolResult(output),
        ConversationItem::Assistant(answer),
    ] = state.context.conversations()
    else {
        panic!("工具请求、执行结果和最终答案未按顺序写回")
    };
    let bytes = fs::metadata(Path::new(env!("CARGO_MANIFEST_DIR")).join("src/lib.rs"))
        .unwrap()
        .len();
    assert_eq!(call.tool_uses().count(), 1);
    assert_eq!(output.text_content(), bytes.to_string());
    assert!(answer.text_content().contains(&bytes.to_string()));
    println!(
        "两轮工具调用，src/lib.rs 实际 {bytes} 字节，最终回复 {}，累计 {} tokens",
        answer.text_content(),
        state.total_usage.total_tokens
    );
}

#[tokio::test]
#[ignore = "真实模型生成上一轮历史，触发自动摘要并在新窗口继续回答"]
#[allow(clippy::print_stdout)]
async fn live_loop_compact() {
    let (result, state, events) = exercise(Scenario::Compact).await;
    result.unwrap();
    verify_two_turns(&state, &events, Continuation::FollowUp);
    let (first, start, end, second) = events
        .windows(6)
        .find_map(|events| {
            let [
                Event::TurnEnded(first),
                Event::PromptAdded(_),
                Event::CompactionStarted(start),
                Event::CompactionEnded(end),
                Event::LoopContinued(_),
                Event::TurnStarted(second),
            ] = events
            else {
                return None;
            };
            Some((first.turn, start, end, *second))
        })
        .expect("第二轮应先领取新问题，再压缩、续跑和采样");
    assert_eq!(first.into_inner(), 1);
    assert_eq!(second.into_inner(), 2);
    assert_eq!(start.turn, Some(second));
    assert_eq!(start.trigger, CompactionTrigger::ThresholdReached);
    let CompactionResult::Completed(done) = &end.result else {
        panic!("压缩未提交，{:?}", end.result)
    };
    assert_eq!(done.kind, CompactionKind::Summary);
    assert!(
        done.after_tokens < done.before_tokens,
        "摘要未缩小窗口，{done:?}"
    );
    assert!(done.usage.total_tokens > 0);
    let sampled = events
        .iter()
        .filter_map(|event| {
            let Event::Sampler(sampling) = event else {
                return None;
            };
            let Ok(StreamEvent::Message(message)) = &sampling.envelope.outcome else {
                return None;
            };
            message.usage
        })
        .fold(Usage::default(), |total, usage| total + usage);
    assert_eq!(sampled + done.usage, state.total_usage);
    assert_eq!(state.compaction.compaction_count, 1);
    assert!(state.context.last_compaction_index().is_some());
    let answer = state.context.last().unwrap().text_content();
    assert!(answer.contains("7419"), "摘要后答案为 {answer}");
    println!(
        "第二轮前真实摘要，窗口 {} → {} tokens，压缩 {} tokens，合计 {} tokens，最终回复 {answer}",
        done.before_tokens,
        done.after_tokens,
        done.usage.total_tokens,
        state.total_usage.total_tokens
    );
}

#[tokio::test]
#[ignore = "真实模型达到输出上限并在下一次采样完成续写"]
#[allow(clippy::print_stdout)]
async fn live_loop_length() {
    let (result, state, events) = exercise(Scenario::Length).await;
    result.unwrap();
    verify_two_turns(&state, &events, Continuation::MaxTokens);
    let mut ends = events.iter().filter_map(|event| {
        let Event::TurnEnded(end) = event else {
            return None;
        };
        Some(end)
    });
    let first = ends.next().unwrap();
    let TurnOutcome::Finished(Some(StopReason::MaxTokens)) = first.outcome else {
        panic!("预期首轮在输出上限处截断，实际为 {:?}", first.outcome)
    };
    let answer = state.context.last().unwrap().text_content();
    assert!(answer.contains("7391"), "续写未完成，{answer}");
    println!(
        "首轮在 {} tokens 截断，下一轮续写得到校验码 7391",
        first.usage.unwrap().completion_tokens
    );
}

/// 真实采样器在序列化后拒绝过大的请求，单独一条新问题没有可压缩的历史。
#[tokio::test]
async fn overflow_without_history_does_not_replay_the_request() {
    let (result, state, events) = exercise(Scenario::Overflow).await;
    result.unwrap();
    assert_eq!(state.context.len(), 1);
    let [
        ..,
        Event::CompactionStarted(start),
        Event::CompactionEnded(end),
        Event::AgentLoopFinished(finished),
    ] = events.as_slice()
    else {
        panic!("溢出后应先尝试压缩，无可替换历史时结束")
    };
    assert_eq!(start.trigger, CompactionTrigger::ContextOverflow);
    let CompactionResult::Failed(_) = end.result else {
        panic!("不应生成摘要")
    };
    assert_eq!(finished.turn_count, 1);
    let LoopOutcome::Failed(failure) = &finished.outcome else {
        panic!("丢失原始溢出错误")
    };
    let TurnFailure::Model(error) = failure.as_ref() else {
        panic!("溢出不是流程错误")
    };
    assert_eq!(error.kind, CanonicalErrorKind::ContextLength);
    assert_eq!(state.compaction.compaction_count, 0);
}

#[tokio::test]
async fn only_a_soft_threshold_allows_sampling_after_compaction_failure() {
    for (scenario, turns) in [(Scenario::SoftFailure, 1), (Scenario::HardFailure, 0)] {
        let (result, state, events) = exercise(scenario).await;
        result.unwrap();
        let Some(Event::AgentLoopFinished(finished)) = events.last() else {
            panic!("循环未结束")
        };
        let LoopOutcome::Failed(failure) = &finished.outcome else {
            panic!("应报告窗口错误")
        };
        let TurnFailure::Model(model) = failure.as_ref() else {
            panic!("上下文容量受限应归入模型结果")
        };
        assert_eq!(model.kind, CanonicalErrorKind::ContextLength);
        assert_eq!(finished.turn_count, turns);
        let mut compressions = events.iter().filter_map(|event| {
            let Event::CompactionEnded(end) = event else {
                return None;
            };
            Some(&end.result)
        });
        let result = compressions.next();
        if scenario == Scenario::SoftFailure {
            let Some(CompactionResult::Skipped) = result else {
                panic!("已抑制的自动压缩应跳过")
            };
        } else {
            let Some(CompactionResult::Failed(_)) = result else {
                panic!("硬窗口没有可替换的历史")
            };
        }
        assert!(compressions.next().is_none());
        assert_eq!(state.compaction.compaction_count, 0);
        assert_eq!(
            state.context.len(),
            if scenario == Scenario::SoftFailure {
                3
            } else {
                1
            }
        );
        assert_eq!(
            state.context.last().unwrap().text_content(),
            "报告当前请求的执行状态"
        );
    }
}

/// 请求和摘要请求均超过一字节。真实策略降级截断后只允许重发一次，随后保留第二次失败。
#[tokio::test]
async fn overflow_retries_only_after_reducing_history() {
    let (result, state, events) = exercise(Scenario::RetryAfterOverflow).await;
    result.unwrap();
    let (compact, retry) = events
        .windows(3)
        .find_map(|window| {
            let [
                Event::CompactionEnded(end),
                Event::ModelRequestRetrying(retry),
                Event::TurnStarted(_),
            ] = window
            else {
                return None;
            };
            Some((end, retry))
        })
        .expect("压缩提交后才允许重发");
    let CompactionResult::Completed(done) = &compact.result else {
        panic!("应完成本地截断")
    };
    assert_eq!(done.kind, CompactionKind::Truncation);
    assert!(done.after_tokens < done.before_tokens);
    assert_eq!(retry.reason, RecoveryReason::ContextCompacted);
    assert_eq!((retry.attempt, retry.max_attempts), (1, 1));
    let Some(Event::AgentLoopFinished(end)) = events.last() else {
        panic!("循环未结束")
    };
    assert_eq!(end.turn_count, 2);
    let LoopOutcome::Failed(failure) = &end.outcome else {
        panic!("丢失重发后的失败")
    };
    let TurnFailure::Model(model) = failure.as_ref() else {
        panic!("应保留模型失败")
    };
    assert_eq!(model.kind, CanonicalErrorKind::ContextLength);
    assert_eq!(state.compaction.compaction_count, 1);
    assert_eq!(
        state.context.last().unwrap().text_content(),
        "报告当前请求的执行状态"
    );
}
