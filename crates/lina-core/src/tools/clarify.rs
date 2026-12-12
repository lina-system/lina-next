//! clarify: one question to the person, opened as a card (crate::host).

use std::future;

use serde_json::Value;

use super::{Entry, Step, Tools, arg_str, err};
use crate::permissions::ask::{Act, Question};

const MAX_CHOICES: usize = 4;
const MAX_CHOICE_CHARS: usize = 8000;
const PREVIEW_CHARS: usize = 80;

pub fn register(tools: &mut Tools) {
    tools.register(
        "clarify",
        Entry {
            description: format!(
                "Ask the user a question when you need a decision or feedback, one question per call. This opens the question card: when you do ask, ask here and do not write the question or its options in your reply. Give up to {MAX_CHOICES} choices, or omit choices to ask open-ended. Always set `recommend`: one of the choices, or your answer to an open-ended question. When nobody answers, the conversation goes on with it after a short wait or the person's next message. Options go ONLY in `choices`, never enumerated inside the question text. The question is one sentence, the question alone: the recommendation goes only in `recommend`, and it never says which question of how many it is, or that the rest may be answered as recommended (the app shows those), nor what happens without an answer. The user may answer in their own words. The call does not wait: its result is {{asked}}, a note that the card is open, and the answer comes as a new message. Prefer deciding low-stakes questions yourself. A decision a goal of yours needs is asked with todo_open on that goal, never here, since clarify is for a question of this conversation."
            ),
            parameters: obj!({
                "question": {"type": "string", "description": "The question text, options excluded"},
                "choices": {"type": "array", "items": {"type": "string"}, "maxItems": MAX_CHOICES, "description": "The offered answers; omit for a free-form answer"},
                "recommend": {"type": "string", "description": "The answer the work goes on with when nobody answers: one of the choices, or your own answer when there are none"},
                "judgement": {"type": "boolean", "description": "True for a decision on the person's ground: money, people outside, anything that cannot be undone, what a thing is"},
                "act": {"type": "object", "description": "When you ask whether to do one act: the command, or the tool and its target. A yes lets that act run once with no second card", "properties": {"command": {"type": "string"}, "tool": {"type": "string"}, "target": {"type": "string"}}},
                "yes": {"type": "string", "description": "With act: the choice that says yes"}
            }, "question"),
            step: Step::AskingThePerson,
            step_of: None,
            preview: Box::new(|args| arg_str(args, "question").trim().lines().next().unwrap_or_default().chars().take(PREVIEW_CHARS).collect()),
            budget: None,
            ask: Box::new(|args| {
                let (question, choices, recommend, judgement, act) = parse(args).ok()?;
                Some(Question::Clarify { question, choices, recommend, judgement, secret: None, act })
            }),
            body: Box::new(|args, _| {
                let res = match parse(&args) {
                    Ok(_) => err("clarify is answered by the host with its card; this body never runs."),
                    Err(reason) => err(reason),
                };
                Box::pin(future::ready(res))
            }),
        },
    );
}

type Parsed = (String, Vec<String>, Option<String>, bool, Option<Act>);

fn parse(args: &Value) -> Result<Parsed, String> {
    let question = arg_str(args, "question").trim();
    if question.is_empty() {
        return Err("question must be non-empty text.".into());
    }
    if !crate::voice::checks::sole_sentence(question) {
        return Err("question must be one sentence, the question alone. Put the recommendation in `recommend`, and leave out which question of how many it is, answering the rest as recommended, or claiming silence picks an option.".into());
    }
    let choices = if args["choices"].is_null() {
        Vec::new()
    } else {
        let all = args["choices"]
            .as_array()
            .and_then(|a| a.iter().map(Value::as_str).collect::<Option<Vec<_>>>());
        let offered = all.ok_or("choices must be a list of strings.")?;
        let trimmed = offered.iter().map(|c| c.trim()).filter(|c| !c.is_empty());
        let kept: Vec<String> = trimmed.map(str::to_owned).collect();
        if kept.is_empty() && !offered.is_empty() {
            return Err(
                "choices are all blank. Send real labels, or omit choices to ask open-ended."
                    .into(),
            );
        }
        if kept.len() > MAX_CHOICES {
            return Err(format!("choices supports at most {MAX_CHOICES} items."));
        }
        if kept.iter().any(|c| c.chars().count() > MAX_CHOICE_CHARS) {
            return Err(format!(
                "a choice is over the limit of {MAX_CHOICE_CHARS} characters. Move detail into the question text and resend."
            ));
        }
        kept
    };
    let recommend = if args["recommend"].is_null() {
        None
    } else {
        let t = arg_str(args, "recommend").trim();
        let open = choices.is_empty() && !t.is_empty();
        Some(
            choices
                .iter()
                .find(|c| *c == t)
                .cloned()
                .or_else(|| open.then(|| t.to_owned()))
                .ok_or("recommend must be one of the choices.")?,
        )
    };
    let judge = args["judgement"].as_bool().unwrap_or_default();
    if recommend.is_none() {
        return Err(
            "recommend is needed: the answer the work goes on with when nobody answers.".into(),
        );
    }
    let act = act(args, &choices)?;
    Ok((question.into(), choices, recommend, judge, act))
}

/// The act a question names, with the choice that approves it.
fn act(args: &Value, choices: &[String]) -> Result<Option<Act>, String> {
    let act = &args["act"];
    if act.is_null() {
        return Ok(None);
    }
    let text = |k: &str| act[k].as_str().map(str::trim).filter(|t| !t.is_empty());
    let (tool, target) = match (text("command"), text("tool")) {
        (Some(command), None) => ("bash", command),
        (None, Some(tool)) => (tool, text("target").unwrap_or_default()),
        _ => return Err("act takes either command, or tool with an optional target.".into()),
    };
    let yes = arg_str(args, "yes").trim();
    let yes = choices
        .iter()
        .find(|c| *c == yes)
        .ok_or("with act, yes must be the choice that says yes.")?;
    Ok(Some(Act::new(tool, target, yes.clone())))
}
