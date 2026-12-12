//! The goal session (lina#1306): one goal, one conversation of kind `goal`.
//! Turns stand on a rendered digest; owner remarks elsewhere reach it via notes (re-sent if failed/interrupted).

use std::collections::HashMap;
use std::fmt::Write;
use std::sync::LazyLock;

use serde_json::{Map, Value, json};
use tokio_postgres::Row;
use tokio_postgres::types::Json;
use uuid::Uuid;

use crate::goals::drive::LIMITS;
use crate::goals::run_result::RunResult;
use crate::goals::{self, GoalId, TaskId};
use crate::memory::briefing;
use crate::prompt;
use crate::store::{AgentId, StoreError, Transaction};
use crate::talk::input::Input;
use crate::talk::{self, Kind, Opener, Said, Turn};

const CONVERSATION: &str = "INSERT INTO talk.conversations (conversation_id, agent_id, kind, system_prompt) VALUES ($1, $2, 'goal', $3)";
const STORED: &str = "SELECT system_prompt FROM talk.conversations WHERE conversation_id = $1";
const RENDERED: &str =
    "UPDATE talk.conversations SET system_prompt = $2 WHERE conversation_id = $1";
const OF_CONVERSATION: &str = "SELECT goal_id, agent, conversation_id, title, state FROM goals.goals WHERE conversation_id = $1";
const OF_GOAL: &str =
    "SELECT goal_id, agent, conversation_id, title, state FROM goals.goals WHERE goal_id = $1";
const TASK: &str = "SELECT task_id FROM goals.tasks WHERE goal_id = $1 AND n = $2";

/// Goal reading, decisions (data fallback for own writes), open to-dos, run/wake counts, and opening message id.
const RECORD: &str = concat!("SELECT g.direction, s.reading, s.detail,
        ARRAY(SELECT coalesce(d.choice, d.data::text) || ' (' || d.origin || coalesce(', tier ' || d.tier, '') || ')' FROM ", super::drift::current!(), " d WHERE d.goal_id = g.goal_id ORDER BY d.decision_id),
        ARRAY(SELECT w.todo_id::text || ' ' || w.what || '. Why: ' || w.why || coalesce('. Recommended: ' || nullif(w.recommend, ''), '') || '.' || coalesce(' (task ' || t.n || ')', '') FROM goals.todos w LEFT JOIN goals.tasks t ON t.task_id = w.task_id WHERE w.goal_id = g.goal_id AND w.state = 'open' ORDER BY w.created_at, w.todo_id),
        (SELECT count(*) FROM goals.runs r JOIN goals.tasks t USING (task_id) WHERE t.goal_id = g.goal_id AND r.state_at >= g.state_at),
        g.wakes,
        (SELECT m.message_id FROM talk.messages m WHERE m.agent_id = g.agent AND m.role = 'user' AND m.speaker = 'owner' AND m.native -> 'opened' ? g.goal_id::text ORDER BY m.message_id DESC LIMIT 1)
    FROM goals.goals g JOIN goals.goal_stand s USING (goal_id) WHERE g.goal_id = $1");

static TASKS: LazyLock<String> = LazyLock::new(|| {
    format!(
        "SELECT t.n, t.title, i.state, t.done_when, t.after, r.attempt, r.state, r.verified_by, r.cause, r.result, t.doer, t.line,
        CASE WHEN l.state = 'stopped' THEN l.state_why END, coalesce(({}), false), r.run_id,
        CASE WHEN r.state IN ('proven', 'accepted') THEN ARRAY(SELECT a.name FROM goals.artifacts a WHERE a.run_id = r.run_id ORDER BY a.name) END, m.name
    FROM goals.tasks t JOIN goals.items i ON i.item_id = t.task_id LEFT JOIN goals.runs r ON r.task_id = t.task_id
        LEFT JOIN public.nodes m ON m.node_id = r.node_id LEFT JOIN goals.goals l ON l.task_id = t.task_id
    WHERE t.goal_id = $1 ORDER BY t.n, r.attempt",
        crate::goals::no_node()
    )
});

/// Proven tools on joined nodes (tools that failed proof are omitted by the node).
const PROVEN: &str =
    "SELECT m.name, k, (coalesce(m.facts->'unconfined', '[]'::jsonb) ? k) FROM public.nodes m,
    jsonb_object_keys(CASE WHEN jsonb_typeof(m.tools) = 'object' THEN m.tools ELSE '{}' END) AS k
    WHERE m.removed_at IS NULL AND m.token_sha256 IS NOT NULL ORDER BY m.name, k";

const NEEDED: &str = "SELECT DISTINCT ON (m.name, f.key) format('%s on %s: %s, exit %s, since %s',
        f.key, m.name, f.value->>'kind', coalesce(f.value->>'exit_code', 'none'),
        to_char(to_timestamp((f.value->>'since')::bigint) AT TIME ZONE 'UTC', 'YYYY-MM-DD\"T\"HH24:MI\"Z\"'))
    FROM goals.tasks t JOIN goals.goals g ON g.goal_id = t.goal_id JOIN public.nodes m ON m.keeper = g.agent AND m.removed_at IS NULL
    CROSS JOIN LATERAL jsonb_each(m.failing) AS f
    WHERE t.goal_id = $1 AND t.state = 'planned' AND t.tool = f.key ORDER BY m.name, f.key";

macro_rules! undelivered {
    ($states:literal) => {
        concat!(
            "messages.agent_id = $1 AND messages.role = 'user' AND messages.speaker = 'owner'
          AND messages.native #>> '{ref,id}' = $2 AND messages.conversation_id <> $3
          AND (NOT (messages.native ? 'told') OR EXISTS (SELECT FROM talk.turns
              WHERE turns.conversation_id = $3::uuid AND turns.turn_id::text = messages.native ->> 'told' AND turns.state IN (", $states, ")))"
        )
    };
}

const SAID: &str = concat!(
    // A message told again keeps each turn it was told to before in `tried` (crate::talk::attempts).
    "WITH told AS (UPDATE talk.messages SET native = native || jsonb_build_object('told', $4::uuid)
        || CASE WHEN native ? 'told' THEN jsonb_build_object('tried', coalesce(native -> 'tried', '[]') || jsonb_build_array(native -> 'told')) ELSE '{}' END WHERE ",
    undelivered!("'failed', 'interrupted'"),
    " RETURNING message_id, content, turn_id) SELECT told.message_id, told.content,
        (SELECT o.content FROM talk.messages o WHERE o.speaker = 'outside' AND o.native ? 'forwarded'
            AND o.message_id = (SELECT min(n.message_id) FROM talk.messages n
                WHERE n.turn_id = told.turn_id AND n.message_id > told.message_id))
    FROM told ORDER BY told.message_id"
);

/// Interrupted turns wait for the next turn so owner stop doesn't re-wake; failed turns wake until last `$4` all failed/interrupted.
const UNTOLD: &str = concat!(
    "SELECT EXISTS (SELECT FROM talk.messages WHERE ",
    undelivered!("'failed'"),
    " AND (NOT (messages.native ? 'told') OR (SELECT count(*) FROM (SELECT turns.state FROM talk.turns
        WHERE turns.conversation_id = $3::uuid ORDER BY turns.seq DESC LIMIT $4) AS last WHERE last.state IN ('failed', 'interrupted')) < $4))"
);

/// Agent's goals, or all goals when `$1` is `watch_agent` (lina#1416, lina#1697).
const GOALS: &str = "SELECT i.item_id, i.title, i.state, s.detail, i.line, coalesce(a.name, i.agent), w.watches
    FROM goals.items i JOIN goals.goal_stand s ON s.goal_id = i.item_id LEFT JOIN world.agent_list a ON a.id = i.agent
    CROSS JOIN (SELECT EXISTS (SELECT FROM world.person WHERE watch_agent = $1) AS watches) w
    WHERE i.kind = 'goal' AND (w.watches OR i.agent = $1) ORDER BY i.born, i.item_id";

macro_rules! place {
    () => { "coalesce('goal \"' || g.title || '\" (' || g.goal_id || ')' || coalesce(', task ' || t.n, ''), 'your conversation')" };
}
macro_rules! todos {
    ($cols:expr, $rest:literal) => {
        concat!("SELECT ", $cols, " FROM goals.todos w LEFT JOIN goals.goals g ON g.goal_id = w.goal_id LEFT JOIN goals.tasks t ON t.task_id = w.task_id WHERE w.keeper = $1 AND ", $rest)
    };
}
macro_rules! line {
    () => { concat!("w.todo_id::text || ' ' || w.what || '.' || CASE WHEN cardinality(w.options) > 0 THEN ' Choices: ' || array_to_string(w.options, ' / ') || '.' ELSE '' END || ' Where: ' || ", place!()) };
}
macro_rules! answered_line {
    () => {
        concat!(
            "w.what || ' -> ' || coalesce(w.answer, '') || '. Where: ' || ",
            place!()
        )
    };
}

const OTHERS: &str = concat!(
    todos!(
        line!(),
        "w.state = 'open' AND w.goal_id IS DISTINCT FROM $2"
    ),
    " ORDER BY w.created_at, w.todo_id"
);
const ANSWERED: &str = concat!(
    todos!(answered_line!(), "w.state = 'done' AND w.ended_by = 'person' AND w.goal_id IS DISTINCT FROM $2
        AND NOT (w.goal_id IS NULL AND coalesce(w.answer, '') = '')
        AND w.state_at > (SELECT created_at FROM talk.turns WHERE conversation_id = $3::uuid AND turn_id <> $4 ORDER BY seq DESC LIMIT 1)"),
    " ORDER BY w.state_at, w.todo_id"
);
const LIVE_TODOS: &str = concat!(
    todos!(concat!("w.todo_id::text, ", line!()), "w.state = 'open'"),
    " ORDER BY w.created_at, w.todo_id"
);
const ANSWERED_APP: &str = concat!(
    todos!(answered_line!(), "w.state = 'done' AND w.ended_by = 'person' AND w.goal_id IS NOT NULL
        AND w.state_at > coalesce((SELECT max(ts) FROM talk.messages WHERE conversation_id = $2::uuid::text AND native ? 'note'),
            (SELECT created_at FROM talk.turns WHERE conversation_id = $2::uuid AND turn_id <> $3 ORDER BY seq DESC LIMIT 1))"),
    " ORDER BY w.state_at, w.todo_id"
);

const READINGS: [&str; 5] = ["not_started", "running", "waiting", "stuck", "stopped"];
const SEEN: &str = "SELECT native #> '{note,goals}', native #> '{note,todos}' FROM talk.messages WHERE conversation_id = $1 AND native ? 'note' ORDER BY message_id DESC LIMIT 1";
const EARLIER: usize = 8;
const WORDS: &str = "the person wrote in this goal's conversation; their message follows.";
pub(crate) const UNSERVED: &str = "the core no longer serves this agent";

pub struct Goal {
    pub id: GoalId,
    pub agent: AgentId,
    pub conversation: Uuid,
    pub title: String,
    pub state: String,
}

pub(crate) fn from_row(r: &Row) -> Goal {
    Goal {
        id: GoalId(r.get(0)),
        agent: AgentId::new(r.get::<_, String>(1)),
        conversation: r.get(2),
        title: r.get(3),
        state: r.get(4),
    }
}

#[expect(
    clippy::too_many_arguments,
    reason = "the goal's agent row, and the title, direction, task, purpose and area it opens with"
)]
pub async fn open(
    tx: &Transaction<'_>,
    agent: &AgentId,
    row: &Row,
    title: &str,
    direction: &str,
    task: Option<TaskId>,
    purpose: Option<&str>,
    area: Option<&str>,
) -> Result<GoalId, StoreError> {
    let system = system(tx, agent, row).await?;
    let conv = Uuid::new_v4();
    tx.execute(CONVERSATION, &[&conv, &agent.as_str(), &system])
        .await?;
    let goal = goals::goal_open(tx, agent, conv, title, direction, area, purpose).await?;
    if let Some(task) = task {
        goals::goal_link(tx, goal, task).await?;
    }
    Ok(goal)
}

async fn system(tx: &Transaction<'_>, agent: &AgentId, row: &Row) -> Result<String, StoreError> {
    let b = briefing::render(tx, agent).await?;
    Ok(render_prompt(prompt::goal_system, agent, row, &b))
}

pub(crate) fn render_prompt(
    p: fn(&str, &str, &str, &str, &briefing::Briefing) -> String,
    agent: &AgentId,
    row: &Row,
    b: &briefing::Briefing,
) -> String {
    p(
        agent.as_str(),
        row.get("display_name"),
        row.get("specialty"),
        row.get("persona"),
        b,
    )
}

/// Re-renders stored system prompt only when fixed rules changed; card-only changes render nothing.
pub(crate) async fn keep_rules(tx: &Transaction<'_>, turn: &Turn) -> Result<(), StoreError> {
    let stored: String = tx.query_one(STORED, &[&turn.conversation]).await?.get(0);
    let rules = briefing::rules(tx, &turn.agent).await?;
    if !briefing::holds_rules(&stored, &rules)
        && let Some(row) = talk::agent(tx, &turn.agent).await?
    {
        let sys = system(tx, &turn.agent, &row).await?;
        tx.execute(RENDERED, &[&turn.conversation, &sys]).await?;
    }
    Ok(())
}

pub async fn of_conversation(tx: &Transaction<'_>, conv: Uuid) -> Result<Option<Goal>, StoreError> {
    Ok(tx
        .query_opt(OF_CONVERSATION, &[&conv])
        .await?
        .as_ref()
        .map(from_row))
}

pub async fn of_goal(tx: &Transaction<'_>, goal: GoalId) -> Result<Option<Goal>, StoreError> {
    Ok(tx
        .query_opt(OF_GOAL, &[&goal.0])
        .await?
        .as_ref()
        .map(from_row))
}

pub(crate) async fn task(
    tx: &Transaction<'_>,
    goal: GoalId,
    n: i32,
) -> Result<Option<TaskId>, StoreError> {
    Ok(tx
        .query_opt(TASK, &[&goal.0, &n])
        .await?
        .map(|r| TaskId(r.get(0))))
}

pub(crate) async fn chat(
    tx: &Transaction<'_>,
    agent: &AgentId,
) -> Result<Option<Uuid>, StoreError> {
    match talk::agent(tx, agent).await? {
        Some(row) => Ok(Some(talk::app_conversation(tx, agent, &row).await?)),
        None => Ok(None),
    }
}

pub async fn digest(tx: &Transaction<'_>, goal: &Goal, turn: Uuid) -> Result<String, StoreError> {
    let (g, a) = (&goal.id.0, goal.agent.as_str());
    let record = tx.query_one(RECORD, &[g]).await?;
    let tasks = tx.query(TASKS.as_str(), &[g]).await?;
    let needed = tx.query(NEEDED, &[g]).await?;
    let earlier =
        talk::history::entries(tx, &goal.agent, Some(&goal.conversation.to_string())).await?;
    let said = said(tx, goal, turn).await?;
    let others = tx.query(OTHERS, &[&a, g]).await?;
    let answered = tx
        .query(ANSWERED, &[&a, g, &goal.conversation, &turn])
        .await?;
    let proven = tx.query(PROVEN, &[]).await?;
    let (direction, reading): (&str, &str) = (record.get(0), record.get(1));
    let dir = match record.get::<_, Option<i64>>(7) {
        Some(m) => format!("Direction, the person's from message {m}: {direction}"),
        None => format!("Direction: {direction}"),
    };
    let mut lines = vec![
        format!("Goal: {}", goal.title),
        dir,
        format!("Stand: {reading}"),
    ];
    let col = |i| record.get::<_, Vec<String>>(i);
    lines.extend(bullets(&col(2)));
    section_bullets(&mut lines, "Decided:", &col(3));
    section(&mut lines, "Tasks:", plan(&tasks));
    section_bullets(&mut lines, "Proven tools:", &proven_lines(&proven));
    section_bullets(
        &mut lines,
        "Failing tools this plan needs:",
        &texts(&needed),
    );
    section_bullets(&mut lines, "Open to-dos:", &col(4));
    section_bullets(&mut lines, "Your other open to-dos:", &texts(&others));
    section_bullets(
        &mut lines,
        "Answered by the person since your last turn:",
        &texts(&answered),
    );
    let (runs, wakes): (i64, i32) = (record.get(5), record.get(6));
    lines.push(format!(
        "Limits used: {runs} of {} runs, {wakes} of {} wakes.",
        LIMITS.runs, LIMITS.wakes
    ));
    let recent = earlier[earlier.len().saturating_sub(EARLIER)..]
        .iter()
        .map(|e| {
            if e.role == "user" {
                format!("- person: {}", talk::words(&e.content))
            } else {
                format!("- you: {}", e.content)
            }
        })
        .collect();
    section(&mut lines, "Earlier in this conversation:", recent);
    section_bullets(&mut lines, "The person said about this goal:", &said);
    Ok(lines.join("\n"))
}

async fn wake_turn(
    tx: &Transaction<'_>,
    goal: &Goal,
    row: &Row,
    id: Uuid,
    digest_uid: Option<String>,
    why: &str,
) -> Result<(Turn, String), StoreError> {
    let turn = talk::queue_turn(tx, &goal.agent, row, goal.conversation, id).await?;
    let digest = digest(tx, goal, turn.id).await?;
    let uid = digest_uid.as_deref().unwrap_or(&turn.message);
    let body = format!("{digest}\n\nWhy you are woken: {why}");
    let content = talk::insert_message(
        tx,
        &turn,
        uid,
        row.get("timezone"),
        Said::Core(Opener::Goal, &body),
        Some(json!({"note": {}})),
    )
    .await?;
    Ok((turn, content))
}

pub async fn admit_wake(
    tx: &Transaction<'_>,
    goal: &Goal,
    row: &Row,
    why: &str,
) -> Result<Turn, StoreError> {
    let (mut turn, content) = wake_turn(tx, goal, row, Uuid::new_v4(), None, why).await?;
    turn.content = content;
    Ok(turn)
}

pub async fn admit_words(
    tx: &Transaction<'_>,
    goal: &Goal,
    row: &Row,
    id: Uuid,
    input: &Input,
    native: Option<Value>,
) -> Result<Turn, StoreError> {
    // Digest precedes the owner's words so the request sees the state first.
    let (mut turn, _) = wake_turn(tx, goal, row, id, Some(talk::uid(&goal.agent)), WORDS).await?;
    let tz = row.get("timezone");
    turn.content =
        talk::insert_message(tx, &turn, &turn.message, tz, Said::Owner(input), native).await?;
    Ok(turn)
}

pub async fn note(
    tx: &Transaction<'_>,
    turn: &Turn,
    kind: Kind,
    timezone: &str,
) -> Result<(), StoreError> {
    if matches!(kind, Kind::Goal) {
        hear(tx, turn, timezone).await?;
    } else if let Some((words, native)) = changed(tx, turn).await? {
        let uid = talk::uid(&turn.agent);
        talk::insert_message(
            tx,
            turn,
            &uid,
            timezone,
            Said::Core(Opener::Note, &words),
            Some(native),
        )
        .await?;
    }
    Ok(())
}

pub async fn hear(
    tx: &Transaction<'_>,
    turn: &Turn,
    timezone: &str,
) -> Result<Option<String>, StoreError> {
    let Some(goal) = of_conversation(tx, turn.conversation).await? else {
        return Ok(None);
    };
    let said = said(tx, &goal, turn.id).await?;
    if said.is_empty() {
        return Ok(None);
    }
    let words = format!(
        "The person said about this goal:\n{}",
        bullets(&said).join("\n")
    );
    let uid = talk::uid(&turn.agent);
    Ok(Some(
        talk::insert_message(
            tx,
            turn,
            &uid,
            timezone,
            Said::Core(Opener::Note, &words),
            Some(json!({"note": {}})),
        )
        .await?,
    ))
}

async fn changed(tx: &Transaction<'_>, turn: &Turn) -> Result<Option<(String, Value)>, StoreError> {
    let agent = turn.agent.as_str();
    let rows = tx.query(GOALS, &[&agent]).await?;
    let watches = rows.first().is_some_and(|r| r.get::<_, bool>(6));
    if watches {
        super::drift::check(tx).await?;
    }
    let todos: Vec<(String, String)> = tx
        .query(LIVE_TODOS, &[&agent])
        .await?
        .iter()
        .map(|r| (r.get(0), r.get(1)))
        .collect();
    let seen = tx
        .query_opt(SEEN, &[&turn.conversation.to_string()])
        .await?;
    let col = |i| {
        seen.as_ref()
            .and_then(|r| r.get::<_, Option<Json<HashMap<String, String>>>>(i))
            .map_or_else(HashMap::new, |Json(s)| s)
    };
    let (seen_goals, seen_todos) = (col(0), col(1));
    let (mut changed, mut live) = (Vec::new(), Map::new());
    for r in &rows {
        let id = r.get::<_, Uuid>(0).to_string();
        let line = live_line(r, &id, watches);
        let done = r.get::<_, &str>(2) == "done";
        if (!done || seen_goals.contains_key(&id)) && seen_goals.get(&id) != Some(&line) {
            changed.push(line.clone());
        }
        if !done {
            live.insert(id, Value::String(line));
        }
    }
    let live_todos: HashMap<String, String> = todos.iter().cloned().collect();
    let answered = tx
        .query(ANSWERED_APP, &[&agent, &turn.conversation, &turn.id])
        .await?;
    if changed.is_empty() && live_todos == seen_todos && answered.is_empty() {
        return Ok(None);
    }
    let mut words = Vec::new();
    let heading = if watches {
        "Goals of every agent changed since your last step:"
    } else {
        "Your goals changed since your last step:"
    };
    section_bullets(&mut words, heading, &changed);
    if watches && !changed.is_empty() {
        words.push(account(&rows));
    }
    if live_todos != seen_todos {
        let open = if todos.is_empty() {
            vec!["none".to_owned()]
        } else {
            todos.iter().map(|(_, l)| format!("- {l}")).collect()
        };
        section(&mut words, "Your open to-dos:", open);
    }
    section_bullets(&mut words, "The person answered:", &texts(&answered));
    Ok(Some((
        words.join("\n"),
        json!({"note": {"goals": live, "todos": live_todos}}),
    )))
}

pub(crate) fn texts(rows: &[Row]) -> Vec<String> {
    rows.iter().map(|row| row.get(0)).collect()
}

fn account(rows: &[Row]) -> String {
    let counts: Vec<String> = READINGS
        .iter()
        .filter_map(|r| {
            let n = rows
                .iter()
                .filter(|row| row.get::<_, &str>(2) == *r)
                .count();
            (n > 0).then(|| format!("{n} {r}"))
        })
        .collect();
    let stuck: Vec<String> = rows
        .iter()
        .filter(|r| r.get::<_, &str>(2) == "stuck")
        .map(|r| {
            format!(
                "{} (goal {}, kept by {})",
                r.get::<_, &str>(1),
                r.get::<_, Uuid>(0),
                r.get::<_, &str>(5)
            )
        })
        .collect();
    let join = |v: Vec<String>, sep, empty: &str| {
        if v.is_empty() {
            empty.to_owned()
        } else {
            v.join(sep)
        }
    };
    format!(
        "Now: {}. Stuck now: {}.",
        join(counts, ", ", "no goal open"),
        join(stuck, "; ", "none")
    )
}

fn live_line(row: &Row, id: &str, watches: bool) -> String {
    let (title, state, detail, line): (&str, &str, Vec<String>, &str) =
        (row.get(1), row.get(2), row.get(3), row.get(4));
    let mut out = if watches {
        format!(
            "{title} (goal {id}, kept by {}): {state}",
            row.get::<_, &str>(5)
        )
    } else {
        format!("{title} (goal {id}): {state}")
    };
    if !detail.is_empty() {
        let _ = write!(out, " - {}", detail.join("; "));
    }
    if !line.is_empty() {
        let _ = write!(out, ". {line}");
    }
    out
}

fn goal_ids(g: &Goal) -> (String, String) {
    (g.id.0.to_string(), g.conversation.to_string())
}

async fn said(tx: &Transaction<'_>, goal: &Goal, turn: Uuid) -> Result<Vec<String>, StoreError> {
    let (g, c) = goal_ids(goal);
    let rows = tx
        .query(SAID, &[&goal.agent.as_str(), &g, &c, &turn])
        .await?;
    // Text the person forwarded with the message goes along in its quoted block, so the goal reads it as outside data.
    Ok(rows
        .iter()
        .map(|r| {
            let own = format!("message {}: {}", r.get::<_, i64>(0), talk::words(r.get(1)));
            match r.get::<_, Option<&str>>(2) {
                Some(forwarded) => format!("{}\n{forwarded}", own.trim_end()),
                None => own,
            }
        })
        .collect())
}

pub(crate) async fn untold(tx: &Transaction<'_>, goal: &Goal) -> Result<bool, StoreError> {
    let (g, c) = goal_ids(goal);
    Ok(tx
        .query_one(UNTOLD, &[&goal.agent.as_str(), &g, &c, &LIMITS.tries])
        .await?
        .get(0))
}

pub(crate) fn one_line(text: &str) -> String {
    text.split_whitespace().collect::<Vec<_>>().join(" ")
}

fn proven_lines(rows: &[Row]) -> Vec<String> {
    rows.iter()
        .map(|r| {
            let (m, t, u): (&str, &str, bool) = (r.get(0), r.get(1), r.get(2));
            if crate::goals::node_tools::reads_web(t, u) {
                format!("{t} on {m}, reads the web")
            } else {
                format!("{t} on {m}")
            }
        })
        .collect()
}

fn push_opt(out: &mut String, prefix: &str, val: Option<&str>) {
    if let Some(v) = val {
        let _ = write!(out, "{prefix}{v}");
    }
}

fn plan(rows: &[Row]) -> Vec<String> {
    let (mut lines, mut last) = (Vec::new(), None);
    for row in rows {
        let n: i32 = row.get(0);
        if last != Some(n) {
            last = Some(n);
            let (title, state, done_when, after): (&str, &str, &str, Vec<i32>) =
                (row.get(1), row.get(2), row.get(3), row.get(4));
            let mut line = format!("{n}. {title} [{state}] done when: {done_when}");
            if let Some(doer) = row.get::<_, Option<&str>>(10) {
                let _ = write!(line, "; handed to {doer}");
                if let Some(why) = row.get::<_, Option<&str>>(12) {
                    let _ = write!(line, ", whose goal stopped: {}", one_line(why));
                }
                let ended: &str = row.get(11);
                if !ended.is_empty() {
                    let _ = write!(line, ": {ended}");
                }
            }
            for (i, a) in after.iter().enumerate() {
                let _ = write!(line, "{}{a}", if i == 0 { "; after " } else { ", " });
            }
            lines.push(line);
        }
        let Some(attempt) = row.get::<_, Option<i32>>(5) else {
            continue;
        };
        let (state, verified_by, cause, result): (&str, Option<&str>, &str, Option<&str>) =
            (row.get(6), row.get(7), row.get(8), row.get(9));
        let mut line = format!("   run {attempt}: {state}");
        push_opt(&mut line, " on ", row.get(16));
        push_opt(&mut line, " by ", verified_by);
        if !cause.is_empty() {
            let _ = write!(line, ": {cause}");
        }
        if row.get::<_, bool>(13) {
            line.push_str("; no machine can take it");
        }
        let result = result.unwrap_or_default();
        if verified_by.is_some() {
            if let Some(g) = gist(result) {
                let _ = write!(line, ". {g}");
            }
            lines.push(line);
        } else {
            lines.push(line);
            lines.extend(result.lines().map(|t| format!("     {t}")));
        }
        if let (Some(run), Some(files)) = (
            row.get::<_, Option<Uuid>>(14),
            row.get::<_, Option<Vec<String>>>(15),
        ) {
            for name in files {
                lines.push(format!("     open file:{run}/{name}"));
            }
        }
    }
    lines
}

fn gist(result: &str) -> Option<String> {
    RunResult::parse(result)
        .map(|r| r.stands)
        .filter(|s| !s.is_empty())
        .or_else(|| {
            result
                .lines()
                .map(str::trim)
                .find(|l| !l.is_empty())
                .map(str::to_owned)
        })
}

pub(crate) fn section(lines: &mut Vec<String>, heading: &str, items: Vec<String>) {
    if !items.is_empty() {
        lines.push(heading.to_owned());
        lines.extend(items);
    }
}

pub(crate) fn bullets(items: &[String]) -> Vec<String> {
    items.iter().map(|i| format!("- {i}")).collect()
}

pub(crate) fn section_bullets(lines: &mut Vec<String>, heading: &str, items: &[String]) {
    section(lines, heading, bullets(items));
}
