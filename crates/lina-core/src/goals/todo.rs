//! To-dos kept by an agent and answered by the person or resolved by the agent/core.

use std::time::SystemTime;

use chrono::{DateTime, NaiveDate, Utc};
use serde_json::Value;
use tokio_postgres::Row;
use uuid::Uuid;

use super::{
    Content, Decision, GoalId, Kind, Origin, RunId, TaskId, TodoId, decision_add, emit, event, exec,
    exec_hit, exists, lock, lock_exec_event, query_col, query_map, query_opt_col, touch,
};
use crate::store::{AgentId, StoreError, Transaction};

const OPEN: &str = "INSERT INTO goals.todos (todo_id, keeper, goal_id, task_id, what, why, recommend, material,
                                           once_key, options, due, judgement, same_as, opened_by, shown_at)
    VALUES ($1, $2, coalesce((SELECT goal_id FROM goals.tasks WHERE task_id = $4), $3), $4, $5, $6, $7, $8, $9,
            $10, $11::text::date, $12, $13, $14, CASE WHEN $15 THEN NULL ELSE now() END)
    ON CONFLICT (once_key) WHERE state = 'open' DO NOTHING
    RETURNING goal_id";
const APPROVAL: &str = "UPDATE goals.todos SET approval = $2 WHERE todo_id = $1";

macro_rules! due {
    () => {
        "WITH newest AS (SELECT settings FROM public.settings ORDER BY rev DESC LIMIT 1),
        rule AS (
            SELECT coalesce((SELECT (settings #>> '{todos,ceiling}')::bigint FROM newest), 5) AS ceiling,
                   coalesce((SELECT settings #> '{todos,times}' FROM newest), '[\"09:00\", \"18:00\"]') AS times,
                   $1::timestamptz AT TIME ZONE $2 AS local),
        slot AS (
            SELECT (rule.local::date + max(t.clock::time)) AT TIME ZONE $2 AS at
            FROM rule, jsonb_array_elements_text(rule.times) AS t(clock)
            WHERE t.clock::time <= rule.local::time
            GROUP BY rule.local),
        room AS (
            SELECT greatest(rule.ceiling - count(w.todo_id), 0) AS n
            FROM rule LEFT JOIN goals.todos w
                ON w.at_set_time AND (w.shown_at AT TIME ZONE $2)::date = rule.local::date
            GROUP BY rule.ceiling),
        due AS (
            SELECT w.todo_id, w.keeper, w.created_at FROM goals.todos w JOIN slot ON w.created_at <= slot.at
            WHERE w.state = 'open' AND w.shown_at IS NULL AND NOT starts_with(coalesce(w.once_key, ''), 'question:')
            ORDER BY w.created_at, w.todo_id
            LIMIT (SELECT n FROM room)) "
    };
}

const DUE_HELD: &str = concat!(
    due!(),
    "SELECT todo_id, keeper FROM due ORDER BY created_at, todo_id"
);
const SHOW: &str = concat!(
    due!(),
    "UPDATE goals.todos SET shown_at = $1, at_set_time = true WHERE todo_id = $3 AND todo_id IN (SELECT todo_id FROM due)"
);

macro_rules! busy {
    ($goal:literal, $task:literal) => {
        concat!(
            "(EXISTS (SELECT FROM goals.runs r JOIN goals.tasks t USING (task_id)
                     WHERE t.goal_id = ", $goal, " AND r.state IN ('queued', 'running', 'checking'))
              OR EXISTS (SELECT FROM goals.tasks t
                     WHERE t.goal_id = ", $goal, " AND t.task_id IS DISTINCT FROM ", $task,
            " AND t.state = 'planned' AND t.doer IS NULL
                       AND NOT EXISTS (SELECT FROM goals.runs r WHERE r.task_id = t.task_id)
                       AND t.after <@ ARRAY(SELECT d.n FROM goals.tasks d
                                            WHERE d.goal_id = t.goal_id AND d.state = 'done')
                       AND NOT EXISTS (SELECT FROM goals.todos w WHERE w.task_id = t.task_id AND w.state = 'open'))
              OR EXISTS (SELECT FROM goals.tasks t JOIN goals.goals l ON l.task_id = t.task_id AND l.state = 'open'
                     WHERE t.goal_id = ", $goal, " AND t.state = 'planned'))"
        )
    };
}

const BUSY: &str = concat!("SELECT ", busy!("$1", "$2::uuid"));
const IDLE: &str = concat!(
    "SELECT held.todo_id, held.keeper FROM goals.todos held
    WHERE held.state = 'open' AND held.shown_at IS NULL AND held.goal_id IS NOT NULL AND NOT ",
    busy!("held.goal_id", "NULL::uuid"),
    " ORDER BY held.created_at, held.todo_id"
);
const RELEASE: &str = "UPDATE goals.todos SET shown_at = now() WHERE todo_id = $1 AND state = 'open' AND shown_at IS NULL";
/// Core-raised to-dos touch `changed_at` without resetting `wake_tries`, so no-op wakes still count as stuck.
const RAISED: &str = "UPDATE goals.goals SET changed_at = now() WHERE goal_id = $1";
const LINE: &str = "UPDATE goals.todos SET line = $2 WHERE todo_id = $1";
const ASSIGN: &str = "UPDATE goals.todos SET assigned_agent = $2 WHERE todo_id = $1 AND assigned_agent IS DISTINCT FROM $2";
/// One statement, so an assignment committed first makes it miss; the time is the store's.
const PREPARE: &str = "UPDATE goals.todos
    SET prepared = jsonb_build_object('line', $3::text, 'file', $4::jsonb, 'needs', $5::text, 'by', $2::text,
                                      'at', floor(extract(epoch FROM now()))::bigint)
    WHERE todo_id = $1 AND assigned_agent = $2 AND state = 'open'";
const CLOSE: &str = "UPDATE goals.todos SET state = 'done', answer = $2, note = $4, ended_by = $3, answer_source = $5, state_at = now()
    WHERE todo_id = $1 AND state = 'open'
    RETURNING goal_id, what, judgement, once_key, created_at";
const ONCE_KEY: &str = "SELECT once_key FROM goals.todos WHERE todo_id = $1";
const WAIT: &str = "UPDATE goals.todos SET auto_at = $2 WHERE todo_id = $1 AND state = 'open'";
const DUE_DEFAULT: &str = "SELECT todo_id FROM goals.todos WHERE state = 'open' AND auto_at <= $1
    ORDER BY auto_at, todo_id";
/// The answer by default: the recommendation, the person's own word nowhere in it. With a time ($2), only a question
/// still due then, and never one that already went ahead in its goal's session.
const DEFAULTED: &str =
    "UPDATE goals.todos SET state = 'done', answer = recommend, ended_by = 'core', state_at = now()
    WHERE todo_id = $1 AND state = 'open' AND recommend <> ''
        AND ($2::timestamptz IS NULL OR auto_at <= $2) AND NOT goals.went_ahead(todo_id)
    RETURNING goal_id, what, recommend, once_key, created_at, judgement";
const WENT_AHEAD: &str =
    "SELECT recommend FROM goals.decisions d JOIN goals.todos w USING (todo_id)
    WHERE d.todo_id = $1 AND d.origin = 'default' ORDER BY d.decision_id DESC LIMIT 1";
const REOPEN: &str = "UPDATE goals.todos SET state = 'open', answer = NULL, note = NULL, ended_by = NULL, answer_source = NULL, auto_at = NULL, state_at = now()
    WHERE todo_id = $1 AND state = 'done' AND ended_by = 'person'
        AND (once_key IS NULL OR NOT EXISTS (SELECT 1 FROM goals.todos other WHERE other.once_key = goals.todos.once_key AND other.state = 'open'))
    RETURNING goal_id";
const ROW: &str = "SELECT state FROM goals.todos WHERE todo_id = $1";
const REVISE: &str = "UPDATE goals.todos SET what = $2, why = $3, recommend = $4, material = $5, options = $6,
        auto_at = CASE WHEN $4 = '' THEN NULL ELSE auto_at END, state = 'open', answer = NULL, note = NULL, ended_by = NULL, answer_source = NULL, state_at = now()
    WHERE todo_id = $1 RETURNING goal_id";
const ASKED: &str = "SELECT todo_id FROM goals.todos
    WHERE keeper = $1 AND what = $3 AND once_key IS NULL AND opened_by = 'agent'
        AND (goal_id IS NULL OR $2::uuid IS NULL OR goal_id = $2)
        AND (task_id IS NULL OR $4::uuid IS NULL OR task_id = $4)
        AND (state = 'open' OR ended_by = 'agent' AND answer IS NULL)
    ORDER BY state = 'open' DESC, state_at DESC, todo_id LIMIT 1";
const DUE: &str = "UPDATE goals.todos SET due = coalesce($2::text::date, due) WHERE todo_id = $1";
/// The last column is an approval card, as `todos_gated_wait` (0213) tells one.
const STATE: &str = "SELECT state, options, recommend, goal_id, judgement,
        coalesce(state = 'done' AND ended_by = 'core' AND answer = recommend AND recommend <> '', false),
        approval IS NOT NULL OR coalesce(once_key LIKE 'question:%:approval:%', false)
    FROM goals.todos WHERE todo_id = $1";
/// A question that went ahead by default stays answerable on its card: the answer reopens it to end it again.
const UNDEFAULT: &str =
    "UPDATE goals.todos SET state = 'open', answer = NULL, ended_by = NULL, state_at = now()
    WHERE todo_id = $1 AND state = 'done' AND ended_by = 'core' AND answer = recommend
        AND (once_key IS NULL OR NOT EXISTS (SELECT 1 FROM goals.todos other WHERE other.once_key = goals.todos.once_key AND other.state = 'open'))";
const NO_WAIT: &str = "UPDATE goals.todos SET auto_at = NULL WHERE todo_id = $1";
const CORRECTED: &str = "UPDATE goals.todos SET note = $2 WHERE todo_id = $1 AND goal_id IS NULL";
const IS_ITEM: &str = "SELECT EXISTS (SELECT FROM goals.items WHERE item_id = $1)";
const RECOMMENDED: &str = "SELECT todo_id, recommend FROM goals.todos
    WHERE goal_id = $1 AND todo_id <> $2 AND state = 'open' AND recommend <> '' AND NOT judgement
    ORDER BY created_at, todo_id";
const HELD: &str = "SELECT w.todo_id, w.what, w.goal_id, g.title, t.n
    FROM goals.todos w LEFT JOIN goals.goals g ON g.goal_id = w.goal_id LEFT JOIN goals.tasks t ON t.task_id = w.task_id
    WHERE w.keeper = $1 AND w.state = 'open' AND w.once_key IS NULL AND w.opened_by = 'agent'
        AND cardinality(w.options) > 0 AND w.options @> $2 AND w.options <@ $2
    ORDER BY w.created_at, w.todo_id";
const SAME: &str = "SELECT goal_id, task_id, coalesce(same_as, todo_id), judgement FROM goals.todos
    WHERE todo_id = $1 AND keeper = $2 AND state = 'open' AND once_key IS NULL AND opened_by = 'agent'
        AND cardinality(options) > 0 AND options @> $3 AND options <@ $3";
const ADOPT: &str = "UPDATE goals.todos
    SET goal_id = coalesce(goal_id, $2), task_id = coalesce(task_id, $3), judgement = judgement OR $4
    WHERE todo_id = $1
        AND (goal_id IS NULL AND $2::uuid IS NOT NULL OR task_id IS NULL AND $3::uuid IS NOT NULL
             OR NOT judgement AND $4)
    RETURNING goal_id";
const GROUP: &str =
    "SELECT other.todo_id FROM goals.todos other JOIN goals.todos todo ON todo.todo_id = $1
    WHERE other.todo_id <> todo.todo_id AND other.keeper = todo.keeper AND other.state = 'open'
        AND coalesce(other.same_as, other.todo_id) = coalesce(todo.same_as, todo.todo_id)
        AND NOT (other.judgement AND $2)
    ORDER BY other.created_at, other.todo_id";

#[derive(Clone, Copy, Debug)]
pub struct NewTodo<'a> {
    pub goal: Option<GoalId>,
    pub task: Option<TaskId>,
    pub what: &'a str,
    pub why: &'a str,
    pub recommend: &'a str,
    pub material: &'a str,
    pub once_key: Option<&'a str>,
    pub options: &'a [String],
    pub due: Option<NaiveDate>,
    pub judgement: bool,
    pub held: bool,
    pub opened_by: OpenedBy,
}

/// What the assigned agent has done of a to-do, for the person (lina#60).
#[derive(Clone, Copy, Debug)]
pub struct Prepared<'a> {
    pub line: &'a str,
    pub file: Option<(RunId, &'a str)>,
    pub needs: Option<&'a str>,
}

#[derive(Clone, Copy, Debug)]
pub struct Revision<'a> {
    pub what: &'a str,
    pub why: &'a str,
    pub recommend: &'a str,
    pub material: &'a str,
    pub options: &'a [String],
}

#[derive(Clone, Copy, Debug)]
pub enum Answer<'a> {
    Option(&'a str),
    Text(&'a str),
    Rest,
}

/// Why a question goes ahead on its recommendation (crate::goals::todo_default).
#[derive(Debug, Clone, Copy)]
pub enum Ending {
    /// The person's next message did not answer it.
    Heard,
    /// Its wait was over at this time.
    Due(DateTime<Utc>),
}

#[derive(Debug, PartialEq, Eq)]
pub enum Answered {
    Ended(Vec<TodoId>),
    Unknown,
    NotOpen,
    NotAnOption,
    NoRecommendation,
    Judgement,
    NotEndable,
}

#[derive(Debug)]
pub struct Held {
    pub todo: TodoId,
    pub what: String,
    pub goal: Option<(GoalId, String)>,
    pub task: Option<i32>,
}

#[derive(Debug, PartialEq, Eq)]
pub enum Same {
    Merged(TodoId),
    Opened(TodoId),
    NotHeld,
}

str_enum!(pub enum OpenedBy [Clone, Copy, Debug, PartialEq, Eq] { Person => "person", Agent => "agent" });

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum EndedBy {
    Person,
    Agent(Source),
    Core,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Source {
    ThisTurn(i64),
    Earlier,
    Evidence,
}

impl Source {
    fn as_str(self) -> &'static str {
        match self {
            Self::ThisTurn(_) => "this_turn",
            Self::Earlier => "earlier",
            Self::Evidence => "evidence",
        }
    }
}

impl EndedBy {
    fn as_str(self) -> &'static str {
        match self {
            EndedBy::Person => "person",
            EndedBy::Agent(_) => "agent",
            EndedBy::Core => "core",
        }
    }

    fn source(self) -> Option<&'static str> {
        match self {
            EndedBy::Agent(s) => Some(s.as_str()),
            _ => None,
        }
    }

    fn decides(self) -> Option<(Origin, Option<i64>)> {
        match self {
            EndedBy::Person => Some((Origin::Person, None)),
            EndedBy::Agent(Source::ThisTurn(word)) => Some((Origin::Person, Some(word))),
            EndedBy::Agent(_) => Some((Origin::Agent, None)),
            EndedBy::Core => None,
        }
    }
}

pub async fn todo_approval(
    tx: &Transaction<'_>,
    todo: TodoId,
    approval: &Value,
) -> Result<(), StoreError> {
    exec(tx, APPROVAL, &[&todo.0, approval]).await
}

pub async fn todo_open(
    tx: &Transaction<'_>,
    keeper: &AgentId,
    new: NewTodo<'_>,
) -> Result<Option<TodoId>, StoreError> {
    insert(tx, keeper, new, None).await
}

async fn insert(
    tx: &Transaction<'_>,
    keeper: &AgentId,
    new: NewTodo<'_>,
    same_as: Option<TodoId>,
) -> Result<Option<TodoId>, StoreError> {
    lock(tx).await?;
    let todo = TodoId(Uuid::new_v4());
    let (goal, task, due, same) = (
        new.goal.map(|g| g.0),
        new.task.map(|t| t.0),
        new.due.map(|d| d.to_string()),
        same_as.map(|r| r.0),
    );
    let Some(goal) = tx
        .query_opt(
            OPEN,
            &[
                &todo.0,
                &keeper.as_str(),
                &goal,
                &task,
                &new.what,
                &new.why,
                &new.recommend,
                &new.material,
                &new.once_key,
                &new.options,
                &due,
                &new.judgement,
                &same,
                &new.opened_by.as_str(),
                &new.held,
            ],
        )
        .await?
    else {
        return Ok(None);
    };
    event(tx, Kind::Todo, todo.0).await?;
    match (goal.get::<_, Option<Uuid>>(0), new.once_key) {
        (Some(goal), None) => touch(tx, GoalId(goal)).await?,
        (Some(goal), Some(_)) => exec(tx, RAISED, &[&goal]).await?,
        (None, _) => {}
    }
    Ok(Some(todo))
}

fn kept_row(row: &Row) -> (TodoId, AgentId) {
    (TodoId(row.get(0)), AgentId::new(row.get::<_, String>(1)))
}

pub async fn todos_due(
    tx: &Transaction<'_>,
    at: DateTime<Utc>,
    zone: &str,
) -> Result<Vec<(TodoId, AgentId)>, StoreError> {
    query_map(tx, DUE_HELD, &[&SystemTime::from(at), &zone], kept_row).await
}

pub async fn todos_idle(tx: &Transaction<'_>) -> Result<Vec<(TodoId, AgentId)>, StoreError> {
    query_map(tx, IDLE, &[], kept_row).await
}

pub async fn goal_busy(
    tx: &Transaction<'_>,
    goal: GoalId,
    task: Option<TaskId>,
) -> Result<bool, StoreError> {
    query_col(tx, BUSY, &[&goal.0, &task.map(|t| t.0)]).await
}

pub async fn todo_show(
    tx: &Transaction<'_>,
    todo: TodoId,
    at: DateTime<Utc>,
    zone: &str,
) -> Result<bool, StoreError> {
    lock_exec_event(
        tx,
        SHOW,
        &[&SystemTime::from(at), &zone, &todo.0],
        Kind::Todo,
        todo.0,
    )
    .await
}

pub async fn todo_release(tx: &Transaction<'_>, todo: TodoId) -> Result<bool, StoreError> {
    lock_exec_event(tx, RELEASE, &[&todo.0], Kind::Todo, todo.0).await
}

pub async fn todo_held(
    tx: &Transaction<'_>,
    keeper: &AgentId,
    options: &[String],
) -> Result<Vec<Held>, StoreError> {
    if options.is_empty() {
        return Ok(Vec::new());
    }
    // Lock so a following open in this transaction sees any concurrent session's open.
    lock(tx).await?;
    query_map(tx, HELD, &[&keeper.as_str(), &options], |row| Held {
        todo: TodoId(row.get(0)),
        what: row.get(1),
        goal: row
            .get::<_, Option<Uuid>>(2)
            .map(|g| (GoalId(g), row.get(3))),
        task: row.get(4),
    })
    .await
}

pub async fn todo_same(
    tx: &Transaction<'_>,
    keeper: &AgentId,
    same_as: TodoId,
    new: NewTodo<'_>,
) -> Result<Same, StoreError> {
    lock(tx).await?;
    let Some(row) = tx
        .query_opt(SAME, &[&same_as.0, &keeper.as_str(), &new.options])
        .await?
    else {
        return Ok(Same::NotHeld);
    };
    let (goal, task) = (new.goal.map(|g| g.0), new.task.map(|t| t.0));
    let agrees = |held: Option<Uuid>, named: Option<Uuid>| {
        held.is_none() || named.is_none() || held == named
    };
    if !(agrees(row.get(0), goal) && agrees(row.get(1), task)) {
        let opened = insert(tx, keeper, new, Some(TodoId(row.get(2)))).await?;
        return Ok(Same::Opened(
            opened.expect("a to-do with no once key always opens"),
        ));
    }
    if let Some(goal) =
        query_opt_col(tx, ADOPT, &[&same_as.0, &goal, &task, &new.judgement]).await?
    {
        emit(tx, Kind::Todo, same_as.0, goal).await?;
    }
    Ok(Same::Merged(same_as))
}

pub async fn todo_line(tx: &Transaction<'_>, todo: TodoId, line: &str) -> Result<bool, StoreError> {
    lock_exec_event(tx, LINE, &[&todo.0, &line], Kind::Todo, todo.0).await
}

/// Names the agent that prepares `todo`. The keeper stays the agent that asked, and a record already written stays
/// with its `by`.
pub async fn todo_assign(
    tx: &Transaction<'_>,
    todo: TodoId,
    agent: &AgentId,
) -> Result<bool, StoreError> {
    lock_exec_event(tx, ASSIGN, &[&todo.0, &agent.as_str()], Kind::Todo, todo.0).await
}

/// Writes the record of an open to-do assigned to `by`, replacing the earlier one. It only appends the event: the
/// to-do stays as it was (held, shown or not) and its goal is not marked changed, so nobody is woken or pushed.
pub async fn todo_prepare(
    tx: &Transaction<'_>,
    todo: TodoId,
    by: &AgentId,
    prepared: Prepared<'_>,
) -> Result<bool, StoreError> {
    let file = prepared
        .file
        .map(|(run, name)| serde_json::json!({"run": run.0, "name": name}));
    lock_exec_event(
        tx,
        PREPARE,
        &[&todo.0, &by.as_str(), &prepared.line, &file, &prepared.needs],
        Kind::Todo,
        todo.0,
    )
    .await
}

#[derive(Debug, PartialEq, Eq)]
pub enum Reopened {
    Open,
    Unknown,
    Refused,
}

pub async fn todo_reopen(tx: &Transaction<'_>, todo: TodoId) -> Result<Reopened, StoreError> {
    lock(tx).await?;
    let Some(goal) = query_opt_col::<Option<Uuid>>(tx, REOPEN, &[&todo.0]).await? else {
        return Ok(if exists(tx, ROW, &[&todo.0]).await? {
            Reopened::Refused
        } else {
            Reopened::Unknown
        });
    };
    emit(tx, Kind::Todo, todo.0, goal).await?;
    Ok(Reopened::Open)
}

/// Closes an open to-do. Secret question answers are never stored; goal decisions keep the agent's line beside any
/// stored person words so a person's sentence alone never stands as an agent decision.
pub async fn todo_close(
    tx: &Transaction<'_>,
    todo: TodoId,
    answer: Option<&str>,
    ended_by: EndedBy,
    note: Option<&str>,
) -> Result<bool, StoreError> {
    lock(tx).await?;
    let secret = query_opt_col::<Option<String>>(tx, ONCE_KEY, &[&todo.0])
        .await?
        .flatten()
        .as_deref()
        .and_then(crate::permissions::ask::todo::secret)
        .is_some();
    let stored = answer.filter(|_| !secret);
    let Some(row) = tx
        .query_opt(
            CLOSE,
            &[
                &todo.0,
                &stored,
                &ended_by.as_str(),
                &note,
                &ended_by.source(),
            ],
        )
        .await?
    else {
        return Ok(false);
    };
    event(tx, Kind::Todo, todo.0).await?;
    if matches!(ended_by, EndedBy::Person)
        && let Some(words) = answer.filter(|w| !w.is_empty())
        && let Some(once_key) = row.get::<_, Option<&str>>(3)
    {
        crate::permissions::ask::todo::answered(tx, once_key, row.get(4), words).await?;
    }
    if let Some(once_key) = row.get::<_, Option<&str>>(3) {
        crate::permissions::ask::todo::show_next(tx, once_key).await?;
    }
    if let Some(goal) = row.get::<_, Option<Uuid>>(0) {
        let goal = GoalId(goal);
        touch(tx, goal).await?;
        if let Some((origin, message)) = ended_by.decides() {
            let said = match (note, stored) {
                (Some(n), Some(w)) => format!("{n} (the person: {w})"),
                (n, a) => n.or(a).unwrap_or_default().to_owned(),
            };
            let sentence = format!("{} -> {said}", row.get::<_, &str>(1));
            // The work went ahead on the recommendation: a different answer corrects it.
            let corrected = match (origin, stored) {
                (Origin::Person, Some(words)) => {
                    query_opt_col::<String>(tx, WENT_AHEAD, &[&todo.0])
                        .await?
                        .filter(|went| went != words)
                        .map(|went| format!("corrects the default: {went}"))
                }
                _ => None,
            };
            let decision = Decision {
                content: Content::Sentence(&sentence),
                origin,
                tier: row.get::<_, bool>(2).then_some(3),
                todo: Some(todo),
                message,
                why: corrected.as_deref(),
            };
            decision_add(tx, goal, decision).await?;
        }
    }
    Ok(true)
}

/// How long a question asked in a conversation waits for the person before it goes ahead on its recommendation, unless
/// their next message comes first (lina#112): `LINA_QUESTION_WAIT_SECS`, five minutes when unset.
pub fn question_wait() -> std::time::Duration {
    let secs = std::env::var("LINA_QUESTION_WAIT_SECS")
        .ok()
        .and_then(|s| s.trim().parse().ok());
    std::time::Duration::from_secs(secs.unwrap_or(300))
}

/// Has the open question `todo` go ahead on its recommendation at `until` when nobody answers it before. The store
/// refuses it on a question at the gate: an approval card or a matching of people's accounts.
pub async fn todo_wait(
    tx: &Transaction<'_>,
    todo: TodoId,
    until: SystemTime,
) -> Result<(), StoreError> {
    exec(tx, WAIT, &[&todo.0, &until]).await
}

/// The open to-dos whose wait for the person ended by `now`.
pub async fn todos_default_due(
    tx: &Transaction<'_>,
    now: DateTime<Utc>,
) -> Result<Vec<TodoId>, StoreError> {
    query_map(tx, DUE_DEFAULT, &[&SystemTime::from(now)], |r| {
        TodoId(r.get(0))
    })
    .await
}

/// Ends a question nobody answered with its recommendation, and records it on its goal as decided by default
/// (lina#112). `None` when it is no longer open or carries no recommendation; else the goal it is on, if any.
/// Ends `todo` with its recommendation: when the person's next message did not answer it (`Ending::Heard`), or when its
/// wait is over at the time given (`Ending::Due`), which is checked again under the lock (lina#730).
pub async fn todo_default(
    tx: &Transaction<'_>,
    todo: TodoId,
    ending: Ending,
) -> Result<Option<Option<GoalId>>, StoreError> {
    let due = match ending {
        Ending::Heard => None,
        Ending::Due(at) => Some(SystemTime::from(at)),
    };
    lock(tx).await?;
    let Some(row) = tx.query_opt(DEFAULTED, &[&todo.0, &due]).await? else {
        return Ok(None);
    };
    event(tx, Kind::Todo, todo.0).await?;
    let (what, recommend): (&str, &str) = (row.get(1), row.get(2));
    if let Some(once_key) = row.get::<_, Option<&str>>(3) {
        crate::permissions::ask::todo::answered(tx, once_key, row.get(4), recommend).await?;
        crate::permissions::ask::todo::show_next(tx, once_key).await?;
    }
    let goal = row.get::<_, Option<Uuid>>(0).map(GoalId);
    if let Some(goal) = goal {
        went_ahead(tx, goal, todo, what, recommend, row.get(5)).await?;
    }
    Ok(Some(goal))
}

/// Records on `goal` that the work goes ahead on `recommend` for the question `what`, nobody having answered it.
pub async fn went_ahead(
    tx: &Transaction<'_>,
    goal: GoalId,
    todo: TodoId,
    what: &str,
    recommend: &str,
    judgement: bool,
) -> Result<(), StoreError> {
    touch(tx, goal).await?;
    exec(tx, NO_WAIT, &[&todo.0]).await?;
    let sentence = format!("{what} -> {recommend}");
    let decision = Decision {
        content: Content::Sentence(&sentence),
        origin: Origin::Default,
        // The tier the person's answer to the same question gets (crate::goals::todo_close).
        tier: judgement.then_some(3),
        todo: Some(todo),
        message: None,
        why: Some("nobody answered"),
    };
    decision_add(tx, goal, decision).await
}

pub async fn todo_revise(
    tx: &Transaction<'_>,
    todo: TodoId,
    revision: Revision<'_>,
) -> Result<bool, StoreError> {
    lock(tx).await?;
    let Some(goal) = query_opt_col(
        tx,
        REVISE,
        &[
            &todo.0,
            &revision.what,
            &revision.why,
            &revision.recommend,
            &revision.material,
            &revision.options,
        ],
    )
    .await?
    else {
        return Ok(false);
    };
    emit(tx, Kind::Todo, todo.0, goal).await?;
    Ok(true)
}

/// The same question as a row's (lina#766): its text, `$text`, up to case, spacing and end punctuation, and its
/// options, `$options`, as a set.
macro_rules! same_question {
    ($text:literal, $options:literal) => {
        concat!(
            "lower(regexp_replace(regexp_replace(btrim(what), '\\s+', ' ', 'g'), '[\\s?.!？。！]+$', ''))
            = lower(regexp_replace(regexp_replace(btrim(", $text, "), '\\s+', ' ', 'g'), '[\\s?.!？。！]+$', ''))
            AND coalesce((SELECT array_agg(o ORDER BY o) FROM unnest(options) AS o), '{}')
            = coalesce((SELECT array_agg(o ORDER BY o) FROM unnest(", $options, "::text[]) AS o), '{}')"
        )
    };
}

/// Where a decision was asked, the only place its earlier answer stands for it (lina#766).
#[derive(Clone, Copy, Debug)]
pub enum AskedIn {
    Goal(GoalId),
    /// A conversation, for a decision outside goals.
    Conversation(Uuid),
}

/// The person's answer to the same decision this agent asked before in the same place (lina#766): the same text up to
/// case, spacing and end punctuation, and the same options as a set. A judgement never counts: it is asked each time.
/// Outside goals only a to-do asked in this very conversation counts (`$5`); one with no known conversation never does.
const ANSWERED_BEFORE: &str = concat!(
    "SELECT todo_id, answer FROM goals.todos
    WHERE keeper = $1 AND (goal_id = $2 OR $2::uuid IS NULL AND goal_id IS NULL AND asked_in = $5)
        AND opened_by = 'agent' AND once_key IS NULL
        AND state = 'done' AND ended_by = 'person' AND answer IS NOT NULL AND answer <> '' AND NOT judgement
        AND cardinality(options) > 0 AND ",
    same_question!("$3", "$4"),
    " ORDER BY state_at DESC, todo_id LIMIT 1"
);

/// The answer the person gave to the same clarification question in one conversation (`$1` its question prefix): the
/// same key (`$2`), or the same text (`$3`) with the same choices (`$4`). A secret, a judgement and an approval never
/// count.
const QUESTION_ANSWERED_BEFORE: &str = concat!(
    "SELECT answer FROM goals.todos WHERE state = 'done' AND ended_by = 'person' AND answer IS NOT NULL AND answer <> ''
        AND starts_with(once_key, $1 || 'clarify:') AND split_part(substr(once_key, length($1) + 9), ':', 2) = ''
        AND NOT judgement AND approval IS NULL
        AND (once_key = $2 OR ",
    same_question!("$3", "$4"),
    ") ORDER BY state_at DESC, todo_id LIMIT 1"
);

/// The person's answer to a clarification question asked again in the conversation of `prefix` (lina#766), for
/// [`crate::permissions::ask::todo::answered_before`], which decides which questions may take one.
pub async fn question_answered_before(
    tx: &Transaction<'_>,
    prefix: &str,
    once_key: &str,
    what: &str,
    options: &[String],
) -> Result<Option<String>, StoreError> {
    let row = tx
        .query_opt(
            QUESTION_ANSWERED_BEFORE,
            &[&prefix, &once_key, &what, &options],
        )
        .await?;
    Ok(row.map(|r| r.get(0)))
}

pub async fn todo_answered_before(
    tx: &Transaction<'_>,
    keeper: &AgentId,
    asked_in: AskedIn,
    what: &str,
    options: &[String],
) -> Result<Option<(TodoId, String)>, StoreError> {
    if options.is_empty() {
        return Ok(None);
    }
    let (goal, conversation) = match asked_in {
        AskedIn::Goal(g) => (Some(g.0), None),
        AskedIn::Conversation(c) => (None, Some(c)),
    };
    let row = tx
        .query_opt(
            ANSWERED_BEFORE,
            &[&keeper.as_str(), &goal, &what, &options, &conversation],
        )
        .await?;
    Ok(row.map(|r| (TodoId(r.get(0)), r.get(1))))
}

/// A to-do outside goals opened in `$2` (`$3`) is asked there; one asked again from another conversation no longer has
/// a known one.
const ASKED_IN: &str = "UPDATE goals.todos SET asked_in = CASE WHEN $3 THEN $2::uuid WHEN asked_in = $2::uuid THEN asked_in END
    WHERE todo_id = $1";

/// Records the conversation a to-do outside goals was asked in (lina#766): `opened` for a new to-do, otherwise one
/// asked again.
pub async fn todo_asked_in(
    tx: &Transaction<'_>,
    todo: TodoId,
    conversation: Uuid,
    opened: bool,
) -> Result<(), StoreError> {
    tx.execute(ASKED_IN, &[&todo.0, &conversation, &opened])
        .await?;
    Ok(())
}

pub async fn todo_ask_again(
    tx: &Transaction<'_>,
    keeper: &AgentId,
    new: NewTodo<'_>,
) -> Result<Option<TodoId>, StoreError> {
    lock(tx).await?;
    let (goal, task) = (new.goal.map(|g| g.0), new.task.map(|t| t.0));
    let Some(id) = query_opt_col(tx, ASKED, &[&keeper.as_str(), &goal, &new.what, &task]).await?
    else {
        return Ok(None);
    };
    let todo = TodoId(id);
    // The trailing revise emits the event and marks the adopted goal changed.
    exec(tx, ADOPT, &[&todo.0, &goal, &task, &new.judgement]).await?;
    exec(tx, DUE, &[&todo.0, &new.due.map(|d| d.to_string())]).await?;
    let rev = Revision {
        what: new.what,
        why: new.why,
        recommend: new.recommend,
        material: new.material,
        options: new.options,
    };
    todo_revise(tx, todo, rev).await?;
    Ok(Some(todo))
}

pub async fn todo_answer(
    tx: &Transaction<'_>,
    todo: TodoId,
    answer: Answer<'_>,
) -> Result<Answered, StoreError> {
    lock(tx).await?;
    let Some(row) = tx.query_opt(STATE, &[&todo.0]).await? else {
        return Ok(if query_col(tx, IS_ITEM, &[&todo.0]).await? {
            Answered::NotOpen
        } else {
            Answered::Unknown
        });
    };
    let defaulted: bool = row.get(5);
    if row.get::<_, &str>(0) != "open" && !(defaulted && !matches!(answer, Answer::Rest)) {
        return Ok(Answered::NotOpen);
    }
    // An approval card ends only on its own approve or reject (lina#772): typed words are neither.
    if row.get::<_, bool>(6) && matches!(answer, Answer::Text(_)) {
        return Ok(Answered::NotAnOption);
    }
    let answer = match answer {
        Answer::Text(words) if words.trim().is_empty() => {
            if !super::read::todo_endable(tx, todo).await? {
                return Ok(Answered::NotEndable);
            }
            Answer::Text("")
        }
        other => other,
    };
    let (options, recommend): (Vec<String>, &str) = (row.get(1), row.get(2));
    let closing = match answer {
        Answer::Option(opt) if !options.iter().any(|offered| offered == opt) => {
            return Ok(Answered::NotAnOption);
        }
        Answer::Rest if row.get(4) => return Ok(Answered::Judgement),
        Answer::Rest if recommend.is_empty() => return Ok(Answered::NoRecommendation),
        Answer::Option(words) | Answer::Text(words) => words,
        Answer::Rest => recommend,
    };
    let rest = matches!(answer, Answer::Rest);
    let mut ended = Vec::new();
    // The same question asked again since has its own open card, which is the one to answer.
    if defaulted && !exec_hit(tx, UNDEFAULT, &[&todo.0]).await? {
        return Ok(Answered::NotOpen);
    }
    person_close(tx, todo, closing, rest, &mut ended).await?;
    // On a goal the decision rows record the correction (crate::goals::todo_close); elsewhere the to-do does.
    if defaulted && closing != recommend {
        let note = format!("corrects the default: {recommend}");
        exec(tx, CORRECTED, &[&todo.0, &note]).await?;
    }
    if let (true, Some(goal)) = (rest, row.get::<_, Option<Uuid>>(3)) {
        for other in tx.query(RECOMMENDED, &[&goal, &todo.0]).await? {
            person_close(tx, TodoId(other.get(0)), other.get(1), rest, &mut ended).await?;
        }
    }
    Ok(Answered::Ended(ended))
}

async fn person_close(
    tx: &Transaction<'_>,
    todo: TodoId,
    answer: &str,
    rest: bool,
    ended: &mut Vec<TodoId>,
) -> Result<(), StoreError> {
    let group = tx.query(GROUP, &[&todo.0, &rest]).await?;
    for closing in std::iter::once(todo).chain(group.iter().map(|r| TodoId(r.get(0)))) {
        if todo_close(tx, closing, Some(answer), EndedBy::Person, None).await? {
            ended.push(closing);
        }
    }
    Ok(())
}
