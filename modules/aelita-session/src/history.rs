//! 分支和回退在同一版工作窗口中解析人工对话。切点仅供在线使用。

use std::collections::HashMap;
use std::num::NonZeroUsize;
use std::ops::Range;

use aelita_absolute_path::AbsolutePathBuf;
use aelita_compaction::util::grouping::{group_conversations, needs_tool_pair_repair};
use aelita_types::context::{Context, ConversationItem};
use aelita_types::id::{PromptId, ResponseId, SessionId};
use aelita_types::prompt::Prompt;
use serde::{Serialize, Serializer};
use uuid::Uuid;

use crate::MailError;

#[derive(Debug, Clone, Copy)]
pub enum ForkRange {
    Full,
    BeforePrompt(PromptId),
    ThroughPrompt(PromptId),
    LastTurns(NonZeroUsize),
}

#[derive(Debug)]
pub struct ForkRequest {
    pub target: AbsolutePathBuf,
    pub range: ForkRange,
    pub child_id: SessionId,
}

impl ForkRequest {
    /// 发送之前即可关联路径与分支 ID，回执只返回成功创建的路径。
    pub fn new(target: AbsolutePathBuf, range: ForkRange) -> Self {
        Self {
            target,
            range,
            child_id: SessionId::now_v7(),
        }
    }
}

#[derive(Debug, Clone, Copy)]
pub enum RewindPoint {
    BeforePrompt(PromptId),
    ThroughPrompt(PromptId),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct HistoryTail(Uuid);

impl HistoryTail {
    /// 旧 Actor 的尾部标识在相同路径重新加载后也应失效。
    pub(crate) fn fresh() -> Self {
        Self(Uuid::now_v7())
    }
}

#[derive(Debug)]
pub struct RewindRequest {
    pub point: RewindPoint,
    pub expected: HistoryTail,
}

#[derive(Debug)]
pub struct RewindReceipt {
    pub point: RewindPoint,
    pub removed: usize,
    pub tail: HistoryTail,
    pub prompts: Vec<Prompt>,
}

/// 宿主可在恢复时提供已知的回答边界。同一个响应的多条助手消息一起保留。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AnswerBoundary {
    pub first: PromptId,
    pub last: PromptId,
    pub response_id: ResponseId,
}

pub(crate) fn human(item: &ConversationItem) -> Option<&Prompt> {
    let ConversationItem::User(user) = item else {
        return None;
    };
    user.synthetic_reason.is_human().then_some(&user.prompt)
}

struct Group<'a> {
    items: Range<usize>,
    answer: &'a AnswerBoundary,
}

/// 只接受能在当前窗口中重新定位的完整组。压缩移走任一端后，旧锚点不能沿用。
fn groups<'a>(items: &[ConversationItem], answers: &'a [AnswerBoundary]) -> Vec<Group<'a>> {
    if answers.is_empty() {
        return Vec::new();
    }
    let starts: HashMap<_, _> = answers
        .iter()
        .map(|answer| (answer.first, answer))
        .collect();
    let mut pending = None;
    let mut groups = Vec::with_capacity(answers.len().min(items.len() / 2));
    for (index, item) in items.iter().enumerate() {
        let (start, answer, last, message) = match (pending, item) {
            (_, ConversationItem::User(user)) if item.is_human_user_turn() => {
                let id = user.prompt.id;
                pending = match starts.get(&id) {
                    Some(&answer) => Some((index, answer, id)),
                    None => pending.map(|(start, answer, _)| (start, answer, id)),
                };
                continue;
            }
            (Some((start, answer, last)), ConversationItem::Assistant(message)) => {
                (start, answer, last, message)
            }
            (_, ConversationItem::Compaction(_)) => {
                pending = None;
                continue;
            }
            _ => continue,
        };
        if answer.last != last || answer.response_id != message.response_id {
            continue;
        }
        let end = index + 1;
        let same_response = items.get(end).is_some_and(|next| {
            let ConversationItem::Assistant(next) = next else {
                return false;
            };
            next.response_id == message.response_id
        });
        if !same_response && !message.has_tool_uses() {
            groups.push(Group {
                items: start..end,
                answer,
            });
            pending = None;
        }
    }
    groups
}

pub(crate) fn retain_answers(context: &Context, answers: &mut Vec<AnswerBoundary>) {
    *answers = groups(context.conversations(), answers)
        .into_iter()
        .map(|group| *group.answer)
        .collect();
}

/// 用两段借用序列化 Context 的 conversations，主系统前缀和保留区间都沿用原条目。
#[derive(Serialize)]
pub(crate) struct Selection<'a> {
    #[serde(serialize_with = "serialize_items")]
    conversations: [&'a [ConversationItem]; 2],
    #[serde(skip)]
    inputs: &'a [ConversationItem],
}

fn serialize_items<S: Serializer>(
    [prefix, kept]: &[&[ConversationItem]; 2],
    serializer: S,
) -> Result<S::Ok, S::Error> {
    serializer.collect_seq(prefix.iter().chain(kept.iter()))
}

impl Selection<'_> {
    pub fn len(&self) -> usize {
        let [prefix, kept] = self.conversations;
        prefix.len() + kept.len()
    }

    pub fn prompts(&self) -> Vec<Prompt> {
        self.inputs.iter().filter_map(human).cloned().collect()
    }
}

fn prefix(
    items: &[ConversationItem],
    groups: &[Group<'_>],
    point: RewindPoint,
) -> Result<(Range<usize>, Range<usize>), MailError> {
    let id = match point {
        RewindPoint::BeforePrompt(id) | RewindPoint::ThroughPrompt(id) => id,
    };
    let mut positions = items
        .iter()
        .enumerate()
        .filter_map(|(index, item)| human(item).filter(|prompt| prompt.id == id).map(|_| index));
    let index = positions.next().ok_or(MailError::PromptNotFound)?;
    if positions.next().is_some() {
        return Err(MailError::BoundaryUnavailable);
    }
    let group = groups.iter().find(|group| group.items.contains(&index));
    match (point, group) {
        (RewindPoint::BeforePrompt(_), Some(group)) if group.answer.first == id => {
            Ok((0..index, group.items.clone()))
        }
        (RewindPoint::ThroughPrompt(_), Some(group)) if group.answer.last == id => {
            Ok((0..group.items.end, 0..0))
        }
        (_, Some(group)) => Err(MailError::SharedAnswer(
            group.answer.first,
            group.answer.last,
        )),
        (RewindPoint::ThroughPrompt(_), None) => Err(MailError::BoundaryUnavailable),
        (RewindPoint::BeforePrompt(_), None) => {
            let previous = groups
                .iter()
                .take_while(|g| g.items.end <= index)
                .last()
                .map_or(0, |g| g.items.end);
            let earlier = items.get(previous..index).ok_or(MailError::UnsafeCut)?;
            if earlier.iter().any(ConversationItem::is_human_user_turn) {
                return Err(MailError::BoundaryUnavailable);
            }
            // 没有结束证据时，最多回传第一批实际一起提交的人工输入。
            let batch = items
                .iter()
                .skip(index)
                .take_while(|item| {
                    let ConversationItem::User(_) = item else {
                        return false;
                    };
                    true
                })
                .count();
            Ok((0..index, index..index + batch))
        }
    }
}

fn recent(
    items: &[ConversationItem],
    groups: &[Group<'_>],
    count: NonZeroUsize,
) -> Result<Range<usize>, MailError> {
    let Some(last) = groups.last() else {
        return Err(if items.iter().any(ConversationItem::is_human_user_turn) {
            MailError::BoundaryUnavailable
        } else {
            MailError::RangeOutOfBounds
        });
    };
    if items
        .iter()
        .skip(last.items.end)
        .any(ConversationItem::is_human_user_turn)
    {
        return Err(MailError::BoundaryUnavailable);
    }
    let mut start = last.items.end;
    for group in groups.iter().rev().take(count.get()) {
        let gap = items
            .get(group.items.end..start)
            .ok_or(MailError::UnsafeCut)?;
        if gap.iter().any(ConversationItem::is_human_user_turn) {
            return Err(MailError::BoundaryUnavailable);
        }
        start = group.items.start;
    }
    if groups.len() < count.get() {
        return Err(
            if items
                .iter()
                .take(start)
                .any(ConversationItem::is_human_user_turn)
            {
                MailError::BoundaryUnavailable
            } else {
                MailError::RangeOutOfBounds
            },
        );
    }
    Ok(start..last.items.end)
}

pub(crate) fn select<'a>(
    source: &'a Context,
    answers: &[AnswerBoundary],
    range: ForkRange,
) -> Result<Selection<'a>, MailError> {
    let items = source.conversations();
    let (keep, inputs) = match range {
        ForkRange::Full => {
            return Ok(Selection {
                conversations: [&[], items],
                inputs: &[],
            });
        }
        ForkRange::BeforePrompt(id) => prefix(
            items,
            &groups(items, answers),
            RewindPoint::BeforePrompt(id),
        )?,
        ForkRange::ThroughPrompt(id) => prefix(
            items,
            &groups(items, answers),
            RewindPoint::ThroughPrompt(id),
        )?,
        ForkRange::LastTurns(count) => (recent(items, &groups(items, answers), count)?, 0..0),
    };
    let kept = items.get(keep.clone()).ok_or(MailError::UnsafeCut)?;
    let mut prefix: &[ConversationItem] = &[];
    if keep.start > 0 {
        // 最近若干组只继承开头的主系统指令，不能从工具调用与结果之间开始。
        if group_conversations(items)
            .iter()
            .any(|g| g.range.start < keep.start && g.range.end > keep.start)
        {
            return Err(MailError::UnsafeCut);
        }
        let count = items
            .iter()
            .take_while(|item| item.is_primary_system_turn())
            .count();
        prefix = items.split_at(count).0;
    }
    if needs_tool_pair_repair(kept) {
        return Err(MailError::UnsafeCut);
    }
    Ok(Selection {
        conversations: [prefix, kept],
        inputs: items.get(inputs).ok_or(MailError::UnsafeCut)?,
    })
}
