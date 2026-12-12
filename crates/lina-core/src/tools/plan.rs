//! plan: adds/drops tasks, records decisions, and sets the goal's status line in one commit.

use serde::Deserialize;
use serde_json::{Value, json};
use uuid::Uuid;

use super::{
    Ctx, Needs, Step, ToolErr, Tools, conv_goal, decision, err, goal_chat, goal_task, parse_args,
    refuse,
};
use crate::goals::run_skills;
use crate::goals::session;
use crate::goals::{self, Content, Decision, NewTask, Origin, TaskKind};
use crate::permissions::secrets::{self, Secrets as _, SecretsError};
use crate::skills;
use crate::store::{self, AgentId, Transaction};
use crate::talk::attempts;
use crate::talk::{self, Notice, point};

const BUDGET: usize = 4_000;
const ADDED: &str = "SELECT t.n, t.title, g.goal_id
    FROM goals.tasks t LEFT JOIN goals.goals g ON g.task_id = t.task_id
    WHERE t.task_id = ANY($1) ORDER BY t.n";
const PROVEN: &str = "SELECT DISTINCT k FROM public.nodes m,
        jsonb_object_keys(CASE WHEN jsonb_typeof(m.tools) = 'object' THEN m.tools ELSE '{}' END) AS k
    WHERE m.removed_at IS NULL AND m.token_sha256 IS NOT NULL
    ORDER BY k";
const CITED: &str = "SELECT message_id FROM talk.messages
    WHERE agent_id = $1 AND role = 'user' AND speaker = 'owner'
      AND CASE WHEN $2::bigint IS NULL THEN turn_id = $3
          ELSE message_id = $2 AND (conversation_id = $4 OR native #>> '{ref,id}' = $5 OR native -> 'opened' ? $5) END
    ORDER BY message_id DESC LIMIT 1";
/// A task an earlier attempt at this turn's instruction saved under the same title, whatever became of it since: a
/// retry keeps the one it has (lina#827). `$4` holds the numbers already matched in this call.
const KEPT: &str = "SELECT n, title, state FROM goals.tasks
    WHERE goal_id = $1 AND added_turn = ANY($2) AND lower(btrim(title)) = lower(btrim($3)) AND n <> ALL($4)
    ORDER BY n LIMIT 1";
const KEPT_DECISION: &str = "SELECT EXISTS (SELECT FROM goals.decisions WHERE goal_id = $1 AND turn_id = ANY($2) AND sentence = $3)";
const UNCITED: &str = "a decided entry by the person needs the message they said it in: give its id from the digest, or leave message out when it is their message of this turn; a choice they did not say is yours";

#[derive(Deserialize)]
struct Arguments {
    #[serde(default)]
    add: Vec<Add>,
    #[serde(default)]
    drop: Vec<Removal>,
    #[serde(default)]
    decided: Vec<Decided>,
    line: Option<String>,
}

#[derive(Deserialize)]
struct Add {
    title: String,
    purpose: String,
    done_when: String,
    kind: AddKind,
    repo: Option<String>,
    base: Option<String>,
    brief: String,
    tool: Option<String>,
    agent: Option<String>,
    #[serde(default)]
    skills: Vec<String>,
    #[serde(default)]
    after: Vec<i32>,
    #[serde(default)]
    needs: Value,
    #[serde(default)]
    secrets: Vec<secrets::Entry>,
}

#[derive(Deserialize)]
#[serde(rename_all = "lowercase")]
enum AddKind {
    Code,
    Other,
}

#[derive(Deserialize)]
struct Removal {
    task: i32,
    why: String,
}

#[derive(Deserialize)]
struct Decided {
    said: String,
    tier: i16,
    why: Option<String>,
    #[serde(default)]
    by: By,
    message: Option<i64>,
}

#[derive(Clone, Copy, Default, Deserialize, PartialEq)]
#[serde(rename_all = "lowercase")]
enum By {
    #[default]
    Agent,
    Person,
}

pub fn register(tools: &mut Tools, needs: &Needs) {
    let ctx = (
        Ctx::new(needs),
        needs.services.home.clone(),
        needs.role.to_owned(),
        needs.services.secrets.clone(),
    );
    tools.add(
        "plan",
        "Change the goal's plan: add tasks, drop planned ones, record what is decided, and set your one line on where the goal stands. Plan in stages: add what can start now, and plan the next stage when you are woken with nothing pending. A task starts by itself once every task in its `after` is done. Name a task's skills from the [LINA skills] note; a name that is not in that note is refused, and no run is made. A task whose run needs a credential names the vault item in `secrets`, never its value. Give at least one of add, drop, decided or line.",
        obj!({
            "add": {
                "type": "array",
                "description": "New tasks, numbered after the goal's last one in this order",
                "items": obj!({
                    "title": {"type": "string", "description": "A short title of the task"},
                    "purpose": {"type": "string", "description": "What the task is for, in the person's words, apart from the check in done_when"},
                    "done_when": {"type": "string", "description": "What a check can decide the task by, e.g. 'the tests in the pull request pass' or 'RESULT.md names report.md, which lists five vendors'"},
                    "kind": {"type": "string", "enum": ["code", "other"], "description": "'code' for commits on a branch of a repository, checked by its forge; 'other' for anything else, proven by the RESULT.md of its run and the files it names"},
                    "repo": {"type": "string", "description": "The repository of a code task, as the work machine clones it with git: a URL or a path, e.g. 'https://example.com/owner/name.git'. A bare 'owner/name' is not cloneable"},
                    "base": {"type": "string", "description": "The branch a code task starts from; the default branch when left out"},
                    "brief": {"type": "string", "description": "Everything the worker needs, since it reads nothing else: what to do, where, and what to leave"},
                    "skills": {"type": "array", "items": {"type": "string"}, "description": "Folder names from the [LINA skills] note. A name that is not in that note is refused, and no run is made"},
                    "tool": {"type": "string", "description": "The tool that must run it, one a joined machine offers as proven, e.g. 'claude'; left out, the machine that takes it chooses"},
                    "agent": {"type": "string", "description": "The id of another agent that takes this part as a goal of its own; only with kind 'other', and with no tool or after"},
                    "after": {"type": "array", "items": {"type": "integer"}, "description": "The numbers of the tasks that must be done first"},
                    "needs": {
                        "type": "object",
                        "description": "What the machine that runs it must have; left out, any machine. Not on a handed part",
                        "properties": {
                            "os": {"type": "string", "enum": ["linux", "macos"]},
                            "memory": {"type": "integer", "description": "The least memory of the machine, in MiB"},
                            "gpu_memory": {"type": "integer", "description": "The least memory of the one GPU the run holds, in MiB"},
                            "permissions": {"type": "array", "items": {"type": "string", "enum": ["screen_recording", "accessibility"]}},
                            "steady": {"type": "boolean", "description": "true for a run of hours: a machine that does not go away or restart without warning"},
                            "fast_link": {"type": "boolean", "description": "true for work that moves large files"}
                        },
                        "additionalProperties": false
                    },
                    "secrets": {
                        "type": "array",
                        "description": "The vault items the run needs, by name; its tool reads each value from a variable. Not on a part handed to an agent",
                        "items": obj!({
                            "item": {"type": "string", "description": "The item's title in the vault"},
                            "field": {"type": "string", "description": "The field's label in the item, e.g. 'password'"},
                            "env": {"type": "string", "description": "The variable the tool reads the value from, in capital letters, digits and _, e.g. 'SERVICE_TOKEN'"},
                            "file": {"type": "boolean", "description": "Not supported: a run is given values only in variables, so a part that asks for a file does not start"}
                        }, "item", "field", "env")
                    }
                }, "title", "purpose", "done_when", "kind", "brief")
            },
            "drop": {
                "type": "array",
                "description": "Planned tasks to drop; a dropped task never runs, and its run on the way is cancelled",
                "items": obj!({"task": {"type": "integer", "description": "The task's number"}, "why": {"type": "string", "description": "Why it is dropped"}}, "task", "why")
            },
            "decided": {
                "type": "array",
                "description": "What is now decided, one fact each, kept for every later turn as yours or the person's",
                "items": obj!({
                    "said": {"type": "string", "description": "The decision in one sentence"},
                    "tier": {"type": "integer", "enum": [1, 2, 3], "description": "1: yours by itself (wording, small fixes, the how); 2: proxy judgment worth noting and easy to undo, and the core tells the person `said` as a notice; 3: the approval floor (spending money, what reaches other people or public channels, what a backup cannot undo) and what a thing is"},
                    "why": {"type": "string", "description": "What your decision on the approval floor or on what a thing is rests on and what changes if it is wrong, in one or two sentences; the person reads it when the goal ends. Required for those, none otherwise"},
                    "by": {"type": "string", "enum": ["agent", "person"], "description": "agent, the default: your choice. person: the person said it"},
                    "message": {"type": "integer", "description": "With by person, the id of the person's message it was said in, as the digest gives it; left out, their message of this turn"}
                }, "said", "tier")
            },
            "line": {"type": "string", "description": "One sentence on where the goal stands, in the person's terms and language, which the person sees on it; name no tool, machine, path or command"}
        }),
        Step::Goal,
        Some(BUDGET),
        |args| format!("+{} -{}", args["add"].as_array().map_or(0, Vec::len), args["drop"].as_array().map_or(0, Vec::len)),
        ctx,
        |(ctx, home, role, vault), args, _| async move {
            let arguments = parse_args::<Arguments>("plan", args)?;
            let mut add = tasks(&arguments.add)?;
            let has_op = !arguments.add.is_empty() || !arguments.drop.is_empty() || !arguments.decided.is_empty() || arguments.line.is_some();
            ensure!(has_op, "plan needs at least one of add, drop, decided or line");
            let dec_ok = arguments.decided.iter().all(|d| !d.said.trim().is_empty() && (1..=3).contains(&d.tier));
            ensure!(dec_ok, "every decided entry needs said and a tier of 1, 2 or 3");
            let miss_why = arguments.decided.iter().any(|d| d.by == By::Agent && d.tier == 3 && d.why.as_deref().is_none_or(|w| w.trim().is_empty()));
            ensure!(!miss_why, "a decided entry on the approval floor or on what a thing is needs why: what the decision rests on and what changes if it is wrong, in one or two sentences");
            ensure!(arguments.drop.iter().all(|r| !r.why.trim().is_empty()), "every dropped task needs a why");
            let names: Vec<&str> = add.iter().flat_map(|t| t.skills.iter().map(String::as_str)).collect();
            if let Some(name) = skills::missing(&home, &role, &names) {
                return Err(err(format!("the skill {name} is not in the index")));
            }
            if let Ok(folder) = run_skills::Folder::read(&home.join("skills")) {
                for t in add.iter_mut().filter(|t| !t.skills.is_empty()) {
                    if let Ok(g) = folder.gather(&t.skills, |_, txt| skills::role_may_start(txt, &role)) {
                        t.needs = run_skills::join(&t.needs.own, t.tool.as_deref(), &g)
                            .map_err(|r| err(format!("the needs of '{}': {r}", t.title)))?;
                    }
                }
            }
            let mut asked: Vec<&str> = Vec::new();
            for entry in add.iter().flat_map(|t| &t.secrets) {
                if asked.contains(&entry.item.as_str()) { continue; }
                asked.push(&entry.item);
                let v = vault.as_deref().ok_or_else(|| err(SecretsError::Off.to_string()))?;
                v.list(Some(&entry.item)).await.map_err(|e| err(e.to_string()))?;
            }
            Ok(ctx.tx(async |tx| change(tx, &ctx, &arguments, &add).await).await)
        },
    );
}

async fn change(
    tx: &Transaction<'_>,
    ctx: &Ctx,
    args: &Arguments,
    add: &[NewTask],
) -> Result<Value, ToolErr> {
    let goal = conv_goal(tx, ctx.conv).await?;
    let gstate = &goal.state;
    ensure!(
        gstate == "open",
        format!("the goal is {gstate}: resume it with goal_set first")
    );
    let mut dropped = Vec::new();
    for r in &args.drop {
        dropped.push((goal_task(tx, goal.id, r.task).await?, r.why.as_str()));
    }
    // Validate everything before mutating so a refused call commits no partial plan changes.
    let named: Vec<_> = add.iter().filter_map(|t| t.tool.as_deref()).collect();
    if !named.is_empty() {
        let rows = tx.query(PROVEN, &[]).await?;
        let proven: Vec<String> = rows.iter().map(|r| r.get(0)).collect();
        if let Some(tool) = named.into_iter().find(|t| !proven.iter().any(|o| o == t)) {
            let offered = if proven.is_empty() {
                "none".to_owned()
            } else {
                proven.join(", ")
            };
            return refuse(format!(
                "no joined machine offers the tool {tool} as proven; the proven tools: {offered}. Name one of them, or leave tool out"
            ));
        }
    }
    // A turn that retries an instruction an earlier turn already read keeps what that turn saved (lina#827).
    let tried = attempts::earlier(tx, &goal.agent, ctx.turn, ctx.conv).await?;
    let mut kept = Vec::new();
    let mut fresh = Vec::with_capacity(add.len());
    for task in add {
        let matched: Vec<i32> = kept
            .iter()
            .map(|k: &Value| k["n"].as_i64().unwrap_or_default() as i32)
            .collect();
        let row = if tried.is_empty() {
            None
        } else {
            tx.query_opt(KEPT, &[&goal.id.0, &tried, &task.title, &matched])
                .await?
        };
        match row {
            Some(r) => kept.push(json!({"n": r.get::<_, i32>(0), "title": r.get::<_, &str>(1), "state": r.get::<_, &str>(2)})),
            None => fresh.push(task.clone()),
        }
    }
    let add = fresh.as_slice();
    let takers = takers(tx, &goal.agent, add).await?;
    let (conv_s, goal_s) = (ctx.conv.to_string(), goal.id.0.to_string());
    let mut cited = Vec::new();
    for d in &args.decided {
        if d.by == By::Agent {
            cited.push(None);
            continue;
        }
        let agent_s = goal.agent.as_str();
        let row = tx
            .query_opt(CITED, &[&agent_s, &d.message, &ctx.turn, &conv_s, &goal_s])
            .await?;
        cited.push(Some(row.ok_or_else(|| err(UNCITED))?.get::<_, i64>(0)));
    }
    let added = goals::plan_change_in(tx, goal.id, add, &dropped, Some(ctx.turn)).await?;
    for ((task, taker), id) in add.iter().zip(&takers).zip(&added) {
        if let Some((agent, row, chat)) = taker {
            store::scope(tx, agent).await?;
            let (t, b) = (&task.title, &task.brief);
            let linked = session::open(tx, agent, row, t, b, Some(*id), None, None).await?;
            let dec = decision(
                Content::Sentence(&task.done_when),
                Origin::Agent,
                None,
                None,
                None,
            );
            goals::decision_add(tx, linked, dec).await?;
            store::scope(tx, &goal.agent).await?;
            point::card(tx, *chat, linked.0).await?;
        }
    }
    let mut kept_decided = Vec::new();
    for (d, msg) in args.decided.iter().zip(cited) {
        let held = !tried.is_empty()
            && tx
                .query_one(KEPT_DECISION, &[&goal.id.0, &tried, &d.said])
                .await?
                .get::<_, bool>(0);
        if held {
            kept_decided.push(d.said.as_str());
            continue;
        }
        let origin = if msg.is_some() {
            Origin::Person
        } else {
            Origin::Agent
        };
        if msg.is_none() && d.tier == 2 {
            talk::notice_add(tx, &goal.agent, Notice::Word(&d.said), Some(goal.id.0)).await?;
        }
        let why = (msg.is_none() && d.tier == 3)
            .then_some(d.why.as_deref())
            .flatten();
        let dec = decision(Content::Sentence(&d.said), origin, Some(d.tier), msg, why);
        goals::decision_add(
            tx,
            goal.id,
            Decision {
                turn: Some(ctx.turn),
                ..dec
            },
        )
        .await?;
    }
    if let Some(line) = &args.line {
        goals::line_set(tx, goal.id.0, line).await?;
    }
    let ids: Vec<Uuid> = added.iter().map(|t| t.0).collect();
    let rows = tx.query(ADDED, &[&ids]).await?;
    let mut tasks = Vec::with_capacity(rows.len());
    for r in rows {
        let mut t = json!({"n": r.get::<_, i32>(0), "title": r.get::<_, &str>(1)});
        if let Some(linked) = r.get::<_, Option<Uuid>>(2) {
            t["goal"] = json!(linked);
        }
        tasks.push(t);
    }
    let mut out = json!({"tasks": tasks});
    if !kept.is_empty() || !kept_decided.is_empty() {
        out["kept"] = json!({
            "why": "an earlier attempt at this instruction saved these; they were not added again",
            "tasks": kept,
            "decided": kept_decided,
        });
    }
    Ok(out)
}

async fn takers(
    tx: &Transaction<'_>,
    own: &AgentId,
    add: &[NewTask],
) -> Result<Vec<Option<(AgentId, tokio_postgres::Row, Uuid)>>, ToolErr> {
    let mut takers = Vec::new();
    for task in add {
        let TaskKind::Other { doer: Some(agent) } = &task.kind else {
            takers.push(None);
            continue;
        };
        ensure!(
            agent != own,
            "you cannot hand a part to yourself: plan it with no agent"
        );
        store::scope(tx, agent).await?;
        let row = talk::agent(tx, agent).await?;
        store::scope(tx, own).await?;
        let Some(row) = row else {
            let all = goals::agents(tx).await?;
            let list = all
                .into_iter()
                .filter_map(|a| a.model.map(|_| a.id))
                .collect::<Vec<_>>()
                .join(", ");
            return refuse(format!(
                "the core serves no agent '{}'; it serves: {list}",
                agent.as_str()
            ));
        };
        takers.push(Some((agent.clone(), row, goal_chat(tx, own).await?)));
    }
    Ok(takers)
}

fn tasks(add: &[Add]) -> Result<Vec<NewTask>, Value> {
    let ok_b = |b: u8| b.is_ascii_uppercase() || b.is_ascii_digit() || b == b'_';
    let bad_env = |e: &secrets::Entry| e.env.is_empty() || !e.env.bytes().all(ok_b);
    add.iter().map(|task| {
        let has_req = !task.title.trim().is_empty() && !task.purpose.trim().is_empty() && !task.done_when.trim().is_empty();
        ensure!(has_req, "every task needs a title, a purpose and a done_when");
        ensure!(task.tool.as_deref() != Some("subagent"), format!("the task '{}' names the tool subagent, which no longer exists: for a short look-up, call the task tool in this goal session; for longer work, plan a run on a machine, leaving tool out or naming one of the proven tools", task.title));
        let bad_n = |m: String| err(format!("the needs of '{}': {m}", task.title));
        let needs = match &task.needs {
            Value::Null => goals::Needs::default(),
            n => serde_json::from_value(n.clone()).map_err(|e| bad_n(e.to_string()))?,
        };
        if task.agent.is_some() {
            ensure!(!matches!(task.kind, AddKind::Code), format!("only a part of kind other is handed to an agent, and '{}' is code", task.title));
            ensure!(task.tool.is_none() && task.after.is_empty(), "a handed part takes no tool or after; hand a part when it can start: plan it in a later stage");
            ensure!(needs.is_empty(), format!("the part '{}' is handed to an agent and takes no needs", task.title));
        }
        ensure!(task.secrets.is_empty() || task.agent.is_none(), format!("the part '{}' is handed to an agent and takes no secrets", task.title));
        if let Some(e) = task.secrets.iter().find(|e| bad_env(e)) {
            return Err(err(format!("a secret's env is a variable name of capital letters, digits and _, and '{}' is not", e.env)));
        }
        let kind = match (&task.kind, &task.repo) {
            (AddKind::Code, Some(repo)) => TaskKind::Code { repo: repo.clone(), base: task.base.clone() },
            (AddKind::Code, None) => return Err(err(format!("the code task '{}' needs a repo", task.title))),
            (AddKind::Other, _) => TaskKind::Other { doer: task.agent.as_deref().map(AgentId::new) },
        };
        let needs = goals::TaskNeeds::planned(needs, task.tool.as_deref()).map_err(bad_n)?;
        Ok(NewTask {
            title: task.title.clone(), purpose: task.purpose.clone(), done_when: task.done_when.clone(),
            kind, brief: task.brief.clone(), skills: task.skills.clone(), tool: task.tool.clone(),
            after: task.after.clone(), needs, secrets: task.secrets.clone(),
        })
    }).collect()
}
