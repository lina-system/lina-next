//! work_list: lists open to-dos and open/stopped goals from the goals view.

use serde::Deserialize;
use serde_json::{Value, json};
use tokio_postgres::Row;

use super::{Ctx, Needs, Step, ToolErr, Tools, err, parse_args};
use crate::store::{AgentId, Transaction};

const LINES: i64 = 20;
const BUDGET: usize = 16_000;
const LINE: usize = 180;
const RECORD: usize = 180;
const WATCHES: &str = "SELECT EXISTS (SELECT FROM world.person WHERE watch_agent = $1)";

const TODOS: &str = "SELECT i.item_id::text, i.title, w.options,
        CASE WHEN g.goal_id IS NULL THEN 'your conversation'
             ELSE 'goal \"' || g.title || '\" (' || g.goal_id::text || ')'
                  || coalesce(', task ' || t.n::text, '') END,
        to_char(i.due, 'YYYY-MM-DD'), w.opened_by, w.state = 'open', count(*) OVER (),
        w.keeper, w.assigned_agent, w.prepared ->> 'line'
    FROM goals.items i
    JOIN goals.todos w ON w.todo_id = i.item_id
    LEFT JOIN goals.goals g ON g.goal_id = i.goal_id
    LEFT JOIN goals.tasks t ON t.task_id = i.task_id
    WHERE i.kind = 'todo' AND (i.agent = $1 OR (w.assigned_agent = $1 AND w.state = 'open'))
      AND (w.state = 'open'
           OR ($2::int IS NOT NULL AND i.since >= now() - make_interval(days => $2::int)))
    ORDER BY w.state <> 'open',
             CASE WHEN w.state = 'open' THEN extract(epoch FROM i.born)
                  ELSE -extract(epoch FROM i.since) END,
             i.item_id
    LIMIT 20";

const GOALS: &str = "SELECT i.item_id::text, i.title, i.state, i.detail, i.line,
        coalesce(a.name, i.agent), count(*) OVER ()
    FROM goals.items i
    LEFT JOIN world.agent_list a ON a.id = i.agent
    WHERE i.kind = 'goal' AND ($2::bool OR i.agent = $1)
      AND (i.state <> 'done'
           OR ($3::int IS NOT NULL AND i.state = 'done'
               AND i.since >= now() - make_interval(days => $3::int)))
    ORDER BY (i.state = 'done'),
             CASE WHEN i.state = 'done' THEN -extract(epoch FROM i.since)
                  ELSE extract(epoch FROM i.born) END,
             i.item_id
    LIMIT 20";

#[derive(Deserialize)]
struct Arguments {
    #[serde(default)]
    closed_days: Option<i64>,
    #[serde(default)]
    done_days: Option<i64>,
    #[serde(default)]
    every: bool,
}

pub fn register(tools: &mut Tools, needs: &Needs) {
    tools.add(
        "work_list",
        "Call this when you need your open to-dos and the goals that are not done, and this turn's note did not list them.",
        obj!({
            "closed_days": {"type": "integer", "description": "Also list to-dos closed within this many days. Leave it out to list none."},
            "done_days": {"type": "integer", "description": "Also list goals done within this many days. Leave it out to list none."},
            "every": {"type": "boolean", "description": "Ask for every agent's goals. Only the agent that watches all goals can."}
        }),
        Step::Other,
        Some(BUDGET),
        |_| "open to-dos and goals".to_owned(),
        Ctx::new(needs),
        |ctx, args, _| async move {
            let arguments = parse_args::<Arguments>("work_list", args)?;
            let closed_days = days("closed_days", arguments.closed_days)?;
            let done_days = days("done_days", arguments.done_days)?;
            Ok(ctx.tx(async |tx| list(tx, &ctx.agent, closed_days, done_days, arguments.every).await).await)
        },
    );
}

fn days(name: &str, value: Option<i64>) -> Result<Option<i32>, Value> {
    let bad = || err(format!("{name} must be a whole number of days, at least 1"));
    value
        .map(|v| i32::try_from(v).ok().filter(|&d| d >= 1).ok_or_else(bad))
        .transpose()
}

async fn list(
    tx: &Transaction<'_>,
    agent: &AgentId,
    closed_days: Option<i32>,
    done_days: Option<i32>,
    every: bool,
) -> Result<Value, ToolErr> {
    let may = !every
        || tx
            .query_one(WATCHES, &[&agent.as_str()])
            .await?
            .get::<_, bool>(0);
    ensure!(
        may,
        "Only the agent that watches all goals can ask for every agent's goals."
    );
    let todo_rows = tx.query(TODOS, &[&agent.as_str(), &closed_days]).await?;
    let total_todos: i64 = todo_rows.first().map(|r| r.get(7)).unwrap_or(0);
    let todos: Vec<String> = todo_rows.iter().map(|row| todo_line(row, agent)).collect();
    let goal_rows = tx
        .query(GOALS, &[&agent.as_str(), &every, &done_days])
        .await?;
    let total_goals: i64 = goal_rows.first().map(|r| r.get(6)).unwrap_or(0);
    let goals: Vec<String> = goal_rows.iter().map(|r| goal_line(r, every)).collect();
    let mut value = json!({"todos": todos, "goals": goals});
    for (key, total) in [("more_todos", total_todos), ("more_goals", total_goals)] {
        let rest = total - LINES.min(total);
        if rest > 0 {
            value[key] = json!(rest);
        }
    }
    Ok(value)
}

fn todo_line(row: &Row, me: &AgentId) -> String {
    let (id, what, place, by): (String, String, String, String) =
        (row.get(0), row.get(1), row.get(3), row.get(5));
    let (options, due): (Vec<String>, Option<String>) = (row.get(2), row.get(4));
    let mut line = format!("{id} {what}.");
    if !options.is_empty() {
        line.push_str(&format!(" Choices: {}.", options.join(" / ")));
    }
    line.push_str(&format!(" Where: {place}."));
    if let Some(due) = due.as_deref() {
        line.push_str(&format!(" Due: {due}."));
    }
    line.push_str(&format!(" Opened by {by}."));
    let (keeper, assigned, prepared): (String, Option<String>, Option<String>) =
        (row.get(8), row.get(9), row.get(10));
    // The assignment and the prepared line have room of their own: a to-do under a goal fills the line by itself, and
    // cut with it they would be the first to go (lina#60).
    let mut record = String::new();
    if keeper != me.as_str() {
        record.push_str(&format!(" Kept by {keeper}, assigned to you."));
    } else if let Some(assigned) = assigned {
        record.push_str(&format!(" Assigned to {assigned}."));
        if let Some(prepared) = prepared {
            record.push_str(&format!(" Prepared: {prepared}"));
        }
    }
    // Keep the closed suffix intact when truncating so a closed to-do never reads as open.
    let mark = if row.get::<_, bool>(6) {
        ""
    } else {
        " Closed."
    };
    let mut out: String = line
        .chars()
        .take(LINE.saturating_sub(mark.chars().count()))
        .collect();
    out.extend(record.chars().take(RECORD));
    out.push_str(mark);
    out
}

fn goal_line(row: &Row, every: bool) -> String {
    let (id, title, state, line, keeper): (String, String, String, String, String) =
        (row.get(0), row.get(1), row.get(2), row.get(4), row.get(5));
    let detail: Vec<String> = row.get(3);
    let (id_mark, state_mark) = (format!(" (goal {id}"), format!("): {state}"));
    let keeper_mark = if every {
        format!(", kept by {keeper}")
    } else {
        String::new()
    };
    // Keep id and state intact when truncating so a long title cannot hide which goal this is.
    let k_room = LINE.saturating_sub(id_mark.chars().count() + state_mark.chars().count());
    let keeper_mark: String = keeper_mark.chars().take(k_room).collect();
    let identity = format!("{id_mark}{keeper_mark}{state_mark}");
    let mut tail = String::new();
    if !detail.is_empty() {
        tail.push_str(&format!(" - {}", detail.join("; ")));
    }
    if !line.is_empty() {
        tail.push_str(&format!(". {line}"));
    }
    let room = LINE.saturating_sub(identity.chars().count());
    let mut head: String = title.chars().take(room).collect();
    let tail: String = tail.chars().take(room - head.chars().count()).collect();
    head.push_str(&identity);
    head.push_str(&tail);
    head
}
