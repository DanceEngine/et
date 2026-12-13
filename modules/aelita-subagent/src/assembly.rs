//! 新建、分支首次唤醒和空闲恢复共用的宿主装配参数。
use std::future::ready;
use std::num::NonZeroU32;
use std::sync::Arc;

use aelita_absolute_path::AbsolutePathBuf;
use aelita_compaction::util::token::estimate_tool_defs_tokens;
use aelita_compaction::v1::{V1Config, evaluate_model_switch};
use aelita_compaction::{CompactionState, CompactionTools, ModelSwitchAction, ModelWindowSpec};
use aelita_hooks::{BoxFuture, ContextHookAction, Hook, HookList, SessionStartParams};
use aelita_permission::{PermissionMode, PermissionSession};
use aelita_session::{SessionConfig, SessionRuntime};
use aelita_session_manager::PreparedSession;
use aelita_tool_executor::{ToolBinding, ToolSet};
use aelita_tools::ToolRegistry;
use aelita_types::id::{HookName, PromptId, PromptSegmentSource, SessionId, ToolName};
use aelita_types::prompt::{SystemPrompt, SystemPromptSegment};

use crate::{Client, Error, tools};

pub(crate) const PORTABLE_REQUIRED: &str = "分支需要便携摘要，请使用空窗口或兼容模型";

pub struct Preparation {
    pub agent_id: SessionId,
    pub parent_id: SessionId,
    pub assignment_id: PromptId,
    pub role: Arc<str>,
    pub model: String,
    pub interactive: bool,
    pub(crate) path: AbsolutePathBuf,
    pub(crate) permission: PermissionSession,
    pub(crate) mode: PermissionMode,
    pub(crate) client: Client,
    pub(crate) source: Option<Arc<ModelWindowSpec>>,
    pub(crate) max_turns: Option<NonZeroU32>,
}

impl Preparation {
    /// 只装入获准绑定，延迟检索也应使用返回的 ToolSet 的目录。
    /// ToolBinding 隐藏定义，宿主使用安装时的键和目录选择候选，装配时再查实际规范名。
    pub fn tool_set<C: Send + 'static>(
        &self,
        registry: &ToolRegistry,
        bindings: impl IntoIterator<Item = (ToolName, ToolBinding<C>)>,
    ) -> Result<Arc<ToolSet<C>>, Error> {
        let mut enabled = Vec::new();
        for (key, binding) in bindings {
            let descriptor = registry
                .get(key.as_str())
                .ok_or_else(|| Error::Config(format!("未安装工具 {key}")))?;
            if self.permission.allows_tool(descriptor) {
                enabled.push(binding);
            }
        }
        enabled.extend(tools::bindings(&self.client, Some(&self.permission))?);
        let tools = ToolSet::build(enabled)?;
        Ok(tools)
    }

    /// 宿主按 model 键读取完整配置。闭包取得独占权限和已筛选目录，供其原有运行时工厂移交。
    pub fn assemble<C: Send + 'static>(
        self,
        mut config: SessionConfig,
        tools: Arc<ToolSet<C>>,
        compaction: V1Config,
        build: impl FnOnce(PermissionSession, Arc<ToolSet<C>>) -> SessionRuntime<C>,
    ) -> Result<PreparedSession<C>, Error> {
        let catalog = &self.client.parent.scope.catalog;
        let def = &catalog
            .roles
            .get(&self.role)
            .ok_or(Error::Unavailable)?
            .definition;
        if config.context_path != self.path || config.run.window != *self.client.current {
            return Err(Error::Config(format!(
                "会话 {} 的窗口路径或模型配置与登记不符",
                self.agent_id
            )));
        }
        if config.mode.extension.is_some() {
            return Err(Error::Config("子会话需要基础模式".into()));
        }
        config.permission_mode = self.mode;
        let run = &mut config.run;
        run.limits.max_turns = [run.limits.max_turns, self.max_turns, def.max_turns]
            .into_iter()
            .flatten()
            .min();
        let source = PromptSegmentSource::try_new(self.role)
            .map_err(|error| Error::Config(error.to_string()))?;
        let mut segments = Vec::new();
        for prompt in run.system.iter() {
            segments.extend_from_slice(&prompt.segments);
        }
        segments.push(SystemPromptSegment::new(
            source,
            Arc::clone(&def.instructions),
        ));
        run.system = Some(Arc::new(SystemPrompt::new(segments)));
        // 只投影 Direct，执行目录和搜索目录仍保留允许的 Deferred 和 Hidden。
        let mut defs = Vec::new();
        for tool in tools.registry().iter() {
            if !self.permission.allows_tool(tool) {
                return Err(Error::Denied(format!("未获准工具 {}", tool.spec().name)));
            }
        }
        defs.extend(tools.registry().direct().map(|tool| tool.spec().clone()));
        run.tools = (!defs.is_empty()).then(|| CompactionTools {
            precomputed_wire_bytes: estimate_tool_defs_tokens(Some(&defs), 1),
            defs: Arc::new(defs),
        });
        let mut runtime = build(self.permission, tools);
        if !self.interactive {
            runtime.approvals = None;
        }
        // Manager 已读取真实分支窗口，此时能使用 Session 冷启动相同的初始压缩状态。
        match self.source {
            Some(source) => {
                let name = HookName::try_new(Arc::from("subagent.history"))
                    .map_err(|e| Error::Config(e.to_string()))?;
                let check = CheckHistory {
                    name: name.clone(),
                    source,
                    target: self.client.current,
                    compaction,
                };
                runtime.hooks = Box::new(HookList::<dyn Hook> {
                    name,
                    hooks: vec![Box::new(check), runtime.hooks],
                });
            }
            None => { /* 同一模型或独立窗口无需跨模型检查。 */ }
        }
        Ok(PreparedSession {
            config,
            runtime,
            answers: Vec::new(),
        })
    }
}

struct CheckHistory {
    name: HookName,
    source: Arc<ModelWindowSpec>,
    target: Arc<ModelWindowSpec>,
    compaction: V1Config,
}

impl Hook for CheckHistory {
    fn name(&self) -> &HookName {
        &self.name
    }

    fn on_session_start<'a>(
        &'a mut self,
        params: SessionStartParams<'a>,
    ) -> BoxFuture<'a, ContextHookAction> {
        let action = match evaluate_model_switch(
            params.context,
            &CompactionState::default(),
            &self.source,
            &self.target,
            &self.compaction,
        ) {
            ModelSwitchAction::None => ContextHookAction::Proceed,
            ModelSwitchAction::PreCompactPortable(reason) => {
                tracing::warn!(?reason, "子代理分支需要便携摘要");
                ContextHookAction::Abort(PORTABLE_REQUIRED.into())
            }
        };
        Box::pin(ready(action))
    }
}
