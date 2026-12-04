//! 工具执行上下文、只读类型化服务容器与结构化输出载体（全程零锁、零拷贝借用）。

use std::any::{Any, TypeId};
use std::fmt::{self, Debug, Formatter};
use std::sync::Arc;

use aelita_events::{Event, Observation, ToolProgress};
use aelita_types::basic_types::ToolExecOutput;
use aelita_types::context::UserItem;
use aelita_types::id::{SessionId, TaskId, ToolCallId, ToolName, TurnIndex};
use rustc_hash::FxHashMap;
use smallvec::{SmallVec, smallvec};
use tokio_util::sync::CancellationToken;

/// 基于 `TypeId` + `FxHashMap` 的只读类型化服务容器（构造后不可变借用，零锁）。
#[derive(Default)]
pub struct ServiceMap {
    entries: FxHashMap<TypeId, Arc<dyn Any + Send + Sync>>,
}

impl Debug for ServiceMap {
    fn fmt(&self, f: &mut Formatter<'_>) -> fmt::Result {
        f.debug_struct("ServiceMap")
            .field("count", &self.entries.len())
            .finish()
    }
}

impl ServiceMap {
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    pub fn insert<T: Send + Sync + 'static>(&mut self, service: Arc<T>) {
        let _prev = self.entries.insert(TypeId::of::<T>(), service);
    }

    #[must_use]
    pub fn find<T: Send + Sync + 'static>(&self) -> Option<&T> {
        self.entries
            .get(&TypeId::of::<T>())
            .and_then(|entry| entry.downcast_ref::<T>())
    }

    #[must_use]
    pub fn find_arc<T: Send + Sync + 'static>(&self) -> Option<Arc<T>> {
        let entry = self.entries.get(&TypeId::of::<T>())?;
        // `TypeId` 键保证类型匹配；`Arc::downcast` 的 `Err` 为所有权归还而非运行时错误。
        #[allow(clippy::manual_ok_err)]
        match Arc::clone(entry).downcast::<T>() {
            Ok(service) => Some(service),
            Err(_returned) => None,
        }
    }

    /// 浅克隆服务指针表并追加一项只读服务（仅 `Arc::clone` 计数，零锁、不丢原服务）。
    #[must_use]
    pub fn with_added<T: Send + Sync + 'static>(&self, service: Arc<T>) -> Self {
        let mut entries = FxHashMap::with_capacity_and_hasher(
            self.entries.len().saturating_add(1),
            Default::default(),
        );
        for (&k, v) in &self.entries {
            let _prev = entries.insert(k, Arc::clone(v));
        }
        let _prev = entries.insert(TypeId::of::<T>(), service);
        Self { entries }
    }
}

/// 工具执行期流式进度上报通道（无订阅者时零开销跳过事件构造）。
#[derive(Clone)]
pub struct ToolProgressSink {
    observation: Option<Observation>,
    turn: TurnIndex,
    tool_call_id: ToolCallId,
    tool_name: ToolName,
    ordinal: u32,
}

impl Debug for ToolProgressSink {
    fn fmt(&self, f: &mut Formatter<'_>) -> fmt::Result {
        f.debug_struct("ToolProgressSink")
            .field("enabled", &self.observation.is_some())
            .field("ordinal", &self.ordinal)
            .finish()
    }
}

impl ToolProgressSink {
    #[must_use]
    pub fn new(
        observation: Option<Observation>,
        turn: TurnIndex,
        tool_call_id: ToolCallId,
        tool_name: ToolName,
        ordinal: u32,
    ) -> Self {
        Self {
            observation,
            turn,
            tool_call_id,
            tool_name,
            ordinal,
        }
    }

    #[must_use]
    pub fn noop(
        turn: TurnIndex,
        tool_call_id: ToolCallId,
        tool_name: ToolName,
        ordinal: u32,
    ) -> Self {
        Self::new(None, turn, tool_call_id, tool_name, ordinal)
    }

    #[must_use]
    pub fn is_enabled(&self) -> bool {
        self.observation.is_some()
    }

    /// 非阻塞投递瞬态进度事件（满载或关闭时静默丢弃，绝不反向阻塞工具执行）。
    pub fn emit(&self, progress: ToolProgress) {
        let Some(tx) = self.observation.as_ref() else {
            return;
        };
        let event = Event::ToolCallProgress {
            turn: self.turn,
            tool_call_id: self.tool_call_id.clone(),
            tool_name: self.tool_name.clone(),
            ordinal: self.ordinal,
            progress,
        };
        drop(tx.try_send(event));
    }
}

/// 单次工具执行期透传的上下文（零锁借用共享服务）。
pub struct ToolCallContext {
    pub session_id: SessionId,
    pub turn: TurnIndex,
    pub call_id: ToolCallId,
    pub ordinal: u32,
    pub cancel: CancellationToken,
    pub background_signal: Option<CancellationToken>,
    pub progress: ToolProgressSink,
    pub services: Arc<ServiceMap>,
}

impl Debug for ToolCallContext {
    fn fmt(&self, f: &mut Formatter<'_>) -> fmt::Result {
        f.debug_struct("ToolCallContext")
            .field("session_id", &self.session_id)
            .field("turn", &self.turn)
            .field("call_id", &self.call_id)
            .field("ordinal", &self.ordinal)
            .finish()
    }
}

/// 单个工具返回的结构化输出（单块返回内联 `SmallVec` 零堆分配）。
#[derive(Debug)]
pub struct ToolOutput {
    pub content: SmallVec<[ToolExecOutput; 2]>,
    pub is_error: bool,
    pub background_task_id: Option<TaskId>,
    /// 严格在同批全部 `ToolResultItem` 写回后再追加，严守协议邻接性。
    pub followup_items: SmallVec<[UserItem; 1]>,
    /// 由检索类工具直接上报的新发现延迟工具名（免去执行器二次反序列化输出 JSON）。
    pub discovered_tools: SmallVec<[Arc<str>; 4]>,
    pub skip_truncation: bool,
}

impl ToolOutput {
    #[must_use]
    pub fn ok_text(text: impl Into<Arc<str>>) -> Self {
        Self {
            content: smallvec![ToolExecOutput::text(text, None)],
            is_error: false,
            background_task_id: None,
            followup_items: SmallVec::new(),
            discovered_tools: SmallVec::new(),
            skip_truncation: false,
        }
    }

    #[must_use]
    pub fn error_text(text: impl Into<Arc<str>>) -> Self {
        Self {
            content: smallvec![ToolExecOutput::text(text, None)],
            is_error: true,
            background_task_id: None,
            followup_items: SmallVec::new(),
            discovered_tools: SmallVec::new(),
            skip_truncation: false,
        }
    }

    #[must_use]
    pub fn backgrounded(task_id: TaskId, text: impl Into<Arc<str>>) -> Self {
        Self {
            content: smallvec![ToolExecOutput::text(text, None)],
            is_error: false,
            background_task_id: Some(task_id),
            followup_items: SmallVec::new(),
            discovered_tools: SmallVec::new(),
            skip_truncation: false,
        }
    }
}
