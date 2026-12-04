//! 工具执行期可插拔 Hook 契约（零拷贝借用入参，支持改写/拒绝/Defer/脱敏替换）。

use std::fmt::Debug;
use std::sync::Arc;

use aelita_tools::{ToolDescriptor, ToolResultStatus};
use aelita_types::basic_types::{ToolDenialSource, ToolExecOutput, ToolInput};
use aelita_types::context::UserItem;
use aelita_types::id::{ToolCallId, ToolName, TurnIndex};
use futures::future::BoxFuture;
use smallvec::SmallVec;

/// `PostToolUse` 允许替换输出的最大字符数（64 KiB，对齐 Grok Build）。
pub const MAX_HOOK_OUTPUT_REPLACEMENT_CHARS: usize = 65_536;

/// `PreToolUse` 只读借用入参视图（零深拷贝）。
#[derive(Debug, Clone, Copy)]
pub struct ToolPreHookRequest<'a> {
    pub turn: TurnIndex,
    pub tool_call_id: &'a ToolCallId,
    pub tool_name: &'a ToolName,
    pub ordinal: u32,
    pub descriptor: &'a ToolDescriptor,
    pub raw_arguments: Option<&'a str>,
    pub input: &'a ToolInput,
}

/// `PreToolUse` 干预动作。
#[derive(Debug)]
pub enum ToolPreHookAction {
    Proceed,
    /// 改写参数：执行器强制重跑 `prepare`（重校验 + 重算 `concurrency_safe`），并发降级时退回独占屏障重排。
    Rewrite(ToolInput),
    /// 拒绝执行；`ends_turn = true` 时级联取消同批兄弟调用。
    Deny {
        why: Arc<str>,
        ends_turn: bool,
    },
    /// 延迟挂起：仅在流已闭合且本批单调用时生效，否则退化为人工审批等待。
    Defer,
}

/// `PostToolUse` 只读借用视图。
#[derive(Debug, Clone, Copy)]
pub struct ToolPostHookRequest<'a> {
    pub turn: TurnIndex,
    pub tool_call_id: &'a ToolCallId,
    pub tool_name: &'a ToolName,
    pub ordinal: u32,
    pub status: ToolResultStatus,
    pub is_error: bool,
    pub output: &'a [ToolExecOutput],
}

/// `PostToolUse` 返回的可选输出替换与伴生提醒。
#[derive(Debug, Default)]
pub struct ToolPostHookOutput {
    pub replacement: Option<SmallVec<[ToolExecOutput; 2]>>,
    pub followup_items: SmallVec<[UserItem; 1]>,
}

/// 工具被拒绝时的通知上下文。
#[derive(Debug, Clone, Copy)]
pub struct ToolDenyNotice<'a> {
    pub turn: TurnIndex,
    pub tool_call_id: &'a ToolCallId,
    pub tool_name: &'a ToolName,
    pub ordinal: u32,
    pub source: ToolDenialSource,
    pub reason: &'a str,
}

/// 可插拔工具级 Hook 链契约（全部方法默认零开销透传）。
pub trait ToolHookChain: Send + Sync + Debug {
    fn on_pre_tool_use<'a>(
        &'a self,
        _req: ToolPreHookRequest<'a>,
    ) -> BoxFuture<'a, ToolPreHookAction> {
        Box::pin(async { ToolPreHookAction::Proceed })
    }

    fn on_post_tool_use<'a>(
        &'a self,
        _req: ToolPostHookRequest<'a>,
    ) -> BoxFuture<'a, ToolPostHookOutput> {
        Box::pin(async { ToolPostHookOutput::default() })
    }

    fn on_tool_denied<'a>(&'a self, _notice: ToolDenyNotice<'a>) -> BoxFuture<'a, ()> {
        Box::pin(async {})
    }
}

/// 零开销空 Hook 实现。
#[derive(Debug, Default, Clone, Copy)]
pub struct NoopToolHooks;

impl ToolHookChain for NoopToolHooks {}
