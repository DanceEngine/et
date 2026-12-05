//! 对外通信与独占句柄：`MailHandle`、`ControlHandle` 与零泛型独占 `SessionHandle`。

use std::fmt::{self, Debug, Formatter};
use std::sync::Arc;

use aelita_agent_loop::prompt_queue::FollowUpMode;
use aelita_agent_loop::{ActiveModelConfig, AgentLoopConfig, InferencePatch};
use aelita_events::{SessionCloseReason, SessionEvictReason, TurnInterruptReason};
use aelita_hooks::ConfigSource;
use aelita_permission::PermissionMode;
use aelita_tools::ToolRegistry;
use aelita_types::context::ToolResultItem;
use aelita_types::id::{ModeName, PromptId, Timestamp, ToolName};
use aelita_types::prompt::Prompt;
use thiserror::Error;
use tokio::sync::oneshot;
use tokio::task::JoinHandle;
use tokio_util::sync::CancellationToken;

use crate::control::{ControlAddr, ControlDisposition, SessionCommand, SessionControlError};
use crate::data::{ForkRequest, SessionIdentity};
use crate::mail::{MailReceipt, SessionMail, SessionMailAddr, SessionMailError};
use crate::paths::SessionPaths;
use crate::session_loop::{OwnerAddr, OwnerCommand, SessionExit, SessionLoopError};

/// 仅投递 Prompt 与队列操作的邮箱句柄（可克隆分发，无运行控制权与销毁权）。
#[derive(Debug, Clone)]
pub struct MailHandle {
    pub tx: SessionMailAddr,
}

impl MailHandle {
    async fn send_mail(
        &self,
        make: impl FnOnce(oneshot::Sender<Result<MailReceipt, SessionMailError>>) -> SessionMail,
    ) -> Result<MailReceipt, SessionMailError> {
        let permit = self
            .tx
            .reserve()
            .await
            .map_err(|_closed| SessionMailError::Closed)?;
        let (reply, rx) = oneshot::channel();
        permit.send(make(reply));
        rx.await.map_err(|_dropped| SessionMailError::Closed)?
    }

    pub async fn push(
        &self,
        prompt: Prompt,
        follow_up: FollowUpMode,
    ) -> Result<MailReceipt, SessionMailError> {
        self.send_mail(|reply| SessionMail::Push {
            prompt,
            follow_up,
            reply,
        })
        .await
    }

    pub async fn replace(
        &self,
        prompt: Prompt,
        follow_up: FollowUpMode,
    ) -> Result<MailReceipt, SessionMailError> {
        self.send_mail(|reply| SessionMail::Replace {
            prompt,
            follow_up,
            reply,
        })
        .await
    }

    pub async fn remove(
        &self,
        id: PromptId,
        at: Timestamp,
    ) -> Result<MailReceipt, SessionMailError> {
        self.send_mail(|reply| SessionMail::Remove { id, at, reply })
            .await
    }

    pub async fn hold(
        &self,
        id: PromptId,
        at: Timestamp,
    ) -> Result<MailReceipt, SessionMailError> {
        self.send_mail(|reply| SessionMail::Hold { id, at, reply })
            .await
    }

    pub async fn unhold(
        &self,
        id: PromptId,
        at: Timestamp,
    ) -> Result<MailReceipt, SessionMailError> {
        self.send_mail(|reply| SessionMail::Unhold { id, at, reply })
            .await
    }
}

/// 运行控制、热更新配置与分叉句柄（可克隆分发，无销毁权）。
#[derive(Debug, Clone)]
pub struct ControlHandle {
    pub tx: ControlAddr,
}

impl ControlHandle {
    async fn send_control(
        &self,
        make: impl FnOnce(
            oneshot::Sender<Result<ControlDisposition, SessionControlError>>,
        ) -> SessionCommand,
    ) -> Result<ControlDisposition, SessionControlError> {
        let permit = self
            .tx
            .reserve()
            .await
            .map_err(|_closed| SessionControlError::Closed)?;
        let (reply, rx) = oneshot::channel();
        permit.send(make(reply));
        rx.await.map_err(|_dropped| SessionControlError::Closed)?
    }

    pub async fn interrupt(
        &self,
        reason: TurnInterruptReason,
    ) -> Result<ControlDisposition, SessionControlError> {
        self.send_control(|reply| SessionCommand::Interrupt { reason, reply })
            .await
    }

    pub async fn preempt(
        &self,
        prompt_id: PromptId,
    ) -> Result<ControlDisposition, SessionControlError> {
        self.send_control(|reply| SessionCommand::Preempt { prompt_id, reply })
            .await
    }

    pub async fn update_inference(
        &self,
        source: ConfigSource,
        patch: InferencePatch,
    ) -> Result<ControlDisposition, SessionControlError> {
        self.send_control(|reply| SessionCommand::UpdateInference {
            source,
            patch: Box::new(patch),
            reply,
        })
        .await
    }

    pub async fn switch_model(
        &self,
        source: ConfigSource,
        next_model: ActiveModelConfig,
    ) -> Result<ControlDisposition, SessionControlError> {
        self.send_control(|reply| SessionCommand::SwitchModel {
            source,
            next_model: Box::new(next_model),
            reply,
        })
        .await
    }

    pub async fn swap_tool_registry(
        &self,
        next_registry: Arc<ToolRegistry>,
        activated: Vec<ToolName>,
        deactivated: Vec<ToolName>,
    ) -> Result<ControlDisposition, SessionControlError> {
        self.send_control(|reply| SessionCommand::SwapToolRegistry {
            next_registry,
            activated,
            deactivated,
            reply,
        })
        .await
    }

    pub async fn force_compact(
        &self,
        custom_instructions: Option<Arc<str>>,
    ) -> Result<ControlDisposition, SessionControlError> {
        self.send_control(|reply| SessionCommand::ForceCompact {
            custom_instructions,
            reply,
        })
        .await
    }

    pub async fn update_loop_config(
        &self,
        source: ConfigSource,
        config: AgentLoopConfig,
    ) -> Result<ControlDisposition, SessionControlError> {
        self.send_control(|reply| SessionCommand::UpdateLoopConfig {
            source,
            config: Box::new(config),
            reply,
        })
        .await
    }

    pub async fn set_permission_mode(
        &self,
        mode: PermissionMode,
    ) -> Result<ControlDisposition, SessionControlError> {
        self.send_control(|reply| SessionCommand::SetPermissionMode { mode, reply })
            .await
    }

    pub async fn switch_mode(
        &self,
        mode: ModeName,
        reason: Option<Arc<str>>,
    ) -> Result<ControlDisposition, SessionControlError> {
        self.send_control(|reply| SessionCommand::SwitchMode {
            mode,
            reason,
            reply,
        })
        .await
    }

    /// 回填外部接管工具的执行结果：原地替换占位、清除挂起单、原子落盘并立即续跑。
    pub async fn resolve_deferred(
        &self,
        result: ToolResultItem,
    ) -> Result<ControlDisposition, SessionControlError> {
        self.send_control(|reply| SessionCommand::ResolveDeferred {
            result: Box::new(result),
            reply,
        })
        .await
    }

    /// 在线分叉：Idle 直接用内存态、Busy 基于最新原子落盘的 Turn 级双文件写出目标 `SessionPaths`。
    pub async fn fork(&self, request: ForkRequest) -> Result<SessionPaths, SessionControlError> {
        let permit = self
            .tx
            .reserve()
            .await
            .map_err(|_closed| SessionControlError::Closed)?;
        let (reply, rx) = oneshot::channel();
        permit.send(SessionCommand::Fork {
            request: Box::new(request),
            reply,
        });
        rx.await.map_err(|_dropped| SessionControlError::Closed)?
    }
}

/// `SessionHandle::evict` 错误：繁忙时完整交还在途 `SessionHandle` 所有权。
#[derive(Debug, Error)]
pub enum SessionEvictError {
    /// 存在活跃运行，拒绝淘汰并归还 `SessionHandle`。
    #[error("session is busy and cannot be evicted")]
    Busy(Box<SessionHandle>),
    /// 控制循环发生终止错误。
    #[error(transparent)]
    Loop(#[from] SessionLoopError),
}

/// 在线会话独占所有者句柄（零泛型、不派生 `Clone`，唯一掌握 `evict` / `close` / `join`）。
pub struct SessionHandle {
    pub identity: SessionIdentity,
    pub paths: SessionPaths,
    pub mail: MailHandle,
    pub control: ControlHandle,
    owner_tx: OwnerAddr,
    close_token: CancellationToken,
    control_task: Option<JoinHandle<Result<SessionExit, SessionLoopError>>>,
}

impl Debug for SessionHandle {
    fn fmt(&self, f: &mut Formatter<'_>) -> fmt::Result {
        f.debug_struct("SessionHandle")
            .field("identity", &self.identity)
            .field("paths", &self.paths)
            .field("active", &self.control_task.is_some())
            .finish()
    }
}

impl SessionHandle {
    #[must_use]
    pub(crate) fn new(
        identity: SessionIdentity,
        paths: SessionPaths,
        mail: MailHandle,
        control: ControlHandle,
        owner_tx: OwnerAddr,
        close_token: CancellationToken,
        control_task: JoinHandle<Result<SessionExit, SessionLoopError>>,
    ) -> Self {
        Self {
            identity,
            paths,
            mail,
            control,
            owner_tx,
            close_token,
            control_task: Some(control_task),
        }
    }

    /// 退内存淘汰（仅空闲态允许；繁忙时返回 `Err(SessionEvictError::Busy(Box<Self>))` 交还句柄）。
    pub async fn evict(
        self,
        reason: SessionEvictReason,
    ) -> Result<SessionExit, SessionEvictError> {
        let Ok(permit) = self.owner_tx.reserve().await else {
            return self.join().await.map_err(SessionEvictError::Loop);
        };
        let (reply, rx) = oneshot::channel();
        permit.send(OwnerCommand::Evict { reason, reply });
        match rx.await {
            Ok(Ok(())) => self.join().await.map_err(SessionEvictError::Loop),
            Ok(Err(SessionLoopError::Busy)) => Err(SessionEvictError::Busy(Box::new(self))),
            Ok(Err(_)) | Err(_) => self.join().await.map_err(SessionEvictError::Loop),
        }
    }

    /// 永久关闭会话：若存在活跃运行则先协作取消并归还，执行 `on_session_end`、最终落盘与终态事件。
    pub async fn close(
        self,
        reason: SessionCloseReason,
        message: Option<Arc<str>>,
    ) -> Result<SessionExit, SessionLoopError> {
        match self.owner_tx.reserve().await {
            Ok(permit) => {
                let (reply, rx) = oneshot::channel();
                permit.send(OwnerCommand::Close {
                    reason,
                    message,
                    reply,
                });
                let _ack = rx.await;
            }
            Err(_closed) => {
                self.close_token.cancel();
            }
        }
        self.join().await
    }

    /// 等待控制循环自然退出或异常结束并取回轻量 `SessionExit`。
    pub async fn join(mut self) -> Result<SessionExit, SessionLoopError> {
        let Some(task) = self.control_task.take() else {
            return Err(SessionLoopError::OccupancyLost);
        };
        match task.await {
            Ok(result) => result,
            Err(join_err) => Err(SessionLoopError::ActiveTaskLost(join_err)),
        }
    }
}

impl Drop for SessionHandle {
    fn drop(&mut self) {
        if self.control_task.is_some() {
            self.close_token.cancel();
        }
    }
}
