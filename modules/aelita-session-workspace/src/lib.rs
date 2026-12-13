//! 工作区目录、项目信任与顶层会话归属。
//!
//! 宿主从用户侧的状态目录打开 [`WorkspaceRegistry`]，登记会话所在目录，再用
//! [`WorkspaceRegistry::access`] 取得组装会话所需的工作区视图。规范 checkout 根是
//! 工作区标识，已验证的主仓根用于共享持久信任及聚合同仓会话。

mod discovery;
mod ledger;
mod model;
mod registry;

pub use discovery::DEFAULT_PROJECT_ROOT_MARKERS;
pub use model::{
    RegistryOptions, SessionScope, TrustConfirmation, TrustDecision, Workspace, WorkspaceAccess,
    WorkspaceAccessRequest, WorkspaceError, WorkspaceLocation, WorkspacePolicy,
    WorkspaceRegistration, WorkspaceSession,
};
pub use registry::WorkspaceRegistry;
