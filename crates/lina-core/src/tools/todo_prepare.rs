//! todo_prepare: writes the prepared record of an open to-do assigned to this agent (lina#60).

use serde_json::json;
use uuid::Uuid;

use super::{Ctx, Needs, Step, Tools, arg_str, err, open, refuse};
use crate::goals::run_result::is_result_file;
use crate::goals::{self, Prepared, RunId, TodoId};

const BUDGET: usize = 200;
const NOT_ASSIGNED: &str = "no open to-do assigned to you has that id";
const NOT_YOURS: &str =
    "file is not a file of a proven run of a goal you keep: name it as <run id>/<name>";

pub fn register(tools: &mut Tools, needs: &Needs) {
    tools.add(
        "todo_prepare",
        "Write the prepared record of an open to-do assigned to you: one sentence for the person on what you have done so far, the file that holds the result, and what still needs the person. It replaces the earlier record and sends nothing. An act that spends money, reaches people or services outside the person's machines, or cannot be undone is never done for it: name it in `needs`.",
        obj!({
            "todo": {"type": "string", "description": "The to-do's id"},
            "line": {"type": "string", "description": "One sentence, in the person's language, on what you have done so far"},
            "file": {"type": "string", "description": "The file that holds the result, as <run id>/<name>"},
            "needs": {"type": "string", "description": "What still needs the person"}
        }, "todo", "line"),
        Step::TodoList,
        Some(BUDGET),
        |args| arg_str(args, "todo").to_owned(),
        Ctx::new(needs),
        |ctx, args, _| async move {
            let line = arg_str(&args, "line").trim();
            ensure!(!line.is_empty(), "a prepared record needs a line: one sentence for the person on what you have done so far");
            ensure!(crate::voice::checks::sole_sentence(line), "a prepared record's line is one line and one sentence");
            let needs = args["needs"].as_str().map(str::trim).filter(|n| !n.is_empty());
            let file = match args["file"].as_str() {
                Some(reference) => {
                    let (run, name) = open::file_ref(reference.trim()).ok_or_else(|| err(NOT_YOURS))?;
                    ensure!(!is_result_file(name), "file is the run's own result, which the person reads on the run; name a file the run handed in");
                    Some((RunId(run), name))
                }
                None => None,
            };
            let todo = args["todo"].as_str().and_then(|s| Uuid::parse_str(s.trim()).ok());
            Ok(ctx.tx(async |tx| {
                if let Some((run, name)) = file {
                    ensure!(goals::artifact_kept(tx, &ctx.agent, run, name).await?.is_some(), NOT_YOURS);
                }
                let Some(todo) = todo else { return refuse(NOT_ASSIGNED) };
                if !goals::todo_prepare(tx, TodoId(todo), &ctx.agent, Prepared { line, file, needs }).await? {
                    return refuse(NOT_ASSIGNED);
                }
                Ok(json!({"prepared": todo}))
            }).await)
        },
    );
}
