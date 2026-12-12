//! `aelita-hooks` 契约集成测试：全部复用仓内真实录制夹具，验证统一 `Hook` 全生命周期、
//! 只读 `&Context` 前缀保护、1:1 工具配对干预、无锁顺序组合与禁止 Hook 控制续跑约束。

#![deny(clippy::indexing_slicing)]

use std::cell::Cell;
use std::error::Error as StdError;
use std::fs;
use std::future;
use std::io::{Error as IoError, ErrorKind};
use std::path::Path;
use std::sync::Arc;

use aelita_hooks::{
    AfterCompactParams, BeforeCompactAction, BeforeCompactParams, BoxFuture, ChangeDecision,
    ConfigChangeEntry, ConfigChangeParams, ConfigChangeSource, ContextHookAction, ContextInjection,
    Hook, HookDecision, HookList, LoopEndParams, LoopStartParams, ModeChangeParams, NoopHook,
    PostToolAction, PostToolParams, PreToolAction, PreToolParams, PromptSubmitAction,
    PromptSubmitParams, SessionCloseReason, SessionEndParams, SessionStartParams,
    SessionStartSource, ToolDeniedParams, ToolsUpdateParams, TurnEndParams, TurnErrorParams,
    TurnStartParams,
};
use aelita_types::basic_types::{
    ContentBlock, ToolDenialSource, ToolExecOutput, ToolInput, ToolUse,
};
use aelita_types::context::{
    AssistantItem, Context, ConversationItem, InputSource, SyntheticReason, ToolResultItem,
    UserItem,
};
use aelita_types::id::{
    CompactionSummaryText, DurationMs, HookName, InjectionTag, ModeName, ModelId, PromptId,
    ResponseId, SessionId, Timestamp, TokenCount, ToolCallId, ToolName, TurnIndex,
};
use aelita_types::prompt::{Delivery, Prompt, PromptContent};
use aelita_types::protocol::{ApiProtocol, ReasoningEffort, StopReason, Usage};
use serde::Deserialize;
use serde_json::Value;
use thiserror::Error;
use tokio::task::yield_now;

type TestResult = Result<(), Box<dyn StdError>>;

const CASSETTE_REL_PATH: &str =
    "../aelita-protocol/tests/fixtures/openai_chat_recorded_cassettes.json";

#[derive(Deserialize)]
struct RecordedCassette {
    name: String,
    request: Option<RecordedRequest>,
    response: Option<RecordedResponse>,
}

#[derive(Deserialize)]
struct RecordedRequest {
    messages: Vec<RecordedMessage>,
}

#[derive(Deserialize)]
struct RecordedMessage {
    role: String,
    content: Option<RecordedMessageContent>,
    tool_call_id: Option<String>,
}

#[derive(Deserialize)]
#[serde(untagged)]
enum RecordedMessageContent {
    Text(String),
    Parts(Vec<RecordedContentPart>),
}

#[derive(Deserialize)]
struct RecordedContentPart {
    text: Option<String>,
}

#[derive(Deserialize)]
#[serde(untagged)]
enum RecordedResponse {
    Completion(RecordedCompletionResponse),
    ApiError(RecordedApiErrorEnvelope),
}

#[derive(Deserialize)]
struct RecordedCompletionResponse {
    created: i64,
    model: String,
    choices: Vec<RecordedChoice>,
    usage: RecordedUsage,
}

#[derive(Deserialize)]
struct RecordedApiErrorEnvelope {
    error: RecordedApiErrorBody,
}

#[derive(Debug, Deserialize, Error)]
#[error("recorded provider error ({error_type}): {message}")]
struct RecordedApiErrorBody {
    message: String,
    #[serde(rename = "type")]
    error_type: String,
}

#[derive(Deserialize)]
struct RecordedChoice {
    message: RecordedAssistantMessage,
    finish_reason: Option<String>,
}

#[derive(Deserialize)]
struct RecordedAssistantMessage {
    tool_calls: Option<Vec<RecordedToolCall>>,
}

#[derive(Deserialize)]
struct RecordedToolCall {
    id: String,
    function: RecordedFunctionCall,
}

#[derive(Deserialize)]
struct RecordedFunctionCall {
    name: String,
    arguments: String,
}

#[derive(Deserialize)]
struct RecordedUsage {
    prompt_tokens: u64,
    completion_tokens: u64,
    total_tokens: u64,
    completion_tokens_details: Option<RecordedCompletionDetails>,
}

#[derive(Deserialize)]
struct RecordedCompletionDetails {
    reasoning_tokens: Option<u64>,
}

fn load_cassettes() -> Result<Vec<RecordedCassette>, Box<dyn StdError>> {
    let path = Path::new(env!("CARGO_MANIFEST_DIR")).join(CASSETTE_REL_PATH);
    let raw = fs::read_to_string(path)?;
    let cassettes = serde_json::from_str::<Vec<RecordedCassette>>(&raw)?;
    Ok(cassettes)
}

fn find_cassette<'a>(
    cassettes: &'a [RecordedCassette],
    name: &str,
) -> Result<&'a RecordedCassette, Box<dyn StdError>> {
    match cassettes.iter().find(|entry| entry.name == name) {
        Some(entry) => Ok(entry),
        None => Err(format!("missing recorded cassette: {name}").into()),
    }
}

fn to_usage(recorded: &RecordedUsage) -> Usage {
    let reasoning_tokens = match &recorded.completion_tokens_details {
        Some(RecordedCompletionDetails {
            reasoning_tokens: Some(tokens),
        }) => *tokens,
        Some(RecordedCompletionDetails {
            reasoning_tokens: None,
        })
        | None => {
            // 部分录制样本未提供 reasoning_tokens 字段，按 0 统计。
            0
        }
    };
    Usage {
        prompt_tokens: recorded.prompt_tokens,
        completion_tokens: recorded.completion_tokens,
        total_tokens: recorded.total_tokens,
        reasoning_tokens,
        cached_prompt_tokens: 0,
        cache_creation_prompt_tokens: 0,
        server_tool_calls: 0,
    }
}

fn extract_completion_response(
    cassette: &RecordedCassette,
) -> Result<&RecordedCompletionResponse, Box<dyn StdError>> {
    match cassette.response.as_ref() {
        Some(RecordedResponse::Completion(resp)) => Ok(resp),
        Some(RecordedResponse::ApiError(err)) => Err(format!(
            "cassette {} returned api error: {}",
            cassette.name, err.error
        )
        .into()),
        None => Err(format!("cassette {} has no unary response", cassette.name).into()),
    }
}

fn extract_api_error(
    cassette: &RecordedCassette,
) -> Result<&RecordedApiErrorBody, Box<dyn StdError>> {
    match cassette.response.as_ref() {
        Some(RecordedResponse::ApiError(envelope)) => Ok(&envelope.error),
        Some(RecordedResponse::Completion(_)) => Err(format!(
            "cassette {} returned completion instead of error",
            cassette.name
        )
        .into()),
        None => Err(format!("cassette {} has no unary response", cassette.name).into()),
    }
}

fn parse_tool_use(call: &RecordedToolCall) -> Result<ToolUse, Box<dyn StdError>> {
    let id = ToolCallId::try_new(Arc::from(call.id.as_str()))?;
    let name = ToolName::try_new(Arc::from(call.function.name.as_str()))?;
    let parsed_json = serde_json::from_str::<Value>(&call.function.arguments)?;
    let input = ToolInput::new(parsed_json);
    Ok(ToolUse::new(id, name, input).with_raw_arguments(call.function.arguments.as_str()))
}

fn extract_first_tool_use(cassette: &RecordedCassette) -> Result<ToolUse, Box<dyn StdError>> {
    let response = extract_completion_response(cassette)?;
    let choice = match response.choices.first() {
        Some(c) => c,
        None => return Err(format!("cassette {} has no choice", cassette.name).into()),
    };
    let calls = match choice.message.tool_calls.as_ref() {
        Some(list) => list,
        None => return Err(format!("cassette {} has no tool_calls", cassette.name).into()),
    };
    let first = match calls.first() {
        Some(call) => call,
        None => return Err(format!("cassette {} has empty tool_calls", cassette.name).into()),
    };
    parse_tool_use(first)
}

fn first_message_text(content: &RecordedMessageContent) -> Option<&str> {
    match content {
        RecordedMessageContent::Text(text) => Some(text.as_str()),
        RecordedMessageContent::Parts(parts) => parts.iter().find_map(|part| part.text.as_deref()),
    }
}

fn extract_user_prompt_text(cassette: &RecordedCassette) -> Result<&str, Box<dyn StdError>> {
    let request = match cassette.request.as_ref() {
        Some(req) => req,
        None => return Err(format!("cassette {} has no request", cassette.name).into()),
    };
    for msg in &request.messages {
        if msg.role == "user" {
            match msg.content.as_ref().and_then(first_message_text) {
                Some(text) => return Ok(text),
                None => {
                    // 跳过无文本内容的非标准 user 消息。
                }
            }
        }
    }
    Err(format!("cassette {} has no user text message", cassette.name).into())
}

fn extract_tool_message(
    cassette: &RecordedCassette,
) -> Result<(ToolCallId, &str), Box<dyn StdError>> {
    let request = match cassette.request.as_ref() {
        Some(req) => req,
        None => return Err(format!("cassette {} has no request", cassette.name).into()),
    };
    for msg in &request.messages {
        if msg.role == "tool" {
            let call_id = match msg.tool_call_id.as_deref() {
                Some(raw) => ToolCallId::try_new(Arc::from(raw))?,
                None => return Err("tool message missing tool_call_id".into()),
            };
            let content = match msg.content.as_ref().and_then(first_message_text) {
                Some(text) => text,
                None => return Err("tool message missing content".into()),
            };
            return Ok((call_id, content));
        }
    }
    Err(format!("cassette {} has no tool message", cassette.name).into())
}

fn map_stop_reason(raw: Option<&str>) -> Option<StopReason> {
    match raw {
        Some("stop") => Some(StopReason::EndTurn),
        Some("tool_calls") => Some(StopReason::ToolUse),
        Some("length") => Some(StopReason::MaxTokens),
        Some("content_filter") => Some(StopReason::ContentFilter),
        Some(_) | None => None,
    }
}

fn apply_append_only_injections(
    context: &mut Context,
    created_at: Timestamp,
    injections: Vec<ContextInjection>,
) {
    for inj in injections {
        let prompt = Prompt::system_injection(
            PromptId::now_v7(),
            created_at,
            Delivery::Steering,
            inj.content,
        );
        context.push(ConversationItem::User(UserItem::synthetic(
            prompt,
            inj.reason,
            InputSource::Engine,
        )));
    }
}

/// 验证 `NoopHook` 覆盖统一 `Hook` 全量 16 个拦截点且零干预透传、不改写上下文。
#[tokio::test]
async fn noop_hook_passes_through_full_session_and_loop_lifecycle() -> TestResult {
    let cassettes = load_cassettes()?;
    let turn0 = find_cassette(&cassettes, "allowed_tools_turn0")?;
    let turn1 = find_cassette(&cassettes, "allowed_tools_turn1_assistant_null_content")?;
    let rejected = find_cassette(&cassettes, "service_tier_ultrafast_rejected_400")?;

    let turn0_resp = extract_completion_response(turn0)?;
    let api_err = extract_api_error(rejected)?;
    let user_text = extract_user_prompt_text(turn0)?;
    let tool_use = extract_first_tool_use(turn0)?;
    let (tool_call_id, tool_output_text) = extract_tool_message(turn1)?;
    let turn0_usage = to_usage(&turn0_resp.usage);
    let stop_reason = match turn0_resp.choices.first() {
        Some(choice) => map_stop_reason(choice.finish_reason.as_deref()),
        None => None,
    };

    let session_id = SessionId::now_v7();
    let mode_exec = ModeName::try_new(Arc::from("exec"))?;
    let mode_plan = ModeName::try_new(Arc::from("plan"))?;
    let model_id = ModelId::try_new(Arc::from(turn0_resp.model.as_str()))?;
    let turn = TurnIndex::new(1);
    let created_at = Timestamp::new(turn0_resp.created);
    let prompt = Prompt::user_text(PromptId::now_v7(), created_at, user_text);

    let mut context = Context::new();
    let initial_epoch = context.append_epoch();

    let noop_name = HookName::try_new(Arc::from("noop"))?;
    let mut hook = NoopHook {
        name: noop_name.clone(),
    };
    assert_eq!(hook.name(), &noop_name);

    assert_eq!(
        hook.on_session_start(SessionStartParams {
            session_id,
            source: SessionStartSource::Create,
            mode: &mode_exec,
            model_id: &model_id,
            protocol: ApiProtocol::OpenAiChatCompletions,
            context: &context,
        })
        .await,
        ContextHookAction::Proceed
    );
    assert_eq!(
        hook.on_mode_change(ModeChangeParams {
            session_id,
            previous_mode: &mode_exec,
            next_mode: &mode_plan,
            reason: Some("user switched mode"),
            context: &context,
        })
        .await,
        ChangeDecision::Allow
    );
    let cfg_changes = [ConfigChangeEntry {
        key: "model_id",
        previous: Some(model_id.as_str()),
        current: Some(model_id.as_str()),
    }];
    assert_eq!(
        hook.on_config_change(ConfigChangeParams {
            session_id,
            turn: None,
            source: ConfigChangeSource::Runtime,
            changes: &cfg_changes,
        })
        .await,
        ChangeDecision::Allow
    );
    let activated_tools = [tool_use.name.clone()];
    assert_eq!(
        hook.on_tools_update(ToolsUpdateParams {
            session_id,
            turn: None,
            revision: 1,
            activated: &activated_tools,
            deactivated: &[],
        })
        .await,
        ChangeDecision::Allow
    );

    assert_eq!(
        hook.on_prompt_submit(PromptSubmitParams {
            session_id,
            turn: Some(turn),
            prompt: &prompt,
            context: &context,
        })
        .await,
        PromptSubmitAction::Proceed
    );
    context.push(ConversationItem::User(UserItem::from_prompt(prompt)));

    assert_eq!(
        hook.on_loop_start(LoopStartParams {
            session_id,
            start_turn: turn,
            model_id: &model_id,
            protocol: ApiProtocol::OpenAiChatCompletions,
            context: &context,
        })
        .await,
        ContextHookAction::Proceed
    );
    assert_eq!(
        hook.on_turn_start(TurnStartParams {
            session_id,
            turn,
            model_id: &model_id,
            protocol: ApiProtocol::OpenAiChatCompletions,
            context: &context,
        })
        .await,
        ContextHookAction::Proceed
    );

    let tokens_before = TokenCount::new(u32::try_from(turn0_usage.prompt_tokens)?);
    let tokens_after = TokenCount::new(u32::try_from(turn0_usage.completion_tokens)?);
    assert_eq!(
        hook.before_compact(BeforeCompactParams {
            session_id,
            turn: Some(turn),
            tokens_before,
            custom_instructions: None,
            context: &context,
        })
        .await,
        BeforeCompactAction::Proceed
    );
    assert_eq!(
        hook.after_compact(AfterCompactParams {
            session_id,
            turn: Some(turn),
            tokens_before,
            tokens_after,
            compacted_items: 1,
            summary: None,
            context: &context,
        })
        .await,
        ContextHookAction::Proceed
    );

    assert_eq!(
        hook.on_pre_tool_use(PreToolParams {
            session_id,
            turn,
            tool_call_id: &tool_use.id,
            tool_name: &tool_use.name,
            input: &tool_use.input,
            raw_arguments: tool_use.raw_arguments.as_deref(),
            context: &context,
        })
        .await,
        PreToolAction::Proceed
    );
    let tool_output = [ToolExecOutput::text(tool_output_text, None)];
    assert_eq!(
        hook.on_post_tool_use(PostToolParams {
            session_id,
            turn,
            tool_call_id: &tool_call_id,
            tool_name: &tool_use.name,
            input: &tool_use.input,
            output: &tool_output,
            is_error: false,
            duration_ms: DurationMs::new(12),
            context: &context,
        })
        .await,
        PostToolAction::Proceed
    );
    hook.on_tool_denied(ToolDeniedParams {
        session_id,
        turn,
        tool_call_id: &tool_use.id,
        tool_name: &tool_use.name,
        input: &tool_use.input,
        source: ToolDenialSource::PermissionCheck,
        reason: None,
    })
    .await;

    assert_eq!(
        hook.on_turn_error(TurnErrorParams {
            session_id,
            turn,
            error: api_err,
            partial_usage: Some(turn0_usage),
            duration_ms: DurationMs::new(25),
            context: &context,
        })
        .await,
        HookDecision::Proceed
    );
    assert_eq!(
        hook.on_turn_end(TurnEndParams {
            session_id,
            turn,
            turn_usage: turn0_usage,
            total_usage: turn0_usage,
            has_tool_use: true,
            context_compacted: false,
            stop_reason,
            duration_ms: DurationMs::new(50),
            context: &context,
        })
        .await,
        HookDecision::Proceed
    );
    hook.on_loop_end(LoopEndParams {
        session_id,
        turn_count: 1,
        total_usage: turn0_usage,
        context_compacted: false,
        duration_ms: DurationMs::new(50),
        error: None,
        context: &context,
    })
    .await;

    hook.on_session_end(SessionEndParams {
        session_id,
        reason: SessionCloseReason::Completed,
        message: None,
        total_usage: turn0_usage,
        context: &context,
    })
    .await;

    assert_eq!(context.append_epoch(), initial_epoch);
    assert_eq!(context.len(), 1);
    Ok(())
}

/// `!Sync` 单所有权插件：统一实现 `Hook`，零锁贯通会话启停、模式/配置/工具准入、
/// 提示词过滤、压缩与回合持久化守卫以及会话关闭清理。
struct WorkspaceLifecycleHook {
    name: HookName,
    budget_tokens: u64,
    spent_tokens: Cell<u64>,
    prefix_tag: InjectionTag,
    forbidden_mode: ModeName,
    forbidden_tool: ToolName,
    fail_next_compact_persist: bool,
    started_source: Option<SessionStartSource>,
    closed_reason: Option<SessionCloseReason>,
    persisted_lengths: Vec<usize>,
    saw_recorded_invalid_request: bool,
    saw_missing_file_error: bool,
    ended_turn_count: Option<u32>,
}

impl WorkspaceLifecycleHook {
    fn new(
        name: HookName,
        budget_tokens: u64,
        prefix_tag: InjectionTag,
        forbidden_mode: ModeName,
        forbidden_tool: ToolName,
    ) -> Self {
        Self {
            name,
            budget_tokens,
            spent_tokens: Cell::new(0),
            prefix_tag,
            forbidden_mode,
            forbidden_tool,
            fail_next_compact_persist: false,
            started_source: None,
            closed_reason: None,
            persisted_lengths: Vec::new(),
            saw_recorded_invalid_request: false,
            saw_missing_file_error: false,
            ended_turn_count: None,
        }
    }
}

impl Hook for WorkspaceLifecycleHook {
    fn name(&self) -> &HookName {
        &self.name
    }

    fn on_session_start<'a>(
        &'a mut self,
        params: SessionStartParams<'a>,
    ) -> BoxFuture<'a, ContextHookAction> {
        self.started_source = Some(params.source);
        let inj = ContextInjection {
            content: vec![PromptContent::text(format!(
                "session={} mode={} model={}",
                params.session_id, params.mode, params.model_id
            ))],
            reason: SyntheticReason::SessionPrefix,
            tag: Some(self.prefix_tag.clone()),
            dedup_key: Some("session-start-prefix".to_owned()),
        };
        Box::pin(future::ready(ContextHookAction::Inject(vec![inj])))
    }

    fn on_session_end<'a>(&'a mut self, params: SessionEndParams<'a>) -> BoxFuture<'a, ()> {
        self.closed_reason = Some(params.reason);
        Box::pin(future::ready(()))
    }

    fn on_mode_change<'a>(
        &'a mut self,
        params: ModeChangeParams<'a>,
    ) -> BoxFuture<'a, ChangeDecision> {
        if *params.next_mode == self.forbidden_mode {
            return Box::pin(future::ready(ChangeDecision::Reject(format!(
                "mode `{}` is disabled by workspace policy",
                params.next_mode
            ))));
        }
        Box::pin(future::ready(ChangeDecision::Allow))
    }

    fn on_config_change<'a>(
        &'a mut self,
        params: ConfigChangeParams<'a>,
    ) -> BoxFuture<'a, ChangeDecision> {
        for entry in params.changes {
            if entry.key == "temperature" && params.source == ConfigChangeSource::User {
                return Box::pin(future::ready(ChangeDecision::Reject(
                    "temperature override locked in this workspace".to_owned(),
                )));
            }
        }
        Box::pin(future::ready(ChangeDecision::Allow))
    }

    fn on_tools_update<'a>(
        &'a mut self,
        params: ToolsUpdateParams<'a>,
    ) -> BoxFuture<'a, ChangeDecision> {
        if params.activated.contains(&self.forbidden_tool) {
            return Box::pin(future::ready(ChangeDecision::Reject(format!(
                "tool `{}` cannot be activated",
                self.forbidden_tool
            ))));
        }
        Box::pin(future::ready(ChangeDecision::Allow))
    }

    fn on_prompt_submit<'a>(
        &'a mut self,
        params: PromptSubmitParams<'a>,
    ) -> BoxFuture<'a, PromptSubmitAction> {
        let text = params.prompt.text_content();
        if text.trim().is_empty() {
            return Box::pin(future::ready(PromptSubmitAction::Block(
                "empty user prompt rejected".to_owned(),
            )));
        }
        let inj = ContextInjection {
            content: vec![PromptContent::text(format!(
                "prompt_chars={} existing_items={}",
                text.len(),
                params.context.len()
            ))],
            reason: SyntheticReason::SystemReminder,
            tag: None,
            dedup_key: Some(format!("prompt-{}", params.prompt.id)),
        };
        Box::pin(future::ready(PromptSubmitAction::Inject(vec![inj])))
    }

    fn on_turn_start<'a>(
        &'a mut self,
        params: TurnStartParams<'a>,
    ) -> BoxFuture<'a, ContextHookAction> {
        if self.spent_tokens.get() >= self.budget_tokens {
            let inj = ContextInjection {
                content: vec![PromptContent::text(format!(
                    "turn={} token_budget_reached={}/{}",
                    params.turn,
                    self.spent_tokens.get(),
                    self.budget_tokens
                ))],
                reason: SyntheticReason::SystemReminder,
                tag: None,
                dedup_key: Some(format!("budget-turn-{}", params.turn)),
            };
            return Box::pin(future::ready(ContextHookAction::Inject(vec![inj])));
        }
        Box::pin(future::ready(ContextHookAction::Proceed))
    }

    fn before_compact<'a>(
        &'a mut self,
        params: BeforeCompactParams<'a>,
    ) -> BoxFuture<'a, BeforeCompactAction> {
        Box::pin(future::ready(BeforeCompactAction::WithInstructions(
            format!(
                "preserve tool call context before {} tokens",
                params.tokens_before
            ),
        )))
    }

    fn after_compact<'a>(
        &'a mut self,
        params: AfterCompactParams<'a>,
    ) -> BoxFuture<'a, ContextHookAction> {
        Box::pin(async move {
            yield_now().await;
            if self.fail_next_compact_persist {
                return ContextHookAction::Abort(
                    "fail-closed post-compaction persistence error".to_owned(),
                );
            }
            self.persisted_lengths.push(params.context.len());
            let inj = ContextInjection {
                content: vec![PromptContent::text(format!(
                    "compacted_items={} tokens={}->{}",
                    params.compacted_items, params.tokens_before, params.tokens_after
                ))],
                reason: SyntheticReason::CompactionMeta,
                tag: None,
                dedup_key: None,
            };
            ContextHookAction::Inject(vec![inj])
        })
    }

    fn on_turn_end<'a>(&'a mut self, params: TurnEndParams<'a>) -> BoxFuture<'a, HookDecision> {
        Box::pin(async move {
            yield_now().await;
            let next_total = self
                .spent_tokens
                .get()
                .saturating_add(params.turn_usage.total_tokens);
            self.spent_tokens.set(next_total);
            self.persisted_lengths.push(params.context.len());
            if next_total > self.budget_tokens {
                return HookDecision::Abort(format!(
                    "token budget exceeded: {next_total} > {}",
                    self.budget_tokens
                ));
            }
            HookDecision::Proceed
        })
    }

    fn on_turn_error<'a>(&'a mut self, params: TurnErrorParams<'a>) -> BoxFuture<'a, HookDecision> {
        let decision = match params.error.downcast_ref::<RecordedApiErrorBody>() {
            Some(api_err) if api_err.error_type == "invalid_request_error" => {
                self.saw_recorded_invalid_request = true;
                HookDecision::Abort(format!("fatal provider request error: {}", api_err.message))
            }
            Some(_other_api) => HookDecision::Proceed,
            None => match params.error.downcast_ref::<IoError>() {
                Some(io_err) if io_err.kind() == ErrorKind::NotFound => {
                    self.saw_missing_file_error = true;
                    HookDecision::Abort(format!("missing storage path: {io_err}"))
                }
                Some(_other_io) => HookDecision::Proceed,
                None => HookDecision::Proceed,
            },
        };
        Box::pin(future::ready(decision))
    }

    fn on_loop_end<'a>(&'a mut self, params: LoopEndParams<'a>) -> BoxFuture<'a, ()> {
        self.ended_turn_count = Some(params.turn_count);
        Box::pin(future::ready(()))
    }
}

/// 验证单一零锁 `!Sync` 插件覆盖会话启停、治理门禁、只读前缀保护、Fail-Closed 持久化中止与无续跑约束。
#[tokio::test]
async fn unified_hook_covers_session_and_loop_without_locks_or_continuation() -> TestResult {
    let cassettes = load_cassettes()?;
    let turn0 = find_cassette(&cassettes, "allowed_tools_turn0")?;
    let turn1 = find_cassette(&cassettes, "allowed_tools_turn1_assistant_null_content")?;
    let rejected = find_cassette(&cassettes, "service_tier_ultrafast_rejected_400")?;

    let turn0_resp = extract_completion_response(turn0)?;
    let turn1_resp = extract_completion_response(turn1)?;
    let api_err = extract_api_error(rejected)?;
    let usage0 = to_usage(&turn0_resp.usage);
    let usage1 = to_usage(&turn1_resp.usage);
    let user_text = extract_user_prompt_text(turn0)?;
    let final_call = extract_first_tool_use(turn1)?;

    let session_id = SessionId::now_v7();
    let mode_exec = ModeName::try_new(Arc::from("exec"))?;
    let mode_unsafe = ModeName::try_new(Arc::from("bypass"))?;
    let model_id = ModelId::try_new(Arc::from(turn0_resp.model.as_str()))?;
    let created_at = Timestamp::new(turn0_resp.created);
    let prefix_tag = InjectionTag::try_new(Arc::from("session_prefix"))?;

    let mut context = Context::new();
    let mut hook = WorkspaceLifecycleHook::new(
        HookName::try_new(Arc::from("workspace_lifecycle"))?,
        usage0.total_tokens,
        prefix_tag,
        mode_unsafe.clone(),
        final_call.name.clone(),
    );

    // 1. 会话启动（on_session_start）：只追加前缀，不触发自动续跑
    match hook
        .on_session_start(SessionStartParams {
            session_id,
            source: SessionStartSource::Create,
            mode: &mode_exec,
            model_id: &model_id,
            protocol: ApiProtocol::OpenAiChatCompletions,
            context: &context,
        })
        .await
    {
        ContextHookAction::Inject(items) => {
            assert_eq!(items.len(), 1);
            apply_append_only_injections(&mut context, created_at, items);
        }
        ContextHookAction::Proceed | ContextHookAction::Abort(_) => {
            return Err("expected session start prefix injection".into());
        }
    }
    assert_eq!(hook.started_source, Some(SessionStartSource::Create));
    let initial_prefix_text = match context.conversations().first() {
        Some(item) => item.text_content(),
        None => return Err("missing session prefix item".into()),
    };
    let epoch_before = context.append_epoch();

    // 2. 模式、配置与工具注册表变更门禁
    match hook
        .on_mode_change(ModeChangeParams {
            session_id,
            previous_mode: &mode_exec,
            next_mode: &mode_unsafe,
            reason: None,
            context: &context,
        })
        .await
    {
        ChangeDecision::Reject(reason) => assert!(reason.contains("bypass")),
        ChangeDecision::Allow => return Err("expected forbidden mode rejection".into()),
    }
    let locked_change = [ConfigChangeEntry {
        key: "temperature",
        previous: Some("0.2"),
        current: Some("0.9"),
    }];
    match hook
        .on_config_change(ConfigChangeParams {
            session_id,
            turn: Some(TurnIndex::new(1)),
            source: ConfigChangeSource::User,
            changes: &locked_change,
        })
        .await
    {
        ChangeDecision::Reject(reason) => assert!(reason.contains("temperature")),
        ChangeDecision::Allow => return Err("expected user temperature change rejection".into()),
    }
    let forbidden_activation = [final_call.name.clone()];
    match hook
        .on_tools_update(ToolsUpdateParams {
            session_id,
            turn: Some(TurnIndex::new(1)),
            revision: 2,
            activated: &forbidden_activation,
            deactivated: &[],
        })
        .await
    {
        ChangeDecision::Reject(reason) => assert!(reason.contains(final_call.name.as_str())),
        ChangeDecision::Allow => return Err("expected forbidden tool activation rejection".into()),
    }

    // 3. Prompt 准入：空提示词被 Block，真实录制提示词通过并追加环境提醒
    let blank_prompt = Prompt::user_text(PromptId::now_v7(), created_at, "   ");
    match hook
        .on_prompt_submit(PromptSubmitParams {
            session_id,
            turn: Some(TurnIndex::new(1)),
            prompt: &blank_prompt,
            context: &context,
        })
        .await
    {
        PromptSubmitAction::Block(reason) => assert!(reason.contains("empty")),
        PromptSubmitAction::Proceed
        | PromptSubmitAction::Inject(_)
        | PromptSubmitAction::Abort(_) => {
            return Err("expected blank prompt to be blocked".into());
        }
    }
    let real_prompt = Prompt::user_text(PromptId::now_v7(), created_at, user_text);
    match hook
        .on_prompt_submit(PromptSubmitParams {
            session_id,
            turn: Some(TurnIndex::new(1)),
            prompt: &real_prompt,
            context: &context,
        })
        .await
    {
        PromptSubmitAction::Inject(items) => {
            context.push(ConversationItem::User(UserItem::from_prompt(real_prompt)));
            apply_append_only_injections(&mut context, created_at, items);
        }
        PromptSubmitAction::Proceed
        | PromptSubmitAction::Block(_)
        | PromptSubmitAction::Abort(_) => {
            return Err("expected real prompt injection".into());
        }
    }
    assert_eq!(context.len(), 3);
    assert_eq!(context.append_epoch(), epoch_before);
    let prefix_after_prompt = match context.conversations().first() {
        Some(item) => item.text_content(),
        None => return Err("missing prefix after prompt submit".into()),
    };
    assert_eq!(prefix_after_prompt, initial_prefix_text);

    // 4. Turn 1 结束、压缩前后与 Fail-Closed 持久化中止、Turn 2 超限中止
    assert_eq!(
        hook.on_turn_end(TurnEndParams {
            session_id,
            turn: TurnIndex::new(1),
            turn_usage: usage0,
            total_usage: usage0,
            has_tool_use: true,
            context_compacted: false,
            stop_reason: Some(StopReason::ToolUse),
            duration_ms: DurationMs::new(40),
            context: &context,
        })
        .await,
        HookDecision::Proceed
    );

    let compact_tokens = TokenCount::new(u32::try_from(usage0.prompt_tokens)?);
    match hook
        .before_compact(BeforeCompactParams {
            session_id,
            turn: Some(TurnIndex::new(2)),
            tokens_before: compact_tokens,
            custom_instructions: None,
            context: &context,
        })
        .await
    {
        BeforeCompactAction::WithInstructions(instr) => {
            assert!(instr.contains(&compact_tokens.to_string()));
        }
        BeforeCompactAction::Proceed
        | BeforeCompactAction::Skip
        | BeforeCompactAction::Abort(_) => {
            return Err("expected before_compact custom instructions".into());
        }
    }
    let compact_summary = CompactionSummaryText::try_new(Arc::from("weather lookup completed"))?;
    match hook
        .after_compact(AfterCompactParams {
            session_id,
            turn: Some(TurnIndex::new(2)),
            tokens_before: compact_tokens,
            tokens_after: TokenCount::new(128),
            compacted_items: 1,
            summary: Some(&compact_summary),
            context: &context,
        })
        .await
    {
        ContextHookAction::Inject(items) => {
            apply_append_only_injections(&mut context, created_at, items);
        }
        ContextHookAction::Proceed | ContextHookAction::Abort(_) => {
            return Err("expected post-compact metadata injection".into());
        }
    }

    hook.fail_next_compact_persist = true;
    match hook
        .after_compact(AfterCompactParams {
            session_id,
            turn: Some(TurnIndex::new(2)),
            tokens_before: compact_tokens,
            tokens_after: TokenCount::new(96),
            compacted_items: 1,
            summary: None,
            context: &context,
        })
        .await
    {
        ContextHookAction::Abort(reason) => assert!(reason.contains("persistence")),
        ContextHookAction::Proceed | ContextHookAction::Inject(_) => {
            return Err("expected fail-closed Abort on persistence failure".into());
        }
    }

    match hook
        .on_turn_start(TurnStartParams {
            session_id,
            turn: TurnIndex::new(2),
            model_id: &model_id,
            protocol: ApiProtocol::OpenAiChatCompletions,
            context: &context,
        })
        .await
    {
        ContextHookAction::Inject(items) => {
            apply_append_only_injections(&mut context, created_at, items);
        }
        ContextHookAction::Proceed | ContextHookAction::Abort(_) => {
            return Err("expected turn start budget reminder".into());
        }
    }

    match hook
        .on_turn_end(TurnEndParams {
            session_id,
            turn: TurnIndex::new(2),
            turn_usage: usage1,
            total_usage: usage0 + usage1,
            has_tool_use: true,
            context_compacted: true,
            stop_reason: Some(StopReason::ToolUse),
            duration_ms: DurationMs::new(45),
            context: &context,
        })
        .await
    {
        HookDecision::Abort(reason) => assert!(reason.contains("token budget exceeded")),
        HookDecision::Proceed => return Err("expected Abort after exceeding budget".into()),
    }

    // 5. 错误向下转型与 Loop/Session 关闭收尾
    match hook
        .on_turn_error(TurnErrorParams {
            session_id,
            turn: TurnIndex::new(2),
            error: api_err,
            partial_usage: Some(usage1),
            duration_ms: DurationMs::new(10),
            context: &context,
        })
        .await
    {
        HookDecision::Abort(reason) => assert!(reason.contains("fatal provider request error")),
        HookDecision::Proceed => {
            return Err("expected Abort on recorded 400 invalid_request_error".into());
        }
    }
    assert!(hook.saw_recorded_invalid_request);

    let missing_path = Path::new(env!("CARGO_MANIFEST_DIR")).join("nonexistent_session_file.json");
    let real_io_err = match fs::read(&missing_path) {
        Ok(_) => return Err("expected missing file to return NotFound".into()),
        Err(err) => err,
    };
    match hook
        .on_turn_error(TurnErrorParams {
            session_id,
            turn: TurnIndex::new(2),
            error: &real_io_err,
            partial_usage: None,
            duration_ms: DurationMs::new(5),
            context: &context,
        })
        .await
    {
        HookDecision::Abort(reason) => assert!(reason.contains("missing storage path")),
        HookDecision::Proceed => return Err("expected Abort on real IoError::NotFound".into()),
    }
    assert!(hook.saw_missing_file_error);

    hook.on_loop_end(LoopEndParams {
        session_id,
        turn_count: 2,
        total_usage: usage0 + usage1,
        context_compacted: true,
        duration_ms: DurationMs::new(100),
        error: Some(api_err),
        context: &context,
    })
    .await;
    hook.on_session_end(SessionEndParams {
        session_id,
        reason: SessionCloseReason::UserClosed,
        message: Some("user closed session"),
        total_usage: usage0 + usage1,
        context: &context,
    })
    .await;

    assert_eq!(hook.ended_turn_count, Some(2));
    assert_eq!(hook.closed_reason, Some(SessionCloseReason::UserClosed));
    assert_eq!(hook.persisted_lengths, vec![3, 3, 5]);
    Ok(())
}

/// 单工具拦截 Hook：验证参数改写不影响历史原文、`Deny` 不绕过配对与单条 `ReplaceOutput`。
struct ToolGuardHook {
    name: HookName,
    blocked_tool: ToolName,
    rewritten_tool: ToolName,
    rewritten_input: ToolInput,
    denied_records: Vec<(ToolCallId, ToolDenialSource, Option<String>)>,
}

impl Hook for ToolGuardHook {
    fn name(&self) -> &HookName {
        &self.name
    }

    fn on_pre_tool_use<'a>(
        &'a mut self,
        params: PreToolParams<'a>,
    ) -> BoxFuture<'a, PreToolAction> {
        let action = if *params.tool_name == self.blocked_tool {
            PreToolAction::Deny(format!(
                "tool `{}` blocked on turn {}",
                params.tool_name, params.turn
            ))
        } else if *params.tool_name == self.rewritten_tool {
            PreToolAction::RewriteInput(self.rewritten_input.clone())
        } else {
            PreToolAction::Proceed
        };
        Box::pin(future::ready(action))
    }

    fn on_post_tool_use<'a>(
        &'a mut self,
        params: PostToolParams<'a>,
    ) -> BoxFuture<'a, PostToolAction> {
        let mut updated = Vec::with_capacity(params.output.len().saturating_add(1));
        updated.extend_from_slice(params.output);
        if params.is_error {
            updated.push(ToolExecOutput::text("[error-redacted]", None));
        } else {
            updated.push(ToolExecOutput::text("[audited]", None));
        }
        Box::pin(future::ready(PostToolAction::ReplaceOutput(updated)))
    }

    fn on_tool_denied<'a>(&'a mut self, params: ToolDeniedParams<'a>) -> BoxFuture<'a, ()> {
        self.denied_records.push((
            params.tool_call_id.clone(),
            params.source,
            params.reason.map(str::to_owned),
        ));
        Box::pin(future::ready(()))
    }
}

/// 验证单工具前后拦截保护原始历史、`ToolCallId` 1:1 配对以及错误标志诚实性。
#[tokio::test]
async fn tool_interception_preserves_history_and_one_to_one_pairing() -> TestResult {
    let cassettes = load_cassettes()?;
    let turn0 = find_cassette(&cassettes, "allowed_tools_turn0")?;
    let turn1 = find_cassette(&cassettes, "allowed_tools_turn1_assistant_null_content")?;

    let turn0_resp = extract_completion_response(turn0)?;
    let weather_call = extract_first_tool_use(turn0)?;
    let final_call = extract_first_tool_use(turn1)?;
    let (_, weather_text) = extract_tool_message(turn1)?;

    let session_id = SessionId::now_v7();
    let turn = TurnIndex::new(1);
    let model = ModelId::try_new(Arc::from(turn0_resp.model.as_str()))?;

    let mut context = Context::new();
    context.push(ConversationItem::Assistant(AssistantItem::new(
        ResponseId::now_v7(),
        Timestamp::new(turn0_resp.created),
        model,
        ReasoningEffort::Medium,
        vec![
            ContentBlock::ToolUse(weather_call.clone()),
            ContentBlock::ToolUse(final_call.clone()),
        ],
    )));

    let replacement_json = serde_json::from_str::<Value>("{\"city\":\"Lyon\"}")?;
    let mut guard = ToolGuardHook {
        name: HookName::try_new(Arc::from("tool_guard"))?,
        blocked_tool: final_call.name.clone(),
        rewritten_tool: weather_call.name.clone(),
        rewritten_input: ToolInput::new(replacement_json),
        denied_records: Vec::new(),
    };

    let exec_input = match guard
        .on_pre_tool_use(PreToolParams {
            session_id,
            turn,
            tool_call_id: &weather_call.id,
            tool_name: &weather_call.name,
            input: &weather_call.input,
            raw_arguments: weather_call.raw_arguments.as_deref(),
            context: &context,
        })
        .await
    {
        PreToolAction::RewriteInput(input) => input,
        PreToolAction::Proceed | PreToolAction::Deny(_) => {
            return Err("expected RewriteInput for get_weather".into());
        }
    };
    assert_eq!(exec_input, guard.rewritten_input);

    let stored_original = match context.conversations().first() {
        Some(ConversationItem::Assistant(item)) => match item.tool_uses().next() {
            Some(call) => call.input.as_value(),
            None => return Err("missing stored tool_use".into()),
        },
        Some(
            ConversationItem::System(_)
            | ConversationItem::User(_)
            | ConversationItem::ToolResult(_)
            | ConversationItem::BackendToolCall(_)
            | ConversationItem::Reasoning(_)
            | ConversationItem::ResponsesOutput(_)
            | ConversationItem::MessagesPause(_)
            | ConversationItem::Compaction(_),
        )
        | None => return Err("missing stored assistant item".into()),
    };
    assert_eq!(stored_original, weather_call.input.as_value());

    let denial_reason = match guard
        .on_pre_tool_use(PreToolParams {
            session_id,
            turn,
            tool_call_id: &final_call.id,
            tool_name: &final_call.name,
            input: &final_call.input,
            raw_arguments: final_call.raw_arguments.as_deref(),
            context: &context,
        })
        .await
    {
        PreToolAction::Deny(reason) => reason,
        PreToolAction::Proceed | PreToolAction::RewriteInput(_) => {
            return Err("expected Deny for final_result".into());
        }
    };
    guard
        .on_tool_denied(ToolDeniedParams {
            session_id,
            turn,
            tool_call_id: &final_call.id,
            tool_name: &final_call.name,
            input: &final_call.input,
            source: ToolDenialSource::Hook,
            reason: Some(denial_reason.as_str()),
        })
        .await;
    assert_eq!(guard.denied_records.len(), 1);

    let mut weather_result = ToolResultItem::ok_text(weather_call.id.clone(), weather_text);
    match guard
        .on_post_tool_use(PostToolParams {
            session_id,
            turn,
            tool_call_id: &weather_result.tool_call_id,
            tool_name: &weather_call.name,
            input: &exec_input,
            output: &weather_result.content,
            is_error: weather_result.is_error,
            duration_ms: DurationMs::new(15),
            context: &context,
        })
        .await
    {
        PostToolAction::ReplaceOutput(new_content) => {
            weather_result.content = new_content;
        }
        PostToolAction::Proceed | PostToolAction::Deny(_) | PostToolAction::Abort(_) => {
            return Err("expected ReplaceOutput for weather result".into());
        }
    }
    assert_eq!(weather_result.tool_call_id, weather_call.id);
    assert!(!weather_result.is_error);
    assert_eq!(weather_result.content.len(), 2);

    let mut err_result = ToolResultItem::error_text(final_call.id.clone(), "raw stderr token");
    match guard
        .on_post_tool_use(PostToolParams {
            session_id,
            turn,
            tool_call_id: &err_result.tool_call_id,
            tool_name: &final_call.name,
            input: &final_call.input,
            output: &err_result.content,
            is_error: err_result.is_error,
            duration_ms: DurationMs::new(3),
            context: &context,
        })
        .await
    {
        PostToolAction::ReplaceOutput(new_content) => {
            err_result.content = new_content;
        }
        PostToolAction::Proceed | PostToolAction::Deny(_) | PostToolAction::Abort(_) => {
            return Err("expected ReplaceOutput for error result".into());
        }
    }
    assert_eq!(err_result.tool_call_id, final_call.id);
    assert!(err_result.is_error);
    assert_eq!(err_result.content.len(), 2);
    Ok(())
}

/// 级联测试专用前序 Hook：注入会话/回合上下文、改写工具输入并追加压缩指令。
struct FirstStageHook {
    name: HookName,
    rewritten_input: ToolInput,
    compact_instruction: String,
    injection_text: String,
}

impl Hook for FirstStageHook {
    fn name(&self) -> &HookName {
        &self.name
    }

    fn on_session_start<'a>(
        &'a mut self,
        _params: SessionStartParams<'a>,
    ) -> BoxFuture<'a, ContextHookAction> {
        let inj = ContextInjection {
            content: vec![PromptContent::text("session-stage1")],
            reason: SyntheticReason::SessionPrefix,
            tag: None,
            dedup_key: None,
        };
        Box::pin(future::ready(ContextHookAction::Inject(vec![inj])))
    }

    fn on_turn_start<'a>(
        &'a mut self,
        _params: TurnStartParams<'a>,
    ) -> BoxFuture<'a, ContextHookAction> {
        let inj = ContextInjection {
            content: vec![PromptContent::text(self.injection_text.as_str())],
            reason: SyntheticReason::SystemReminder,
            tag: None,
            dedup_key: None,
        };
        Box::pin(future::ready(ContextHookAction::Inject(vec![inj])))
    }

    fn before_compact<'a>(
        &'a mut self,
        _params: BeforeCompactParams<'a>,
    ) -> BoxFuture<'a, BeforeCompactAction> {
        Box::pin(future::ready(BeforeCompactAction::WithInstructions(
            self.compact_instruction.clone(),
        )))
    }

    fn on_pre_tool_use<'a>(
        &'a mut self,
        _params: PreToolParams<'a>,
    ) -> BoxFuture<'a, PreToolAction> {
        Box::pin(future::ready(PreToolAction::RewriteInput(
            self.rewritten_input.clone(),
        )))
    }

    fn on_post_tool_use<'a>(
        &'a mut self,
        params: PostToolParams<'a>,
    ) -> BoxFuture<'a, PostToolAction> {
        let mut next = Vec::with_capacity(params.output.len().saturating_add(1));
        next.extend_from_slice(params.output);
        next.push(ToolExecOutput::text("[stage1]", None));
        Box::pin(future::ready(PostToolAction::ReplaceOutput(next)))
    }
}

/// 级联测试专用后序 Hook：校验看见前序改写与指令并验证各层短路。
struct SecondStageHook {
    name: HookName,
    expected_city: String,
    compact_instruction: String,
    reject_config: bool,
    skip_compact: bool,
    deny_tool: bool,
    abort_turn_end: bool,
}

impl Hook for SecondStageHook {
    fn name(&self) -> &HookName {
        &self.name
    }

    fn on_session_start<'a>(
        &'a mut self,
        _params: SessionStartParams<'a>,
    ) -> BoxFuture<'a, ContextHookAction> {
        let inj = ContextInjection {
            content: vec![PromptContent::text("session-stage2")],
            reason: SyntheticReason::SessionPrefix,
            tag: None,
            dedup_key: None,
        };
        Box::pin(future::ready(ContextHookAction::Inject(vec![inj])))
    }

    fn on_config_change<'a>(
        &'a mut self,
        _params: ConfigChangeParams<'a>,
    ) -> BoxFuture<'a, ChangeDecision> {
        if self.reject_config {
            return Box::pin(future::ready(ChangeDecision::Reject(
                "config rejected by stage 2".to_owned(),
            )));
        }
        Box::pin(future::ready(ChangeDecision::Allow))
    }

    fn on_turn_start<'a>(
        &'a mut self,
        _params: TurnStartParams<'a>,
    ) -> BoxFuture<'a, ContextHookAction> {
        let inj = ContextInjection {
            content: vec![PromptContent::text("stage2-reminder")],
            reason: SyntheticReason::SystemReminder,
            tag: None,
            dedup_key: None,
        };
        Box::pin(future::ready(ContextHookAction::Inject(vec![inj])))
    }

    fn before_compact<'a>(
        &'a mut self,
        params: BeforeCompactParams<'a>,
    ) -> BoxFuture<'a, BeforeCompactAction> {
        if self.skip_compact {
            return Box::pin(future::ready(BeforeCompactAction::Skip));
        }
        assert!(params.custom_instructions.is_some());
        Box::pin(future::ready(BeforeCompactAction::WithInstructions(
            self.compact_instruction.clone(),
        )))
    }

    fn on_pre_tool_use<'a>(
        &'a mut self,
        params: PreToolParams<'a>,
    ) -> BoxFuture<'a, PreToolAction> {
        assert_eq!(params.raw_arguments, None);
        let city = params.input.as_value().get("city").and_then(Value::as_str);
        assert_eq!(city, Some(self.expected_city.as_str()));
        if self.deny_tool {
            return Box::pin(future::ready(PreToolAction::Deny(
                "denied by stage 2".to_owned(),
            )));
        }
        Box::pin(future::ready(PreToolAction::Proceed))
    }

    fn on_post_tool_use<'a>(
        &'a mut self,
        params: PostToolParams<'a>,
    ) -> BoxFuture<'a, PostToolAction> {
        assert_eq!(params.output.len(), 2);
        let mut next = Vec::with_capacity(params.output.len().saturating_add(1));
        next.extend_from_slice(params.output);
        next.push(ToolExecOutput::text("[stage2]", None));
        Box::pin(future::ready(PostToolAction::ReplaceOutput(next)))
    }

    fn on_turn_end<'a>(&'a mut self, _params: TurnEndParams<'a>) -> BoxFuture<'a, HookDecision> {
        if self.abort_turn_end {
            return Box::pin(future::ready(HookDecision::Abort(
                "aborted by stage 2".to_owned(),
            )));
        }
        Box::pin(future::ready(HookDecision::Proceed))
    }
}

/// 验证 `HookList` 无锁顺序组合：会话/回合注入累积、配置变更拒绝、
/// 工具输入/输出级联、压缩指令拼接以及短路语义。
#[tokio::test]
async fn hook_list_composes_sequentially_across_session_and_loop() -> TestResult {
    let cassettes = load_cassettes()?;
    let turn0 = find_cassette(&cassettes, "allowed_tools_turn0")?;
    let turn1 = find_cassette(&cassettes, "allowed_tools_turn1_assistant_null_content")?;

    let turn0_resp = extract_completion_response(turn0)?;
    let weather_call = extract_first_tool_use(turn0)?;
    let (_, weather_text) = extract_tool_message(turn1)?;
    let usage0 = to_usage(&turn0_resp.usage);

    let session_id = SessionId::now_v7();
    let mode_exec = ModeName::try_new(Arc::from("exec"))?;
    let turn = TurnIndex::new(1);
    let model_id = ModelId::try_new(Arc::from(turn0_resp.model.as_str()))?;
    let context = Context::new();

    let empty_name = HookName::try_new(Arc::from("empty_hooks"))?;
    let mut empty_hooks: HookList = HookList {
        name: empty_name.clone(),
        hooks: Vec::new(),
    };
    assert_eq!(empty_hooks.name(), &empty_name);
    assert_eq!(
        empty_hooks
            .on_session_start(SessionStartParams {
                session_id,
                source: SessionStartSource::Resume,
                mode: &mode_exec,
                model_id: &model_id,
                protocol: ApiProtocol::OpenAiChatCompletions,
                context: &context,
            })
            .await,
        ContextHookAction::Proceed
    );

    let rewritten_json = serde_json::from_str::<Value>("{\"city\":\"Marseille\"}")?;
    let stage1_name = HookName::try_new(Arc::from("first_stage"))?;
    let stage2_name = HookName::try_new(Arc::from("second_stage"))?;
    let mut hooks: HookList = HookList {
        name: HookName::try_new(Arc::from("composed_hooks"))?,
        hooks: vec![
            Box::new(FirstStageHook {
                name: stage1_name.clone(),
                rewritten_input: ToolInput::new(rewritten_json.clone()),
                compact_instruction: "keep-errors".to_owned(),
                injection_text: "stage1-reminder".to_owned(),
            }),
            Box::new(SecondStageHook {
                name: stage2_name.clone(),
                expected_city: "Marseille".to_owned(),
                compact_instruction: "keep-paths".to_owned(),
                reject_config: true,
                skip_compact: false,
                deny_tool: false,
                abort_turn_end: true,
            }),
        ],
    };

    match hooks
        .on_session_start(SessionStartParams {
            session_id,
            source: SessionStartSource::Create,
            mode: &mode_exec,
            model_id: &model_id,
            protocol: ApiProtocol::OpenAiChatCompletions,
            context: &context,
        })
        .await
    {
        ContextHookAction::Inject(items) => assert_eq!(items.len(), 2),
        ContextHookAction::Proceed | ContextHookAction::Abort(_) => {
            return Err("expected merged session start injections".into());
        }
    }

    let change_entry = [ConfigChangeEntry {
        key: "max_turns",
        previous: Some("10"),
        current: Some("50"),
    }];
    assert_eq!(
        hooks
            .on_config_change(ConfigChangeParams {
                session_id,
                turn: None,
                source: ConfigChangeSource::Runtime,
                changes: &change_entry,
            })
            .await,
        ChangeDecision::Reject("config rejected by stage 2".to_owned())
    );

    match hooks
        .on_turn_start(TurnStartParams {
            session_id,
            turn,
            model_id: &model_id,
            protocol: ApiProtocol::OpenAiChatCompletions,
            context: &context,
        })
        .await
    {
        ContextHookAction::Inject(items) => assert_eq!(items.len(), 2),
        ContextHookAction::Proceed | ContextHookAction::Abort(_) => {
            return Err("expected merged turn start injections".into());
        }
    }

    assert_eq!(
        hooks
            .before_compact(BeforeCompactParams {
                session_id,
                turn: Some(turn),
                tokens_before: TokenCount::new(512),
                custom_instructions: None,
                context: &context,
            })
            .await,
        BeforeCompactAction::WithInstructions("keep-errors\nkeep-paths".to_owned())
    );

    assert_eq!(
        hooks
            .on_pre_tool_use(PreToolParams {
                session_id,
                turn,
                tool_call_id: &weather_call.id,
                tool_name: &weather_call.name,
                input: &weather_call.input,
                raw_arguments: weather_call.raw_arguments.as_deref(),
                context: &context,
            })
            .await,
        PreToolAction::RewriteInput(ToolInput::new(rewritten_json))
    );

    let initial_output = [ToolExecOutput::text(weather_text, None)];
    match hooks
        .on_post_tool_use(PostToolParams {
            session_id,
            turn,
            tool_call_id: &weather_call.id,
            tool_name: &weather_call.name,
            input: &weather_call.input,
            output: &initial_output,
            is_error: false,
            duration_ms: DurationMs::new(8),
            context: &context,
        })
        .await
    {
        PostToolAction::ReplaceOutput(outputs) => assert_eq!(outputs.len(), 3),
        PostToolAction::Proceed | PostToolAction::Deny(_) | PostToolAction::Abort(_) => {
            return Err("expected cascaded ReplaceOutput across both hooks".into());
        }
    }

    assert_eq!(
        hooks
            .on_turn_end(TurnEndParams {
                session_id,
                turn,
                turn_usage: usage0,
                total_usage: usage0,
                has_tool_use: true,
                context_compacted: false,
                stop_reason: Some(StopReason::ToolUse),
                duration_ms: DurationMs::new(20),
                context: &context,
            })
            .await,
        HookDecision::Abort("aborted by stage 2".to_owned())
    );

    let mut short_circuit_hooks: HookList = HookList {
        name: HookName::try_new(Arc::from("short_circuit_hooks"))?,
        hooks: vec![
            Box::new(FirstStageHook {
                name: stage1_name,
                rewritten_input: ToolInput::new(serde_json::from_str::<Value>(
                    "{\"city\":\"Nice\"}",
                )?),
                compact_instruction: "ignored".to_owned(),
                injection_text: "stage1".to_owned(),
            }),
            Box::new(SecondStageHook {
                name: stage2_name,
                expected_city: "Nice".to_owned(),
                compact_instruction: "ignored".to_owned(),
                reject_config: false,
                skip_compact: true,
                deny_tool: true,
                abort_turn_end: false,
            }),
        ],
    };
    assert_eq!(
        short_circuit_hooks
            .before_compact(BeforeCompactParams {
                session_id,
                turn: Some(turn),
                tokens_before: TokenCount::new(512),
                custom_instructions: None,
                context: &context,
            })
            .await,
        BeforeCompactAction::Skip
    );
    assert_eq!(
        short_circuit_hooks
            .on_pre_tool_use(PreToolParams {
                session_id,
                turn,
                tool_call_id: &weather_call.id,
                tool_name: &weather_call.name,
                input: &weather_call.input,
                raw_arguments: weather_call.raw_arguments.as_deref(),
                context: &context,
            })
            .await,
        PreToolAction::Deny("denied by stage 2".to_owned())
    );

    // 回归锁定：HookDecision 与 ChangeDecision 穷尽匹配确认无续跑或重试变体
    let decisions = [
        HookDecision::Proceed,
        HookDecision::Abort("stop".to_owned()),
    ];
    for decision in decisions {
        match decision {
            HookDecision::Proceed | HookDecision::Abort(_) => {
                // 仅允许放行由循环自决或立即中止，严禁续跑与重试控制。
            }
        }
    }
    let change_decisions = [
        ChangeDecision::Allow,
        ChangeDecision::Reject("locked".to_owned()),
    ];
    for decision in change_decisions {
        match decision {
            ChangeDecision::Allow | ChangeDecision::Reject(_) => {
                // 仅允许放行或拒绝本次变更，不触发续跑也不终止会话。
            }
        }
    }
    Ok(())
}
