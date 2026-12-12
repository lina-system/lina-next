//! Stored one-shot approval grants in `permissions.call_grants`.

use uuid::Uuid;

use crate::permissions::ask::Act;
use crate::store::{AgentId, StoreError, Transaction};

const GRANT: &str =
    "INSERT INTO permissions.call_grants (agent_id, conversation_id, content_version, summary)
    VALUES ($1, $2, $3, $4)
    ON CONFLICT (conversation_id, content_version)
        DO UPDATE SET summary = excluded.summary, granted_at = now(), used_at = NULL";
const TAKE: &str = "UPDATE permissions.call_grants SET used_at = clock_timestamp()
    WHERE conversation_id = $1 AND content_version = $2 AND summary = $3 AND used_at IS NULL
      AND (starts_with(content_version, 'act:') OR granted_at > clock_timestamp() - interval '24 hours')";
/// The act a clarification question named, from the question on its call's row (crate::host).
const ACT: &str = "SELECT question -> 'act' FROM talk.tool_calls
    WHERE conversation_id = $1 AND question ->> 'version' = $2 AND question ? 'act'
    ORDER BY asked_at DESC LIMIT 1";

pub async fn grant(
    tx: &Transaction<'_>,
    agent: &AgentId,
    conv: Uuid,
    version: &str,
    summary: &str,
) -> Result<(), StoreError> {
    tx.execute(GRANT, &[&agent.as_str(), &conv, &version, &summary])
        .await?;
    Ok(())
}

/// Consumes a grant only when the current summary matches what the person approved.
pub async fn take(
    tx: &Transaction<'_>,
    conv: Uuid,
    version: &str,
    summary: &str,
) -> Result<bool, StoreError> {
    Ok(tx.execute(TAKE, &[&conv, &version, &summary]).await? == 1)
}

pub async fn act_of(
    tx: &Transaction<'_>,
    conv: Uuid,
    version: &str,
) -> Result<Option<Act>, StoreError> {
    let row = tx.query_opt(ACT, &[&conv, &version]).await?;
    Ok(row.and_then(|r| serde_json::from_value(r.get::<_, serde_json::Value>(0)).ok()))
}
