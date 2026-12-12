//! 每次更新整体替换请求参数和窗口画像，采样与压缩始终使用同一份配置。

use std::num::NonZeroU32;

use aelita_compaction::{
    CompactionCarryover, CompactionTools, ModelWindowSpec, ReconstructionSnapshot,
};
use aelita_compaction::{CompactionStrategy, CompactionTrigger, ModelSwitchAction};
use aelita_events::{
    ChangeRejected, ChangeTarget, ConfigChange, ConfigChangeSource, ConfigScope, Event,
    LoopOutcome, ModelChanged, SessionConfigChanged, TurnInterruptReason, emit_observation,
};
use aelita_hooks::{ChangeDecision, ConfigChangeEntry, ConfigChangeParams};
use aelita_types::prompt::PromptContent;
use aelita_types::protocol::Usage;

use crate::compaction::{self, Plan, Status};
use crate::{AgentLoop, LoopError, QueueRecord, TurnRequest, turn};

/// 限额由调用方明确给出。长度续写提示直接取自宿主。
pub struct LoopLimits {
    pub max_turns: Option<NonZeroU32>,
    pub max_pause_continuations: u32,
    pub max_length_continuations: u32,
    pub max_overflow_compactions: u8,
    pub max_stream_retries: u32,
    pub max_overload_retries: u32,
    pub max_malformed_tool_retries: u32,
    pub max_doom_loop_retries: u32,
    pub unary_fallback: bool,
}

pub struct LoopConfig<'a> {
    pub request: TurnRequest<'a>,
    pub window: ModelWindowSpec,
    pub limits: LoopLimits,
    pub length_continuation: &'a [PromptContent],
    pub compaction_tools: Option<&'a CompactionTools>,
    pub carryover: Option<&'a CompactionCarryover>,
    pub reconstruction: Option<&'a ReconstructionSnapshot>,
}

/// 变更清单供 Hook 和观测端展示，实际请求只读取通过门禁的配置。
pub struct ConfigUpdate<'a> {
    pub source: ConfigChangeSource,
    pub changes: Vec<ConfigChange>,
    pub next: LoopConfig<'a>,
}

/// 宿主按提交顺序投递，循环只在轮间排空。正在执行的请求通过取消令牌中断。
pub enum LoopCommand<'a> {
    Prompt(QueueRecord),
    Configure(Box<ConfigUpdate<'a>>),
    ForceCompact(Option<String>),
    Interrupt(TurnInterruptReason),
}

/// 序列化、解码和窗口评估必须指向同一个模型。
pub(crate) fn validate(config: &LoopConfig<'_>) -> Result<(), LoopError> {
    let protocol = turn::sampling::protocol(&config.request)?;
    if protocol != config.window.protocol
        || config.request.inference.model != &config.window.model_id
        || config.request.endpoint.base_url.as_str() != config.window.endpoint_url.as_str()
    {
        return Err(LoopError::RequestMismatch);
    }
    Ok(())
}

/// 先让 Hook 审核配置。切换模型需要便携摘要时，仍用旧端点生成，提交后才替换配置。
pub(crate) async fn configure<'cfg>(
    agent: &mut AgentLoop<'_, 'cfg>,
    strategy: &impl CompactionStrategy,
    update: ConfigUpdate<'cfg>,
    cost: &mut Option<Usage>,
) -> Result<Option<LoopOutcome>, LoopError> {
    let ConfigUpdate {
        source,
        changes,
        next,
    } = update;
    let turn = Some(agent.state.next_turn);
    let switching = agent.config.window.model_id != next.window.model_id
        || agent.config.window.protocol != next.window.protocol
        || agent.config.window.endpoint_url != next.window.endpoint_url;
    let change = if switching {
        ChangeTarget::Model
    } else {
        ChangeTarget::Configuration
    };
    let entries: Vec<_> = changes
        .iter()
        .map(|item| ConfigChangeEntry {
            key: &item.key,
            previous: item.previous.as_deref(),
            current: item.current.as_deref(),
        })
        .collect();
    let decision = agent
        .hooks
        .on_config_change(ConfigChangeParams {
            session_id: agent.session_id,
            turn,
            source,
            changes: &entries,
        })
        .await;
    let next = match decision {
        ChangeDecision::Allow => next,
        ChangeDecision::Reject(reason) => {
            emit_observation(
                agent.observation,
                Event::ChangeRejected(ChangeRejected { change, reason }),
            )
            .await?;
            return Ok(None);
        }
    };
    validate(&next)?;
    if agent.config.window != next.window {
        let action = strategy.evaluate_model_switch(
            &agent.state.context,
            &agent.state.compaction,
            &agent.config.window,
            &next.window,
        );
        let ready = match action {
            ModelSwitchAction::None => true,
            ModelSwitchAction::PreCompactPortable(_) => {
                let plan = Plan {
                    trigger: CompactionTrigger::ModelSwitch,
                    instructions: None,
                };
                match compaction::compact(agent, strategy, plan, cost, Some(&next)).await? {
                    Status::Completed => true,
                    Status::Skipped => false,
                    Status::Stopped(end) => return Ok(Some(end)),
                }
            }
        };
        if !ready {
            let rejected = ChangeRejected {
                change,
                reason: "模型切换所需的便携摘要未生成".into(),
            };
            emit_observation(agent.observation, Event::ChangeRejected(rejected)).await?;
            return Ok(None);
        }
        agent.state.compaction.on_model_switched(
            u64::from(agent.config.window.context_window.into_inner()),
            u64::from(next.window.context_window.into_inner()),
        );
    }
    *agent.config = next;
    if switching {
        emit_observation(
            agent.observation,
            Event::ModelChanged(ModelChanged {
                turn,
                model_id: agent.config.window.model_id.clone(),
                protocol: agent.config.window.protocol,
                source,
            }),
        )
        .await?;
    }
    emit_observation(
        agent.observation,
        Event::SessionConfigChanged(SessionConfigChanged {
            turn,
            source,
            scope: ConfigScope::Runtime,
            changes,
        }),
    )
    .await?;
    Ok(None)
}
