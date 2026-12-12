//! Goal completion (lina#1758): opens one turn in the keeper's app conversation when a goal ends
//! so the keeper reports it in its own words without exposing the hidden goal conversation.

use serde_json::json;
use tokio_postgres::Row;
use uuid::Uuid;

use crate::events;
use crate::goals::drive::{PENDING, scoped_or, shared_or};
use crate::goals::session::{bullets, section, section_bullets, texts};
use crate::store::{AgentId, Store, StoreError, Transaction};
use crate::talk::{self, Opener, Said, Turn};

/// `$desk` is the parameter that says the core commits to a forge. With one, an end is not told while the commit pass
/// still owes the Desk a file of the goal (lina#581), and an end held past its day is told within a day of the commit
/// that saved its last file.
macro_rules! endable {
    ($desk:literal) => {
        concat!(
            "g.state IN ('done', 'stopped') AND g.task_id IS NULL AND NOT (g.state = 'done' AND g.state_why = 'person')
            AND (g.state_at > now() - interval '1 day' OR EXISTS (
                SELECT FROM goals.artifacts a JOIN goals.runs r USING (run_id) JOIN goals.tasks t USING (task_id)
                WHERE t.goal_id = g.goal_id AND a.committed_at > g.state_at
                  AND a.committed_at > now() - interval '1 day'))
            AND NOT (",
            $desk,
            " AND EXISTS (
                SELECT FROM goals.artifacts a JOIN goals.runs r USING (run_id) JOIN goals.tasks t USING (task_id)
                WHERE t.goal_id = g.goal_id AND ",
            crate::forge::owed!(),
            "))"
        )
    };
}

// 1-day window avoids announcing pre-deploy goals; `end` hash changes if a resumed goal ends again.
const ENDS: &str = concat!(
    "SELECT g.goal_id, g.agent FROM goals.goals g WHERE ",
    endable!("$1"),
    " ORDER BY g.state_at, g.goal_id"
);
const END: &str = concat!(
    r#"SELECT g.goal_id, g.conversation_id, g.title, g.state, g.state_why, g.line, md5(g.goal_id::text || '/' || extract(epoch FROM g.state_at)::text)::uuid AS "end" FROM goals.goals g WHERE g.goal_id = $1 AND "#,
    endable!("$2")
);
const TOLD: &str = "SELECT EXISTS (SELECT FROM talk.turns WHERE turn_id = $1)";
const FILES: &str = "SELECT a.name || ': open file:' || a.run_id || '/' || a.name FROM goals.artifacts a JOIN goals.runs r USING (run_id) JOIN goals.tasks t USING (task_id) WHERE t.goal_id = $1 AND r.state IN ('proven', 'accepted') ORDER BY t.n, r.attempt, a.name";
const REPORTS: &str = "SELECT v.title || ' (report ' || r.report_id || '): ' || v.summary, v.body FROM goals.reports r JOIN goals.report_versions v ON v.report_id = r.report_id AND v.version = r.version WHERE r.goal = $1 ORDER BY r.created_at, r.report_id";
const FINISH: &str = "SELECT content FROM talk.messages WHERE turn_id = (SELECT turn_id FROM talk.turns WHERE conversation_id = $1 AND state = 'complete' ORDER BY seq DESC LIMIT 1) AND role = 'assistant' AND content <> '' ORDER BY message_id";

const WHY: &str = "Why you are woken: this goal ended. Tell the person in your own words, at most a few sentences: \
    point to its files and reports above; write no result, comparison or table of your own (lina#1698), and say \
    nothing of earlier replies the chat does not hold.";

/// `desk`: the core commits the files of runs to a forge.
pub async fn admit(store: &Store, desk: bool) -> Vec<Turn> {
    let mut turns = Vec::new();
    for end in shared_or(store, async |tx| Ok(tx.query(ENDS, &[&desk]).await?)).await {
        let (goal, agent): (Uuid, AgentId) = (
            end.get("goal_id"),
            AgentId::new(end.get::<_, String>("agent")),
        );
        turns.extend(scoped_or(store, &agent, async |tx| tell(tx, &agent, goal, desk).await).await);
    }
    turns
}

async fn tell(
    tx: &Transaction<'_>,
    agent: &AgentId,
    goal: Uuid,
    desk: bool,
) -> Result<Option<Turn>, StoreError> {
    tx.execute(events::LOCK, &[]).await?;
    let Some(row) = talk::agent(tx, agent).await? else {
        return Ok(None);
    };
    let Some(end) = tx.query_opt(END, &[&goal, &desk]).await? else {
        return Ok(None);
    };
    let (session, id): (Uuid, Uuid) = (end.get("conversation_id"), end.get("end"));
    if tx.query_one(PENDING, &[&session]).await?.get(0) || tx.query_one(TOLD, &[&id]).await?.get(0)
    {
        return Ok(None);
    }
    let mat = material(tx, &end).await?;
    let conv = talk::app_conversation(tx, agent, &row).await?;
    let mut turn = talk::queue_turn(tx, agent, &row, conv, id).await?;
    let native = Some(json!({"ended": {"goal": goal.to_string()}}));
    turn.content = talk::insert_message(
        tx,
        &turn,
        &turn.message,
        row.get("timezone"),
        Said::Core(Opener::Goal, &mat),
        native,
    )
    .await?;
    Ok(Some(turn))
}

async fn material(tx: &Transaction<'_>, end: &Row) -> Result<String, StoreError> {
    let goal: Uuid = end.get("goal_id");
    let (title, state, why, line): (&str, &str, &str, &str) = (
        end.get("title"),
        end.get("state"),
        end.get("state_why"),
        end.get("line"),
    );
    let ended = if state == "stopped" {
        format!("stopped - {why}")
    } else {
        state.to_owned()
    };
    let mut lines = vec![format!("{title} (goal {goal}) ended: {ended}")];
    if !line.is_empty() {
        lines.push(format!("Line: {line}"));
    }
    section_bullets(
        &mut lines,
        "Files:",
        &texts(&tx.query(FILES, &[&goal]).await?),
    );
    let mut reports = Vec::new();
    for r in tx.query(REPORTS, &[&goal.to_string()]).await? {
        reports.extend(bullets(&[r.get(0)]));
        reports.extend(r.get::<_, &str>(1).lines().map(|l| format!("  {l}")));
    }
    section(&mut lines, "Reports:", reports);
    let finish = texts(
        &tx.query(FINISH, &[&end.get::<_, Uuid>("conversation_id")])
            .await?,
    );
    section(&mut lines, "Finish report:", finish);
    Ok(format!("{}\n\n{WHY}", lines.join("\n")))
}
