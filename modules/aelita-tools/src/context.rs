//! 工具执行上下文、只读类型化服务容器与结构化输出载体（全程零锁、零拷贝借用）。

use aelita_events::{Event, Observation, ToolProgress};
use aelita_types::basic_types::ToolExecOutput;
use aelita_types::context::UserItem;
use aelita_types::id::{SessionId, TaskId, ToolCallId, ToolName, TurnIndex};
use rustc_hash::FxHashMap;
use smallvec::{SmallVec, smallvec};
use std::any::{Any, TypeId};
use std::fmt::{self, Debug, Formatter};
use std::sync::Arc;
use tokio_util::sync::CancellationToken;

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
            .and_then(|e| e.downcast_ref::<T>())
    }
    #[must_use]
    pub fn find_arc<T: Send + Sync + 'static>(&self) -> Option<Arc<T>> {
        let entry = self.entries.get(&TypeId::of::<T>())?;
        #[allow(clippy::manual_ok_err)]
        match Arc::clone(entry).downcast::<T>() {
            Ok(s) => Some(s),
            Err(_returned) => None,
        }
    }
    #[must_use]
    pub fn with_added<T: Send + Sync + 'static>(&self, service: Arc<T>) -> Self {
        let mut entries = FxHashMap::with_capacity_and_hasher(
            self.entries.len().saturating_add(1),
            Default::default(),
        );
        entries.extend(self.entries.iter().map(|(&k, v)| (k, Arc::clone(v))));
        let _prev = entries.insert(TypeId::of::<T>(), service);
        Self { entries }
    }
}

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
    pub fn noop(turn: TurnIndex, id: ToolCallId, name: ToolName, ordinal: u32) -> Self {
        Self::new(None, turn, id, name, ordinal)
    }
    #[must_use]
    pub fn is_enabled(&self) -> bool {
        self.observation.is_some()
    }
    pub fn emit(&self, progress: ToolProgress) {
        let Some(tx) = self.observation.as_ref() else {
            return;
        };
        let max_cap = tx.max_capacity();
        if max_cap > 1 && tx.capacity() <= max_cap / 2 {
            return;
        }
        drop(tx.try_send(Event::ToolCallProgress {
            turn: self.turn,
            tool_call_id: self.tool_call_id.clone(),
            tool_name: self.tool_name.clone(),
            ordinal: self.ordinal,
            progress,
        }));
    }
}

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

#[derive(Debug)]
pub struct ToolOutput {
    pub content: SmallVec<[ToolExecOutput; 2]>,
    pub is_error: bool,
    pub background_task_id: Option<TaskId>,
    pub followup_items: SmallVec<[UserItem; 1]>,
    pub discovered_tools: SmallVec<[ToolName; 4]>,
    pub skip_truncation: bool,
}

impl ToolOutput {
    fn with_text(
        text: impl Into<Arc<str>>,
        is_error: bool,
        background_task_id: Option<TaskId>,
    ) -> Self {
        Self {
            content: smallvec![ToolExecOutput::text(text, None)],
            is_error,
            background_task_id,
            followup_items: SmallVec::new(),
            discovered_tools: SmallVec::new(),
            skip_truncation: false,
        }
    }
    #[must_use]
    pub fn ok_text(text: impl Into<Arc<str>>) -> Self {
        Self::with_text(text, false, None)
    }
    #[must_use]
    pub fn error_text(text: impl Into<Arc<str>>) -> Self {
        Self::with_text(text, true, None)
    }
    #[must_use]
    pub fn backgrounded(task_id: TaskId, text: impl Into<Arc<str>>) -> Self {
        Self::with_text(text, false, Some(task_id))
    }
}
