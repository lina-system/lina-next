//! view: an agent's views of the Desk (lina#26). One tool, offered in an ordinary conversation and never in a goal
//! session, and a guide the agent reads when it needs it, so a turn pays for one short description.

use std::sync::Arc;

use serde_json::{Value, json};
use uuid::Uuid;

use super::{Ctx, Needs, Step, Tools, arg_str, err, one_line};
use crate::forge::{Author, Git, INBOX};
use crate::goals::{self, GoalId};
use crate::store::{self, StoreError};
use crate::talk;
use crate::talk::point;
use crate::views::access::DeskAccess;
use crate::views::{self, Actor, Edit, Place, Refused, Write};

const GUIDE: &str = include_str!("view_guide.md");
const LINE_MAX: usize = 280;

#[derive(Clone)]
struct Desk {
    ctx: Ctx,
    forge: Option<Arc<Git>>,
}

pub fn register(tools: &mut Tools, needs: &Needs) {
    tools.add(
        "view",
        "Make and keep a view: a small tool for the person, kept in the Desk and opened from the chat, built from a fixed toolkit (a list to fill in, a choice among files, a preview, notes, a status filter). The person and you then read and change the same records. `do: \"guide\"` answers how a definition is written, with an example: read it before your first `make` or `revise`.",
        obj!({
            "do": {"type": "string", "enum": ["guide", "make", "open", "revise", "edit", "reuse", "remove"]},
            "id": {"type": "string", "description": "The view's id, for every `do` but guide and make."},
            "definition": {"type": "object", "description": "make, revise: the whole definition."},
            "base": {"type": "string", "description": "revise, remove: the `version` of the definition you read. edit: the `version` of the source you read."},
            "source": {"type": "string", "description": "edit: the records source to change."},
            "change": {"type": "object", "description": "edit: one of {\"add\": {\"values\": {}}}, {\"set\": {\"record\": \"<id>\", \"values\": {}}}, {\"remove\": {\"record\": \"<id>\"}}."},
            "goal": {"type": "string", "description": "make, reuse: the id of a goal you keep, to put the view in its folder. Leave it out for a view of no goal."},
            "line": {"type": "string", "description": "make, reuse: one sentence that tells the person what the view is for. It goes in the chat with a card that opens the view."}
        }, "do"),
        Step::Other,
        None,
        shown,
        Desk { ctx: Ctx::new(needs), forge: needs.services.forge.clone() },
        |desk, args, call| async move { run(&desk, &args, &call).await },
    );
    tools.step_by("view", step);
}

/// What one call does, for the person who watches the conversation.
fn step(args: &Value) -> Step {
    match arg_str(args, "do") {
        "make" | "reuse" => Step::MakingAView,
        "open" => Step::OpeningAView,
        "revise" | "edit" => Step::ChangingAView,
        "remove" => Step::RemovingAView,
        _ => Step::Other,
    }
}

/// The words beside the step. Only what the agent itself wrote for the person: the title of a definition it sends, or
/// its sentence for a view made from another. Never an id or a place in the Desk, and no title is looked up, so a
/// call cannot show the title of a view its agent may not open.
fn shown(args: &Value) -> String {
    let title = args["definition"]["title"].as_str();
    one_line(title.unwrap_or_else(|| arg_str(args, "line")))
}

fn stored(error: StoreError) -> Value {
    store::report(&error);
    err(store::STORE_FAILED)
}

/// What the agent reads of a refusal. A forge's own words stay on standard error: they can name an address with its
/// sign-in.
fn refused(refusal: Refused) -> Value {
    match refusal {
        Refused::Conflict(c) => json!({
            "error": format!("conflict: {} changed since you read it, and nothing was written", c.source),
            "source": c.source,
            "current": {"version": c.version, "records": c.records},
        }),
        Refused::Stale { version } => json!({
            "error": "the definition changed since you read it, and nothing was written: open the view and revise from what it is now",
            "version": version,
        }),
        Refused::NotAllowed { of: Some(source) } => {
            err(format!("you are not allowed to do this with {source}"))
        }
        Refused::NotAllowed { of: None } => {
            err("only the agent a view belongs to revises or removes it")
        }
        Refused::SourceMissing(source) => err(format!(
            "the file of {source} is gone: revise the definition and name the file to bind"
        )),
        Refused::Forge(error) => {
            eprintln!("lina-core: the view tool: {error}");
            err("the forge that holds the Desk cannot be reached")
        }
        told @ (Refused::Unsupported(_) | Refused::Invalid(_) | Refused::UnknownView) => {
            err(told.to_string())
        }
    }
}

/// Where a new view goes: the folder of a goal the agent keeps, in that goal's repository, or the inbox.
async fn place(desk: &Desk, goal: &str) -> Result<(String, Option<Uuid>), Value> {
    if goal.is_empty() {
        return Ok((INBOX.to_owned(), None));
    }
    let unknown = || err("goal is the id of a goal you keep");
    let id = Uuid::parse_str(goal).map_err(|_| unknown())?;
    let agent = desk.ctx.agent.as_str();
    let area = desk
        .ctx
        .store
        .shared(async |tx| goals::goal_area_kept(tx, GoalId(id), agent).await)
        .await
        .map_err(stored)?
        .ok_or_else(unknown)?;
    Ok((area.unwrap_or_else(|| INBOX.to_owned()), Some(id)))
}

async fn run(desk: &Desk, args: &Value, call: &str) -> Result<Value, Value> {
    let action = arg_str(args, "do");
    if action == "guide" {
        return Ok(json!({"guide": GUIDE}));
    }
    let Some(forge) = desk.forge.as_deref() else {
        return Err(err("this core keeps no Desk, so there are no views"));
    };
    let (store, agent) = (&desk.ctx.store, desk.ctx.agent.as_str());
    let access = DeskAccess { store, forge };
    let mut repos = vec![INBOX.to_owned()];
    repos.extend(
        store
            .shared(async |tx| goals::area_repos(tx).await)
            .await
            .map_err(stored)?,
    );
    let repos: Vec<&str> = repos.iter().map(String::as_str).collect();
    let (actor, id, base) = (
        Actor::Agent(agent),
        arg_str(args, "id"),
        arg_str(args, "base"),
    );
    let line = one_line(arg_str(args, "line"));
    if matches!(action, "make" | "reuse") {
        ensure!(
            !line.is_empty(),
            "a new view needs a line: what it is for, in one sentence"
        );
        ensure!(
            line.chars().count() <= LINE_MAX,
            "the line is longer than 280 characters"
        );
    }
    let made = match action {
        "make" | "reuse" => {
            let (repo, goal) = place(desk, arg_str(args, "goal")).await?;
            let place = Place { repo: &repo, goal };
            if action == "make" {
                views::make(forge, &access, agent, &place, &args["definition"]).await
            } else {
                views::reuse(forge, &access, agent, &repos, id, &place).await
            }
            .map_err(refused)?
        }
        "open" => {
            let opened = views::open(forge, &access, actor, &repos, id).await;
            return opened.map(|seen| seen.answer()).map_err(refused);
        }
        "revise" => {
            let revised =
                views::revise(forge, &access, actor, &repos, id, base, &args["definition"]).await;
            return revised.map(|view| view.answer()).map_err(refused);
        }
        "edit" => {
            let edit: Edit = serde_json::from_value(args["change"].clone())
                .map_err(|e| err(format!("change: {e}")))?;
            let by = Author {
                name: agent.to_owned(),
                email: agent.to_owned(),
            };
            // The call's id is the edit's: a call that is run again writes nothing more.
            let write = Write {
                source: arg_str(args, "source"),
                base,
                request: call,
                edit,
            };
            let saved = views::edit(forge, &access, actor, &by, &repos, id, write).await;
            return saved
                .map(|saved| json!({"version": saved.version, "record": saved.record}))
                .map_err(refused);
        }
        "remove" => {
            let removed = views::remove(forge, &access, actor, &repos, id, base).await;
            return removed.map(|()| json!({"removed": id})).map_err(refused);
        }
        _ => {
            return Err(err(
                "do is one of guide, make, open, revise, edit, reuse, remove",
            ));
        }
    };
    let answer = made.answer();
    let (view, title) = (
        arg_str(&answer["definition"], "id"),
        arg_str(&answer["definition"], "title"),
    );
    let (message, pointer) = desk
        .ctx
        .store
        .scoped(&desk.ctx.agent, async |tx| {
            point::view_card(tx, desk.ctx.conv, view, title, &line).await
        })
        .await
        .map_err(stored)?;
    talk::pointed(
        &desk.ctx.frames,
        message,
        pointer,
        &line,
        Some(call.to_owned()),
    );
    Ok(answer)
}
