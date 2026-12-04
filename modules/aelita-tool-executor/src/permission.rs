//! 工具执行前权限裁决 Trait（位于 `PreToolUse` 之后、工具执行之前；支持异步 `oneshot` 人工审批与撤销）。

use std::fmt::Debug;
use std::sync::Arc;

use aelita_tools::ToolDescriptor;
use aelita_types::basic_types::ToolInput;
use aelita_types::id::{ToolCallId, ToolName, TurnIndex};
use futures::future::BoxFuture;
use tokio::sync::oneshot;

/// 权限裁决只读借用请求（零深拷贝，作用于 `PreToolUse` 改写后的最终参数）。
#[derive(Debug, Clone, Copy)]
pub struct ToolPermissionRequest<'a> {
    pub turn: TurnIndex,
    pub tool_call_id: &'a ToolCallId,
    pub tool_name: &'a ToolName,
    pub ordinal: u32,
    pub descriptor: &'a ToolDescriptor,
    pub raw_arguments: Option<&'a str>,
    pub input: &'a ToolInput,
}

/// 人工审批答复。
#[derive(Debug)]
pub enum ToolPermissionAnswer {
    AllowOnce,
    AllowSession,
    AllowAlways,
    Deny {
        feedback: Option<Arc<str>>,
        ends_turn: bool,
    },
    Cancel,
}

/// 权限裁决结果。
#[derive(Debug)]
pub enum ToolPermissionDecision {
    Allow,
    /// 需要人工审批等待：携带可选审批摘要与一次性回执接收端（取消时 Drop 接收端自动通知撤销）。
    Ask {
        summary: Option<Arc<str>>,
        answer_rx: oneshot::Receiver<ToolPermissionAnswer>,
    },
    Deny {
        why: Arc<str>,
        ends_turn: bool,
    },
    Defer,
}

/// 工具权限裁决契约（无锁 `Send + Sync`，每次进入前可应用最新动态权限模式）。
pub trait ToolPermissionGate: Send + Sync + Debug {
    fn decide<'a>(
        &'a self,
        req: ToolPermissionRequest<'a>,
    ) -> BoxFuture<'a, ToolPermissionDecision>;
}

/// 默认全部放行权限门（适用于测试或完全受控沙箱）。
#[derive(Debug, Default, Clone, Copy)]
pub struct AllowAllPermissionGate;

impl ToolPermissionGate for AllowAllPermissionGate {
    fn decide<'a>(
        &'a self,
        _req: ToolPermissionRequest<'a>,
    ) -> BoxFuture<'a, ToolPermissionDecision> {
        Box::pin(async { ToolPermissionDecision::Allow })
    }
}
