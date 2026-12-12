//! Aelita 统一单所有权零锁 `Hook` 核心契约。

#![deny(clippy::indexing_slicing)]

pub mod action;
pub mod hook;
pub mod params;

pub use action::{
    BeforeCompactAction, ChangeDecision, ConfigChangeEntry, ConfigChangeSource, ContextHookAction,
    ContextInjection, HookDecision, PostToolAction, PreToolAction, PromptSubmitAction,
    SessionCloseReason, SessionStartSource,
};
pub use futures::future::BoxFuture;
pub use hook::{Hook, HookList, NoopHook};
pub use params::{
    AfterCompactParams, BeforeCompactParams, ConfigChangeParams, LoopEndParams, LoopStartParams,
    ModeChangeParams, PostToolParams, PreToolParams, PromptSubmitParams, SessionEndParams,
    SessionStartParams, ToolDeniedParams, ToolsUpdateParams, TurnEndParams, TurnErrorParams,
    TurnStartParams,
};
