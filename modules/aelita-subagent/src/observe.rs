//! 在宿主已有的事件消费点借用事件，只把委托需要的事实送入协调邮箱。
use std::sync::Arc;

use aelita_events::{
    AgentLoopFinished, AssistantPosition, Event, LoopOutcome, PromptRejection, StreamEvent,
    TurnFailure,
};
use aelita_types::id::{PromptId, RequestId, SessionId};
use aelita_types::protocol::Usage;
use tokio::runtime::Handle;
use tokio::sync::{mpsc, mpsc::error::TrySendError};

use crate::driver::Command;
use crate::{Conclusion, Error, Phase, Problem, ResultKind, Stage};

pub(crate) enum Fact {
    Started,
    Added(PromptId),
    Rejected(PromptId, String),
    Finished(RunEnd),
    Closed(Option<Problem>),
    Evicted,
    Disconnected,
}

pub(crate) struct RunEnd {
    pub result: Result<Conclusion, (Phase, Problem)>,
    pub usage: Usage,
    pub complete: bool,
}

impl Conclusion {
    pub(crate) fn new(kind: ResultKind, problem: Option<Problem>) -> Self {
        Self {
            kind,
            answer: None,
            position: None,
            omitted: false,
            problem,
        }
    }

    pub(crate) fn failure(stage: Stage, reason: String) -> Self {
        Self::new(ResultKind::Failed, Some(Problem { stage, reason }))
    }
}

struct Candidate {
    request: RequestId,
    texts: Vec<String>,
}

/// 一次装配对应一个 Observer。先 observe 再把原事件交给界面或日志，接收端结束时调用 finish。
pub struct Observer {
    sender: mpsc::Sender<Command>,
    id: SessionId,
    instance: u64,
    candidate: Option<Candidate>,
    committed: Option<Candidate>,
    usage: Usage,
    complete: bool,
    ended: bool,
}

impl Observer {
    pub(crate) fn new(sender: mpsc::Sender<Command>, id: SessionId, instance: u64) -> Self {
        Self {
            sender,
            id,
            instance,
            candidate: None,
            committed: None,
            usage: Usage::default(),
            complete: true,
            ended: false,
        }
    }

    pub async fn observe(&mut self, event: &Event) -> Result<(), Error> {
        let fact = match event {
            Event::AgentLoopStarted(_) => {
                self.usage = Usage::default();
                self.complete = true;
                self.committed = None;
                self.candidate = None;
                Fact::Started
            }
            Event::PromptAdded(input) => Fact::Added(input.item.prompt.id),
            Event::PromptRejected(input) => {
                let reason = match &input.reason {
                    PromptRejection::Queue(_) => return Ok(()),
                    PromptRejection::EmptyContent => "输入内容为空".to_owned(),
                    PromptRejection::Blocked(reason) | PromptRejection::Aborted(reason) => {
                        reason.clone()
                    }
                };
                Fact::Rejected(input.prompt_id, reason)
            }
            Event::Sampler(sample) => {
                let Ok(StreamEvent::Message(message)) = &sample.envelope.outcome else {
                    return Ok(());
                };
                self.candidate = Some(Candidate {
                    request: sample.envelope.request_id,
                    texts: message.messages.iter().map(|m| m.text_content()).collect(),
                });
                return Ok(());
            }
            Event::AssistantCommitted(request) => {
                self.committed = self.candidate.take().filter(|c| c.request == *request);
                return Ok(());
            }
            Event::TurnEnded(turn) => {
                match turn.usage {
                    Some(usage) => self.usage += usage,
                    None => self.complete = false,
                }
                return Ok(());
            }
            Event::AgentLoopFinished(end) => Fact::Finished(self.finish_run(end)),
            Event::SessionEvicted(_) => Fact::Evicted,
            Event::SessionClosed(info) => {
                Fact::Closed(info.message.as_ref().map(|message| Problem {
                    stage: Stage::Session,
                    reason: message.clone(),
                }))
            }
            Event::SessionStartFailed(info) => Fact::Closed(Some(Problem {
                stage: Stage::Prepare,
                reason: info.message.clone(),
            })),
            Event::SessionInitialized(_)
            | Event::SessionResumed(_)
            | Event::SessionForked(_)
            | Event::SessionForkFailed(_)
            | Event::SessionConfigChanged(_)
            | Event::ModeChanged(_)
            | Event::PermissionModeChanged(_)
            | Event::ModelChanged(_)
            | Event::ChangeRejected(_)
            | Event::PromptQueueChanged(_)
            | Event::TurnStarted(_)
            | Event::LoopContinued(_)
            | Event::ModelRequestStarted(_)
            | Event::ModelCancellationRequested(_)
            | Event::ModelRequestRetrying(_)
            | Event::CompactionStarted(_)
            | Event::CompactionEnded(_)
            | Event::ImageStripped(_)
            | Event::ToolCallPrepared(_)
            | Event::ToolPermissionRequested(_)
            | Event::ToolPermissionDecided(_)
            | Event::ToolApprovalWithdrawn(_)
            | Event::ToolCallStarted(_)
            | Event::ToolCallProgress(_)
            | Event::ToolCallCompleted(_)
            | Event::ToolCallInterrupted(_)
            | Event::ToolResultCommitted(_)
            | Event::ToolResultDiscarded(_)
            | Event::ToolDeferred(_)
            | Event::DeferredResolved(_)
            | Event::DynamicToolsChanged(_)
            | Event::HookFailed(_) => return Ok(()),
        };
        let ended = match &fact {
            Fact::Closed(_) | Fact::Evicted | Fact::Disconnected => true,
            Fact::Started | Fact::Added(_) | Fact::Rejected(..) | Fact::Finished(_) => false,
        };
        self.send(fact).await?;
        self.ended |= ended;
        Ok(())
    }

    async fn send(&self, fact: Fact) -> Result<(), Error> {
        self.sender
            .send(Command::Observe(self.id, self.instance, fact))
            .await
            .map_err(|error| {
                tracing::debug!(%error,"协调器已结束观测");
                Error::Stopped
            })
    }

    pub async fn finish(mut self) -> Result<(), Error> {
        if !self.ended {
            self.send(Fact::Disconnected).await?;
            self.ended = true;
        }
        Ok(())
    }

    fn finish_run(&mut self, end: &AgentLoopFinished) -> RunEnd {
        let result = match &end.outcome {
            LoopOutcome::Natural(None) => Ok(Conclusion::new(ResultKind::NoAnswer, None)),
            LoopOutcome::Natural(Some(position)) => Ok(answer(*position, self.committed.take())),
            LoopOutcome::MaxTurnsReached => Ok(Conclusion::new(ResultKind::MaxTurnsReached, None)),
            LoopOutcome::HookStopped(message) => Ok(Conclusion::new(
                ResultKind::HookStopped,
                Some(Problem {
                    stage: Stage::Loop,
                    reason: message.clone(),
                }),
            )),
            LoopOutcome::ToolStopped => Ok(Conclusion::new(ResultKind::ToolStopped, None)),
            LoopOutcome::ModelStopped(reason) => Ok(Conclusion::new(
                ResultKind::ModelStopped,
                reason.map(|r| Problem {
                    stage: Stage::Model,
                    reason: format!("{r:?}"),
                }),
            )),
            LoopOutcome::Deferred => Err((
                Phase::Uncertain,
                Problem {
                    stage: Stage::Loop,
                    reason: "运行已延后，需核对待办".into(),
                },
            )),
            LoopOutcome::Interrupted(reason) => {
                self.complete = false;
                Err((
                    Phase::Interrupted,
                    Problem {
                        stage: Stage::Loop,
                        reason: format!("{reason:?}"),
                    },
                ))
            }
            LoopOutcome::Failed(error) => {
                self.complete = false;
                // 详细错误留在原事件，模型只收到失败类别。
                let (stage, reason) = match error.as_ref() {
                    TurnFailure::Model(model) => (Stage::Model, format!("{:?}", model.kind)),
                    TurnFailure::Internal(internal) => (Stage::Loop, internal.code.clone()),
                };
                Ok(Conclusion::failure(stage, reason))
            }
        };
        self.candidate = None;
        self.committed = None;
        RunEnd {
            result,
            usage: self.usage,
            complete: self.complete,
        }
    }
}

impl Drop for Observer {
    fn drop(&mut self) {
        if self.ended {
            return;
        }
        // 消费任务被取消时也要解除等待。通道已满时保持与此前事实的顺序。
        let command = Command::Observe(self.id, self.instance, Fact::Disconnected);
        match self.sender.try_send(command) {
            Ok(()) | Err(TrySendError::Closed(_)) => { /* 已通知或协调器已退出。 */ }
            Err(TrySendError::Full(command)) => {
                let Ok(runtime) = Handle::try_current() else {
                    return;
                };
                let sender = self.sender.clone();
                drop(runtime.spawn(async move {
                    if sender.send(command).await.is_err() {
                        tracing::debug!("协调器已结束观测");
                    }
                }));
            }
        }
    }
}

fn answer(position: AssistantPosition, committed: Option<Candidate>) -> Conclusion {
    let text = committed
        .filter(|c| c.request == position.request_id)
        .and_then(|c| c.texts.into_iter().nth(position.message_index));
    let mut result = match text {
        Some(text) => {
            let mut result = Conclusion::new(ResultKind::Answer, None);
            result.answer = Some(Arc::from(text));
            result
        }
        None => Conclusion::failure(Stage::Extraction, "没有找到对应的已提交消息".into()),
    };
    result.position = Some(position);
    result
}
