use aelita_absolute_path::AbsolutePathBuf;
use aelita_types::id::SessionId;
use rusqlite::{OptionalExtension, Row, params};

use crate::registry::{path_key, read_path};
use crate::{SessionScope, WorkspaceError, WorkspaceRegistry, WorkspaceSession};

impl WorkspaceRegistry {
    /// 通过会话使用的目录登记归属。同一会话重复绑定保留归档状态。
    pub fn bind_session(
        &self,
        session_id: SessionId,
        working_directory: &AbsolutePathBuf,
    ) -> Result<(), WorkspaceError> {
        let workspace = self
            .workspace_for_path(working_directory)?
            .ok_or_else(|| WorkspaceError::Unregistered(working_directory.clone()))?;
        let changed = self.connection.execute(
            "INSERT INTO workspace_sessions(session_id, workspace_root, archived) VALUES (?1, ?2, 0)
             ON CONFLICT(session_id) DO UPDATE SET workspace_root = excluded.workspace_root
             WHERE workspace_sessions.workspace_root = excluded.workspace_root",
            params![session_id.as_ref(), path_key(&workspace.location.root)?],
        )?;
        if changed == 0 {
            return Err(WorkspaceError::SessionAlreadyBound(session_id));
        }
        Ok(())
    }

    pub fn session(
        &self,
        session_id: SessionId,
    ) -> Result<Option<WorkspaceSession>, WorkspaceError> {
        Ok(self
            .connection
            .prepare_cached(
                "SELECT session_id, workspace_root, archived FROM workspace_sessions
                 WHERE session_id = ?1",
            )?
            .query_row([session_id.as_ref()], read_binding)
            .optional()?)
    }

    /// 同仓查询按已登记的主仓聚合。普通目录以自身作为查询范围。
    pub fn sessions(
        &self,
        scope: SessionScope<'_>,
        archived: Option<bool>,
    ) -> Result<Vec<WorkspaceSession>, WorkspaceError> {
        let (root, sql) = match scope {
            SessionScope::Workspace(root) => (
                root,
                "SELECT session_id, workspace_root, archived FROM workspace_sessions
                 WHERE workspace_root = ?1 AND (?2 IS NULL OR archived = ?2)
                 ORDER BY session_id",
            ),
            SessionScope::Repository(root) => (
                root,
                "SELECT session_id, workspace_root, archived FROM workspace_sessions
                 WHERE (workspace_root = ?1 OR workspace_root IN (
                    SELECT root FROM workspaces WHERE main_repository = (
                        SELECT main_repository FROM workspaces WHERE root = ?1
                    )
                 )) AND (?2 IS NULL OR archived = ?2)
                 ORDER BY session_id",
            ),
        };
        let mut statement = self.connection.prepare_cached(sql)?;
        Ok(statement
            .query_map(params![path_key(root)?, archived], read_binding)?
            .collect::<Result<_, _>>()?)
    }

    pub fn set_archived(
        &self,
        session_id: SessionId,
        archived: bool,
    ) -> Result<(), WorkspaceError> {
        let changed = self.connection.execute(
            "UPDATE workspace_sessions SET archived = ?2 WHERE session_id = ?1",
            params![session_id.as_ref(), archived],
        )?;
        if changed == 0 {
            return Err(WorkspaceError::SessionUnbound(session_id));
        }
        Ok(())
    }

    /// 会话被宿主删除后摘除归属。
    pub fn unbind_session(&self, session_id: SessionId) -> Result<bool, WorkspaceError> {
        let changed = self.connection.execute(
            "DELETE FROM workspace_sessions WHERE session_id = ?1",
            [session_id.as_ref()],
        )?;
        Ok(changed != 0)
    }
}

fn read_binding(row: &Row<'_>) -> rusqlite::Result<WorkspaceSession> {
    Ok(WorkspaceSession {
        session_id: SessionId::new(row.get(0)?),
        workspace_root: read_path(row, 1)?,
        archived: row.get(2)?,
    })
}
