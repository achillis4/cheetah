//! Which notebooks were open, to reopen them with the workspace.

use std::path::PathBuf;

use db::{
    query,
    sqlez::{domain::Domain, thread_safe_connection::ThreadSafeConnection},
    sqlez_macros::sql,
};
use workspace::{ItemId, WorkspaceDb, WorkspaceId};

pub struct NotebookDb(ThreadSafeConnection);

impl Domain for NotebookDb {
    const NAME: &str = stringify!(NotebookDb);

    const MIGRATIONS: &[&str] = &[sql!(
        CREATE TABLE notebooks (
            workspace_id INTEGER,
            item_id INTEGER UNIQUE,

            path BLOB,

            PRIMARY KEY(workspace_id, item_id),
            FOREIGN KEY(workspace_id) REFERENCES workspaces(workspace_id)
            ON DELETE CASCADE
        ) STRICT;
    )];
}

db::static_connection!(NotebookDb, [WorkspaceDb]);

impl NotebookDb {
    query! {
        pub async fn save_path(
            item_id: ItemId,
            workspace_id: WorkspaceId,
            path: PathBuf
        ) -> Result<()> {
            INSERT OR REPLACE INTO notebooks(item_id, workspace_id, path)
            VALUES (?, ?, ?)
        }
    }

    query! {
        pub fn path(item_id: ItemId, workspace_id: WorkspaceId) -> Result<Option<PathBuf>> {
            SELECT path
            FROM notebooks
            WHERE item_id = ? AND workspace_id = ?
        }
    }
}
