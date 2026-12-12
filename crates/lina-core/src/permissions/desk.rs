//! What the owner, or the core for a view it made, allowed an agent on one Desk file (lina#26), in
//! `permissions.desk_grants`. An allowance is for the file as it exists: its row names the commit that put the file
//! at its path, so a different file at the same path and a moved file have none. Every allowance and every
//! revocation stays as a row.

use serde_json::Value;
use tokio_postgres::types::Json;

use crate::store::{Store, StoreError};
use crate::views::{Can, FileRef};

const MAY: &str = "SELECT EXISTS (
        SELECT FROM permissions.desk_grants
        WHERE agent_id = $1 AND repo = $2 AND path = $3 AND born = $4 AND revoked_at IS NULL
          AND (can = 'edit' OR NOT $5))";
/// Ends what is in force for the agent at the path, but for the very allowance that is asked for.
const SUPERSEDE: &str = "UPDATE permissions.desk_grants SET revoked_at = now(), revoked_by = $6
    WHERE agent_id = $1 AND repo = $2 AND path = $3 AND revoked_at IS NULL AND (born <> $4 OR can <> $5)";
const ALLOW: &str =
    "INSERT INTO permissions.desk_grants (agent_id, repo, path, born, can, granted_by)
    VALUES ($1, $2, $3, $4, $5, $6)
    ON CONFLICT (agent_id, repo, path, born) WHERE revoked_at IS NULL DO NOTHING";
const REVOKE: &str = "UPDATE permissions.desk_grants SET revoked_at = now(), revoked_by = $4
    WHERE agent_id = $1 AND repo = $2 AND path = $3 AND revoked_at IS NULL";
const IN_FORCE: &str = "SELECT agent_id, can, granted_by ->> 'kind' = 'core', floor(extract(epoch FROM granted_at))::bigint
    FROM permissions.desk_grants
    WHERE repo = $1 AND path = $2 AND born = $3 AND revoked_at IS NULL ORDER BY agent_id";

/// An allowance in force.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Grant {
    pub agent: String,
    pub can: Can,
    /// The core gave it, for a file it made for a view of the agent. Otherwise the owner did, from a device.
    pub by_core: bool,
    /// Seconds since the epoch.
    pub at: i64,
}

fn word(can: Can) -> &'static str {
    match can {
        Can::Read => "read",
        Can::Edit => "edit",
    }
}

/// Whether an allowance in force lets the agent do this with the file that `born` put at its path.
pub async fn granted(
    store: &Store,
    agent: &str,
    file: &FileRef,
    born: &str,
    can: Can,
) -> Result<bool, StoreError> {
    let edit = can == Can::Edit;
    store
        .shared(async |tx| {
            Ok(tx
                .query_one(MAY, &[&agent, &file.repo, &file.path, &born, &edit])
                .await?
                .get(0))
        })
        .await
}

/// One allowance for the file that `born` put at its path, by `by`. What the agent already holds there with another
/// reach ends, and the very allowance that is in force stays as it is.
pub async fn allow(
    store: &Store,
    agent: &str,
    file: &FileRef,
    born: &str,
    can: Can,
    by: &Value,
) -> Result<(), StoreError> {
    let (can, by) = (word(can), Json(by));
    let row: [&(dyn tokio_postgres::types::ToSql + Sync); 6] =
        [&agent, &file.repo, &file.path, &born, &can, &by];
    store
        .shared(async |tx| {
            tx.execute(SUPERSEDE, &row).await?;
            tx.execute(ALLOW, &row).await?;
            Ok(())
        })
        .await
}

/// Takes back what an agent was allowed at a path, by `by`. False when it was allowed nothing there.
pub async fn revoke(
    store: &Store,
    agent: &str,
    file: &FileRef,
    by: &Value,
) -> Result<bool, StoreError> {
    let by = Json(by);
    store
        .shared(async |tx| {
            Ok(tx
                .execute(REVOKE, &[&agent, &file.repo, &file.path, &by])
                .await?
                > 0)
        })
        .await
}

/// The allowances in force for the file that `born` put at its path.
pub async fn in_force(store: &Store, file: &FileRef, born: &str) -> Result<Vec<Grant>, StoreError> {
    store
        .shared(async |tx| {
            let rows = tx.query(IN_FORCE, &[&file.repo, &file.path, &born]).await?;
            Ok(rows
                .iter()
                .map(|row| Grant {
                    agent: row.get(0),
                    can: match row.get::<_, &str>(1) {
                        "edit" => Can::Edit,
                        _ => Can::Read,
                    },
                    by_core: row.get(2),
                    at: row.get(3),
                })
                .collect())
        })
        .await
}
