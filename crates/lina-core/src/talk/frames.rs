//! `AgentTalkEvent` frames (docs/api/talk.yaml) and turn envelope.

use std::time::{SystemTime, UNIX_EPOCH};

use axum::response::sse::Event;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::talk::failure::Failure;
use crate::talk::point::Pointer;

macro_rules! steps {
    ($($(#[$meta:meta])* $variant:ident => $name:literal),* $(,)?) => {
        #[derive(Clone, Copy, PartialEq, Eq, Debug)]
        pub enum Step { $($(#[$meta])* $variant),* }

        impl Step {
            #[allow(dead_code, reason = "the step test compares this with the talk contract")]
            pub const ALL: [Step; 15] = [$(Self::$variant),*];

            pub const fn as_str(self) -> &'static str {
                match self { $(Self::$variant => $name),* }
            }
        }
    };
}

steps! {
    SearchingTheWeb => "searching_the_web",
    ReadingAPage => "reading_a_page",
    RunningACommand => "running_a_command",
    ReadingAFile => "reading_a_file",
    WritingAFile => "writing_a_file",
    TodoList => "todo_list",
    Goal => "goal",
    Memory => "memory",
    Report => "report",
    AskingThePerson => "asking_the_person",
    MakingAView => "making_a_view",
    OpeningAView => "opening_a_view",
    ChangingAView => "changing_a_view",
    RemovingAView => "removing_a_view",
    Other => "other",
}

/// What a web search or a page read found (lina#686): at most three pages, written by the web, not the owner, so
/// marked untrusted (ARCHITECTURE.md, principle 8) and masked like other tool output. The model never reads it.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "trust", rename = "untrusted")]
pub struct Found {
    pub pages: Vec<Page>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Page {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    pub url: String,
}

#[derive(Clone)]
pub struct ToolCall {
    pub call_id: String,
    pub tool_name: String,
    pub preview: String,
    pub step: Step,
}

pub enum Delivery {
    Steered,
    Queued,
    /// The core already took this message; the request posted nothing.
    Duplicate,
}

pub enum Frame {
    TalkStarted {
        agent: String,
        session_id: String,
        message_id: Option<String>,
        delivery: Option<Delivery>,
    },
    RunStarted {
        content: String,
    },
    MessageStarted {
        id: String,
        pointer: Option<Pointer>,
        call_id: Option<String>,
    },
    AssistantDelta {
        message_id: String,
        delta: String,
    },
    AssistantCompleted {
        message_id: String,
        content: String,
    },
    RunCompleted {
        message_id: String,
        usage: Option<Value>,
    },
    RunCancelled {
        message_id: String,
    },
    ToolStarted(ToolCall),
    ToolEnded {
        call: ToolCall,
        failed: bool,
        found: Option<Found>,
    },
    /// Client sees only the cause, never failure text.
    Error(Failure),
    Done,
}

fn opt(obj: &mut Value, key: &str, val: Option<impl serde::Serialize>) {
    if let Some(v) = val {
        obj[key] = json!(v);
    }
}

impl Frame {
    fn into_parts(self) -> (&'static str, Value) {
        match self {
            Self::TalkStarted {
                agent,
                session_id,
                message_id,
                delivery,
            } => {
                let mut d = json!({"agent": agent, "session_id": session_id});
                let del = delivery.map(|d| match d {
                    Delivery::Steered => "steered",
                    Delivery::Queued => "queued",
                    Delivery::Duplicate => "duplicate",
                });
                opt(&mut d, "message_id", message_id);
                opt(&mut d, "delivery", del);
                ("talk.started", d)
            }
            Self::RunStarted { content } => (
                "run.started",
                json!({"user_message": {"role": "user", "content": content}}),
            ),
            Self::MessageStarted {
                id,
                pointer,
                call_id,
            } => {
                let mut msg = json!({"id": id, "role": "assistant"});
                opt(&mut msg, "ref", pointer);
                let mut d = json!({"message": msg});
                opt(&mut d, "call_id", call_id);
                ("message.started", d)
            }
            Self::AssistantDelta { message_id, delta } => (
                "assistant.delta",
                json!({"message_id": message_id, "delta": delta}),
            ),
            Self::AssistantCompleted {
                message_id,
                content,
            } => (
                "assistant.completed",
                json!({"message_id": message_id, "content": content}),
            ),
            Self::RunCompleted { message_id, usage } => {
                let mut d = json!({"message_id": message_id});
                opt(&mut d, "usage", usage);
                ("run.completed", d)
            }
            Self::RunCancelled { message_id } => {
                ("run.cancelled", json!({"message_id": message_id}))
            }
            Self::ToolStarted(call) => ("tool.started", tool_json(call)),
            Self::ToolEnded {
                call,
                failed,
                found,
            } => {
                let ev = if failed {
                    "tool.failed"
                } else {
                    "tool.completed"
                };
                let mut d = tool_json(call);
                opt(&mut d, "found", found);
                (ev, d)
            }
            Self::Error(failure) => {
                let mut d = json!({"cause": failure.cause.name()});
                let resets = failure
                    .cause
                    .resets()
                    .map(|r| r.duration_since(UNIX_EPOCH).unwrap_or_default().as_secs());
                opt(&mut d, "resets_at", resets);
                ("error", d)
            }
            Self::Done => ("done", json!({})),
        }
    }
}

fn tool_json(call: ToolCall) -> Value {
    json!({
        "call_id": call.call_id,
        "tool_name": call.tool_name,
        "preview": call.preview,
        "step": call.step.as_str()
    })
}

/// Numbers turn frames from 1 and attaches the envelope (`talk.started` goes without it).
pub struct Envelope {
    session_id: String,
    run_id: String,
    seq: u64,
}

impl Envelope {
    pub fn new(session_id: String, run_id: String) -> Self {
        Self {
            session_id,
            run_id,
            seq: 0,
        }
    }

    pub fn seal(&mut self, frame: Frame) -> Event {
        let (event, mut data) = frame.into_parts();
        if event != "talk.started" {
            self.seq += 1;
            let ts = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap_or_default()
                .as_secs_f64();
            data["session_id"] = json!(self.session_id);
            data["run_id"] = json!(self.run_id);
            data["seq"] = json!(self.seq);
            data["ts"] = json!(ts);
        }
        Event::default().event(event).data(data.to_string())
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::{Found, Frame, Page, Step, ToolCall};

    #[test]
    fn a_tool_frame_carries_the_tools_step() {
        for (step, failed, want_ev, want_step) in [
            (
                Step::RunningACommand,
                None,
                "tool.started",
                "running_a_command",
            ),
            (
                Step::ReadingAFile,
                Some(false),
                "tool.completed",
                "reading_a_file",
            ),
            (Step::Other, Some(true), "tool.failed", "other"),
        ] {
            let call = ToolCall {
                call_id: "c".into(),
                tool_name: "terminal".into(),
                preview: "pwd".into(),
                step,
            };
            let frame = match failed {
                None => Frame::ToolStarted(call),
                Some(failed) => Frame::ToolEnded {
                    call,
                    failed,
                    found: None,
                },
            };
            let (ev, data) = frame.into_parts();
            assert_eq!(ev, want_ev);
            assert_eq!(
                data,
                json!({"call_id": "c", "tool_name": "terminal", "preview": "pwd", "step": want_step})
            );
        }
    }

    #[test]
    fn a_finished_search_carries_its_pages_marked_untrusted() {
        let call = ToolCall {
            call_id: "c".into(),
            tool_name: "web_search".into(),
            preview: "quiet keyboards".into(),
            step: Step::SearchingTheWeb,
        };
        let found = Found {
            pages: vec![
                Page {
                    title: Some("Quiet keyboards".into()),
                    url: "https://example.com/k".into(),
                },
                Page {
                    title: None,
                    url: "https://example.org/".into(),
                },
            ],
        };
        let (ev, data) = Frame::ToolEnded {
            call,
            failed: false,
            found: Some(found),
        }
        .into_parts();
        assert_eq!(ev, "tool.completed");
        assert_eq!(
            data["found"],
            json!({"trust": "untrusted", "pages": [{"title": "Quiet keyboards", "url": "https://example.com/k"}, {"url": "https://example.org/"}]})
        );
        assert_eq!(
            serde_json::from_value::<Found>(data["found"].clone())
                .ok()
                .map(|f| f.pages.len()),
            Some(2)
        );
    }
}
