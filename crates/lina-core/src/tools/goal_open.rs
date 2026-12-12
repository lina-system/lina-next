//! goal_open: opens a goal with its own session, card, and opened-message link.

use serde_json::{Value, json};

use super::{Ctx, Needs, Step, Tools, arg_str, err, refuse};
use crate::goals;
use crate::goals::session;
use crate::talk;
use crate::talk::point::{self, Pointer, PointerKind};

const BUDGET: usize = 1_000;

const OPENED: &str = "UPDATE talk.messages SET native = coalesce(native, '{}')
        || jsonb_build_object('opened', coalesce(native -> 'opened', '[]') || to_jsonb($2::text))
    WHERE message_id = (SELECT message_id FROM talk.messages
                        WHERE turn_id = $1 AND role = 'user' AND speaker = 'owner'
                        ORDER BY message_id DESC LIMIT 1)";

const AREAS_SHOWN: usize = 20;

pub(super) fn unknown_area(name: &str, known: &[String]) -> String {
    if known.is_empty() {
        return "there is no area yet; leave area out".to_owned();
    }
    let mut names: Vec<&str> = known.iter().map(String::as_str).collect();
    names.sort_unstable();
    let rest = names.len().saturating_sub(AREAS_SHOWN);
    let shown = &names[..names.len().min(AREAS_SHOWN)];
    let mut line = format!(
        "no area is named '{name}'; the areas are: {}",
        shown.join(", ")
    );
    if rest > 0 {
        line.push_str(&format!(", and {rest} more"));
    }
    line
}

pub fn register(tools: &mut Tools, needs: &Needs) {
    tools.add(
        "goal_open",
        "Open a goal for work the person asks for that takes more than this conversation can do now: several steps, a change to a repository, research, anything that needs workers. The goal gets a session of its own that plans it into tasks, hands them out and checks the results, and its card in this conversation shows where it stands. Do not open a goal for a question you can answer now, nor while a choice the person said is theirs is unanswered: ask it first. Do not open a second goal for work an open goal already holds: point the person's words at it with goal_tell. Purpose is why the person wants it, in their terms, kept apart from the direction you write for its session. One of the person's areas, by its exact name. Leave it out when you do not know one: the goal stays in the inbox.",
        obj!({
            "title": {"type": "string", "description": "A short title of the goal, as the person would name it"},
            "purpose": {"type": "string", "description": "Why the person wants the goal, in their terms, apart from the direction"},
            "direction": {"type": "string", "description": "The working direction for the goal's session: every requirement, preference and limit the person gave"},
            "area": {"type": "string", "description": "One of the person's areas, by its exact name. Leave it out when you do not know one: the goal stays in the inbox."}
        }, "title", "purpose", "direction"),
        Step::Goal,
        Some(BUDGET),
        |args| arg_str(args, "title").to_owned(),
        Ctx::new(needs),
        |ctx, args, _| async move {
            let purpose = arg_str(&args, "purpose").trim();
            ensure!(!purpose.is_empty(), "goal_open needs a purpose: why the person wants it");
            let title = arg_str(&args, "title").trim();
            let direction = args["direction"].as_str().ok_or_else(|| err("goal_open needs a direction: what the person wants"))?;
            ensure!(!title.is_empty(), "goal_open needs a title");
            let area = args["area"].as_str().map(str::trim).filter(|a| !a.is_empty());
            let mut res = ctx.tx(async |tx| {
                let Some(row) = talk::agent(tx, &ctx.agent).await? else { return refuse(session::UNSERVED); };
                if let Some(area) = area {
                    let known = goals::area_repos(tx).await?;
                    ensure!(known.iter().any(|one| one == area), unknown_area(area, &known));
                }
                let id = session::open(tx, &ctx.agent, &row, title, direction, None, Some(purpose), area).await?;
                tx.execute(OPENED, &[&ctx.turn, &id.0.to_string()]).await?;
                let card = point::card(tx, ctx.conv, id.0).await?;
                let next = "The goal's own session plans it now; its card in this conversation shows where it stands.";
                Ok(json!({"goal": id.0, "title": title, "next": next, "card": card}))
            }).await;
            if let Some(Value::String(card)) = res.as_object_mut().and_then(|m| m.remove("card")) {
                let id = res["goal"].as_str().unwrap_or_default().to_owned();
                talk::pointed(&ctx.frames, card, Pointer::to(PointerKind::Item, id), "", None);
            }
            Ok(res)
        },
    );
}
