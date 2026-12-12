//! routine_set: sets or updates a scheduled routine in this conversation.

use std::time::SystemTime;

use serde_json::json;

use super::{Ctx, Needs, Step, Tools, arg_str, err};
use crate::scheduler::{self, RoutineChange};

pub fn register(tools: &mut Tools, needs: &Needs) {
    tools.add(
        "routine_set",
        "Create or change a routine that runs a prompt in this conversation at the times the cron field names. Use it when the person asks for a routine (\"every morning\", \"each Friday at 5\"). A new routine needs cron, zone and prompt; to change one, give its name and only the fields that change. state 'off' pauses it and 'on' resumes it from the next slot.",
        obj!({
            "name": {"type": "string", "description": "Short name of the routine, e.g. 'morning-news'; the same name changes the same routine"},
            "cron": {"type": "string", "description": "Five fields: minute hour day-of-month month day-of-week, e.g. '0 8 * * *' for 08:00 every day"},
            "zone": {"type": "string", "description": "IANA time zone of the person's wall clock, e.g. 'Asia/Seoul'"},
            "prompt": {"type": "string", "description": "What to do at each run, written as the instruction the run will read"},
            "state": {"type": "string", "enum": ["on", "off"], "description": "'off' pauses the routine, 'on' resumes it; a new routine starts on"}
        }, "name"),
        Step::Other,
        None,
        |args| arg_str(args, "name").to_owned(),
        Ctx::new(needs),
        |ctx, args, _| async move {
            let name = args["name"].as_str().ok_or_else(|| err("routine_set needs a name"))?;
            let change = RoutineChange {
                cron: args["cron"].as_str(), zone: args["zone"].as_str(),
                prompt: args["prompt"].as_str(), on: args["state"].as_str().map(|s| s == "on"),
            };
            let now = SystemTime::now().into();
            match ctx.store.scoped(&ctx.agent, async |tx| scheduler::routine_set(tx, &ctx.agent, ctx.conv, name, change, now).await).await {
                Ok(Ok(_)) => Ok(json!({"set": name})),
                Ok(Err(e)) => Err(err(e.to_string())),
                Err(e) => Err(err(e.to_string())),
            }
        },
    );
}
