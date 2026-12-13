//! 同一子会话串行接单。邮箱受理、输入写入和最终提交是三种独立事实。
use aelita_agent_loop::QueuedPrompt;
use aelita_session_manager::SessionRecord;
use aelita_types::id::{PromptId, SessionId};
use aelita_types::protocol::Usage;

use crate::observe::{Fact, RunEnd};
use crate::{
    AssignmentStatus, Conclusion, Dispatch, Phase, Problem, RejectedInput, ResultKind, Stage,
};

pub(crate) struct Work {
    pub root: SessionId,
    pub parent: SessionId,
    pub dispatch: Dispatch,
    parent_assignment_id: Option<PromptId>,
    pub pending_message: Option<PromptId>,
    rejected: Vec<RejectedInput>,
    pub can_continue: bool,
    pub issue: Option<Problem>,
    pub conclusion: Option<Conclusion>,
    usage: Usage,
    usage_complete: bool,
    pub written: bool,
    pub running: bool,
    /// 仅分支回执丢失时保留未投递的原首信，恢复沿用原 ID 和路径。
    pub pending_fork: Option<Box<(SessionRecord, QueuedPrompt)>>,
    /// 补充输入可能要等下一次运行才能被领取，保存此前已完整的答案。
    held: Option<Conclusion>,
}

impl Work {
    pub fn new(
        root: SessionId,
        parent: SessionId,
        parent_assignment_id: Option<PromptId>,
        dispatch: Dispatch,
    ) -> Self {
        Self {
            root,
            parent,
            written: false,
            running: false,
            pending_fork: None,
            held: None,
            dispatch,
            parent_assignment_id,
            pending_message: None,
            rejected: Vec::new(),
            can_continue: false,
            issue: None,
            conclusion: None,
            usage: Usage::default(),
            usage_complete: true,
        }
    }

    pub fn status(&self, reusable: bool) -> AssignmentStatus {
        AssignmentStatus {
            dispatch: self.dispatch.clone(),
            parent_assignment_id: self.parent_assignment_id,
            pending_message: self.pending_message,
            rejected: self.rejected.clone(),
            can_continue: self.can_continue,
            reusable,
            issue: self.issue.clone(),
            conclusion: self.conclusion.clone(),
            usage: self.usage,
            usage_complete: self.usage_complete,
        }
    }

    pub fn begin_close(&mut self) {
        self.dispatch.phase = Phase::Closing;
        self.can_continue = false;
    }

    pub fn needs_action(&self) -> bool {
        self.dispatch.phase == Phase::Interrupted
            || self.dispatch.phase == Phase::Uncertain
            || self.issue.as_ref().is_some_and(|p| p.stage == Stage::Close)
    }

    pub fn pause(&mut self, phase: Phase, problem: Problem) {
        self.dispatch.phase = phase;
        self.issue = Some(problem);
        self.can_continue = phase == Phase::Interrupted;
    }

    fn mark_running(&mut self) {
        self.dispatch.phase = Phase::Running;
        self.issue = None;
        self.can_continue = false;
    }

    /// 未确认的首信和补充前的临时回答只在运行时保留，归档只保留最终结果。
    pub fn conclude(&mut self, result: Conclusion, close_error: &Option<Problem>) {
        self.pending_fork = None;
        self.held = None;
        self.usage_complete &= !self.running;
        self.conclusion = Some(result);
        self.begin_close();
        self.issue.clone_from(close_error);
    }

    pub fn reject_message(&mut self, id: PromptId, reason: String) -> Option<Conclusion> {
        if self.pending_message != Some(id) {
            return None;
        }
        self.pending_message = None;
        self.rejected.push(RejectedInput {
            prompt_id: id,
            reason,
        });
        if self.running {
            return None;
        }
        self.held.take()
    }

    /// 运行事件可能先于 Router 回执。已观察到的写入、中断和结论优先。
    pub fn observe(&mut self, fact: Fact, closing: bool) -> Option<Conclusion> {
        if self.conclusion.is_some() {
            return None;
        }
        let first = self.dispatch.assignment_id;
        match fact {
            Fact::Started => {
                self.running = true;
                if self.written && !closing {
                    self.mark_running();
                }
            }
            Fact::Added(id) => {
                if id == first {
                    self.written = true;
                } else if self.pending_message == Some(id) {
                    self.pending_message = None;
                    self.held = None;
                } else {
                    return None;
                }
                if !closing {
                    self.mark_running();
                }
            }
            Fact::Rejected(id, reason) => {
                if id == first && !self.written {
                    return Some(Conclusion::new(
                        ResultKind::Rejected,
                        Some(Problem {
                            stage: Stage::Input,
                            reason,
                        }),
                    ));
                }
                return self.reject_message(id, reason);
            }
            Fact::Finished(end) => {
                self.running = false;
                self.usage += end.usage;
                self.usage_complete &= end.complete;
                if !closing {
                    return self.finish_run(end);
                }
            }
            Fact::Closed(problem) => {
                self.running = false;
                self.usage_complete = false;
                return Some(Conclusion::new(
                    ResultKind::Failed,
                    problem.or_else(|| {
                        Some(Problem {
                            stage: Stage::Session,
                            reason: "会话在报告运行结论前关闭".into(),
                        })
                    }),
                ));
            }
            Fact::Disconnected => {
                self.usage_complete = false;
                if !closing {
                    self.pause(
                        Phase::Uncertain,
                        Problem {
                            stage: Stage::Observation,
                            reason: "观测流提前断开，无法确认执行结果".into(),
                        },
                    );
                }
            }
            Fact::Evicted => { /* 自动卸载只结束本次驻留。 */ }
        }
        None
    }

    fn finish_run(&mut self, end: RunEnd) -> Option<Conclusion> {
        let result = match end.result {
            Err((phase, problem)) => {
                self.pause(phase, problem);
                return None;
            }
            Ok(result) => result,
        };
        if !result.natural() {
            return Some(result);
        }
        if !self.written {
            self.pause(
                Phase::Uncertain,
                Problem {
                    stage: Stage::Input,
                    reason: "运行已结束，未确认首信写入".into(),
                },
            );
            return None;
        }
        if self.pending_message.is_some() {
            self.held = Some(result);
            return None;
        }
        // 补充在新一轮被明确拒绝，这一轮的空结束不能抹掉此前已完成的回答。
        Some(self.held.take().unwrap_or(result))
    }
}

impl Conclusion {
    pub(crate) fn natural(&self) -> bool {
        self.kind == ResultKind::Answer || self.kind == ResultKind::NoAnswer
    }
}
