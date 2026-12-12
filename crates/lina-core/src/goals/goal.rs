//! Goals, their lines, and their decisions.

use uuid::Uuid;

use super::{
    GoalId, Kind, RunId, TaskId, TodoId, artifact, emit, event, exec, exec_hit, exists, lock,
    lock_exec_event, query_col, query_map, query_opt_col, run, touch,
};
use crate::store::{AgentId, StoreError, Transaction};

const OPEN: &str =
    "INSERT INTO goals.goals (goal_id, agent, conversation_id, title, direction, area, purpose)
    VALUES ($1, $2, $3, $4, $5, $6, $7)";
const LINK: &str = "UPDATE goals.goals SET task_id = $2 WHERE goal_id = $1";
/// Single statement so inserting the old title and updating the current title share a snapshot.
const RENAME: &str = "WITH old AS (
        SELECT goal_id, title FROM goals.goals WHERE goal_id = $1 AND title IS DISTINCT FROM $2),
    kept AS (
        INSERT INTO goals.goal_titles (goal_id, n, title)
        SELECT goal_id, coalesce((SELECT max(n) FROM goals.goal_titles WHERE goal_id = old.goal_id), 0) + 1, title
        FROM old RETURNING goal_id),
    renamed AS (
        UPDATE goals.goals AS g SET title = $2, changed_at = now(), wake_tries = 0
        FROM old WHERE g.goal_id = old.goal_id RETURNING g.goal_id)
    SELECT renamed.goal_id FROM renamed JOIN kept ON kept.goal_id = renamed.goal_id";
const STOP: &str = "UPDATE goals.goals SET state = 'stopped', state_why = $2, state_at = now(), changed_at = now(), wake_tries = 0
    WHERE goal_id = $1 AND state = 'open'";
const FIRST: &str = "SELECT t.goal_id FROM goals.goals g JOIN goals.tasks t USING (task_id)
    WHERE g.goal_id = $1 AND t.state = 'planned'";
const PARTS: &str = "SELECT g.goal_id FROM goals.goals g JOIN goals.tasks t USING (task_id)
    WHERE t.goal_id = $1 AND t.state = 'planned' AND g.state = 'open' ORDER BY t.n";
const LIVE_RUNS: &str = "SELECT r.run_id FROM goals.runs r JOIN goals.tasks t USING (task_id)
    WHERE t.goal_id = $1 AND r.state IN ('queued','running') ORDER BY t.n";
const RESUME: &str = "UPDATE goals.goals SET state = 'open', state_why = '', state_at = now(), changed_at = now(), wake_tries = 0, wakes = 0
    WHERE goal_id = $1 AND state = 'stopped'";
const DONE: &str = "UPDATE goals.goals g SET state = 'done', state_why = $3, line = coalesce($2, g.line),
        state_at = now(), changed_at = now(), wake_tries = 0
    WHERE g.goal_id = $1 AND g.state = 'open'
      AND NOT EXISTS (SELECT FROM goals.tasks t WHERE t.goal_id = g.goal_id AND t.state = 'planned')
      AND NOT EXISTS (SELECT FROM goals.runs r JOIN goals.tasks t USING (task_id)
                      WHERE t.goal_id = g.goal_id AND r.state NOT IN ('proven','accepted','rejected','cancelled'))";
const HAND_BACK: &str = "UPDATE goals.tasks t SET state = 'done', state_at = now(), line = g.line
    FROM goals.goals g WHERE g.goal_id = $1 AND t.task_id = g.task_id AND t.state = 'planned'
    RETURNING t.task_id, t.goal_id";
const AREA: &str = "UPDATE goals.goals SET area = $2, changed_at = now(), wake_tries = 0
    WHERE goal_id = $1 AND state = 'open' AND area IS DISTINCT FROM $2";
const RETRO: &str = "INSERT INTO goals.retros (goal_id, worked, failed) VALUES ($1, $2, $3)";
const KNOWN: &str = "SELECT FROM goals.goals WHERE goal_id = $1";
const CURRENT_AREA: &str = "SELECT area FROM goals.goals WHERE goal_id = $1";
const KEPT_AREA: &str = "SELECT area FROM goals.goals WHERE goal_id = $1 AND agent = $2";
const WAKE: &str = "UPDATE goals.goals SET wake_tries = wake_tries + 1, wakes = wakes + 1 WHERE goal_id = $1 AND state = 'open'";
const FOLDERS: &str = "SELECT goal_id, title, area, floor(extract(epoch FROM created_at))::bigint, state = 'done' FROM goals.goals";
const LINE_SET: &str = "WITH g AS (UPDATE goals.goals SET line = $2 WHERE goal_id = $1 RETURNING 'goal' AS kind, goal_id),
         t AS (UPDATE goals.tasks SET line = $2 WHERE task_id = $1 RETURNING 'task', goal_id),
         w AS (UPDATE goals.todos SET line = $2 WHERE todo_id = $1 RETURNING 'todo', goal_id)
    SELECT * FROM g UNION ALL SELECT * FROM t UNION ALL SELECT * FROM w";
const DECISION_ADD: &str = "INSERT INTO goals.decisions (goal_id, agent, sentence, data, origin, tier, todo_id, message_id, why, turn_id)
    SELECT goal_id, agent, $2, $3, $4, $5, $6, $7, $8, $9 FROM goals.goals WHERE goal_id = $1";
const DECISION_HELD: &str = "SELECT EXISTS (SELECT FROM goals.decisions
    WHERE goal_id = $1 AND origin = 'person' AND todo_id IS NULL AND message_id = $2 AND sentence = $3)";

pub async fn goal_open(
    tx: &Transaction<'_>,
    agent: &AgentId,
    conversation: Uuid,
    title: &str,
    direction: &str,
    area: Option<&str>,
    purpose: Option<&str>,
) -> Result<GoalId, StoreError> {
    lock(tx).await?;
    let goal = GoalId(Uuid::new_v4());
    exec(
        tx,
        OPEN,
        &[
            &goal.0,
            &agent.as_str(),
            &conversation,
            &title,
            &direction,
            &area,
            &purpose,
        ],
    )
    .await?;
    if let Some(area) = area {
        remember(tx, area).await?;
    }
    event(tx, Kind::Goal, goal.0).await?;
    Ok(goal)
}

pub async fn goal_rename(
    tx: &Transaction<'_>,
    goal: GoalId,
    title: &str,
) -> Result<bool, StoreError> {
    lock(tx).await?;
    if !exists(tx, RENAME, &[&goal.0, &title]).await? {
        return Ok(false);
    }
    event(tx, Kind::Goal, goal.0).await?;
    Ok(true)
}

pub(crate) async fn goal_link(
    tx: &Transaction<'_>,
    goal: GoalId,
    task: TaskId,
) -> Result<(), StoreError> {
    exec(tx, LINK, &[&goal.0, &task.0]).await
}

/// Stops an open goal, cancels live runs, recursively stops linked sub-goals, and touches any waiting parent goal.
pub async fn goal_stop(tx: &Transaction<'_>, goal: GoalId, why: &str) -> Result<bool, StoreError> {
    if !lock_exec_event(tx, STOP, &[&goal.0, &why], Kind::Goal, goal.0).await? {
        return Ok(false);
    }
    for row in tx.query(LIVE_RUNS, &[&goal.0]).await? {
        run::cancel(tx, RunId(row.get(0))).await?;
    }
    for row in tx.query(PARTS, &[&goal.0]).await? {
        Box::pin(goal_stop(tx, GoalId(row.get(0)), why)).await?;
    }
    for row in tx.query(FIRST, &[&goal.0]).await? {
        touch(tx, GoalId(row.get(0))).await?;
    }
    Ok(true)
}

pub async fn goal_resume(tx: &Transaction<'_>, goal: GoalId) -> Result<bool, StoreError> {
    lock_exec_event(tx, RESUME, &[&goal.0], Kind::Goal, goal.0).await
}

pub fn valid_area(name: &str) -> bool {
    !name.is_empty()
        && name != crate::forge::INBOX
        && name != crate::forge::BRAIN
        && !name.starts_with(['.', '-'])
        && !name.chars().any(|ch| {
            matches!(ch, '/' | '\\' | '\0' | '?' | '#' | ':')
                || ch.is_whitespace()
                || ch.is_control()
        })
}

pub async fn goal_area(tx: &Transaction<'_>, goal: GoalId, area: &str) -> Result<bool, StoreError> {
    if area != crate::forge::INBOX && !valid_area(area) {
        return Ok(false);
    }
    lock(tx).await?;
    if !exec_hit(tx, AREA, &[&goal.0, &area]).await? {
        return Ok(false);
    }
    remember(tx, area).await?;
    event(tx, Kind::Goal, goal.0).await?;
    Ok(true)
}

async fn remember(tx: &Transaction<'_>, area: &str) -> Result<(), StoreError> {
    if valid_area(area) {
        exec(
            tx,
            "INSERT INTO goals.area_repos (area) VALUES ($1) ON CONFLICT DO NOTHING",
            &[&area],
        )
        .await?;
    }
    Ok(())
}

pub async fn goal_done(
    tx: &Transaction<'_>,
    goal: GoalId,
    line: Option<&str>,
    worked: &[String],
    failed: &[String],
) -> Result<bool, StoreError> {
    end(tx, goal, line, "", worked, failed).await
}

async fn end(
    tx: &Transaction<'_>,
    goal: GoalId,
    line: Option<&str>,
    why: &str,
    worked: &[String],
    failed: &[String],
) -> Result<bool, StoreError> {
    lock(tx).await?;
    if !exec_hit(tx, DONE, &[&goal.0, &line, &why]).await? {
        return Ok(false);
    }
    exec(tx, RETRO, &[&goal.0, &worked, &failed]).await?;
    event(tx, Kind::Goal, goal.0).await?;
    for row in tx.query(HAND_BACK, &[&goal.0]).await? {
        emit(tx, Kind::Task, row.get(0), Some(row.get(1))).await?;
    }
    Ok(true)
}

#[derive(Debug, PartialEq, Eq)]
pub enum AreaSet {
    Changed,
    Unchanged,
    Unknown,
    NotOpen,
    Invalid,
}

/// The area of a goal this agent keeps, `None` inside when the goal has none yet. `None` when the agent keeps no such
/// goal.
pub async fn goal_area_kept(
    tx: &Transaction<'_>,
    goal: GoalId,
    agent: &str,
) -> Result<Option<Option<String>>, StoreError> {
    query_opt_col(tx, KEPT_AREA, &[&goal.0, &agent]).await
}

pub async fn goal_area_by_person(
    tx: &Transaction<'_>,
    goal: GoalId,
    area: &str,
) -> Result<AreaSet, StoreError> {
    if !valid_area(area) {
        return Ok(AreaSet::Invalid);
    }
    if goal_area(tx, goal, area).await? {
        return Ok(AreaSet::Changed);
    }
    let Some(current) = query_opt_col::<Option<String>>(tx, CURRENT_AREA, &[&goal.0]).await? else {
        return Ok(AreaSet::Unknown);
    };
    if current.as_deref() == Some(area) {
        return Ok(AreaSet::Unchanged);
    }
    // The update matches only an open goal whose area differs, so any remaining known goal is not open.
    Ok(AreaSet::NotOpen)
}

#[derive(Debug, PartialEq, Eq)]
pub enum Renamed {
    Changed,
    Unchanged,
    Unknown,
}

pub async fn goal_rename_by_person(
    tx: &Transaction<'_>,
    goal: GoalId,
    title: &str,
) -> Result<Renamed, StoreError> {
    if goal_rename(tx, goal, title).await? {
        return Ok(Renamed::Changed);
    }
    Ok(if exists(tx, KNOWN, &[&goal.0]).await? {
        Renamed::Unchanged
    } else {
        Renamed::Unknown
    })
}

#[derive(Debug, PartialEq, Eq)]
pub enum Marked {
    Done,
    Unknown,
    Refused,
}

/// Person-marked completion also accepts every artifact on the goal's runs; an agent's `goal_done` accepts none.
pub async fn goal_done_by_person(tx: &Transaction<'_>, goal: GoalId) -> Result<Marked, StoreError> {
    if end(tx, goal, None, "person", &[], &[]).await? {
        artifact::artifacts_accept(tx, goal).await?;
        return Ok(Marked::Done);
    }
    Ok(if exists(tx, KNOWN, &[&goal.0]).await? {
        Marked::Refused
    } else {
        Marked::Unknown
    })
}

pub struct GoalFolder {
    pub goal: Uuid,
    pub title: String,
    pub area: Option<String>,
    pub started_at: i64,
    pub done: bool,
}

pub async fn goal_folders(tx: &Transaction<'_>) -> Result<Vec<GoalFolder>, StoreError> {
    query_map(tx, FOLDERS, &[], |r| GoalFolder {
        goal: r.get(0),
        title: r.get(1),
        area: r.get(2),
        started_at: r.get(3),
        done: r.get(4),
    })
    .await
}

/// Counts one wake without changing `changed_at`, so three no-op wakes read as stuck.
pub async fn goal_wake(tx: &Transaction<'_>, goal: GoalId) -> Result<bool, StoreError> {
    lock_exec_event(tx, WAKE, &[&goal.0], Kind::Goal, goal.0).await
}

/// Writes the state line on a goal, task, or to-do; on a task, also mirrors onto its running run.
pub async fn line_set(tx: &Transaction<'_>, item: Uuid, line: &str) -> Result<bool, StoreError> {
    lock(tx).await?;
    let Some(row) = tx.query_opt(LINE_SET, &[&item, &line]).await? else {
        return Ok(false);
    };
    let kind = match row.get::<_, &str>(0) {
        "goal" => Kind::Goal,
        "task" => Kind::Task,
        "todo" => Kind::Todo,
        other => unreachable!("the statement returns no kind {other}"),
    };
    emit(tx, kind, item, row.get(1)).await?;
    if matches!(kind, Kind::Task) {
        exec(
            tx,
            "UPDATE goals.runs SET line = NULLIF($2, '') WHERE task_id = $1 AND state = 'running'",
            &[&item, &line],
        )
        .await?;
    }
    Ok(true)
}

str_enum!(pub enum Origin [Clone, Copy, Debug, PartialEq, Eq] {
    Person => "person", Agent => "agent", Default => "default"
});

#[derive(Clone, Copy, Debug)]
pub enum Content<'a> {
    Sentence(&'a str),
    Data(&'a serde_json::Value),
}

#[derive(Clone, Copy, Debug)]
pub struct Decision<'a> {
    pub content: Content<'a>,
    pub origin: Origin,
    pub tier: Option<i16>,
    pub todo: Option<TodoId>,
    pub message: Option<i64>,
    pub why: Option<&'a str>,
    /// The goal turn that records it, none outside a turn (lina#827).
    pub turn: Option<Uuid>,
}

/// Records one decision and marks the goal changed, deduplicating a person sentence from the same message.
pub async fn decision_add(
    tx: &Transaction<'_>,
    goal: GoalId,
    decision: Decision<'_>,
) -> Result<(), StoreError> {
    let (sentence, data) = match decision.content {
        Content::Sentence(s) => (Some(s), None),
        Content::Data(d) => (None, Some(d)),
    };
    lock(tx).await?;
    if let (Origin::Person, None, Some(message), Some(sentence)) =
        (decision.origin, decision.todo, decision.message, sentence)
        && query_col::<bool>(tx, DECISION_HELD, &[&goal.0, &message, &sentence]).await?
    {
        return Ok(());
    }
    exec(
        tx,
        DECISION_ADD,
        &[
            &goal.0,
            &sentence,
            &data,
            &decision.origin.as_str(),
            &decision.tier,
            &decision.todo.map(|t| t.0),
            &decision.message,
            &decision.why,
            &decision.turn,
        ],
    )
    .await?;
    emit(tx, Kind::Goal, goal.0, Some(goal.0)).await
}

#[cfg(test)]
mod tests {
    use super::valid_area;

    #[test]
    fn valid_area_accepts_single_segments_and_rejects_unsafe_names() {
        for name in ["work", "client-acme", "업무", "v1.0", "acme_2"] {
            assert!(valid_area(name), "{name:?}");
        }
        for name in [
            "",
            "inbox",
            "brain",
            ".",
            "..",
            ".hidden",
            "-flag",
            "--upload-pack=x",
            "a/b",
            "a\\b",
            "a\0b",
            "a?b",
            "a#b",
            "a:b",
            "a b",
            "a\tb",
            "a\nb",
            "a\x1bb",
            "a\x7fb",
        ] {
            assert!(!valid_area(name), "{name:?}");
        }
    }
}
