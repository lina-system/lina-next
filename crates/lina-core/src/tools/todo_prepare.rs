use std::sync::LazyLock;

use regex::Regex;
use serde_json::json;
use uuid::Uuid;

use super::{Ctx, Needs, Step, Tools, arg_str, err, open, refuse};
use crate::goals::run_result::is_result_file;
use crate::goals::{self, Prepared, RunId, TodoId};

const BUDGET: usize = 200;
const NOT_ASSIGNED: &str = "no open to-do assigned to you has that id";
const NOT_YOURS: &str =
    "file is not a file of a proven run of a goal you keep: name it as <run id>/<name>";
const BOOKKEEPING: &str = "a prepared record's line names a task or run by its number, or counts runs or attempts: say what is done in words the person knows";

/// A task or run named by its number, and a count of runs or attempts (lina#60): the plan's own bookkeeping, which the
/// person never saw. Only this line is held to it. A sum, a date, a time, a size and an outside reference stay.
static NAMES_BOOKKEEPING: LazyLock<Regex> = LazyLock::new(|| {
    const N: &str = r"(?:\d+|한|두|세|네|다섯|여섯|일곱|여덟|아홉|열)";
    const TRIED: &str = "(?:실행|시도|재시도)";
    let patterns = [
        r"\d+\s*번\s*(?:작업|실행|태스크)".to_owned(),
        r"(?:작업|실행|태스크)\s*\d+\s*번".to_owned(),
        format!(r"{TRIED}\s*{N}\s*(?:회|번|차례)"),
        format!(r"{N}\s*(?:번째|회차|번|회|차례)\s*{TRIED}"),
        format!(r"{N}\s*(?:번|회|차례)\s*(?:다시\s*)?돌[려리린렸]"),
        r"\b(?:task|run|attempt|retry)\s*#?\s*\d+\b".to_owned(),
        r"\b(?:\d+|one|two|three|four|five|six|seven|eight|nine|ten)\s+(?:attempts?|retries|tries|runs?|reruns?)\b".to_owned(),
        r"\b(?:\d+(?:st|nd|rd|th)|first|second|third|fourth|fifth)\s+(?:attempt|try|retry|run|rerun)\b".to_owned(),
    ];
    Regex::new(&format!("(?i){}", patterns.join("|"))).unwrap()
});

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
            ensure!(!line.is_empty(), "a prepared record needs a line: one sentence for the person");
            ensure!(crate::voice::checks::sole_sentence(line), "a prepared record's line is one line and one sentence");
            ensure!(!NAMES_BOOKKEEPING.is_match(line), BOOKKEEPING);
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
