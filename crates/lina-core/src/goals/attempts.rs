//! The plan changes a goal's turn saved, and the tasks they added whose newest run was verified (lina#827). A plan
//! change names the turn that saved it (`added_turn`, `dropped_turn`, `turn_id`, written in its own transaction), so it
//! either stands with that turn's id or was never saved. Which turns read one instruction is the talk domain's to say
//! (crate::talk::attempts).

use serde_json::{Value, json};
use uuid::Uuid;

use crate::store::{StoreError, Transaction};

const ADDED: &str =
    "SELECT n, title FROM goals.tasks WHERE goal_id = $1 AND added_turn = $2 ORDER BY n";
const DROPPED: &str =
    "SELECT n FROM goals.tasks WHERE goal_id = $1 AND dropped_turn = $2 ORDER BY n";
const DECIDED: &str = "SELECT coalesce(sentence, data::text) FROM goals.decisions WHERE goal_id = $1 AND turn_id = $2 ORDER BY decision_id";
/// A task those turns added whose newest run was verified and keeps files.
const RESULTS: &str = "SELECT t.n, t.title, ARRAY(SELECT a.name FROM goals.artifacts a WHERE a.run_id = r.run_id ORDER BY a.name)
    FROM goals.tasks t CROSS JOIN LATERAL (SELECT run_id, state FROM goals.runs WHERE task_id = t.task_id ORDER BY attempt DESC LIMIT 1) r
    WHERE t.goal_id = $1 AND t.added_turn = ANY($2) AND r.state IN ('proven', 'accepted')
        AND EXISTS (SELECT FROM goals.artifacts a WHERE a.run_id = r.run_id)
    ORDER BY t.n";

/// The plan changes one turn saved in a goal.
#[derive(Debug, Default)]
pub(crate) struct Changes {
    pub added: Vec<(i32, String)>,
    pub dropped: Vec<i32>,
    pub decided: Vec<String>,
}

pub(crate) async fn changes(
    tx: &Transaction<'_>,
    goal: Uuid,
    turn: Uuid,
) -> Result<Changes, StoreError> {
    let added = tx
        .query(ADDED, &[&goal, &turn])
        .await?
        .iter()
        .map(|r| (r.get(0), r.get(1)))
        .collect();
    let dropped = tx
        .query(DROPPED, &[&goal, &turn])
        .await?
        .iter()
        .map(|r| r.get(0))
        .collect();
    let decided = tx
        .query(DECIDED, &[&goal, &turn])
        .await?
        .iter()
        .map(|r| r.get(0))
        .collect();
    Ok(Changes {
        added,
        dropped,
        decided,
    })
}

/// The tasks `turns` added whose newest run was verified and keeps files, each with the names of its files.
pub(crate) async fn results(
    tx: &Transaction<'_>,
    goal: Uuid,
    turns: &[Uuid],
) -> Result<Vec<Value>, StoreError> {
    Ok(tx
        .query(RESULTS, &[&goal, &turns])
        .await?
        .iter()
        .map(|r| json!({"n": r.get::<_, i32>(0), "title": r.get::<_, String>(1), "files": r.get::<_, Vec<String>>(2)}))
        .collect())
}
