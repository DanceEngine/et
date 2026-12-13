//! 在 AgentLoop 的提交点保存窗口。其他拦截点仍由宿主裁决。

use aelita_absolute_path::AbsolutePathBuf;
use aelita_hooks::{
    AfterCompactParams, BeforeCompactAction, BeforeCompactParams, BoxFuture, ChangeDecision,
    ConfigChangeParams, ContextHookAction, Hook, HookDecision, LoopEndParams, LoopStartParams,
    PostToolAction, PostToolParams, PreToolAction, PreToolParams, PromptSubmitAction,
    PromptSubmitParams, ToolDeniedParams, ToolsUpdateParams, TurnEndParams, TurnErrorParams,
    TurnStartParams,
};
use aelita_types::context::Context;
use aelita_types::id::HookName;

use crate::storage::{self, StorageError, WriteMode};

/// 追加改变长度，原位修改和截断改变 append_epoch。成功压缩总会显式提交。
fn mark(context: &Context) -> (usize, u64) {
    (context.len(), context.append_epoch())
}

pub(super) struct Persist<'a> {
    host: &'a mut dyn Hook,
    path: &'a AbsolutePathBuf,
    saved: (usize, u64),
    error: Option<StorageError>,
    pub changed: bool,
    pub compacted: bool,
}

impl<'a> Persist<'a> {
    pub fn new(host: &'a mut dyn Hook, path: &'a AbsolutePathBuf, context: &Context) -> Self {
        Self {
            host,
            path,
            saved: mark(context),
            error: None,
            changed: false,
            compacted: false,
        }
    }

    async fn commit(&mut self, context: &Context) {
        if self.error.is_some() {
            return;
        }
        match storage::save(self.path, context, WriteMode::Update).await {
            Ok(()) => {
                self.saved = mark(context);
                self.changed = true;
            }
            Err(error) => self.error = Some(error),
        }
    }

    /// 取消和模型失败可能只追加了输入。先保留原始写盘错误，避免重试掩盖失败。
    pub async fn finish(&mut self, context: &Context) -> Result<(), StorageError> {
        if self.saved != mark(context) {
            self.commit(context).await;
        }
        match self.error.take() {
            Some(error) => Err(error),
            None => Ok(()),
        }
    }
}

impl Hook for Persist<'_> {
    fn name(&self) -> &HookName {
        self.host.name()
    }

    fn on_turn_end<'a>(&'a mut self, params: TurnEndParams<'a>) -> BoxFuture<'a, HookDecision> {
        Box::pin(async move {
            self.commit(params.context).await;
            let action = self.host.on_turn_end(params).await;
            match &self.error {
                Some(error) => HookDecision::Abort(error.to_string()),
                None => action,
            }
        })
    }

    fn after_compact<'a>(
        &'a mut self,
        params: AfterCompactParams<'a>,
    ) -> BoxFuture<'a, ContextHookAction> {
        Box::pin(async move {
            self.commit(params.context).await;
            self.compacted = true;
            let action = self.host.after_compact(params).await;
            match &self.error {
                Some(error) => ContextHookAction::Abort(error.to_string()),
                None => action,
            }
        })
    }

    fn on_config_change<'a>(
        &'a mut self,
        params: ConfigChangeParams<'a>,
    ) -> BoxFuture<'a, ChangeDecision> {
        self.host.on_config_change(params)
    }

    fn on_tools_update<'a>(
        &'a mut self,
        params: ToolsUpdateParams<'a>,
    ) -> BoxFuture<'a, ChangeDecision> {
        self.host.on_tools_update(params)
    }

    fn on_loop_start<'a>(
        &'a mut self,
        params: LoopStartParams<'a>,
    ) -> BoxFuture<'a, ContextHookAction> {
        self.host.on_loop_start(params)
    }

    fn on_loop_end<'a>(&'a mut self, params: LoopEndParams<'a>) -> BoxFuture<'a, ()> {
        self.host.on_loop_end(params)
    }

    fn on_prompt_submit<'a>(
        &'a mut self,
        params: PromptSubmitParams<'a>,
    ) -> BoxFuture<'a, PromptSubmitAction> {
        self.host.on_prompt_submit(params)
    }

    fn on_turn_start<'a>(
        &'a mut self,
        params: TurnStartParams<'a>,
    ) -> BoxFuture<'a, ContextHookAction> {
        self.host.on_turn_start(params)
    }

    fn on_turn_error<'a>(&'a mut self, params: TurnErrorParams<'a>) -> BoxFuture<'a, HookDecision> {
        self.host.on_turn_error(params)
    }

    fn before_compact<'a>(
        &'a mut self,
        params: BeforeCompactParams<'a>,
    ) -> BoxFuture<'a, BeforeCompactAction> {
        self.host.before_compact(params)
    }

    fn on_pre_tool_use<'a>(
        &'a mut self,
        params: PreToolParams<'a>,
    ) -> BoxFuture<'a, PreToolAction> {
        self.host.on_pre_tool_use(params)
    }

    fn on_post_tool_use<'a>(
        &'a mut self,
        params: PostToolParams<'a>,
    ) -> BoxFuture<'a, PostToolAction> {
        self.host.on_post_tool_use(params)
    }

    fn on_tool_denied<'a>(&'a mut self, params: ToolDeniedParams<'a>) -> BoxFuture<'a, ()> {
        self.host.on_tool_denied(params)
    }
}
