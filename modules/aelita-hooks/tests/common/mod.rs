//! L0 确定性测试共享构造夹具（零模型、零磁盘、零锁）。

#![allow(dead_code)]

use std::error::Error;
use std::sync::Arc;

use aelita_hooks::{
    DEFAULT_MAX_STOP_CONTINUATIONS, HookContextInjection, LoopStateSnapshot, PreToolUseContext,
    StopHookContext, TurnStateSnapshot,
};
use aelita_tools::{ServiceMap, ToolDescriptor};
use aelita_types::basic_types::ToolInput;
use aelita_types::context::{Context, SyntheticReason};
use aelita_types::id::{DurationMs, ModelId, SessionId, ToolCallId, ToolName, TurnIndex};
use aelita_types::prompt::PromptContent;
use aelita_types::protocol::Usage;

pub type TestResult = Result<(), Box<dyn Error>>;

pub fn tool_name(name: &str) -> Result<ToolName, Box<dyn Error>> {
    Ok(ToolName::try_new(Arc::from(name))?)
}

pub fn tool_call_id(id: &str) -> Result<ToolCallId, Box<dyn Error>> {
    Ok(ToolCallId::try_new(Arc::from(id))?)
}

pub fn model_id(id: &str) -> Result<ModelId, Box<dyn Error>> {
    Ok(ModelId::try_new(Arc::from(id))?)
}

pub fn sample_injection(text: &str) -> HookContextInjection {
    HookContextInjection {
        content: vec![PromptContent::text(text)],
        reason: SyntheticReason::SystemReminder,
        tag: None,
        dedup_key: None,
    }
}

pub fn sample_pre_tool_ctx<'a>(
    tool_call_id: &'a ToolCallId,
    tool_name: &'a ToolName,
    descriptor: &'a ToolDescriptor,
    input: &'a ToolInput,
    context: &'a Context,
    services: &'a ServiceMap,
) -> PreToolUseContext<'a> {
    PreToolUseContext {
        session_id: SessionId::now_v7(),
        turn: TurnIndex::new(1),
        tool_call_id,
        tool_name,
        ordinal: 0,
        descriptor,
        raw_arguments: None,
        input,
        context,
        subagent: None,
        services,
    }
}

pub fn sample_stop_ctx<'a>(
    turn: TurnIndex,
    usage: &'a Usage,
    context: &'a Context,
    services: &'a ServiceMap,
) -> StopHookContext<'a> {
    StopHookContext {
        session_id: SessionId::now_v7(),
        turn_state: TurnStateSnapshot {
            turn,
            usage,
            has_tool_use: false,
            context_compacted: false,
            stop_reason: None,
            duration_ms: DurationMs::new(10),
        },
        loop_state: LoopStateSnapshot {
            total_usage: usage,
            turn_count: 1,
            context_compacted: false,
            outcome: None,
            duration_ms: DurationMs::new(10),
        },
        context,
        stop_hook_active: false,
        continuation_count: 0,
        max_continuations: DEFAULT_MAX_STOP_CONTINUATIONS,
        last_assistant_text: Some("done"),
        services,
    }
}
