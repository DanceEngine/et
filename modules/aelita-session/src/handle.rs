//! 对外通信与独占句柄：`MailHandle`、`ControlHandle` 与零泛型独占 `SessionHandle`。

use std::fmt::{self, Debug, Formatter};
use std::sync::Arc;

use aelita_agent_loop::prompt_queue::FollowUpMode;
use aelita_agent_loop::{ActiveModelConfig, InferencePatch};
use aelita_events::{SessionCloseReason, SessionEvictReason, TurnInterruptReason};
use aelita_hooks::ConfigSource;
use aelita_permission::PermissionMode;
use aelita_tools::ToolRegistry;
use aelita_types::context::ToolResultItem;
use aelita_types::id::{ModeName, PromptId, Timestamp, ToolName};
use aelita_types::prompt::Prompt;
use thiserror::Error;
use tokio::sync::{mpsc, oneshot};
use tokio::task::JoinHandle;
use tokio_util::sync::CancellationToken;

use crate::control::{
    ControlAddr, ControlDisposition, LoopConfigPatch, SessionCommand, SessionControlError,
};
use crate::data::{ForkRequest, SessionIdentity};
use crate::mail::{MailReceipt, SessionMail, SessionMailAddr, SessionMailError};
use crate::paths::SessionPaths;
use crate::session_loop::{OwnerAddr, OwnerCommand, SessionExit, SessionLoopError};

async fn rpc_call<M, R, E>(
    tx: &mpsc::Sender<M>,
    closed: E,
    make: impl FnOnce(oneshot::Sender<Result<R, E>>) -> M,
) -> Result<R, E> {
    let Ok(permit) = tx.reserve().await else {
        return Err(closed);
    };
    let (reply, rx) = oneshot::channel();
    permit.send(make(reply));
    match rx.await {
        Ok(res) => res,
        Err(_dropped) => Err(closed),
    }
}

macro_rules! rpc_methods {
    ($err_ty:ty, $err:expr; $( $fn_name:ident ( $( $arg:ident : $ty:ty ),* ) -> $ret:ty => |$reply:ident| $msg:expr );* $(;)?) => {
        $( pub async fn $fn_name(&self, $( $arg: $ty ),*) -> Result<$ret, $err_ty> { rpc_call(&self.tx, $err, |$reply| $msg).await } )*
    };
}

#[derive(Debug, Clone)]
pub struct MailHandle {
    pub tx: SessionMailAddr,
}

impl MailHandle {
    rpc_methods! { SessionMailError, SessionMailError::Closed;
        push(prompt: Prompt, follow_up: FollowUpMode) -> MailReceipt => |reply| SessionMail::Push { prompt, follow_up, reply };
        replace(prompt: Prompt, follow_up: FollowUpMode) -> MailReceipt => |reply| SessionMail::Replace { prompt, follow_up, reply };
        remove(id: PromptId, at: Timestamp) -> MailReceipt => |reply| SessionMail::Remove { id, at, reply };
        hold(id: PromptId, at: Timestamp) -> MailReceipt => |reply| SessionMail::Hold { id, at, reply };
        unhold(id: PromptId, at: Timestamp) -> MailReceipt => |reply| SessionMail::Unhold { id, at, reply };
    }
}

#[derive(Debug, Clone)]
pub struct ControlHandle {
    pub tx: ControlAddr,
}

impl ControlHandle {
    rpc_methods! { SessionControlError, SessionControlError::Closed;
        interrupt(reason: TurnInterruptReason) -> ControlDisposition => |reply| SessionCommand::Interrupt { reason, reply };
        preempt(prompt_id: PromptId) -> ControlDisposition => |reply| SessionCommand::Preempt { prompt_id, reply };
        update_inference(source: ConfigSource, patch: InferencePatch) -> ControlDisposition => |reply| SessionCommand::UpdateInference { source, patch: Box::new(patch), reply };
        switch_model(source: ConfigSource, next_model: ActiveModelConfig) -> ControlDisposition => |reply| SessionCommand::SwitchModel { source, next_model: Box::new(next_model), reply };
        swap_tool_registry(next_registry: Arc<ToolRegistry>, activated: Vec<ToolName>, deactivated: Vec<ToolName>) -> ControlDisposition => |reply| SessionCommand::SwapToolRegistry { next_registry, activated, deactivated, reply };
        force_compact(custom_instructions: Option<Arc<str>>) -> ControlDisposition => |reply| SessionCommand::ForceCompact { custom_instructions, reply };
        update_loop_config(source: ConfigSource, patch: LoopConfigPatch) -> ControlDisposition => |reply| SessionCommand::UpdateLoopConfig { source, patch: Box::new(patch), reply };
        set_permission_mode(mode: PermissionMode) -> ControlDisposition => |reply| SessionCommand::SetPermissionMode { mode, reply };
        switch_mode(mode: ModeName, reason: Option<Arc<str>>) -> ControlDisposition => |reply| SessionCommand::SwitchMode { mode, reason, reply };
        resolve_deferred(result: ToolResultItem) -> ControlDisposition => |reply| SessionCommand::ResolveDeferred { result: Box::new(result), reply };
        fork(request: ForkRequest) -> SessionPaths => |reply| SessionCommand::Fork { request: Box::new(request), reply };
    }
}

#[derive(Debug, Error)]
pub enum SessionEvictError {
    #[error("session is busy and cannot be evicted")]
    Busy(Box<SessionHandle>),
    #[error(transparent)]
    Loop(#[from] SessionLoopError),
}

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

    pub async fn evict(self, reason: SessionEvictReason) -> Result<SessionExit, SessionEvictError> {
        let Ok(permit) = self.owner_tx.reserve().await else {
            return self.join().await.map_err(SessionEvictError::Loop);
        };
        let (reply, rx) = oneshot::channel();
        permit.send(OwnerCommand::Evict { reason, reply });
        match rx.await {
            Ok(Err(SessionLoopError::Busy)) => Err(SessionEvictError::Busy(Box::new(self))),
            _ => self.join().await.map_err(SessionEvictError::Loop),
        }
    }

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
            Err(_closed) => self.close_token.cancel(),
        }
        self.join().await
    }

    pub async fn join(mut self) -> Result<SessionExit, SessionLoopError> {
        let Some(task) = self.control_task.take() else {
            return Err(SessionLoopError::OccupancyLost);
        };
        match task.await {
            Ok(res) => res,
            Err(err) => Err(SessionLoopError::ActiveTaskLost(err)),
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
