use std::collections::BTreeSet;
use std::fs;
use std::io;
use std::path::Path;

use aelita_absolute_path::AbsolutePathBuf;
use aelita_permission::PermissionMode;
use rusqlite::types::Type;
use rusqlite::{Connection, ErrorCode, OptionalExtension, Row, TransactionBehavior, params};

use crate::discovery::{
    Discovery, canonical, canonical_directory, entry, git_boundary, io_error, main_repository,
    probe_markers,
};
use crate::{
    RegistryOptions, TrustConfirmation, TrustDecision, Workspace, WorkspaceAccess,
    WorkspaceAccessRequest, WorkspaceError, WorkspaceLocation, WorkspacePolicy,
    WorkspaceRegistration,
};

const DATABASE_NAME: &str = "session-workspaces.sqlite3";
const WORKSPACE_BY_ROOT: &str = "SELECT root, main_repository, additional_roots
                                FROM workspaces WHERE root = ?1";
const SCHEMA: &str = "
    CREATE TABLE IF NOT EXISTS workspaces (
        root TEXT PRIMARY KEY,
        main_repository TEXT,
        additional_roots TEXT NOT NULL,
        policy TEXT
    ) STRICT, WITHOUT ROWID;
    CREATE INDEX IF NOT EXISTS workspaces_by_repository ON workspaces(main_repository);

    CREATE TABLE IF NOT EXISTS workspace_trust (
        root TEXT PRIMARY KEY,
        trusted INTEGER NOT NULL CHECK (trusted IN (0, 1))
    ) STRICT, WITHOUT ROWID;

    CREATE TABLE IF NOT EXISTS workspace_sessions (
        session_id BLOB PRIMARY KEY CHECK (length(session_id) = 16),
        workspace_root TEXT NOT NULL REFERENCES workspaces(root) ON DELETE RESTRICT,
        archived INTEGER NOT NULL CHECK (archived IN (0, 1))
    ) STRICT, WITHOUT ROWID;
    CREATE INDEX IF NOT EXISTS workspace_sessions_by_root
        ON workspace_sessions(workspace_root, archived, session_id);";

/// 一个用户状态目录对应一份目录账本。不同宿主可分别打开同一个数据库。
pub struct WorkspaceRegistry {
    pub(crate) connection: Connection,
    discovery: Discovery,
    state_directory: AbsolutePathBuf,
}

impl WorkspaceRegistry {
    pub fn open(options: RegistryOptions<'_>) -> Result<Self, WorkspaceError> {
        let timeout_ms = i32::try_from(options.busy_timeout.as_millis())
            .map_err(|error| WorkspaceError::InvalidBusyTimeout(options.busy_timeout, error))?;
        let discovery = Discovery::new(options.home_dir, options.project_root_markers)?;
        let state_directory = canonical_directory(options.user_state_dir)?;
        // 与项目目录隔离，包含将主目录用作 dotfiles 仓库的情形。
        for ancestor in state_directory.as_path().ancestors() {
            if git_boundary(ancestor)? {
                return Err(WorkspaceError::StateInsideWorkspace(state_directory));
            }
        }
        let database = state_directory.as_path().join(DATABASE_NAME);
        if entry(&database)?.is_some_and(|metadata| !metadata.is_file()) {
            return Err(WorkspaceError::InvalidStateFile(database));
        }
        let mut connection = Connection::open(database)?;
        connection.pragma_update(None, "busy_timeout", timeout_ms)?;
        connection.pragma_update(None, "foreign_keys", true)?;

        let transaction = connection.transaction_with_behavior(TransactionBehavior::Immediate)?;
        transaction.execute_batch(SCHEMA)?;
        let broken_reference = transaction
            .query_row("PRAGMA foreign_key_check", [], |row| {
                row.get::<_, String>(0)
            })
            .optional()?;
        if broken_reference.is_some() {
            return Err(WorkspaceError::InvalidSessionReference);
        }
        transaction.commit()?;

        Ok(Self {
            connection,
            discovery,
            state_directory,
        })
    }

    /// 登记规范 checkout 并更新附加目录及主仓归属。会话和策略沿用原登记。
    pub fn register(
        &self,
        request: WorkspaceRegistration<'_>,
    ) -> Result<Workspace, WorkspaceError> {
        let location = self.discovery.resolve(request.working_directory)?;
        self.check_state_separation(&location.root)?;
        let mut additional_roots = BTreeSet::new();
        for directory in request.additional_roots {
            let directory = canonical_directory(directory)?;
            self.check_state_separation(&directory)?;
            if directory != location.root {
                additional_roots.insert(directory);
            }
        }
        self.connection.execute(
            "INSERT INTO workspaces(root, main_repository, additional_roots) VALUES (?1, ?2, ?3)
             ON CONFLICT(root) DO UPDATE SET
                main_repository = excluded.main_repository, additional_roots = excluded.additional_roots",
            params![
                path_key(&location.root)?,
                location.main_repository.as_deref().map(path_key).transpose()?,
                serde_json::to_string(&additional_roots)?,
            ],
        )?;
        Ok(Workspace {
            location,
            additional_roots,
        })
    }

    /// 注销目录登记。归档会话也须先摘除归属。
    pub fn unregister(&self, root: &AbsolutePathBuf) -> Result<bool, WorkspaceError> {
        match self
            .connection
            .execute("DELETE FROM workspaces WHERE root = ?1", [path_key(root)?])
        {
            Ok(changed) => Ok(changed != 0),
            Err(error) if error.sqlite_error_code() == Some(ErrorCode::ConstraintViolation) => {
                Err(WorkspaceError::WorkspaceInUse(root.clone(), error))
            }
            Err(error) => Err(error.into()),
        }
    }

    pub fn workspace(&self, root: &AbsolutePathBuf) -> Result<Option<Workspace>, WorkspaceError> {
        Ok(self
            .connection
            .prepare_cached(WORKSPACE_BY_ROOT)?
            .query_row([path_key(root)?], read_workspace)
            .optional()?)
    }

    pub fn workspaces(&self) -> Result<Vec<Workspace>, WorkspaceError> {
        let mut query = self.connection.prepare_cached(
            "SELECT root, main_repository, additional_roots FROM workspaces ORDER BY root",
        )?;
        Ok(query
            .query_map([], read_workspace)?
            .collect::<Result<_, _>>()?)
    }

    /// 由现存文件或目录反查最近的登记，搜索以项目边界和用户目录为止。
    pub fn workspace_for_path(
        &self,
        path: &AbsolutePathBuf,
    ) -> Result<Option<Workspace>, WorkspaceError> {
        let path = canonical(path)?;
        let directory = if fs::metadata(&path)
            .map_err(|error| io_error(&path, error))?
            .is_dir()
        {
            path.as_path()
        } else {
            // 文件所属目录是查询起点。
            let Some(parent) = path.as_path().parent() else {
                return Ok(None);
            };
            parent
        };
        let mut query = self.connection.prepare_cached(WORKSPACE_BY_ROOT)?;
        for ancestor in directory.ancestors() {
            if self.discovery.protected(ancestor) && ancestor != path.as_path() {
                break;
            }
            let root = path_key(ancestor)?;
            match query.query_row([root], read_workspace).optional()? {
                Some(workspace) => return Ok(Some(workspace)),
                None => {
                    // 未登记的独立项目保留自己的会话与信任边界。
                    if git_boundary(ancestor)? || self.discovery.project_marker(ancestor, false)? {
                        break;
                    }
                }
            }
        }
        Ok(None)
    }

    /// 按用户已确认的信任根记录决定。已验证的 linked worktree 使用同一主仓键。
    pub fn set_trust(
        &self,
        root: &AbsolutePathBuf,
        confirmation: TrustConfirmation<'_>,
    ) -> Result<(), WorkspaceError> {
        let trust_root = self.live_trust_root(root)?;
        let decision = confirmed_decision(&trust_root, confirmation)?;
        if self.discovery.protected(&trust_root) {
            return Err(WorkspaceError::TemporaryTrustOnly(trust_root));
        }
        let changed = self.connection.execute(
            "INSERT INTO workspace_trust(root, trusted)
             SELECT ?2, ?3 FROM workspaces WHERE root = ?1
             ON CONFLICT(root) DO UPDATE SET trusted = excluded.trusted",
            params![
                path_key(root)?,
                path_key(&trust_root)?,
                decision == TrustDecision::Trusted
            ],
        )?;
        require_workspace(changed, root)
    }

    /// 按已记录的信任根撤销决定，即使对应目录已经移除。
    pub fn revoke_trust(&self, trust_root: &AbsolutePathBuf) -> Result<bool, WorkspaceError> {
        let changed = self.connection.execute(
            "DELETE FROM workspace_trust WHERE root = ?1",
            [path_key(trust_root)?],
        )?;
        Ok(changed != 0)
    }

    pub fn set_policy(
        &self,
        root: &AbsolutePathBuf,
        policy: Option<&WorkspacePolicy>,
    ) -> Result<(), WorkspaceError> {
        validate_policy(policy)?;
        let policy = policy.map(serde_json::to_string).transpose()?;
        let changed = self.connection.execute(
            "UPDATE workspaces SET policy = ?2 WHERE root = ?1",
            params![path_key(root)?, policy],
        )?;
        require_workspace(changed, root)
    }

    /// 同一数据库读视图返回归属、规则与信任。Git 信任根根据当前 checkout 重新验证。
    pub fn access(
        &self,
        request: WorkspaceAccessRequest<'_>,
    ) -> Result<WorkspaceAccess, WorkspaceError> {
        let root = request.workspace_root;
        let trust_root = self.live_trust_root(root)?;
        let can_persist_trust = !self.discovery.protected(&trust_root);
        let persisted_key = can_persist_trust
            .then(|| path_key(&trust_root))
            .transpose()?;
        let row = self
            .connection
            .query_row(
                "SELECT w.root, w.main_repository, w.additional_roots, w.policy, t.trusted
             FROM workspaces w LEFT JOIN workspace_trust t ON t.root = ?2
             WHERE w.root = ?1",
                params![path_key(root)?, persisted_key],
                |row| {
                    Ok((
                        read_workspace(row)?,
                        row.get::<_, Option<String>>(3)?,
                        row.get::<_, Option<bool>>(4)?,
                    ))
                },
            )
            .optional()?;
        let (workspace, policy, recorded) =
            row.ok_or_else(|| WorkspaceError::Unregistered(root.clone()))?;
        let temporary = request
            .temporary_trust
            .map(|confirmation| confirmed_decision(&trust_root, confirmation))
            .transpose()?;
        let trust = temporary.or(recorded.map(|trusted| {
            if trusted {
                TrustDecision::Trusted
            } else {
                TrustDecision::Denied
            }
        }));
        let policy = policy.as_deref().map(serde_json::from_str).transpose()?;
        validate_policy(policy.as_ref())?;
        let ceiling = policy.as_ref().and_then(|policy| policy.permission_ceiling);
        let permission_mode = ceiling.map_or(request.global_permission_mode, |ceiling| {
            request.global_permission_mode.meet(ceiling)
        });
        let risk_markers = if trust.is_none() {
            Some(probe_markers(root, request.risk_markers)?)
        } else {
            None
        };
        Ok(WorkspaceAccess {
            workspace,
            trust_root,
            trust,
            can_persist_trust,
            risk_markers,
            permission_mode,
            policy: policy.filter(|_| trust == Some(TrustDecision::Trusted)),
        })
    }

    fn live_trust_root(&self, root: &AbsolutePathBuf) -> Result<AbsolutePathBuf, WorkspaceError> {
        let checkout = canonical_directory(root)?;
        if checkout != *root {
            return Err(WorkspaceError::WorkspaceMoved(root.clone(), checkout));
        }
        self.check_state_separation(root)?;
        Ok(main_repository(&checkout)?.unwrap_or(checkout))
    }

    fn check_state_separation(&self, root: &AbsolutePathBuf) -> Result<(), WorkspaceError> {
        let state = self.state_directory.as_path();
        let root = root.as_path();
        if root.starts_with(state) || (state.starts_with(root) && !self.discovery.protected(root)) {
            return Err(WorkspaceError::StateInsideWorkspace(
                self.state_directory.clone(),
            ));
        }
        Ok(())
    }
}

fn validate_policy(policy: Option<&WorkspacePolicy>) -> Result<(), WorkspaceError> {
    match policy.and_then(|policy| policy.permission_ceiling) {
        Some(mode @ (PermissionMode::Auto | PermissionMode::Bypass)) => {
            Err(WorkspaceError::InvalidPermissionCeiling(mode))
        }
        Some(
            PermissionMode::Default
            | PermissionMode::AcceptEdits
            | PermissionMode::ReadOnly
            | PermissionMode::DontAsk,
        )
        | None => Ok(()),
    }
}

fn confirmed_decision(
    trust_root: &AbsolutePathBuf,
    confirmation: TrustConfirmation<'_>,
) -> Result<TrustDecision, WorkspaceError> {
    if confirmation.trust_root != trust_root {
        return Err(WorkspaceError::TrustRootChanged(
            confirmation.trust_root.clone(),
            trust_root.clone(),
        ));
    }
    Ok(confirmation.decision)
}

fn read_workspace(row: &Row<'_>) -> rusqlite::Result<Workspace> {
    let root = read_path(row, 0)?;
    let main_repository = row
        .get::<_, Option<String>>(1)?
        .map(|path| decode_path(&path, 1))
        .transpose()?;
    let additional_roots = serde_json::from_str(&row.get::<_, String>(2)?).map_err(|error| {
        rusqlite::Error::FromSqlConversionFailure(2, Type::Text, Box::new(error))
    })?;
    Ok(Workspace {
        location: WorkspaceLocation {
            root,
            main_repository,
        },
        additional_roots,
    })
}

pub(crate) fn read_path(row: &Row<'_>, index: usize) -> rusqlite::Result<AbsolutePathBuf> {
    decode_path(&row.get::<_, String>(index)?, index)
}

fn decode_path(path: &str, index: usize) -> rusqlite::Result<AbsolutePathBuf> {
    let path = Path::new(path);
    let result = if path.is_absolute() {
        AbsolutePathBuf::from_absolute_path_checked(path)
    } else {
        Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "登记路径须为绝对路径",
        ))
    };
    result.map_err(|error| {
        rusqlite::Error::FromSqlConversionFailure(index, Type::Text, Box::new(error))
    })
}

pub(crate) fn path_key(path: &Path) -> Result<&str, WorkspaceError> {
    path.to_str()
        .ok_or_else(|| WorkspaceError::PathEncoding(path.to_path_buf()))
}

fn require_workspace(changed: usize, root: &AbsolutePathBuf) -> Result<(), WorkspaceError> {
    if changed == 0 {
        return Err(WorkspaceError::Unregistered(root.clone()));
    }
    Ok(())
}
