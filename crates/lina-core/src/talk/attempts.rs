//! What a goal's turns did with the person's words, read from what the store holds and never from the words
//! (lina#827). The plan changes a turn saved are the goals domain's to say (crate::goals::attempts); any other call is
//! known only by its row in `talk.tool_calls`: one that ended `unknown`, whose result the turn never kept, or that
//! returned an error, may or may not have changed something.
//!
//! An earlier attempt of a turn is a turn that read the same instruction: the message the turn reads, the message it
//! retries (`native.retry_of`, set only by the client), and each turn that message was told to before (`native.told`,
//! `native.tried`). Words alike in two messages link nothing.

use serde_json::{Value, json};
use uuid::Uuid;

use super::{Opener, Said, Turn};
use crate::goals::attempts::{self as goal_attempts, Changes};
use crate::goals::session as goal;
use crate::store::{AgentId, StoreError, Transaction};

/// The messages of `$1` from which an instruction's chain is read, `up` to the message first sent: each message it
/// retries, back to the first; then `chain` every message that retries any of those (two retries of one message sent
/// together are one instruction). `{seed}` picks the messages the chain starts from.
macro_rules! chain {
    ($seed:literal, $select:literal) => {
        concat!(
            "WITH RECURSIVE up AS (
        SELECT m.message_id, m.native FROM talk.messages m WHERE m.agent_id = $1 AND ",
            $seed,
            "
        UNION
        SELECT o.message_id, o.native FROM talk.messages o JOIN up u ON o.message_id = (u.native ->> 'retry_of')::bigint
        WHERE o.agent_id = $1),
    chain AS (
        SELECT m.message_id, m.turn_id, m.native FROM talk.messages m WHERE m.message_id IN (SELECT message_id FROM up)
        UNION
        SELECT d.message_id, d.turn_id, d.native FROM talk.messages d JOIN chain c ON (d.native ->> 'retry_of')::bigint = c.message_id
        WHERE d.agent_id = $1 AND d.role = 'user' AND d.speaker = 'owner')
    ",
            $select,
            "
        AND (t.turn_id IN (SELECT turn_id FROM chain)
            OR t.turn_id::text IN (SELECT native ->> 'told' FROM chain)
            OR t.turn_id::text IN (SELECT jsonb_array_elements_text(coalesce(native -> 'tried', '[]')) FROM chain))
    ORDER BY t.seq"
        )
    };
}
/// The turns of conversation `$3` that read the instruction turn `$2` reads, other than `$2`.
const EARLIER: &str = chain!(
    "m.role = 'user' AND m.speaker = 'owner' AND (m.turn_id = $2 OR m.native ->> 'told' = $2::text)",
    "SELECT t.turn_id FROM talk.turns t WHERE t.agent_id = $1 AND t.turn_id <> $2 AND t.conversation_id = $3"
);
/// The turns that read the instruction of message `$2`, each with its conversation.
const READERS: &str = chain!(
    "m.message_id = $2",
    "SELECT t.turn_id, t.conversation_id FROM talk.turns t WHERE t.agent_id = $1"
);
/// The conversation's turns since its last one that finished, which ended before they finished themselves.
const UNFINISHED: &str = "SELECT t.turn_id FROM talk.turns t
    WHERE t.conversation_id = $1 AND t.turn_id <> $2 AND t.state IN ('failed', 'interrupted')
        AND t.seq > coalesce((SELECT max(seq) FROM talk.turns WHERE conversation_id = $1 AND state = 'complete'), 0)
    ORDER BY t.seq";
const STATE: &str = "SELECT state FROM talk.turns WHERE turn_id = $1";
/// The person's messages a turn read: its own, and those told to it then or before.
const READ: &str = "SELECT message_id FROM talk.messages
    WHERE agent_id = $1 AND role = 'user' AND speaker = 'owner'
        AND (turn_id = $2 OR native ->> 'told' = $2::text OR coalesce(native -> 'tried', '[]') ? $2::text)
    ORDER BY message_id";
/// The turn's calls other than plan, whose changes name their turn, and the tools that only read; with `$3`, plan's
/// too.
const CALLS: &str = "SELECT c.tool_name, c.state,
        (SELECT r.content FROM talk.messages r WHERE r.turn_id = c.turn_id AND r.role = 'tool' AND r.tool_call_id = c.call_id
            ORDER BY r.message_id DESC LIMIT 1),
        (SELECT coalesce((r.native ->> 'failed')::boolean, false) FROM talk.messages r
            WHERE r.turn_id = c.turn_id AND r.role = 'tool' AND r.tool_call_id = c.call_id ORDER BY r.message_id DESC LIMIT 1)
    FROM talk.tool_calls c
    WHERE c.turn_id = $1 AND (c.tool_name <> ALL($2) OR (c.tool_name = 'plan' AND $3))
    ORDER BY c.call_id";
/// Whether the turn was stored before migration 0231, when a plan change did not yet name its turn: what its plan
/// calls saved is not recorded.
const UNRECORDED: &str = "SELECT NOT changes_named FROM talk.turns WHERE turn_id = $1";
const NOTED: &str =
    "SELECT EXISTS (SELECT FROM talk.messages WHERE turn_id = $1 AND native ? 'attempts')";
/// Tools that change nothing, and plan, whose changes name their turn.
const NOT_CALLS: [&str; 6] = [
    "plan",
    "work_list",
    "open",
    "search",
    "skill_view",
    "skills_list",
];

/// What one turn saved, and the calls it made whose outcome the store cannot tell.
#[derive(Debug, Default)]
pub(crate) struct Saved {
    pub state: String,
    pub read: Vec<i64>,
    pub changes: Changes,
    /// Calls that returned with no error. What they changed is theirs to say, not this record's.
    pub returned: Vec<String>,
    /// Calls that may or may not have run, and plan calls of a turn from before their changes named it.
    pub unknown: Vec<String>,
}

pub(crate) async fn earlier(
    tx: &Transaction<'_>,
    agent: &AgentId,
    turn: Uuid,
    conversation: Uuid,
) -> Result<Vec<Uuid>, StoreError> {
    let rows = tx
        .query(EARLIER, &[&agent.as_str(), &turn, &conversation])
        .await?;
    Ok(rows.iter().map(|r| r.get(0)).collect())
}

async fn unfinished(
    tx: &Transaction<'_>,
    conversation: Uuid,
    turn: Uuid,
) -> Result<Vec<Uuid>, StoreError> {
    let rows = tx.query(UNFINISHED, &[&conversation, &turn]).await?;
    Ok(rows.iter().map(|r| r.get(0)).collect())
}

async fn saved(
    tx: &Transaction<'_>,
    agent: &AgentId,
    goal: Uuid,
    turn: Uuid,
) -> Result<Saved, StoreError> {
    let state = tx
        .query_opt(STATE, &[&turn])
        .await?
        .map(|r| r.get(0))
        .unwrap_or_default();
    let read = tx
        .query(READ, &[&agent.as_str(), &turn])
        .await?
        .iter()
        .map(|r| r.get(0))
        .collect();
    let changes = goal_attempts::changes(tx, goal, turn).await?;
    let unrecorded: bool = tx
        .query_opt(UNRECORDED, &[&turn])
        .await?
        .is_some_and(|r| r.get(0));
    let (mut returned, mut unknown) = (Vec::new(), Vec::new());
    for row in tx
        .query(CALLS, &[&turn, &NOT_CALLS.as_slice(), &unrecorded])
        .await?
    {
        let (tool, state): (String, String) = (row.get(0), row.get(1));
        let (result, failed): (Option<String>, Option<bool>) = (row.get(2), row.get(3));
        match (state.as_str(), result) {
            ("done", Some(result)) if failed != Some(true) && !refused(&result) => {
                if tool == "plan" {
                    unknown.push(tool)
                } else {
                    returned.push(tool)
                }
            }
            // plan saves its change in one transaction, so its error saved nothing. Another tool may have changed
            // something outside before it failed (a vault entry before its usage row): its error tells nothing.
            ("done", Some(_)) if tool == "plan" => {}
            _ => unknown.push(tool),
        }
    }
    Ok(Saved {
        state,
        read,
        changes,
        returned,
        unknown,
    })
}

/// A call whose result is an error (crate::host::Host::tool_call).
fn refused(result: &str) -> bool {
    serde_json::from_str::<Value>(result).is_ok_and(|v| v.get("error").is_some())
}

/// One line of the note for an earlier turn: what of it stands, for the goal's session only.
fn line(saved: &Saved) -> String {
    let on = match saved.read.as_slice() {
        [] => "a turn".to_owned(),
        ids => format!(
            "the turn on {}",
            ids.iter()
                .map(|id| format!("message {id}"))
                .collect::<Vec<_>>()
                .join(", ")
        ),
    };
    let Changes {
        added,
        dropped,
        decided,
    } = &saved.changes;
    let mut parts = Vec::new();
    if !added.is_empty() {
        let tasks: Vec<String> = added
            .iter()
            .map(|(n, t)| format!("task {n} ({t})"))
            .collect();
        parts.push(format!("added {}", tasks.join(", ")));
    }
    if !dropped.is_empty() {
        let tasks: Vec<String> = dropped.iter().map(|n| format!("task {n}")).collect();
        parts.push(format!("dropped {}", tasks.join(", ")));
    }
    if !decided.is_empty() {
        let said: Vec<String> = decided.iter().map(|d| format!("\"{d}\"")).collect();
        parts.push(format!("decided {}", said.join(", ")));
    }
    if !saved.returned.is_empty() {
        parts.push(format!(
            "called {} with no error",
            saved.returned.join(", ")
        ));
    }
    let mut out = match (parts.is_empty(), saved.unknown.is_empty()) {
        (true, true) => format!(
            "- {on}, {}: none of its calls changed anything",
            saved.state
        ),
        (true, false) => format!("- {on}, {}: no change of it is recorded", saved.state),
        (false, _) => format!("- {on}, {}: {}", saved.state, parts.join("; ")),
    };
    if !saved.unknown.is_empty() {
        out.push_str(&format!(
            "; not known whether {} ran or what it changed: look at what it would have changed before you call it again",
            saved.unknown.join(", ")
        ));
    }
    out
}

/// Tells a goal's turn, as it starts, what each earlier attempt at its instruction saved, and what each turn of the
/// conversation that ended early since the last finished one saved. Written once per turn, after the person's words
/// and the words told to it are stored, so a retry the client links and a wake on words told again read the same.
pub(crate) async fn note(
    tx: &Transaction<'_>,
    turn: &Turn,
    timezone: &str,
) -> Result<(), StoreError> {
    let Some(g) = goal::of_conversation(tx, turn.conversation).await? else {
        return Ok(());
    };
    if tx.query_one(NOTED, &[&turn.id]).await?.get::<_, bool>(0) {
        return Ok(());
    }
    let tried = earlier(tx, &turn.agent, turn.id, turn.conversation).await?;
    let mut sections = Vec::new();
    let mut before = Vec::new();
    for t in &tried {
        before.push(line(&saved(tx, &turn.agent, g.id.0, *t).await?));
    }
    if !before.is_empty() {
        sections.push(format!(
            "Earlier attempts at the instruction this turn reads (what they saved stands, and plan does not add it again):\n{}",
            before.join("\n")
        ));
    }
    let mut ended = Vec::new();
    for t in unfinished(tx, turn.conversation, turn.id).await? {
        if !tried.contains(&t) {
            ended.push(line(&saved(tx, &turn.agent, g.id.0, t).await?));
        }
    }
    if !ended.is_empty() {
        sections.push(format!(
            "Your turns that ended before they finished (what they saved stands):\n{}",
            ended.join("\n")
        ));
    }
    if sections.is_empty() {
        return Ok(());
    }
    let uid = super::uid(&turn.agent);
    super::insert_message(
        tx,
        turn,
        &uid,
        timezone,
        Said::Core(Opener::Note, &sections.join("\n\n")),
        Some(json!({"note": {}, "attempts": true})),
    )
    .await?;
    Ok(())
}

/// What the person may read of their message's instruction once a goal's turn read it: whether each attempt was taken
/// and how it ended, the plan changes they saved in that goal, and the tasks among them whose newest run was verified
/// with its files. Saved is not done: a task is in `results` only when its run was verified and its files are kept.
/// `uncertain` says some call may or may not have run; no tool, argument or result is told.
pub(crate) async fn outcome(
    tx: &Transaction<'_>,
    agent: &AgentId,
    message: i64,
) -> Result<Option<Value>, StoreError> {
    let readers = tx.query(READERS, &[&agent.as_str(), &message]).await?;
    let mut found = None;
    for conversation in readers.iter().map(|r| r.get::<_, Uuid>(1)) {
        if let Some(g) = goal::of_conversation(tx, conversation).await? {
            found = Some((g.id.0, conversation));
            break;
        }
    }
    let Some((goal, conversation)) = found else {
        return Ok(None);
    };
    let turns: Vec<Uuid> = readers
        .iter()
        .filter(|r| r.get::<_, Uuid>(1) == conversation)
        .map(|r| r.get(0))
        .collect();
    let (mut attempts, mut added, mut dropped, mut decided, mut uncertain) =
        (Vec::new(), Vec::new(), Vec::new(), 0, false);
    for turn in &turns {
        let s = saved(tx, agent, goal, *turn).await?;
        attempts.push(json!({"state": s.state}));
        added.extend(
            s.changes
                .added
                .iter()
                .map(|(n, title)| json!({"n": n, "title": title})),
        );
        dropped.extend(s.changes.dropped);
        decided += s.changes.decided.len();
        uncertain |= !s.unknown.is_empty();
    }
    let results = goal_attempts::results(tx, goal, &turns).await?;
    Ok(Some(json!({
        "goal": goal,
        "attempts": attempts,
        "saved": {"added": added, "dropped": dropped, "decided": decided},
        "uncertain": uncertain,
        "results": results,
    })))
}
