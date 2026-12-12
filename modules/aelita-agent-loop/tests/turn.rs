//! 从宿主侧驱动单轮。读取仓内真实工具调用记录，使用工作区的模型配置。
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use std::collections::{HashMap, HashSet};
use std::fs;
use std::num::NonZeroUsize;
use std::path::Path;
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use aelita_agent_loop::{LoopError, Turn, TurnEnd, TurnRequest, TurnResult, TurnTools, run_turn};
use aelita_events::{Event, TurnFailure, TurnInterruptReason, TurnOutcome, observation_channel};
use aelita_hooks::{HookDecision, NoopHook};
use aelita_permission::{
    Access, AnalyzerRegistry, InputAnalyzer, PermissionConfig, PermissionRule, PermissionSession,
    RuleAction, RuleLayer, TargetField, TargetMatcher, TargetPattern, ToolSelector,
};
use aelita_protocol_serialization::{InferenceConfig, ToolDefinition, ToolsConfig};
use aelita_sampler::{
    AuthScheme, CanonicalErrorKind, ContentBlock, CredentialSource, Endpoint, EndpointUrl,
    MaxAttempts, MaxRequestBytes, ProtocolDecodeContext, RateLimitMaxAttempts, RequestOptions,
    RetryPolicy, SamplerActor, SamplerActorConfig, SecretToken, StreamEvent, TransportError,
};
use aelita_tool_executor::{ExecutionConfig, Invocation, OutputLimits, ToolBinding, ToolSet};
use aelita_tools::{ToolDescriptor, ToolExposure, ToolMetadata, ToolSource};
use aelita_types::basic_types::{ToolChoice, ToolExecOutput, ToolSpec, ToolUse};
use aelita_types::context::{Context, ConversationItem, UserItem};
use aelita_types::id::{
    ChannelCapacity, HookName, MaxOutputTokens, ModelId, PromptId, RequestId, SessionId, Timestamp,
    TurnIndex,
};
use aelita_types::prompt::Prompt;
use aelita_types::protocol::{ApiProtocol, ReasoningEffort, StopReason, Usage};
use serde_json::json;
use tokio::sync::Notify;
use tokio::time::timeout;
use tokio_util::sync::CancellationToken;

#[derive(PartialEq, Eq)]
enum Case {
    Cancelled,
    MailClosed,
    RequestTooLarge,
    Execute,
    Deny,
    DenyThenExecute,
}

mod agent_loop;

fn endpoint(case: &Case) -> (Arc<Endpoint>, ModelId) {
    let root = Path::new(env!("CARGO_MANIFEST_DIR"));
    let (base, model, credential) = match case {
        Case::Execute | Case::Deny | Case::DenyThenExecute => {
            let env: HashMap<_, _> = dotenvy::from_path_iter(root.join("../../.env"))
                .unwrap()
                .collect::<Result<_, _>>()
                .unwrap();
            let base = env
                .get("AELITA_LIVE_BASE_URL")
                .unwrap()
                .trim_end_matches('/')
                .trim_end_matches("/v1")
                .to_owned();
            let token =
                SecretToken::try_new(env.get("AELITA_LIVE_API_KEY").unwrap().clone()).unwrap();
            (
                base,
                env.get("AELITA_LIVE_MODEL").unwrap().clone(),
                CredentialSource::Static(token),
            )
        }
        Case::Cancelled | Case::MailClosed | Case::RequestTooLarge => {
            // 三条本地路径均在 HTTP 之前结束，只从真实录制样本读取端点和模型名。
            let records: Vec<serde_json::Value> =
                serde_json::from_reader(
                    fs::File::open(root.join(
                        "../aelita-protocol/tests/fixtures/openai_chat_recorded_cassettes.json",
                    ))
                    .unwrap(),
                )
                .unwrap();
            let record = records.first().unwrap();
            let uri = record.get("uri").unwrap().as_str().unwrap();
            let model = record.pointer("/request/model").unwrap().as_str().unwrap();
            (
                uri.strip_suffix("/v1/chat/completions").unwrap().to_owned(),
                model.to_owned(),
                CredentialSource::None,
            )
        }
    };
    let mut endpoint = Endpoint::new(
        EndpointUrl::try_new(base).unwrap(),
        AuthScheme::Bearer,
        credential,
    );
    endpoint.force_http1 = true;
    let model = ModelId::try_new(Arc::from(model)).unwrap();

    (Arc::new(endpoint), model)
}

/// 在真实文件打开后留出取消窗口。下一次请求由宿主放行读取文件属性。
#[derive(Default)]
struct FileRead {
    opened: Notify,
    proceed: Notify,
}

fn file_tool(
    mixed: bool,
    pause: Option<Arc<FileRead>>,
) -> (Arc<ToolSet<()>>, ToolUse, AnalyzerRegistry) {
    let root = Path::new(env!("CARGO_MANIFEST_DIR"));
    // 只向模型提供记录中这一项工具和合法相对路径，工具实际读取本 crate 的源文件。
    let data = include_str!("../../aelita-tool-executor/tests/fixtures/qwen-tool-uses.jsonl");
    let call: ToolUse = serde_json::from_str(data.lines().next().unwrap()).unwrap();
    let path = call.input.as_value().get("path").unwrap().as_str().unwrap();
    let paths = if mixed {
        vec![path, "src/turn/mod.rs"]
    } else {
        vec![path]
    };
    let descriptor = ToolDescriptor::from_spec(
        ToolSpec {
            name: call.name.clone(),
            description: Some(Arc::from("读取指定 Rust 源文件的实际字节数")),
            parameters: json!({
                "type":"object", "properties":{"path":{"type":"string","enum":paths}},
                "required":["path"], "additionalProperties":false
            }),
        },
        ToolMetadata {
            source: ToolSource::Builtin,
            exposure: ToolExposure::Direct,
            aliases: Box::new([]),
            namespace: None,
            search_hint: None,
        },
    )
    .unwrap();
    let binding = ToolBinding::dynamic(descriptor, move |input| {
        let file = root.join(input.as_value().get("path").unwrap().as_str().unwrap());
        let pause = pause.clone();
        Ok(Invocation::concurrent(
            async move {
                let file = fs::File::open(file)?;
                let Some(pause) = pause else {
                    return Ok(file.metadata()?.len());
                };
                pause.opened.notify_one();
                pause.proceed.notified().await;
                Ok(file.metadata()?.len())
            },
            |bytes| Ok([ToolExecOutput::text(bytes.to_string(), None)]),
        ))
    })
    .unwrap();
    let library = ToolSet::build([binding]).unwrap();
    let mut analyzers = AnalyzerRegistry::default();
    analyzers.register(
        ToolSource::Builtin,
        call.name.clone(),
        Arc::new(InputAnalyzer {
            access: Access::ReadOnly,
            fields: Box::new([TargetField {
                kind: Arc::from("path"),
                pointer: Arc::from("/path"),
            }]),
        }),
    );

    (library, call, analyzers)
}

fn timestamp() -> Timestamp {
    Timestamp::new(
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_millis()
            .try_into()
            .unwrap(),
    )
}

fn execution(library: &Arc<ToolSet<()>>, cancellation: CancellationToken) -> ExecutionConfig<()> {
    ExecutionConfig {
        tools: Arc::clone(library),
        exclusive: (),
        max_concurrency: NonZeroUsize::MIN,
        queue_capacity: NonZeroUsize::MIN,
        timeout: Some(Duration::from_secs(5)),
        cancellation,
        output: OutputLimits {
            max_bytes: NonZeroUsize::new(1024).unwrap(),
            max_blocks: NonZeroUsize::MIN,
            spill_directory: None,
        },
    }
}

async fn run(case: Case) -> (Result<TurnResult, LoopError>, Context, Vec<Event>) {
    let mixed = case == Case::DenyThenExecute;
    let (endpoint, model) = endpoint(&case);
    let (library, call, analyzers) = file_tool(mixed, None);
    let path = call.input.as_value().get("path").unwrap().as_str().unwrap();
    let definitions: Vec<_> = library
        .registry()
        .direct()
        .map(|tool| ToolDefinition::from_spec(tool.spec()))
        .collect();
    let choice = ToolChoice::Required;
    let inference = InferenceConfig::new(&model, MaxOutputTokens::try_new(1024).unwrap())
        .with_tools(
            ToolsConfig::try_new(Some(&definitions), &[], Some(&choice), Some(mixed)).unwrap(),
        );
    let mut options = RequestOptions::for_protocol(ProtocolDecodeContext::new(
        ApiProtocol::OpenAiChatCompletions,
        model.clone(),
        ReasoningEffort::None,
    ));
    // 单次验证只允许一次传输尝试，原始故障直接交给本轮。
    options.retry_policy = Some(RetryPolicy {
        max_attempts: MaxAttempts::try_new(1).unwrap(),
        rate_limit_max_attempts: RateLimitMaxAttempts::try_new(1).unwrap(),
        rebuild_http1_on_first_transport_retry: false,
    });
    let mut config = PermissionConfig::default();
    let mut rules = Vec::new();
    let cancel = CancellationToken::new();
    let (sampler, actor) = SamplerActor::spawn(SamplerActorConfig::default());
    match case {
        Case::Cancelled => cancel.cancel(),
        Case::MailClosed => {
            // 在提交前等待真实 Actor 完全退出。
            sampler.shutdown().await.unwrap();
        }
        Case::RequestTooLarge => {
            options.max_request_bytes = Some(MaxRequestBytes::try_new(1).unwrap())
        }
        Case::Deny => {
            config.disallowed_tools.insert(call.name.clone());
        }
        Case::DenyThenExecute => {
            // 同一批只拒绝第一个路径，第二条调用仍使用原序号 1。
            rules.push(PermissionRule {
                layer: RuleLayer::Project,
                action: RuleAction::Deny,
                tool: ToolSelector::Exact(call.name.clone()),
                target: Some(TargetMatcher {
                    kind: Some(Arc::from("path")),
                    pattern: TargetPattern::Exact(Arc::from(path)),
                }),
                reason: None,
            });
        }
        Case::Execute => {
            // 保持只读工具的正常授权路径。
        }
    }
    let mut permission = PermissionSession::try_new(config, rules, analyzers, None).unwrap();
    let now = timestamp();
    let input = if mixed {
        format!(
            "请在同一条回复中按顺序调用两次 {}，先查询 {path}，再查询 src/turn/mod.rs 的实际字节数。两个文件各调用一次。",
            call.name
        )
    } else {
        format!("请调用 {} 查询 {path} 的实际字节数。", call.name)
    };
    let prompt = Prompt::user_text(PromptId::now_v7(), now, input);
    let mut context =
        Context::from_conversations(vec![ConversationItem::User(UserItem::from_prompt(prompt))]);
    let mut hook = NoopHook {
        name: HookName::try_new(Arc::from(env!("CARGO_PKG_NAME"))).unwrap(),
    };
    let (tx, mut rx) = observation_channel(ChannelCapacity::try_new(1).unwrap());
    let mut keys = HashSet::new();
    let mut total_usage = Usage::default();
    let turn = Turn {
        session_id: SessionId::now_v7(),
        index: TurnIndex::new(1),
        request_id: RequestId::now_v7(),
        started_at: now,
        total_usage: &mut total_usage,
        compaction_usage: None,
        context_compacted: false,
        context: &mut context,
        next_prompt_id: PromptId::now_v7,
        injection_keys: &mut keys,
        hooks: &mut hook,
        observation: &tx,
        cancel: &cancel,
    };
    let request = TurnRequest {
        inference: &inference,
        endpoint,
        path: "/v1/chat/completions".into(),
        headers: Vec::new(),
        options,
        channel_capacity: ChannelCapacity::try_new(1).unwrap(),
    };
    let tools = TurnTools {
        execution: execution(&library, cancel.child_token()),
        permission: &mut permission,
        approvals: None,
        reviewer: None,
    };

    // 宿主独立消费有界事件通道。采样器的启动、关闭及回收均留在调用方。
    let reader = tokio::spawn(async move {
        let mut events = Vec::new();
        while let Some(event) = rx.recv().await {
            events.push(event);
        }
        events
    });
    let actor = match case {
        Case::MailClosed => {
            actor.await.unwrap();
            None
        }
        Case::Cancelled
        | Case::RequestTooLarge
        | Case::Deny
        | Case::Execute
        | Case::DenyThenExecute => Some(actor),
    };
    let result = timeout(
        Duration::from_secs(90),
        run_turn(&sampler, turn, request, tools),
    )
    .await
    .unwrap();
    match actor {
        Some(actor) => {
            sampler.shutdown().await.unwrap();
            actor.await.unwrap();
        }
        None => assert!(sampler.is_closed()),
    }
    drop(tx);
    (result, context, reader.await.unwrap())
}

#[tokio::test]
async fn cancellation_model_failure_and_closed_mail_are_distinct() {
    let (cancelled, context, events) = run(Case::Cancelled).await;
    let TurnEnd::Interrupted(TurnInterruptReason::Cancelled) = cancelled.unwrap().end else {
        panic!("未返回取消")
    };
    assert_eq!(context.len(), 1);
    assert_eq!(events.len(), 2);

    let (failed, context, events) = run(Case::RequestTooLarge).await;
    let failed = failed.unwrap();
    let TurnEnd::ModelFailed(error, _) = failed.end else {
        panic!("未返回请求失败")
    };
    assert_eq!(error.kind, CanonicalErrorKind::ContextLength);
    assert_eq!(context.len(), 1);
    let Some(Event::TurnEnded(end)) = events.last() else {
        panic!("缺少轮次终态")
    };
    let received = events
        .iter()
        .find_map(|event| {
            let Event::Sampler(sampling) = event else {
                return None;
            };
            let Err(failure) = &sampling.envelope.outcome else {
                return None;
            };
            Some(failure.received_usage)
        })
        .expect("缺少采样失败事件");
    assert_eq!(failed.usage, received);
    assert_eq!(end.usage, received);
    let TurnOutcome::Failed(failure) = &end.outcome else {
        panic!("错误的轮次终态")
    };
    let TurnFailure::Model(_) = failure.as_ref() else {
        panic!("模型失败归类错误")
    };

    let (closed, context, events) = run(Case::MailClosed).await;
    let Err(LoopError::Sampler(TransportError::ActorClosed)) = closed else {
        panic!("未报告邮箱关闭")
    };
    assert_eq!(context.len(), 1);
    let Some(Event::TurnEnded(end)) = events.last() else {
        panic!("缺少轮次终态")
    };
    let TurnOutcome::Failed(failure) = &end.outcome else {
        panic!("错误的轮次终态")
    };
    let TurnFailure::Internal(_) = failure.as_ref() else {
        panic!("流程失败归类错误")
    };
}

#[tokio::test]
#[ignore = "通过工作区配置发起真实模型请求"]
async fn live_tool_and_denial_commit_once() {
    for (case, denied) in [(Case::Execute, false), (Case::Deny, true)] {
        let (result, context, events) = run(case).await;
        let result = result.unwrap();
        assert_eq!(result.hook, HookDecision::Proceed);
        let TurnEnd::Finished(response) = result.end else {
            panic!("采样未完成，{:?}", result.end)
        };
        assert_eq!(response.stop_reason, Some(StopReason::ToolUse));
        assert_eq!(response.assistant_range, 1..2);
        assert_eq!(response.tool_count, 1);
        let [
            ConversationItem::User(_),
            ConversationItem::Assistant(assistant),
            ConversationItem::ToolResult(output),
        ] = context.conversations()
        else {
            panic!("调用和结果没有按顺序配对")
        };
        assert_eq!(
            assistant.tool_uses().next().unwrap().id,
            output.tool_call_id
        );
        assert_eq!(output.is_error, denied);
        if !denied {
            let source = Path::new(env!("CARGO_MANIFEST_DIR")).join("src/lib.rs");
            assert_eq!(
                output.text_content(),
                fs::metadata(source).unwrap().len().to_string()
            );
        }
        let [
            Event::TurnStarted(_),
            Event::ModelRequestStarted(request),
            middle @ ..,
            Event::AssistantCommitted(id),
            Event::ToolResultCommitted(committed),
            Event::TurnEnded(end),
        ] = events.as_slice()
        else {
            panic!("采样与提交事件顺序错误")
        };
        assert_eq!(request.request_id, *id);
        assert_eq!(committed.position.request_id, *id);
        assert_eq!(committed.replacement.is_some(), denied);
        // 完整块触发准入，终态只确认本次消息。每个执行阶段只投递一次。
        let block = middle
            .iter()
            .position(|event| {
                let Event::Sampler(sampling) = event else {
                    return false;
                };
                let Ok(StreamEvent::ContentBlock(block)) = &sampling.envelope.outcome else {
                    return false;
                };
                let ContentBlock::ToolUse(tool) = &block.block else {
                    return false;
                };
                tool.id == output.tool_call_id
            })
            .unwrap();
        let prepared = middle
            .iter()
            .position(|event| {
                let Event::ToolCallPrepared(call) = event else {
                    return false;
                };
                call.position == committed.position
            })
            .unwrap();
        let permission = middle
            .iter()
            .position(|event| {
                let Event::ToolPermissionDecided(decision) = event else {
                    return false;
                };
                decision.position == committed.position
            })
            .unwrap();
        let (message, message_usage) = middle
            .iter()
            .enumerate()
            .find_map(|(index, event)| {
                let Event::Sampler(sampling) = event else {
                    return None;
                };
                let Ok(StreamEvent::Message(reply)) = &sampling.envelope.outcome else {
                    return None;
                };
                Some((index, reply.usage))
            })
            .unwrap();
        let ended = middle
            .iter()
            .position(|event| {
                let Event::Sampler(sampling) = event else {
                    return false;
                };
                let Ok(StreamEvent::StreamEnded(_)) = &sampling.envelope.outcome else {
                    return false;
                };
                true
            })
            .unwrap();
        assert!(
            block < prepared && prepared < permission && permission < message && message < ended
        );
        let completed = middle.iter().filter_map(|event| {
            let Event::ToolCallCompleted(done) = event else {
                return None;
            };
            Some(&done.position)
        });
        assert!(completed.eq((!denied).then_some(&committed.position)));
        let starts = middle.iter().filter_map(|event| {
            let Event::ToolCallStarted(position) = event else {
                return None;
            };
            Some(position)
        });
        assert!(starts.eq((!denied).then_some(&committed.position)));
        assert_eq!(result.usage, message_usage);
        assert_eq!(end.usage, message_usage);
    }
}

#[tokio::test]
#[ignore = "真实模型在一轮内依次请求两个文件，第一条被权限规则拒绝"]
#[allow(clippy::print_stdout)]
async fn live_denied_call_preserves_next_order() {
    let (result, context, events) = run(Case::DenyThenExecute).await;
    let result = result.unwrap();
    let TurnEnd::Finished(response) = result.end else {
        panic!("混合工具批次未正常结束")
    };
    assert_eq!(response.assistant_range, 1..2);
    assert_eq!(response.tool_count, 2);
    let [
        ConversationItem::User(_),
        ConversationItem::Assistant(assistant),
        ConversationItem::ToolResult(denied),
        ConversationItem::ToolResult(executed),
    ] = context.conversations()
    else {
        panic!("混合工具批次的历史顺序错误")
    };
    assert!(
        assistant
            .tool_uses()
            .map(|tool| &tool.id)
            .eq([&denied.tool_call_id, &executed.tool_call_id])
    );
    assert!(denied.is_error);
    assert!(!executed.is_error);
    let file = Path::new(env!("CARGO_MANIFEST_DIR")).join("src/turn/mod.rs");
    let bytes = fs::metadata(file).unwrap().len();
    assert_eq!(executed.text_content(), bytes.to_string());

    // 观测端只收到第二条调用的开始和结束，两条写回仍按模型调用顺序排列。
    let mut stages = events.iter().filter(|event| {
        let (Event::ToolCallStarted(_)
        | Event::ToolCallCompleted(_)
        | Event::ToolResultCommitted(_)) = event
        else {
            return false;
        };
        true
    });
    let Some(Event::ToolCallStarted(started)) = stages.next() else {
        panic!("缺少工具开始事件")
    };
    let Some(Event::ToolCallCompleted(done)) = stages.next() else {
        panic!("缺少工具完成事件")
    };
    let Some(Event::ToolResultCommitted(first)) = stages.next() else {
        panic!("拒绝项未写回")
    };
    let Some(Event::ToolResultCommitted(second)) = stages.next() else {
        panic!("执行项未写回")
    };
    assert!(stages.next().is_none());
    assert_eq!(first.position.order, 0);
    assert_eq!(first.replacement.as_ref(), Some(denied));
    assert_eq!(second.position.order, 1);
    assert_eq!(started, &second.position);
    assert_eq!(done.position, second.position);
    assert_eq!(&done.result, executed);
    assert!(second.replacement.is_none());

    // 只打印本次请求的模型和工具结果，供宿主核对实际写回顺序。
    let [
        Event::TurnStarted(_),
        Event::ModelRequestStarted(request),
        ..,
    ] = events.as_slice()
    else {
        panic!("缺少模型请求事件")
    };
    println!(
        "模型 {}，{:?}，请求 {}",
        request.model_id, request.mode, request.request_id
    );
    for (tool, (commit, output)) in assistant
        .tool_uses()
        .zip([(first, denied), (second, executed)])
    {
        println!(
            "order={}  {}({})  is_error={}  {}",
            commit.position.order,
            tool.name,
            tool.input.as_value().get("path").unwrap(),
            output.is_error,
            output.text_content()
        );
    }
    println!("实际启动序号 {}，磁盘核对 {bytes} 字节", started.order);
    println!(
        "助手消息范围 {:?}，写回 {} 条工具结果，终止原因 {:?}，用量 {:?}",
        response.assistant_range, response.tool_count, response.stop_reason, result.usage
    );
}
