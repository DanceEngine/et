//! 用户输入和 Hook 注入都从这里写入上下文并通知宿主。

use std::collections::HashSet;

use aelita_events::{Event, Observation, PromptAdded, emit_observation};
use aelita_hooks::{ContextHookAction, HookDecision};
use aelita_types::context::{Context, ConversationItem, InputSource, UserItem};
use aelita_types::id::{InjectionTag, PromptId, Timestamp, TurnIndex};
use aelita_types::prompt::{Delivery, Prompt};

use crate::{AgentLoop, LoopError};

pub(crate) async fn append(
    context: &mut Context,
    observation: &Observation,
    index: TurnIndex,
    item: UserItem,
    tag: Option<InjectionTag>,
) -> Result<(), LoopError> {
    context.push(ConversationItem::User(item.clone()));
    emit_observation(
        observation,
        Event::PromptAdded(PromptAdded {
            turn: Some(index),
            item,
            tag,
        }),
    )
    .await?;
    Ok(())
}

/// 同一个会话的所有注入点共享去重集合。
pub(crate) async fn apply(
    action: ContextHookAction,
    context: &mut Context,
    keys: &mut HashSet<String>,
    observation: &Observation,
    index: TurnIndex,
    next_id: fn() -> PromptId,
    now: Timestamp,
) -> Result<HookDecision, LoopError> {
    let items = match action {
        ContextHookAction::Proceed => return Ok(HookDecision::Proceed),
        ContextHookAction::Abort(reason) => return Ok(HookDecision::Abort(reason)),
        ContextHookAction::Inject(items) => items,
    };
    for item in items {
        if item.content.is_empty() || item.dedup_key.is_some_and(|key| !keys.insert(key)) {
            continue;
        }
        let prompt = Prompt::system_injection(next_id(), now, Delivery::Steering, item.content);
        let user = UserItem::synthetic(prompt, item.reason, InputSource::Engine);
        append(context, observation, index, user, item.tag).await?;
    }
    Ok(HookDecision::Proceed)
}

pub(crate) async fn handle(
    agent: &mut AgentLoop<'_, '_>,
    action: ContextHookAction,
) -> Result<HookDecision, LoopError> {
    apply(
        action,
        &mut agent.state.context,
        &mut agent.state.injection_keys,
        agent.observation,
        agent.state.next_turn,
        agent.next_prompt_id,
        (agent.now)(),
    )
    .await
}
