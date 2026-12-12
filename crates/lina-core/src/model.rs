mod magpie;
mod parts;
mod stream;

use std::time::Duration;

pub(crate) use magpie::{Course, TOO_LONG, record};
pub use magpie::{Embedding, Magpie};
pub use parts::{Image, Part, summary, text, with_images};

use serde::{Deserialize, Serialize};
use serde_json::Value;
use uuid::Uuid;

use crate::store::AgentId;
use crate::talk::failure::{Cause, Failure};

/// One tool call of an assistant message, as the model sent it.
/// Serialized in the OpenAI shape, the one the request body and `talk.messages.tool_calls` share.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(from = "WireCall", into = "WireCall")]
pub struct Call {
    pub id: String,
    pub name: String,
    /// The model's JSON text, unparsed: the tool decides what it accepts.
    pub arguments: String,
}

#[derive(Serialize, Deserialize)]
struct WireCall {
    id: String,
    #[serde(rename = "type")]
    kind: Kind,
    function: Function,
}

#[derive(Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
enum Kind {
    Function,
}

#[derive(Serialize, Deserialize)]
struct Function {
    name: String,
    arguments: String,
}

impl From<WireCall> for Call {
    fn from(wire: WireCall) -> Self {
        Self {
            id: wire.id,
            name: wire.function.name,
            arguments: wire.function.arguments,
        }
    }
}

impl From<Call> for WireCall {
    fn from(call: Call) -> Self {
        Self {
            id: call.id,
            kind: Kind::Function,
            function: Function {
                name: call.name,
                arguments: call.arguments,
            },
        }
    }
}

#[derive(Clone, Debug)]
pub enum Message {
    /// A model that takes images reads `parts` in place of `content`, which is then their summary; a message sent
    /// with no image has none.
    User {
        content: String,
        parts: Vec<Part>,
    },
    Assistant {
        content: String,
        calls: Vec<Call>,
    },
    /// `call` is the id of the call this result answers. A model that takes images reads `parts` in place of
    /// `content`, which is then their summary; a plain text result has none.
    Tool {
        call: String,
        content: String,
        parts: Vec<Part>,
    },
}

/// How long the provider keeps a request's cached start. A request names no cache life, and the gateway writes each
/// cached start for an hour.
pub const CACHE_LIFE: Duration = Duration::from_secs(60 * 60);

/// What a model call is for, and the ids the call has: each variant holds exactly its caller's, so a call that needs a
/// turn id cannot be built without one. The call's row in `public.model_calls` stores them.
#[derive(Clone, Copy)]
pub enum Purpose<'a> {
    Turn {
        agent: &'a AgentId,
        turn: Uuid,
    },
    GoalTurn {
        agent: &'a AgentId,
        turn: Uuid,
    },
    Summary {
        agent: &'a AgentId,
    },
    Extraction {
        agent: &'a AgentId,
    },
    Promotion {
        agent: &'a AgentId,
    },
    Consolidation {
        agent: &'a AgentId,
    },
    Person {
        agent: &'a AgentId,
    },
    Sentence {
        agent: &'a AgentId,
    },
    /// The voice check's comparing model, which belongs to no agent.
    Comparison,
    /// An embedding request for a batch of an agent's memory rows, made for no turn.
    Index {
        agent: &'a AgentId,
    },
    /// An embedding request for a search's query, made for the turn that searched.
    Search {
        agent: &'a AgentId,
        turn: Uuid,
    },
    /// The embedding request that checks the model at startup, which belongs to no agent.
    Probe,
}

impl Purpose<'_> {
    pub fn name(&self) -> &'static str {
        match self {
            Self::Turn { .. } => "turn",
            Self::GoalTurn { .. } => "goal_turn",
            Self::Summary { .. } => "summary",
            Self::Extraction { .. } => "extraction",
            Self::Promotion { .. } => "promotion",
            Self::Consolidation { .. } => "consolidation",
            Self::Person { .. } => "person",
            Self::Sentence { .. } => "sentence",
            Self::Comparison => "comparison",
            Self::Index { .. } => "index",
            Self::Search { .. } => "search",
            Self::Probe => "probe",
        }
    }

    pub fn agent(&self) -> Option<&AgentId> {
        match self {
            Self::Turn { agent, .. }
            | Self::GoalTurn { agent, .. }
            | Self::Summary { agent }
            | Self::Extraction { agent }
            | Self::Promotion { agent }
            | Self::Consolidation { agent }
            | Self::Person { agent }
            | Self::Sentence { agent }
            | Self::Index { agent }
            | Self::Search { agent, .. } => Some(agent),
            Self::Comparison | Self::Probe => None,
        }
    }

    pub fn turn(&self) -> Option<Uuid> {
        match self {
            Self::Turn { turn, .. } | Self::GoalTurn { turn, .. } | Self::Search { turn, .. } => {
                Some(*turn)
            }
            _ => None,
        }
    }
}

#[derive(Clone, Copy)]
pub struct Request<'a> {
    pub purpose: Purpose<'a>,
    pub model: &'a str,
    /// The turn's `reasoning_effort` column; the table's CHECK already validated it.
    pub effort: &'a str,
    /// Sent as the `session-id` header.
    pub conversation: &'a str,
    pub system: &'a str,
    pub messages: &'a [Message],
}

pub struct Completion {
    pub text: String,
    /// Magpie's last `usage` object, as it sent it.
    pub usage: Option<Value>,
}

/// Why a call failed; the message is redacted and capped, safe to store and to show.
#[derive(Debug)]
pub enum ModelError {
    /// No text reached the caller. The loop may call again.
    Retry {
        after: Option<Duration>,
        cause: Cause,
        message: String,
    },
    Final {
        cause: Cause,
        message: String,
    },
    /// Magpie refused the request as longer than the model's context window; the same request will not fit either.
    TooLong {
        message: String,
    },
}

impl ModelError {
    pub fn into_message(self) -> String {
        self.into_failure().text
    }

    pub fn into_failure(self) -> Failure {
        let (cause, text) = match self {
            Self::Retry { cause, message, .. } | Self::Final { cause, message } => (cause, message),
            Self::TooLong { message } => (Cause::Refused, message),
        };
        Failure { cause, text }
    }
}

pub const WIDTH: usize = 1024;
pub const MAX_TEXT: usize = 24_000;

/// What an embedding request of an agent is for: the purposes of `Purpose` an `Embed` call may record. It owns its
/// ids, as the request outlives a caller that stops waiting for it.
#[derive(Clone)]
pub enum EmbedFor {
    Index { agent: AgentId },
    Search { agent: AgentId, turn: Uuid },
}

impl EmbedFor {
    pub fn purpose(&self) -> Purpose<'_> {
        match self {
            Self::Index { agent } => Purpose::Index { agent },
            Self::Search { agent, turn } => Purpose::Search { agent, turn: *turn },
        }
    }
}

pub trait Embed: Send + Sync {
    /// One vector per text, each cut to WIDTH and L2-normalised again. The request leaves its row in the ledger, also
    /// when the caller stops waiting for it.
    fn embed(
        &self,
        texts: &[String],
        purpose: EmbedFor,
    ) -> impl Future<Output = Result<Vec<Vec<f32>>, ModelError>> + Send;
    fn model(&self) -> &str;
}

pub(crate) fn vector_text(vector: &[f32]) -> String {
    let values: Vec<String> = vector.iter().map(f32::to_string).collect();
    format!("[{}]", values.join(","))
}
