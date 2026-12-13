//! 在 AgentLoop 的提交点保存窗口。扩展只接收通过宿主门禁的输入和工具事实。

use std::time::Instant;

use aelita_absolute_path::AbsolutePathBuf;
use aelita_hooks::{
    AfterCompactParams, BeforeCompactAction, BeforeCompactParams, BoxFuture, ChangeDecision,
    ConfigChangeParams, ContextHookAction, Hook, HookDecision, LoopEndParams, LoopStartParams,
    PostToolAction, PostToolParams, PreToolAction, PreToolParams, PromptSubmitAction,
    PromptSubmitParams, ToolDeniedParams, ToolsUpdateParams, TurnEndParams, TurnErrorParams,
    TurnStartParams,
};
use aelita_types::context::Context;
use aelita_types::id::{DurationMs, HookName, TurnIndex};
use aelita_types::protocol::Usage;
use tokio::sync::mpsc;

use crate::storage::{self, StorageError, WriteMode};
use crate::{ModeExtension, Session};

/// 追加改变长度，原位修改和截断改变 append_epoch。成功压缩总会显式提交。
fn mark(context: &Context) -> (usize, u64) {
    (context.len(), context.append_epoch())
}

pub(super) struct Persist<'a> {
    host: &'a mut dyn Hook,
    mode: Option<&'a mut (dyn ModeExtension + 'static)>,
    usage: Usage,
    // 采样完成先于工具结果提交。每个请求的读数只消费一次。
    samples: Option<mpsc::Receiver<(TurnIndex, Usage)>>,
    charged: Option<TurnIndex>,
    measured: Instant,
    path: &'a AbsolutePathBuf,
    saved: (usize, u64),
    error: Option<StorageError>,
    previous_len: usize,
    encoded: Option<Vec<u8>>,
    pub compacted: bool,
}

impl<'a> Persist<'a> {
    pub fn new(
        host: &'a mut dyn Hook,
        mode: Option<&'a mut (dyn ModeExtension + 'static)>,
        path: &'a AbsolutePathBuf,
        session: &Session,
        samples: Option<mpsc::Receiver<(TurnIndex, Usage)>>,
    ) -> Self {
        Self {
            host,
            mode,
            usage: session.state.total_usage,
            samples,
            charged: None,
            measured: Instant::now(),
            path,
            saved: mark(&session.state.context),
            error: None,
            previous_len: session.encoded_len,
            encoded: None,
            compacted: false,
        }
    }

    /// 工具提交前结算本次采样，轮末累计值负责压缩、重试和取消的差额。
    fn observe(&mut self, current: Usage) {
        let previous = self.usage;
        self.usage = current;
        let Some(mode) = self.mode.as_mut() else {
            return;
        };
        let now = Instant::now();
        mode.on_usage(previous, current, DurationMs::from(now - self.measured));
        self.measured = now;
    }

    async fn sample(&mut self, turn: TurnIndex) {
        if self.charged == Some(turn) {
            return;
        }
        let Some(samples) = &mut self.samples else {
            return;
        };
        while let Some((index, cost)) = samples.recv().await {
            if index == turn {
                self.charged = Some(turn);
                self.observe(self.usage + cost);
                break;
            }
        }
    }

    async fn commit(&mut self, context: &Context) {
        if self.error.is_some() {
            return;
        }
        // 仅在实际写盘时分配。第一次按上次窗口长度预留，后续轮次直接复用。
        let buffer = self.encoded.take().or_else(|| {
            (self.saved.0 != 0 && self.previous_len != 0)
                .then(|| Vec::with_capacity(self.previous_len.next_power_of_two()))
        });
        match storage::save(self.path, context, WriteMode::Update, buffer).await {
            Ok(bytes) => {
                self.saved = mark(context);
                self.encoded = Some(bytes);
            }
            Err(error) => self.error = Some(error),
        }
    }

    /// 取消和模型失败可能只追加了输入。先保留原始写盘错误，避免重试掩盖失败。
    pub async fn finish(&mut self, context: &Context) -> Result<Option<usize>, StorageError> {
        if self.saved != mark(context) {
            self.commit(context).await;
        }
        match self.error.take() {
            Some(error) => Err(error),
            None => Ok(self.encoded.as_ref().map(Vec::len)),
        }
    }
}

impl Hook for Persist<'_> {
    fn name(&self) -> &HookName {
        self.host.name()
    }

    fn on_turn_end<'a>(&'a mut self, params: TurnEndParams<'a>) -> BoxFuture<'a, HookDecision> {
        Box::pin(async move {
            self.sample(params.turn).await;
            self.observe(params.total_usage);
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
            // 压缩后新窗口可能大幅缩小，立即归还旧窗口的编码空间。
            self.encoded = None;
            self.previous_len = 0;
            self.commit(params.context).await;
            self.compacted = true;
            let mut action = self.host.after_compact(params).await;
            let mode = match (&self.error, self.mode.as_ref()) {
                (Some(error), _) => return ContextHookAction::Abort(error.to_string()),
                (None, None) => return action,
                (None, Some(mode)) => mode,
            };
            let Some(item) = mode.after_compact() else {
                return action;
            };
            match &mut action {
                ContextHookAction::Proceed => return ContextHookAction::Inject(vec![item]),
                ContextHookAction::Inject(items) => items.push(item),
                ContextHookAction::Abort(_) => return action,
            }
            action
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
        // 仅压缩或中断时没有正常轮末，循环此时已停止。
        if self.usage != params.total_usage {
            self.observe(params.total_usage);
        }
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
        let host = self.host.on_turn_start(params);
        let Some(mode) = self.mode.as_mut() else {
            return host;
        };
        Box::pin(async move {
            match host.await {
                ContextHookAction::Abort(reason) => ContextHookAction::Abort(reason),
                ContextHookAction::Proceed => match mode.before_turn(params.context) {
                    Some(item) => ContextHookAction::Inject(vec![item]),
                    None => ContextHookAction::Proceed,
                },
                ContextHookAction::Inject(mut items) => {
                    items.extend(mode.before_turn(params.context));
                    ContextHookAction::Inject(items)
                }
            }
        })
    }

    fn on_turn_error<'a>(&'a mut self, params: TurnErrorParams<'a>) -> BoxFuture<'a, HookDecision> {
        self.observe(self.usage + params.partial_usage.unwrap_or_default());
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
        if self.mode.is_none() {
            return self.host.on_post_tool_use(params);
        }
        Box::pin(async move {
            self.sample(params.turn).await;
            let action = self.host.on_post_tool_use(params).await;
            let Some(mode) = self.mode.as_mut() else {
                return action;
            };
            if action != PostToolAction::Proceed {
                return action;
            }
            mode.on_tool_result(params)
        })
    }

    fn on_tool_denied<'a>(&'a mut self, params: ToolDeniedParams<'a>) -> BoxFuture<'a, ()> {
        self.host.on_tool_denied(params)
    }
}
