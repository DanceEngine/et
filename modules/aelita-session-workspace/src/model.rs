use std::collections::{BTreeMap, BTreeSet};
use std::io;
use std::num::TryFromIntError;
use std::path::{Path, PathBuf};
use std::time::Duration;

use aelita_absolute_path::AbsolutePathBuf;
use aelita_permission::PermissionMode;
use aelita_types::id::{ModeName, ModelId, Namespace, SessionId};
use aelita_types::prompt::SystemPromptSegment;
use aelita_types::protocol::ReasoningEffort;
use serde::{Deserialize, Serialize};
use serde_json::value::RawValue;
use thiserror::Error;

pub struct RegistryOptions<'a> {
    /// 宿主提供的既有用户状态目录，位置须独立于项目。
    pub user_state_dir: &'a AbsolutePathBuf,
    pub home_dir: &'a AbsolutePathBuf,
    /// 由宿主配置提供的根标记文件名。空切片使用精确工作目录。
    pub project_root_markers: &'a [&'a str],
    /// 多个宿主同时写入时，SQLite 等待写事务的时限。
    pub busy_timeout: Duration,
}

pub struct WorkspaceRegistration<'a> {
    pub working_directory: &'a AbsolutePathBuf,
    /// 工具可访问的附加目录。更新登记时替换整组目录。
    pub additional_roots: &'a [AbsolutePathBuf],
}

#[derive(Debug, PartialEq, Eq)]
pub struct WorkspaceLocation {
    /// 规范 checkout 或普通目录根，也是持久化标识。
    pub root: AbsolutePathBuf,
    /// 登记时识别出的主仓根，供历史会话按仓库查询。
    pub main_repository: Option<AbsolutePathBuf>,
}

#[derive(Debug, PartialEq, Eq)]
pub struct Workspace {
    pub location: WorkspaceLocation,
    pub additional_roots: BTreeSet<AbsolutePathBuf>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TrustDecision {
    Trusted,
    Denied,
}

/// 用户对当时展示的信任根作出的决定。
pub struct TrustConfirmation<'a> {
    pub trust_root: &'a AbsolutePathBuf,
    pub decision: TrustDecision,
}

/// 宿主选择写入的工作区配置。插件载荷由各插件的命名空间和配置格式确定。
#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct WorkspacePolicy {
    pub model: Option<ModelId>,
    pub reasoning_effort: Option<ReasoningEffort>,
    pub initial_mode: Option<ModeName>,
    pub permission_ceiling: Option<PermissionMode>,
    pub rules: Vec<SystemPromptSegment>,
    pub plugin_overrides: BTreeMap<Namespace, Box<RawValue>>,
}

pub struct WorkspaceAccessRequest<'a> {
    pub workspace_root: &'a AbsolutePathBuf,
    pub global_permission_mode: PermissionMode,
    /// 宿主对本次请求中指定工作区作出的临时决定。
    pub temporary_trust: Option<TrustConfirmation<'a>>,
    /// 宿主实际加载的项目配置和规则路径，相对于工作区根。
    pub risk_markers: &'a [&'a Path],
}

#[derive(Debug)]
pub struct WorkspaceAccess {
    pub workspace: Workspace,
    pub trust_root: AbsolutePathBuf,
    /// 缺少决定时，基础工作区仍可使用，项目配置等待用户授权。
    pub trust: Option<TrustDecision>,
    pub can_persist_trust: bool,
    /// 仅在尚无信任决定时探测。空列表表示未发现指定标记。
    pub risk_markers: Option<Vec<AbsolutePathBuf>>,
    pub permission_mode: PermissionMode,
    /// 已授权的工作区配置与规则。
    pub policy: Option<WorkspacePolicy>,
}

pub enum SessionScope<'a> {
    Workspace(&'a AbsolutePathBuf),
    /// 以已登记的工作区为锚点，按登记时的主仓归属聚合。
    Repository(&'a AbsolutePathBuf),
}

#[derive(Debug, PartialEq, Eq)]
pub struct WorkspaceSession {
    pub session_id: SessionId,
    pub workspace_root: AbsolutePathBuf,
    pub archived: bool,
}

#[derive(Debug, Error)]
pub enum WorkspaceError {
    #[error("SQLite 写入等待时长 {0:?} 超出毫秒表示范围")]
    InvalidBusyTimeout(Duration, #[source] TryFromIntError),
    #[error("路径 {0:?} 操作失败")]
    Io(PathBuf, #[source] io::Error),
    #[error("项目根标记须为单个文件名，收到 {0:?}")]
    InvalidRootMarker(String),
    #[error("风险标记须相对于工作区根，收到 {0:?}")]
    InvalidRiskMarker(PathBuf),
    #[error("用户状态目录 {0:?} 位于工作区内")]
    StateInsideWorkspace(AbsolutePathBuf),
    #[error("用户状态文件 {0:?} 须为普通文件")]
    InvalidStateFile(PathBuf),
    #[error("路径 {0:?} 无法以 UTF-8 写入工作区目录")]
    PathEncoding(PathBuf),
    #[error("工作区 {0:?} 已解析到其他目录 {1:?}")]
    WorkspaceMoved(AbsolutePathBuf, AbsolutePathBuf),
    #[error("确认时的信任根 {0:?} 已变为 {1:?}")]
    TrustRootChanged(AbsolutePathBuf, AbsolutePathBuf),
    #[error("路径 {0:?} 未登记工作区")]
    Unregistered(AbsolutePathBuf),
    #[error("工作区 {0:?} 仍有关联会话")]
    WorkspaceInUse(AbsolutePathBuf, #[source] rusqlite::Error),
    #[error("信任根 {0:?} 仅接受临时决定")]
    TemporaryTrustOnly(AbsolutePathBuf),
    #[error("工作区权限上限不能设置为 {0:?}")]
    InvalidPermissionCeiling(PermissionMode),
    #[error("会话 {0} 已绑定到其他工作区")]
    SessionAlreadyBound(SessionId),
    #[error("会话 {0} 尚未绑定工作区")]
    SessionUnbound(SessionId),
    #[error("工作区数据库存在悬空的会话归属")]
    InvalidSessionReference,
    #[error("工作区数据库操作失败")]
    Database(#[from] rusqlite::Error),
    #[error("工作区配置或目录数据编解码失败")]
    Configuration(#[from] serde_json::Error),
}
