//! Aelita 统一单所有权零锁 `Hook` 核心契约、空实现与无锁顺序组合。

use std::future;

use aelita_types::basic_types::{ToolExecOutput, ToolInput};
use aelita_types::id::HookName;
use futures::future::BoxFuture;

use crate::action::{
    BeforeCompactAction, ChangeDecision, ContextHookAction, HookDecision, PostToolAction,
    PreToolAction, PromptSubmitAction,
};
use crate::params::{
    AfterCompactParams, BeforeCompactParams, ConfigChangeParams, LoopEndParams, LoopStartParams,
    ModeChangeParams, PostToolParams, PreToolParams, PromptSubmitParams, SessionEndParams,
    SessionStartParams, ToolDeniedParams, ToolsUpdateParams, TurnEndParams, TurnErrorParams,
    TurnStartParams,
};

/// Aelita 统一单所有权零锁干预契约（覆盖 Session、Loop、Prompt、Turn、Compaction 与 Tool 全链路）。
///
/// 除 [`Hook::name`] 外所有拦截点默认透传；所有历史感知参数均以只读 `&Context` 传入，
/// 且没有任何拦截点可触发额外循环续跑。
pub trait Hook: Send {
    /// 用于日志与诊断的强类型稳定名称。
    fn name(&self) -> &HookName;

    /// 会话创建或冷恢复启动前调用一次。
    fn on_session_start<'a>(
        &'a mut self,
        _params: SessionStartParams<'a>,
    ) -> BoxFuture<'a, ContextHookAction> {
        Box::pin(future::ready(ContextHookAction::Proceed))
    }

    /// 会话关闭退出时调用一次（不可阻断关闭；内存淘汰不触发）。
    fn on_session_end<'a>(&'a mut self, _params: SessionEndParams<'a>) -> BoxFuture<'a, ()> {
        Box::pin(future::ready(()))
    }

    /// 会话切换运行模式前调用。
    fn on_mode_change<'a>(
        &'a mut self,
        _params: ModeChangeParams<'a>,
    ) -> BoxFuture<'a, ChangeDecision> {
        Box::pin(future::ready(ChangeDecision::Allow))
    }

    /// 应用模型、推理或循环配置变更前调用。
    fn on_config_change<'a>(
        &'a mut self,
        _params: ConfigChangeParams<'a>,
    ) -> BoxFuture<'a, ChangeDecision> {
        Box::pin(future::ready(ChangeDecision::Allow))
    }

    /// 切换活跃工具注册表前调用。
    fn on_tools_update<'a>(
        &'a mut self,
        _params: ToolsUpdateParams<'a>,
    ) -> BoxFuture<'a, ChangeDecision> {
        Box::pin(future::ready(ChangeDecision::Allow))
    }

    /// 首轮 Turn 开始前调用一次。
    fn on_loop_start<'a>(
        &'a mut self,
        _params: LoopStartParams<'a>,
    ) -> BoxFuture<'a, ContextHookAction> {
        Box::pin(future::ready(ContextHookAction::Proceed))
    }

    /// 循环统一收尾时调用一次（无论正常完成、中止、取消还是出错）。
    fn on_loop_end<'a>(&'a mut self, _params: LoopEndParams<'a>) -> BoxFuture<'a, ()> {
        Box::pin(future::ready(()))
    }

    /// 用户 `Prompt` 从队列领取、写入上下文前调用。
    fn on_prompt_submit<'a>(
        &'a mut self,
        _params: PromptSubmitParams<'a>,
    ) -> BoxFuture<'a, PromptSubmitAction> {
        Box::pin(future::ready(PromptSubmitAction::Proceed))
    }

    /// 已调度的单轮 Turn 开始前调用（压缩与模型采样之前）。
    fn on_turn_start<'a>(
        &'a mut self,
        _params: TurnStartParams<'a>,
    ) -> BoxFuture<'a, ContextHookAction> {
        Box::pin(future::ready(ContextHookAction::Proceed))
    }

    /// 单轮 Turn 完成且条目提交至上下文后、循环判定停止条件前调用。
    fn on_turn_end<'a>(&'a mut self, _params: TurnEndParams<'a>) -> BoxFuture<'a, HookDecision> {
        Box::pin(future::ready(HookDecision::Proceed))
    }

    /// 单轮 Turn 执行出错、进入循环内置恢复策略前调用。
    fn on_turn_error<'a>(
        &'a mut self,
        _params: TurnErrorParams<'a>,
    ) -> BoxFuture<'a, HookDecision> {
        Box::pin(future::ready(HookDecision::Proceed))
    }

    /// 上下文压缩执行前调用（自动压缩与手动压缩共用）。
    fn before_compact<'a>(
        &'a mut self,
        _params: BeforeCompactParams<'a>,
    ) -> BoxFuture<'a, BeforeCompactAction> {
        Box::pin(future::ready(BeforeCompactAction::Proceed))
    }

    /// 上下文压缩完成后调用（自动压缩与手动压缩共用）。
    fn after_compact<'a>(
        &'a mut self,
        _params: AfterCompactParams<'a>,
    ) -> BoxFuture<'a, ContextHookAction> {
        Box::pin(future::ready(ContextHookAction::Proceed))
    }

    /// 本地工具调用进入 `ToolPermission` 裁决与执行前调用。
    fn on_pre_tool_use<'a>(
        &'a mut self,
        _params: PreToolParams<'a>,
    ) -> BoxFuture<'a, PreToolAction> {
        Box::pin(future::ready(PreToolAction::Proceed))
    }

    /// 单条本地工具执行完成后、写入上下文前调用。
    fn on_post_tool_use<'a>(
        &'a mut self,
        _params: PostToolParams<'a>,
    ) -> BoxFuture<'a, PostToolAction> {
        Box::pin(future::ready(PostToolAction::Proceed))
    }

    /// 本地工具调用被 Hook、权限策略、用户或取消拒绝时调用。
    fn on_tool_denied<'a>(&'a mut self, _params: ToolDeniedParams<'a>) -> BoxFuture<'a, ()> {
        Box::pin(future::ready(()))
    }
}

/// 不执行任何干预的空 Hook 实现。
#[derive(Debug, PartialEq, Eq)]
pub struct NoopHook {
    pub name: HookName,
}

impl Hook for NoopHook {
    fn name(&self) -> &HookName {
        &self.name
    }
}

/// 按注册顺序执行的无锁 Hook 列表。
pub struct HookList<H: Hook + ?Sized = dyn Hook> {
    pub name: HookName,
    pub hooks: Vec<Box<H>>,
}

impl<H: Hook + ?Sized> Hook for HookList<H> {
    fn name(&self) -> &HookName {
        &self.name
    }

    fn on_session_start<'a>(
        &'a mut self,
        params: SessionStartParams<'a>,
    ) -> BoxFuture<'a, ContextHookAction> {
        Box::pin(async move {
            let mut injections = Vec::new();
            for hook in self.hooks.iter_mut() {
                match hook.on_session_start(params).await {
                    ContextHookAction::Proceed => {
                        // 当前 Hook 无注入与中止决策，继续按序执行后续 Hook。
                    }
                    ContextHookAction::Inject(mut items) => {
                        injections.append(&mut items);
                    }
                    ContextHookAction::Abort(reason) => {
                        return ContextHookAction::Abort(reason);
                    }
                }
            }
            if injections.is_empty() {
                ContextHookAction::Proceed
            } else {
                ContextHookAction::Inject(injections)
            }
        })
    }

    fn on_session_end<'a>(&'a mut self, params: SessionEndParams<'a>) -> BoxFuture<'a, ()> {
        Box::pin(async move {
            for hook in self.hooks.iter_mut() {
                hook.on_session_end(params).await;
            }
        })
    }

    fn on_mode_change<'a>(
        &'a mut self,
        params: ModeChangeParams<'a>,
    ) -> BoxFuture<'a, ChangeDecision> {
        Box::pin(async move {
            for hook in self.hooks.iter_mut() {
                match hook.on_mode_change(params).await {
                    ChangeDecision::Allow => {
                        // 当前 Hook 允许切换模式，继续执行后续 Hook。
                    }
                    ChangeDecision::Reject(reason) => {
                        return ChangeDecision::Reject(reason);
                    }
                }
            }
            ChangeDecision::Allow
        })
    }

    fn on_config_change<'a>(
        &'a mut self,
        params: ConfigChangeParams<'a>,
    ) -> BoxFuture<'a, ChangeDecision> {
        Box::pin(async move {
            for hook in self.hooks.iter_mut() {
                match hook.on_config_change(params).await {
                    ChangeDecision::Allow => {
                        // 当前 Hook 允许应用配置变更，继续执行后续 Hook。
                    }
                    ChangeDecision::Reject(reason) => {
                        return ChangeDecision::Reject(reason);
                    }
                }
            }
            ChangeDecision::Allow
        })
    }

    fn on_tools_update<'a>(
        &'a mut self,
        params: ToolsUpdateParams<'a>,
    ) -> BoxFuture<'a, ChangeDecision> {
        Box::pin(async move {
            for hook in self.hooks.iter_mut() {
                match hook.on_tools_update(params).await {
                    ChangeDecision::Allow => {
                        // 当前 Hook 允许更新工具注册表，继续执行后续 Hook。
                    }
                    ChangeDecision::Reject(reason) => {
                        return ChangeDecision::Reject(reason);
                    }
                }
            }
            ChangeDecision::Allow
        })
    }

    fn on_loop_start<'a>(
        &'a mut self,
        params: LoopStartParams<'a>,
    ) -> BoxFuture<'a, ContextHookAction> {
        Box::pin(async move {
            let mut injections = Vec::new();
            for hook in self.hooks.iter_mut() {
                match hook.on_loop_start(params).await {
                    ContextHookAction::Proceed => {
                        // 当前 Hook 无注入与中止决策，继续按序执行后续 Hook。
                    }
                    ContextHookAction::Inject(mut items) => {
                        injections.append(&mut items);
                    }
                    ContextHookAction::Abort(reason) => {
                        return ContextHookAction::Abort(reason);
                    }
                }
            }
            if injections.is_empty() {
                ContextHookAction::Proceed
            } else {
                ContextHookAction::Inject(injections)
            }
        })
    }

    fn on_loop_end<'a>(&'a mut self, params: LoopEndParams<'a>) -> BoxFuture<'a, ()> {
        Box::pin(async move {
            for hook in self.hooks.iter_mut() {
                hook.on_loop_end(params).await;
            }
        })
    }

    fn on_prompt_submit<'a>(
        &'a mut self,
        params: PromptSubmitParams<'a>,
    ) -> BoxFuture<'a, PromptSubmitAction> {
        Box::pin(async move {
            let mut injections = Vec::new();
            for hook in self.hooks.iter_mut() {
                match hook.on_prompt_submit(params).await {
                    PromptSubmitAction::Proceed => {
                        // 当前 Hook 放行该 Prompt，继续执行后续 Hook。
                    }
                    PromptSubmitAction::Inject(mut items) => {
                        injections.append(&mut items);
                    }
                    PromptSubmitAction::Block(reason) => {
                        return PromptSubmitAction::Block(reason);
                    }
                    PromptSubmitAction::Abort(reason) => {
                        return PromptSubmitAction::Abort(reason);
                    }
                }
            }
            if injections.is_empty() {
                PromptSubmitAction::Proceed
            } else {
                PromptSubmitAction::Inject(injections)
            }
        })
    }

    fn on_turn_start<'a>(
        &'a mut self,
        params: TurnStartParams<'a>,
    ) -> BoxFuture<'a, ContextHookAction> {
        Box::pin(async move {
            let mut injections = Vec::new();
            for hook in self.hooks.iter_mut() {
                match hook.on_turn_start(params).await {
                    ContextHookAction::Proceed => {
                        // 当前 Hook 无注入与中止决策，继续按序执行后续 Hook。
                    }
                    ContextHookAction::Inject(mut items) => {
                        injections.append(&mut items);
                    }
                    ContextHookAction::Abort(reason) => {
                        return ContextHookAction::Abort(reason);
                    }
                }
            }
            if injections.is_empty() {
                ContextHookAction::Proceed
            } else {
                ContextHookAction::Inject(injections)
            }
        })
    }

    fn on_turn_end<'a>(&'a mut self, params: TurnEndParams<'a>) -> BoxFuture<'a, HookDecision> {
        Box::pin(async move {
            for hook in self.hooks.iter_mut() {
                match hook.on_turn_end(params).await {
                    HookDecision::Proceed => {
                        // 当前 Hook 放行，继续按序执行后续 Hook。
                    }
                    HookDecision::Abort(reason) => {
                        return HookDecision::Abort(reason);
                    }
                }
            }
            HookDecision::Proceed
        })
    }

    fn on_turn_error<'a>(&'a mut self, params: TurnErrorParams<'a>) -> BoxFuture<'a, HookDecision> {
        Box::pin(async move {
            for hook in self.hooks.iter_mut() {
                match hook.on_turn_error(params).await {
                    HookDecision::Proceed => {
                        // 当前 Hook 放行，继续按序执行后续 Hook。
                    }
                    HookDecision::Abort(reason) => {
                        return HookDecision::Abort(reason);
                    }
                }
            }
            HookDecision::Proceed
        })
    }

    fn before_compact<'a>(
        &'a mut self,
        params: BeforeCompactParams<'a>,
    ) -> BoxFuture<'a, BeforeCompactAction> {
        Box::pin(async move {
            let mut instructions: Option<String> = None;
            for hook in self.hooks.iter_mut() {
                let current_instructions = instructions.as_deref().or(params.custom_instructions);
                let step_params = BeforeCompactParams {
                    custom_instructions: current_instructions,
                    ..params
                };
                match hook.before_compact(step_params).await {
                    BeforeCompactAction::Proceed => {
                        // 当前 Hook 不改动压缩策略，继续执行后续 Hook。
                    }
                    BeforeCompactAction::WithInstructions(extra) => {
                        if !extra.trim().is_empty() {
                            match instructions.as_mut() {
                                Some(merged) => {
                                    merged.push('\n');
                                    merged.push_str(&extra);
                                }
                                None => {
                                    instructions = Some(extra);
                                }
                            }
                        }
                    }
                    BeforeCompactAction::Skip => {
                        return BeforeCompactAction::Skip;
                    }
                    BeforeCompactAction::Abort(reason) => {
                        return BeforeCompactAction::Abort(reason);
                    }
                }
            }
            match instructions {
                Some(merged) => BeforeCompactAction::WithInstructions(merged),
                None => BeforeCompactAction::Proceed,
            }
        })
    }

    fn after_compact<'a>(
        &'a mut self,
        params: AfterCompactParams<'a>,
    ) -> BoxFuture<'a, ContextHookAction> {
        Box::pin(async move {
            let mut injections = Vec::new();
            for hook in self.hooks.iter_mut() {
                match hook.after_compact(params).await {
                    ContextHookAction::Proceed => {
                        // 当前 Hook 无注入与中止决策，继续按序执行后续 Hook。
                    }
                    ContextHookAction::Inject(mut items) => {
                        injections.append(&mut items);
                    }
                    ContextHookAction::Abort(reason) => {
                        return ContextHookAction::Abort(reason);
                    }
                }
            }
            if injections.is_empty() {
                ContextHookAction::Proceed
            } else {
                ContextHookAction::Inject(injections)
            }
        })
    }

    fn on_pre_tool_use<'a>(
        &'a mut self,
        params: PreToolParams<'a>,
    ) -> BoxFuture<'a, PreToolAction> {
        Box::pin(async move {
            let mut rewritten: Option<ToolInput> = None;
            for hook in self.hooks.iter_mut() {
                let (current_input, current_raw_arguments) = match &rewritten {
                    Some(updated) => (updated, None),
                    None => (params.input, params.raw_arguments),
                };
                let step_params = PreToolParams {
                    input: current_input,
                    raw_arguments: current_raw_arguments,
                    ..params
                };
                match hook.on_pre_tool_use(step_params).await {
                    PreToolAction::Proceed => {
                        // 当前 Hook 未改写也未拒绝，继续执行后续 Hook。
                    }
                    PreToolAction::RewriteInput(next_input) => {
                        rewritten = Some(next_input);
                    }
                    PreToolAction::Deny(reason) => {
                        return PreToolAction::Deny(reason);
                    }
                }
            }
            match rewritten {
                Some(updated) => PreToolAction::RewriteInput(updated),
                None => PreToolAction::Proceed,
            }
        })
    }

    fn on_post_tool_use<'a>(
        &'a mut self,
        params: PostToolParams<'a>,
    ) -> BoxFuture<'a, PostToolAction> {
        Box::pin(async move {
            let mut replaced: Option<Vec<ToolExecOutput>> = None;
            for hook in self.hooks.iter_mut() {
                let current_output = match replaced.as_deref() {
                    Some(updated) => updated,
                    None => params.output,
                };
                let step_params = PostToolParams {
                    output: current_output,
                    ..params
                };
                match hook.on_post_tool_use(step_params).await {
                    PostToolAction::Proceed => {
                        // 当前 Hook 保持工具输出不变，继续执行后续 Hook。
                    }
                    PostToolAction::ReplaceOutput(next_output) => {
                        replaced = Some(next_output);
                    }
                    PostToolAction::Deny(reason) => {
                        return PostToolAction::Deny(reason);
                    }
                    PostToolAction::Abort(reason) => {
                        return PostToolAction::Abort(reason);
                    }
                }
            }
            match replaced {
                Some(updated) => PostToolAction::ReplaceOutput(updated),
                None => PostToolAction::Proceed,
            }
        })
    }

    fn on_tool_denied<'a>(&'a mut self, params: ToolDeniedParams<'a>) -> BoxFuture<'a, ()> {
        Box::pin(async move {
            for hook in self.hooks.iter_mut() {
                hook.on_tool_denied(params).await;
            }
        })
    }
}
