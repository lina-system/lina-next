mod claim;

use serde_json::json;
use tokio_postgres::Row;

use super::{Content, GoalId, Origin, decision_add, lock, valid_area};
use crate::store::{StoreError, Transaction};
use crate::tools::decision;

macro_rules! records {
    () => {
        concat!(
            "(SELECT g.goal_id, l.path, l.line_id, l.text FROM goals.goals g CROSS JOIN LATERAL ",
            $crate::memory::pages::area_records!("g.area"),
            " l)"
        )
    };
}
pub(super) use records;

macro_rules! current {
    () => {
        concat!("(SELECT d.*, coalesce(l.text, d.sentence) AS choice, c.decision_id AS correction,
                    c.change, l.line_id AS applied
            FROM goals.decisions d LEFT JOIN LATERAL (
                SELECT a.decision_id, a.data -> 'area_correction' AS change FROM goals.decisions a
                WHERE a.goal_id = d.goal_id AND a.data #> '{area_correction,undo}' = to_jsonb(d.decision_id)
                ORDER BY a.decision_id DESC LIMIT 1) c ON true
            LEFT JOIN ", $crate::goals::drift::records!(), " l ON l.goal_id = d.goal_id
                AND l.line_id = (c.change ->> 'line')::bigint AND NOT c.change ? 'restored'
            WHERE d.data -> 'area_correction' IS NULL)")
    };
}
pub(super) use current;

macro_rules! history_sentence {
    () => {
        concat!("CASE WHEN d.data -> 'area_correction' IS NULL THEN d.sentence
          WHEN d.data -> 'area_correction' ? 'restored' THEN 'Restored decision ' || (d.data #>> '{area_correction,undo}')
          ELSE coalesce((SELECT l.text FROM ", $crate::goals::drift::records!(), " l
            WHERE l.goal_id = d.goal_id AND l.line_id = (d.data #>> '{area_correction,line}')::bigint),
            'Area record unavailable') END")
    };
}
pub(super) use history_sentence;

const CHECK: &str = concat!(
    "SELECT g.goal_id, g.area, d.decision_id, d.choice, l.path, l.line_id, l.text,
            d.change -> 'line' = to_jsonb(l.line_id) AS seen
     FROM goals.goals g JOIN ",
    current!(),
    " d USING (goal_id) JOIN ",
    records!(),
    " l USING (goal_id)
     WHERE g.state = 'open' AND d.origin IN ('agent', 'default') AND d.sentence IS NOT NULL
         AND ",
    crate::world::current_agent_watches!(),
    "
     ORDER BY d.decision_id, l.line_id"
);

const UNDO: &str = concat!(
    "SELECT d.decision_id, d.applied FROM ",
    current!(),
    " d
     JOIN goals.goals g USING (goal_id) WHERE g.goal_id = $1 AND g.state = 'open'
         AND d.correction = $2 AND d.applied IS NOT NULL
         AND ",
    crate::world::current_agent_watches!()
);

fn evidence(rows: &[Row]) -> Option<&Row> {
    if rows
        .iter()
        .any(|r| r.get::<_, Option<bool>>("seen") == Some(true))
    {
        return None;
    }
    let index = claim::correction(rows[0].get("choice"), rows.iter().map(|r| r.get("text")))?;
    rows.get(index)
}

pub(super) async fn check(tx: &Transaction<'_>) -> Result<(), StoreError> {
    lock(tx).await?;
    let rows = tx.query(CHECK, &[]).await?;
    for group in
        rows.chunk_by(|a, b| a.get::<_, i64>("decision_id") == b.get::<_, i64>("decision_id"))
    {
        if !valid_area(group[0].get("area")) {
            continue;
        }
        let Some(r) = evidence(group) else { continue };
        let data = json!({"area_correction": {
            "undo": r.get::<_, i64>("decision_id"), "path": r.get::<_, &str>("path"),
            "line": r.get::<_, i64>("line_id")
        }});
        let change = decision(Content::Data(&data), Origin::Agent, None, None, None);
        decision_add(tx, GoalId(r.get("goal_id")), change).await?;
    }
    Ok(())
}

pub async fn undo(tx: &Transaction<'_>, goal: GoalId, correction: i64) -> Result<bool, StoreError> {
    lock(tx).await?;
    let Some(r) = tx.query_opt(UNDO, &[&goal.0, &correction]).await? else {
        return Ok(false);
    };
    let data = json!({"area_correction": {
        "undo": r.get::<_, i64>(0), "line": r.get::<_, i64>(1), "restored": correction
    }});
    let restore = decision(Content::Data(&data), Origin::Agent, None, None, None);
    decision_add(tx, goal, restore).await?;
    Ok(true)
}
