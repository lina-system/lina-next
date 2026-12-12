//! goal_set: stops, resumes, ends, renames, or re-assigns the area of the conversation's goal.

use serde::Deserialize;
use serde_json::{Value, json};
use uuid::Uuid;

use super::goal_open::unknown_area;
use super::{Ctx, Needs, Step, ToolErr, Tools, conv_goal, parse_args, refuse};
use crate::goals;
use crate::goals::session::{self, Goal};
use crate::permissions::ask::todo::{CHANGE, KEEP};
use crate::store::Transaction;
use crate::talk::point;

const BUDGET: usize = 4_000;
const NOW: &str = "SELECT area FROM goals.goals WHERE goal_id = $1";
const GROUND: &str = "SELECT decision_id, sentence, coalesce(why, '') FROM goals.decisions
    WHERE goal_id = $1 AND origin = 'agent' AND tier = 3 AND sentence IS NOT NULL
    ORDER BY decision_id";
const LEFT: &str = "SELECT n, 0, 'task ' || n || ' (' || title || ') is still planned'
    FROM goals.tasks WHERE goal_id = $1 AND state = 'planned'
    UNION ALL
    SELECT t.n, r.attempt, 'run ' || r.attempt || ' of task ' || t.n || ' (' || t.title || ') is ' || r.state
        || ' and has no verdict'
    FROM goals.runs r JOIN goals.tasks t USING (task_id)
    WHERE t.goal_id = $1 AND r.state NOT IN ('proven', 'accepted', 'rejected', 'cancelled')
    ORDER BY 1, 2";
const VERIFIED_RUN_IN_GOAL_TREE: &str = "WITH RECURSIVE completed(task_id) AS (
        SELECT task_id FROM goals.tasks WHERE goal_id = $1 AND state = 'done'
        UNION ALL
        SELECT t.task_id FROM completed c JOIN goals.goals g ON g.task_id = c.task_id
        JOIN goals.tasks t ON t.goal_id = g.goal_id WHERE g.state = 'done' AND t.state = 'done')
    SELECT FROM completed JOIN goals.runs USING (task_id) WHERE state IN ('proven', 'accepted') LIMIT 1";

#[derive(Deserialize)]
struct Arguments {
    #[serde(default)]
    state: Option<State>,
    title: Option<String>,
    area: Option<String>,
    why: Option<String>,
    line: Option<String>,
    #[serde(default)]
    worked: Vec<String>,
    #[serde(default)]
    failed: Vec<String>,
}

#[derive(Deserialize)]
#[serde(rename_all = "lowercase")]
enum State {
    Stopped,
    Open,
    Done,
}

fn state_refusal<T>(goal: &Goal) -> Result<T, ToolErr> {
    refuse(format!("the goal is {}", goal.state))
}

pub fn register(tools: &mut Tools, needs: &Needs) {
    tools.add(
        "goal_set",
        "Stop, resume or end the goal, or give it a new title. stopped holds it with the reason and cancels its runs on the way, open resumes a stopped goal, done requires at least one proven or accepted run, every task done or dropped and every run decided. title is the goal's new title, and the earlier title stays. One of the person's areas, by its exact name. Leave it out when you do not know one: the goal stays in the inbox. It sets or changes this open goal's area. Before done, write your finish report to the person yourself; done takes your one line on what now stands, and what worked and what failed in how the goal went.",
        obj!({
            "state": {"type": "string", "enum": ["stopped", "open", "done"], "description": "The goal's new state"},
            "title": {"type": "string", "description": "The goal's new title. The earlier title stays."},
            "area": {"type": "string", "description": "One of the person's areas, by its exact name. Leave it out when you do not know one: the goal stays in the inbox. It sets or changes this open goal's area."},
            "why": {"type": "string", "description": "For stopped: why the goal stops"},
            "line": {"type": "string", "description": "For done: one sentence for the person on what now stands"},
            "worked": {"type": "array", "items": {"type": "string"}, "description": "For done: what worked in how the goal went, one line each"},
            "failed": {"type": "array", "items": {"type": "string"}, "description": "For done: what failed or cost a redo, one line each"}
        }, []),
        Step::Goal,
        Some(BUDGET),
        |args| args["state"].as_str().or_else(|| args["title"].as_str()).or_else(|| args["area"].as_str()).unwrap_or_default().to_owned(),
        Ctx::new(needs),
        |ctx, args, _| async move {
            let mut arguments = parse_args::<Arguments>("goal_set", args)?;
            for (slot, label) in [(&mut arguments.title, "a title"), (&mut arguments.area, "an area")] {
                if let Some(val) = slot {
                    let trimmed = val.trim();
                    ensure!(!trimmed.is_empty(), format!("goal_set needs {label}"));
                    *val = trimmed.to_owned();
                }
            }
            ensure!(arguments.state.is_some() || arguments.title.is_some() || arguments.area.is_some(), "goal_set needs a state, a title, or an area");
            let nonblank = |t: &Option<String>| t.as_deref().is_some_and(|s| !s.trim().is_empty());
            match arguments.state {
                Some(State::Stopped) => ensure!(nonblank(&arguments.why), "stopping the goal needs a why"),
                Some(State::Done) => ensure!(nonblank(&arguments.line), "ending the goal needs a line: one sentence for the person on what now stands"),
                _ => {}
            }
            Ok(ctx.tx(async |tx| set(tx, ctx.conv, &arguments).await).await)
        },
    );
}

async fn check_end(tx: &Transaction<'_>, goal: &Goal) -> Result<(), ToolErr> {
    if goal.state != "open" {
        return state_refusal(goal);
    }
    let rows = tx.query(LEFT, &[&goal.id.0]).await?;
    let left: Vec<String> = rows.iter().map(|r| r.get(2)).collect();
    let msg = format!(
        "The goal is not done yet: {}. Verify each run that waits for a verdict, and finish or drop each planned task first.",
        left.join("; ")
    );
    ensure!(left.is_empty(), msg);
    ensure!(
        tx.query_opt(VERIFIED_RUN_IN_GOAL_TREE, &[&goal.id.0])
            .await?
            .is_some(),
        "The goal has no proven or accepted run. Complete and verify at least one task first."
    );
    Ok(())
}

async fn set(tx: &Transaction<'_>, conv: Uuid, args: &Arguments) -> Result<Value, ToolErr> {
    let goal = conv_goal(tx, conv).await?;
    // Validate area and state transitions before any write so a partial title update does not stick on refusal.
    let area_changed = match args.area.as_deref() {
        Some(area) => {
            let known = goals::area_repos(tx).await?;
            ensure!(known.iter().any(|o| o == area), unknown_area(area, &known));
            let cur: Option<String> = tx.query_one(NOW, &[&goal.id.0]).await?.get(0);
            cur.as_deref() != Some(area)
        }
        None => false,
    };
    if area_changed && goal.state != "open" {
        return state_refusal(&goal);
    }
    match &args.state {
        Some(State::Stopped) if goal.state != "open" => return state_refusal(&goal),
        Some(State::Open) if goal.state != "stopped" => return state_refusal(&goal),
        Some(State::Done) => check_end(tx, &goal).await?,
        _ => {}
    }
    let mut answer = json!({});
    if let Some(area) = args.area.as_deref() {
        if area_changed && !goals::goal_area(tx, goal.id, area).await? {
            return state_refusal(&goal);
        }
        answer["area"] = json!(area);
    }
    match &args.state {
        Some(State::Stopped) => {
            let why = args.why.as_deref().unwrap_or_default().trim();
            if !goals::goal_stop(tx, goal.id, why).await? {
                return state_refusal(&goal);
            }
            answer["goal"] = json!("stopped");
        }
        Some(State::Open) => {
            if !goals::goal_resume(tx, goal.id).await? {
                return state_refusal(&goal);
            }
            answer["goal"] = json!("open");
        }
        Some(State::Done) => {
            check_end(tx, &goal).await?;
            let line = session::one_line(args.line.as_deref().unwrap_or_default());
            let (w, f) = (&args.worked, &args.failed);
            if !goals::goal_done(tx, goal.id, Some(&line), w, f).await? {
                check_end(tx, &goal).await?;
                return state_refusal(&goal);
            }
            let chat = session::chat(tx, &goal.agent).await?;
            let options = [KEEP.to_owned(), CHANGE.to_owned()];
            for row in tx.query(GROUND, &[&goal.id.0]).await? {
                let (id, what, why): (i64, String, String) = (row.get(0), row.get(1), row.get(2));
                let once = format!("decision:{id}");
                let new = goals::NewTodo {
                    goal: Some(goal.id),
                    task: None,
                    what: &what,
                    why: &why,
                    recommend: KEEP,
                    material: "",
                    once_key: Some(&once),
                    options: &options,
                    due: None,
                    judgement: true,
                    held: false,
                    opened_by: goals::OpenedBy::Agent,
                };
                if let Some(todo) = goals::todo_open(tx, &goal.agent, new).await?
                    && let Some(c) = chat
                {
                    point::card(tx, c, todo.0).await?;
                }
            }
            answer["goal"] = json!("done");
        }
        None => {}
    }
    if let Some(title) = args.title.as_deref() {
        goals::goal_rename(tx, goal.id, title).await?;
        answer["title"] = json!(title);
    }
    Ok(answer)
}
