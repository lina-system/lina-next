//! report: a markdown report document with a pointing message in the chat.

use serde_json::json;

use super::{Ctx, Needs, Step, Tools, arg_str, err, one_line};
use crate::goals::session;
use crate::store;
use crate::talk;
use crate::talk::point::{self, NewReport, Pointer, PointerKind};

const TITLE_MAX: usize = 200;
const SUMMARY_MAX: usize = 280;
const BUDGET: usize = 200;

pub fn register(tools: &mut Tools, needs: &Needs) {
    tools.add(
        "report",
        "Write a long report as a document the person opens from the chat. Use it when you have more to tell than about three short chat messages: a long result, findings, a plan, a review. The full text (markdown: headings, tables, lists, links) goes into body. The chat shows the report's title and summary and your line on what the person must do with it, so never paste the report's text into the chat.",
        obj!({
            "title": {"type": "string", "description": "The report's title."},
            "summary": {"type": "string", "description": "One line, at most 280 characters, that says what the report tells."},
            "body": {"type": "string", "description": "The whole report, in markdown."},
            "line": {"type": "string", "description": "One sentence that tells the person what they must do with the report."}
        }, "title", "summary", "body", "line"),
        Step::Report,
        Some(BUDGET),
        |args| one_line(arg_str(args, "title")),
        Ctx::new(needs),
        |ctx, args, call| async move {
            let (title, summary) = (one_line(arg_str(&args, "title")), one_line(arg_str(&args, "summary")));
            let (body, line) = (arg_str(&args, "body").trim(), arg_str(&args, "line").trim());
            ensure!(!title.is_empty(), "a report needs a title");
            ensure!(!summary.is_empty(), "a report needs a one-line summary: the line the chat shows");
            ensure!(title.chars().count() <= TITLE_MAX, "the title is longer than 200 characters");
            ensure!(summary.chars().count() <= SUMMARY_MAX, "the summary is longer than 280 characters: it is one line in a chat");
            ensure!(!body.is_empty(), "a report needs a body (markdown)");
            ensure!(!line.is_empty(), "a report needs a line: what the person must do with it");
            let saved = match ctx.store.scoped(&ctx.agent, async |tx| {
                let item = session::of_conversation(tx, ctx.conv).await?.map(|g| g.id.0);
                point::report_save(tx, ctx.conv, &NewReport { title: &title, summary: &summary, body, line, item }).await
            }).await {
                Ok(saved) => saved,
                Err(error) => { store::report(&error); return Err(err(store::STORE_FAILED)); }
            };
            talk::pointed(&ctx.frames, saved.message, Pointer::to(PointerKind::Report, saved.report.clone()), line, Some(call));
            Ok(json!({"report_id": saved.report}))
        },
    );
}
