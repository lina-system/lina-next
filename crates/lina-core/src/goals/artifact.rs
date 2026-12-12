//! Files produced by a run: staged hashes/sizes and forge commits.

use tokio_postgres::Row;
use uuid::Uuid;

use super::{Claim, GoalId, RunId, TaskId, exec, exec_hit, exists, lock, query_map};
use crate::forge;
use crate::store::{AgentId, StoreError, Transaction};

const ADD: &str = "INSERT INTO goals.artifacts (run_id, name, sha256, bytes, large)
    SELECT run_id, $3, $4, $5, $6 FROM goals.runs
    WHERE run_id = $1 AND state = 'running' AND ($2::uuid IS NULL OR claim = $2)
    ON CONFLICT (run_id, name) DO UPDATE SET sha256 = EXCLUDED.sha256, bytes = EXCLUDED.bytes,
      large = EXCLUDED.large";
const HELD: &str =
    "SELECT 1 FROM goals.runs WHERE run_id = $1 AND claim = $2 AND state = 'running'";
const BLOB_USED: &str = "SELECT 1 FROM goals.artifacts WHERE run_id = $1 AND sha256 = $2 LIMIT 1";
const ONE: &str = "SELECT a.sha256, a.bytes, a.commit, t.goal_id, a.repo, a.large
    FROM goals.artifacts a JOIN goals.runs r USING (run_id) JOIN goals.tasks t USING (task_id)
    WHERE a.run_id = $1 AND a.name = $2";
const KEPT: &str = "SELECT a.sha256, a.bytes, a.commit, t.goal_id, a.repo, a.large
    FROM goals.artifacts a JOIN goals.runs r USING (run_id) JOIN goals.tasks t USING (task_id)
    JOIN goals.goals g USING (goal_id)
    WHERE a.run_id = $1 AND a.name = $2 AND r.state IN ('proven', 'accepted') AND g.agent = $3";
/// The agents that keep the goal a file is a result of, once the run that left it is proven or accepted.
const KEEPERS: &str = "SELECT DISTINCT g.agent
    FROM goals.artifacts a JOIN goals.runs r USING (run_id) JOIN goals.tasks t USING (task_id)
    JOIN goals.goals g USING (goal_id)
    WHERE g.goal_id = $1 AND a.name = $2 AND a.repo = $3 AND r.state IN ('proven', 'accepted')";
const AFTER: &str =
    "SELECT d.n, d.title, a.run_id, a.name, a.sha256, a.bytes, a.commit, d.goal_id, a.repo, a.large
    FROM goals.tasks t
    JOIN goals.tasks d ON d.goal_id = t.goal_id AND d.n = ANY (t.after)
    JOIN LATERAL (SELECT run_id FROM goals.runs r
                  WHERE r.task_id = d.task_id AND r.state IN ('proven', 'accepted')
                  ORDER BY r.attempt DESC LIMIT 1) r ON true
    JOIN goals.artifacts a ON a.run_id = r.run_id
    WHERE t.task_id = $1 ORDER BY d.n, a.name";
const AREAS: &str = "SELECT DISTINCT area FROM goals.goals WHERE area IS NOT NULL ORDER BY area";
pub const AREA_REPOS: &str = "SELECT area FROM goals.area_repos UNION
    SELECT area FROM goals.goals WHERE area IS NOT NULL AND area <> 'inbox' AND area <> 'brain' ORDER BY 1";
const LOOKUP: &str = "SELECT a.run_id, t.task_id, t.goal_id, a.commit, a.accepted_at IS NOT NULL
    FROM goals.artifacts a JOIN goals.runs r USING (run_id) JOIN goals.tasks t USING (task_id)
    JOIN goals.goals g USING (goal_id)
    WHERE coalesce(g.area, $4) = $1 AND t.goal_id = $2 AND a.name = $3
    ORDER BY r.not_before, r.run_id";
const ACCEPT: &str = "UPDATE goals.artifacts a SET accepted_at = now()
    FROM goals.runs r JOIN goals.tasks t USING (task_id) JOIN goals.goals g USING (goal_id)
    WHERE a.run_id = r.run_id AND coalesce(g.area, $4) = $1 AND t.goal_id = $2 AND a.name = $3
      AND a.accepted_at IS NULL";
const ACCEPT_GOAL: &str = "UPDATE goals.artifacts a SET accepted_at = now()
    FROM goals.runs r JOIN goals.tasks t USING (task_id)
    WHERE a.run_id = r.run_id AND t.goal_id = $1 AND a.accepted_at IS NULL";

pub struct Touch {
    pub run: Uuid,
    pub task: Uuid,
    pub goal: Uuid,
    pub commit: Option<String>,
    pub accepted: bool,
}

#[derive(Debug, PartialEq, Eq)]
pub struct Artifact {
    pub sha256: Vec<u8>,
    pub bytes: i64,
    pub commit: Option<Commit>,
    pub goal: Uuid,
    pub large: bool,
}

#[derive(Debug, PartialEq, Eq)]
pub struct AfterRow {
    pub task: i32,
    pub title: String,
    pub run: RunId,
    pub name: String,
    pub artifact: Artifact,
}

#[derive(Debug, PartialEq, Eq)]
pub struct Commit {
    pub repo: String,
    pub id: String,
}

/// Records an artifact without an event: no reader waits on a run's files before its end.
pub async fn artifact_add(
    tx: &Transaction<'_>,
    run: RunId,
    claim: Option<Claim>,
    name: &str,
    sha256: &[u8],
    bytes: i64,
    large: bool,
) -> Result<bool, StoreError> {
    lock(tx).await?;
    exec_hit(
        tx,
        ADD,
        &[&run.0, &claim.map(|c| c.0), &name, &sha256, &bytes, &large],
    )
    .await
}

pub async fn artifact_claim_holds(
    tx: &Transaction<'_>,
    run: RunId,
    claim: Claim,
) -> Result<bool, StoreError> {
    exists(tx, HELD, &[&run.0, &claim.0]).await
}

pub async fn artifact_blob_used(
    tx: &Transaction<'_>,
    run: RunId,
    sha256: &[u8],
) -> Result<bool, StoreError> {
    exists(tx, BLOB_USED, &[&run.0, &sha256]).await
}

pub async fn areas(tx: &Transaction<'_>) -> Result<Vec<String>, StoreError> {
    query_map(tx, AREAS, &[], |r| r.get(0)).await
}

pub async fn area_repos(tx: &Transaction<'_>) -> Result<Vec<String>, StoreError> {
    query_map(tx, AREA_REPOS, &[], |r| r.get(0)).await
}

pub async fn artifact_lookup(
    tx: &Transaction<'_>,
    repo: &str,
    goal: Uuid,
    name: &str,
) -> Result<Vec<Touch>, StoreError> {
    query_map(tx, LOOKUP, &[&repo, &goal, &name, &forge::INBOX], |row| {
        Touch {
            run: row.get(0),
            task: row.get(1),
            goal: row.get(2),
            commit: row.get(3),
            accepted: row.get(4),
        }
    })
    .await
}

pub async fn artifact_accept(
    tx: &Transaction<'_>,
    repo: &str,
    goal: Uuid,
    name: &str,
) -> Result<(), StoreError> {
    lock(tx).await?;
    exec(tx, ACCEPT, &[&repo, &goal, &name, &forge::INBOX]).await
}

pub(super) async fn artifacts_accept(tx: &Transaction<'_>, goal: GoalId) -> Result<(), StoreError> {
    lock(tx).await?;
    exec(tx, ACCEPT_GOAL, &[&goal.0]).await
}

pub async fn artifact(
    tx: &Transaction<'_>,
    run: RunId,
    name: &str,
) -> Result<Option<Artifact>, StoreError> {
    Ok(tx
        .query_opt(ONE, &[&run.0, &name])
        .await?
        .map(|r| artifact_at(&r, 0)))
}

/// Checks `proven`/`accepted` and goal ownership because `goals.artifacts` has no agent scope column.
pub async fn artifact_kept(
    tx: &Transaction<'_>,
    agent: &AgentId,
    run: RunId,
    name: &str,
) -> Result<Option<Artifact>, StoreError> {
    Ok(tx
        .query_opt(KEPT, &[&run.0, &name, &agent.as_str()])
        .await?
        .map(|r| artifact_at(&r, 0)))
}

/// Who keeps the goal that the file `name` in `repo` is a result of. Empty when it is no result of that goal.
pub async fn result_keepers(
    tx: &Transaction<'_>,
    goal: Uuid,
    name: &str,
    repo: &str,
) -> Result<Vec<String>, StoreError> {
    query_map(tx, KEEPERS, &[&goal, &name, &repo], |row| row.get(0)).await
}

pub async fn artifacts_after(
    tx: &Transaction<'_>,
    task: TaskId,
) -> Result<Vec<AfterRow>, StoreError> {
    query_map(tx, AFTER, &[&task.0], |row| AfterRow {
        task: row.get(0),
        title: row.get(1),
        run: RunId(row.get(2)),
        name: row.get(3),
        artifact: artifact_at(row, 4),
    })
    .await
}

fn artifact_at(row: &Row, at: usize) -> Artifact {
    Artifact {
        sha256: row.get(at),
        bytes: row.get(at + 1),
        commit: row
            .get::<_, Option<String>>(at + 4)
            .zip(row.get(at + 2))
            .map(|(repo, id)| Commit { repo, id }),
        goal: row.get(at + 3),
        large: row.get(at + 5),
    }
}
