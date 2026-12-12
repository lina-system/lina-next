//! todo_open: opens or updates a to-do on the person, with optional card streaming or deferred hold.

use std::time::SystemTime;

use chrono::NaiveDate;
use serde::Deserialize;
use serde_json::{Value, json};
use uuid::Uuid;

use super::{
    Ctx, Needs, Step, ToolErr, Tools, arg_str, err, goal_chat, goal_task, parse_args, refuse,
    refuse_unserved, store_err,
};
use crate::goals::drive;
use crate::goals::session;
use crate::goals::{self, AskedIn, GoalId, NewTodo, OpenedBy, Same, TodoId};
use crate::store::{AgentId, Transaction};
use crate::talk::point::{self, Pointer, PointerKind};
use crate::talk::{self, Kind};

const BUDGET: usize = 1_000;
const MAY_HOLD: &str = "SELECT ($2::text::date IS NULL OR $2::text::date > (now() AT TIME ZONE $3)::date)
    AND NOT EXISTS (SELECT FROM talk.messages WHERE turn_id = $1 AND role = 'user' AND speaker = 'owner')
    AND NOT EXISTS (SELECT FROM talk.messages
        WHERE agent_id = $4 AND native ->> 'told' = $1::text AND role = 'user' AND speaker = 'owner')";
/// The result of a decision the person already answered (lina#766).
const ANSWERED_BEFORE: &str =
    "The person already answered this decision, and no to-do was opened: go on with their answer.";
const KEPT_ASK: &str =
    "SELECT coalesce(recommend, ''), judgement, what FROM goals.todos WHERE todo_id = $1";
const KEPT: &str = "SELECT state FROM goals.goals WHERE goal_id = $1 AND agent = $2";

#[derive(Deserialize)]
struct Arguments {
    what: String,
    #[serde(default)]
    why: String,
    recommend: Option<String>,
    #[serde(default)]
    options: Vec<String>,
    due: Option<String>,
    #[serde(default)]
    material: String,
    task: Option<i32>,
    #[serde(default)]
    judgement: bool,
    same_as: Option<String>,
    #[serde(default)]
    different: bool,
    #[serde(default)]
    own: bool,
    goal: Option<String>,
    assigned_agent: Option<String>,
}

pub fn register(tools: &mut Tools, needs: &Needs) {
    let mut parameters = obj!({
        "what": {"type": "string", "description": "What the person must do or decide, as one short line"},
        "why": {"type": "string", "description": "Why it is needed: what waits on it"},
        "recommend": {"type": "string", "description": "The option the work goes on with when nobody answers; needed whenever options are given"},
        "options": {"type": "array", "items": {"type": "string"}, "description": "The answers you offer, for a decision; leave out for a plain to-do"},
        "due": {"type": "string", "description": "The date it is due, YYYY-MM-DD"},
        "material": {"type": "string", "description": "What the person needs at hand to answer: the facts, links, drafts"},
        "judgement": {"type": "boolean", "description": "True for a decision on the person's ground: money, people outside, anything that cannot be undone, what a thing is"},
        "same_as": {"type": "string", "description": "The id of an open to-do you already keep that is this same decision, when the call told you of it"},
        "different": {"type": "boolean", "description": "True when you already keep an open to-do with these choices and this one is another decision"},
        "assigned_agent": {"type": "string", "description": "The id of the agent that prepares this to-do before the person acts"}
    }, "what");
    let with_person = needs.kind != Kind::Goal;
    let goal_turn = (!with_person).then_some(needs.turn.id);
    let p = &mut parameters["properties"];
    if with_person {
        p["goal"] = json!({"type": "string", "description": "The id of a goal you keep that is not done, when this to-do is that goal's"});
        p["own"] = json!({"type": "boolean", "description": "True when the person asked for this on their list"});
    } else {
        p["task"] = json!({"type": "integer", "description": "The number of the task that waits on it; it does not start until the to-do is done"});
    }
    let ctx = Ctx::new(needs);
    tools.add(
        "todo_open",
        "Put a to-do on the person: a decision, an answer or an action only they can give. It is the only way to ask the person something that outlives this turn. Always give the reason. A decision with options always carries `recommend`, the option the work goes on with when nobody answers: in a goal's session at once, from your conversation after a short wait; the to-do stays open for a later answer. A decision you already keep open with the same choices is not opened again until you say which it is. The same what as a to-do you keep open, or closed with no answer from the person, changes that to-do in place. Tell the person the recommendation as your own, with its reason, or not at all, never as something this tool asked for. A decision a goal of yours needs is asked here, on that goal, as one card the goal session sees, never with clarify; from your conversation, name the goal with `goal`. When the person asked for this on their list, set own true and leave out the reason, the choices, the recommendation and judgement; a due day they said as tomorrow is taken from the day line of the prompt.",
        parameters,
        Step::TodoList,
        Some(BUDGET),
        |args| arg_str(args, "what").to_owned(),
        ctx,
        move |ctx, args, _| async move {
            let arguments = parse_args::<Arguments>("todo_open", args)?;
            let due = checked(&arguments, with_person)?;
            let hold = match goal_turn {
                Some(id) if arguments.judgement => Some((id, drive::person_zone(&ctx.store).await.map_err(store_err)?)),
                _ => None,
            };
            let mut res = ctx.tx(async |tx| open(tx, &ctx, &arguments, due, hold.as_ref()).await).await;
            if let Some(Value::String(card)) = res.as_object_mut().and_then(|m| m.remove("card")) {
                let id = res["todo"].as_str().unwrap_or_default().to_owned();
                talk::pointed(&ctx.frames, card, Pointer { kind: PointerKind::Item, id }, "", None);
            }
            Ok(res)
        },
    );
}

fn checked(a: &Arguments, with_person: bool) -> Result<Option<NaiveDate>, Value> {
    ensure!(
        !a.own || with_person,
        "own is taken only in a conversation with the person"
    );
    let req = !a.what.trim().is_empty() && (a.own || !a.why.trim().is_empty());
    ensure!(
        req,
        "a to-do needs what and why: it is recorded only with its reason"
    );
    if a.own {
        let disallowed = a.recommend.as_deref().is_some_and(|t| !t.trim().is_empty())
            || !a.options.is_empty()
            || a.judgement
            || a.same_as.is_some()
            || a.different
            || a.task.is_some()
            || a.goal.is_some();
        ensure!(
            !disallowed,
            "a to-do on the person's list takes no choices, recommendation, judgement or task"
        );
    } else if let Some(rec) = &a.recommend {
        ensure!(
            !rec.trim().is_empty() && (a.options.is_empty() || a.options.contains(rec)),
            "recommend must be one of the options"
        );
    } else {
        ensure!(
            a.options.is_empty(),
            "a decision with options needs recommend, the option the work goes on with when nobody answers"
        );
    }
    let bad = |d: &str| err(format!("due '{d}' is not a date of the form YYYY-MM-DD"));
    a.due
        .as_deref()
        .map(|d| d.parse::<NaiveDate>().map_err(|_| bad(d)))
        .transpose()
}

async fn open(
    tx: &Transaction<'_>,
    ctx: &Ctx,
    args: &Arguments,
    due: Option<NaiveDate>,
    hold: Option<&(Uuid, String)>,
) -> Result<Value, ToolErr> {
    let (agent, conversation) = (&ctx.agent, ctx.conv);
    let chat = goal_chat(tx, agent).await?;
    // Before any write: a refusal commits what the call wrote before it.
    let assigned = match args.assigned_agent.as_deref() {
        Some(id) => {
            let assigned = AgentId::new(id.trim());
            if !goals::agent_served(tx, &assigned).await? {
                return refuse_unserved(tx, &assigned).await;
            }
            Some(assigned)
        }
        None => None,
    };
    let mut new = NewTodo {
        goal: None,
        task: None,
        what: &args.what,
        why: &args.why,
        recommend: "",
        material: &args.material,
        once_key: None,
        options: &[],
        due,
        judgement: false,
        held: false,
        opened_by: OpenedBy::Person,
    };
    if args.own {
        let todo = goals::todo_open(tx, agent, new)
            .await?
            .expect("a to-do with no once key always opens");
        if let Some(assigned) = &assigned {
            goals::todo_assign(tx, todo, assigned).await?;
        }
        return card_res(tx, chat, conversation, todo, None).await;
    }
    let conv_goal = session::of_conversation(tx, conversation).await?;
    let goal = match (&conv_goal, args.goal.as_deref()) {
        (Some(g), _) => Some(g.id),
        (None, Some(raw)) => {
            let id = Uuid::parse_str(raw.trim()).map_err(|_| err("goal is not a goal id"))?;
            let row = tx
                .query_opt(KEPT, &[&id, &agent.as_str()])
                .await?
                .ok_or_else(|| err("no goal of yours has that id"))?;
            ensure!(row.get::<_, String>(0) != "done", "that goal is done");
            Some(GoalId(id))
        }
        (None, None) => None,
    };
    let task = match (&conv_goal, args.task) {
        (Some(g), Some(n)) => Some(goal_task(tx, g.id, n).await?),
        _ => None,
    };
    // A judgement waits only while the goal has other work once this to-do parks its task.
    let held = match (goal, hold) {
        (Some(g), Some((turn_id, zone))) => {
            let due_s = due.map(|d| d.to_string());
            let row = tx
                .query_one(MAY_HOLD, &[turn_id, &due_s, zone, &agent.as_str()])
                .await?;
            row.get::<_, bool>(0) && goals::goal_busy(tx, g, task).await?
        }
        _ => false,
    };
    // A decision the person already answered is not asked again (lina#766); a judgement always is, and so is one the
    // agent marks as another decision (`different`). Outside goals that is a decision of this conversation only.
    let asked_in = goal.map_or(AskedIn::Conversation(conversation), AskedIn::Goal);
    if args.same_as.is_none()
        && !args.different
        && !args.judgement
        && let Some((todo, answer)) =
            goals::todo_answered_before(tx, agent, asked_in, &args.what, &args.options).await?
    {
        return Ok(json!({"todo": todo.0, "answered": answer, "note": ANSWERED_BEFORE}));
    }
    let same_as = args
        .same_as
        .as_deref()
        .map(|s| Uuid::parse_str(s).map_err(|_| err("same_as is not a to-do id")))
        .transpose()?;
    (new.goal, new.task, new.recommend) =
        (goal, task, args.recommend.as_deref().unwrap_or_default());
    (new.options, new.judgement, new.held, new.opened_by) =
        (&args.options, args.judgement, held, OpenedBy::Agent);
    // A to-do asked again keeps its card; it goes ahead like a new one.
    let (todo, again) = match same_as.map(TodoId) {
        Some(same) => match goals::todo_same(tx, agent, same, new).await? {
            Same::Merged(todo) => (todo, true),
            Same::Opened(todo) => (todo, false),
            Same::NotHeld => {
                return refuse("same_as is not an open to-do you keep with these choices");
            }
        },
        None => {
            if !args.different {
                let conflicts = goals::todo_held(tx, agent, &args.options).await?;
                if !conflicts.is_empty() {
                    let list: Vec<Value> = conflicts
                        .iter()
                        .map(|h| {
                            let place = match (&h.goal, h.task) {
                                (None, _) => "your conversation".to_owned(),
                                (Some((g, t)), None) => format!("goal \"{t}\" ({})", g.0),
                                (Some((g, t)), Some(n)) => {
                                    format!("goal \"{t}\" ({}), task {n}", g.0)
                                }
                            };
                            json!({"todo": h.todo.0, "what": h.what, "where": place})
                        })
                        .collect();
                    return Err(json!({"held": list, "error": "No to-do opened: you already keep an open to-do with these choices. Call again with same_as set to its id if it is the same decision, or with different: true if it is not."}).into());
                }
            }
            let asked = match args.different {
                true => None,
                false => goals::todo_ask_again(tx, agent, new).await?,
            };
            match asked {
                Some(todo) => (todo, true),
                None => {
                    let todo = goals::todo_open(tx, agent, new).await?;
                    (todo.expect("a to-do with no once key always opens"), false)
                }
            }
        }
    };
    if let Some(assigned) = &assigned {
        goals::todo_assign(tx, todo, assigned).await?;
    }
    if goal.is_none() {
        goals::todo_asked_in(tx, todo, conversation, !again).await?;
    }
    // Outside the gate a question goes ahead on its recommendation (lina#112): at once in a goal's session, which
    // stays open for the person, and from a conversation when nobody answers before the wait is over.
    // A card asked again keeps its recommendation, judgement and title (crate::goals::todo_same), and goes on with those.
    let (kept, judgement, what): (String, bool, String) = match again {
        true => {
            let row = tx.query_one(KEPT_ASK, &[&todo.0]).await?;
            (row.get(0), row.get(1), row.get(2))
        }
        false => (new.recommend.to_owned(), args.judgement, args.what.clone()),
    };
    let go_on_with = (!kept.is_empty()).then_some(kept.as_str());
    if let Some(recommend) = go_on_with {
        match &conv_goal {
            Some(g) => goals::went_ahead(tx, g.id, todo, &what, recommend, judgement).await?,
            None => goals::todo_wait(tx, todo, SystemTime::now() + goals::question_wait()).await?,
        }
    }
    let mut out = if again {
        card_res(tx, chat, conversation, todo, Some(held)).await?
    } else if held {
        json!({"todo": todo.0, "shown": "at the next set time, or sooner when the goal has no other work"})
    } else {
        card_res(tx, chat, conversation, todo, None).await?
    };
    if let (Some(_), Some(recommend)) = (&conv_goal, go_on_with) {
        out["go_on_with"] = json!(recommend);
    }
    Ok(out)
}

async fn card_res(
    tx: &Transaction<'_>,
    chat: Uuid,
    conv: Uuid,
    todo: TodoId,
    release: Option<bool>,
) -> Result<Value, ToolErr> {
    if let Some(held) = release
        && (held || !goals::todo_release(tx, todo).await?)
    {
        return Ok(json!({"todo": todo.0}));
    }
    // Only a card in the turn's own conversation is the turn's to stream.
    let mut out = json!({"todo": todo.0});
    if let Some(card) = point::card(tx, chat, todo.0)
        .await?
        .filter(|_| chat == conv)
    {
        out["card"] = json!(card);
    }
    Ok(out)
}
