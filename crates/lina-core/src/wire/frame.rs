//! The frames of the engine protocol and the decoder of the engine's lines. Pure: no I/O.

use std::collections::BTreeMap;
use std::fmt;
use std::path::PathBuf;
use std::time::Duration;

use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

use crate::memory::sources;
use crate::permissions::redact;

/// Protocol version (both sides build from one tree, so nothing is negotiated).
pub const VERSION: u32 = 1;
pub const FRAME_LIMIT: usize = 64 << 20;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
#[rustfmt::skip]
pub enum When { Now, After }

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Words {
    pub text: String,
    pub images: Vec<String>,
}

impl<T: Into<String>> From<T> for Words {
    fn from(text: T) -> Self {
        Self {
            text: text.into(),
            images: Vec::new(),
        }
    }
}

/// Whether a tool's schema is in every model request (`Essential`) or the model finds it by search first (`Discoverable`).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
#[rustfmt::skip]
pub enum ToolLoadMode { Essential, Discoverable }

/// The tool set a session offers; it fixes which of the core's tools are essential.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[rustfmt::skip]
pub enum ToolPackage { Conversation, Goal, Worker }

impl ToolPackage {
    pub fn load_mode(self, name: &str) -> ToolLoadMode {
        let essential: &[&str] = match self {
            Self::Conversation => &[
                "clarify",
                "goal_open",
                "open",
                "remember",
                "search",
                "todo_open",
            ],
            Self::Goal => &["goal_set", "open", "plan", "search", "todo_open", "verify"],
            Self::Worker => &["lina_recall", "lina_open"],
        };
        if essential.contains(&name) {
            ToolLoadMode::Essential
        } else {
            ToolLoadMode::Discoverable
        }
    }
}

#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct Tool {
    pub name: String,
    pub description: String,
    pub parameters: Value,
    pub load_mode: ToolLoadMode,
}

#[derive(Clone, PartialEq, Serialize)]
pub struct Model {
    pub id: String,
    pub api: String,
    pub base_url: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub api_key: Option<String>,
    pub context_window: u64,
    pub max_output: u64,
    pub reasoning: bool,
    /// Whether requests carry image parts; otherwise the engine sends a line in place of each.
    pub images: bool,
}

/// A model prints without its key, so no log of a frame holds one.
impl fmt::Debug for Model {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Model")
            .field("id", &self.id)
            .field("api", &self.api)
            .field("base_url", &self.base_url)
            .finish_non_exhaustive()
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
#[rustfmt::skip]
pub enum Effort { None, Minimal, Low, Medium, High, Xhigh, Max }

#[derive(Debug, PartialEq, Eq, thiserror::Error)]
#[error("{0:?} is not a reasoning effort")]
pub struct UnknownEffort(pub String);

impl std::str::FromStr for Effort {
    type Err = UnknownEffort;

    #[rustfmt::skip]
    fn from_str(word: &str) -> Result<Self, Self::Err> {
        Ok(match word {
            "none" => Self::None, "minimal" => Self::Minimal, "low" => Self::Low,
            "medium" => Self::Medium, "high" => Self::High, "xhigh" => Self::Xhigh, "max" => Self::Max,
            _ => return Err(UnknownEffort(word.to_owned())),
        })
    }
}

#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct McpServer {
    pub name: String,
    #[serde(flatten)]
    pub transport: Transport,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub timeout_ms: Option<u64>,
    /// How the server's tools load unless `tool_modes` names one.
    pub load_mode: ToolLoadMode,
    /// Overrides of `load_mode`, keyed by the tool's name on the MCP server.
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    pub tool_modes: BTreeMap<String, ToolLoadMode>,
}

#[derive(Clone, PartialEq, Serialize)]
#[serde(untagged)]
#[rustfmt::skip]
pub enum Transport {
    Stdio {
        command: String,
        #[serde(skip_serializing_if = "Vec::is_empty")] args: Vec<String>,
        #[serde(skip_serializing_if = "BTreeMap::is_empty")] env: BTreeMap<String, String>,
    },
    Http {
        url: String,
        #[serde(skip_serializing_if = "BTreeMap::is_empty")] headers: BTreeMap<String, String>,
    },
}

/// Arguments, variables and headers may hold keys, so no log of a frame prints them.
impl fmt::Debug for Transport {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Stdio { command, .. } => f
                .debug_struct("Stdio")
                .field("command", command)
                .finish_non_exhaustive(),
            Self::Http { .. } => f.debug_struct("Http").finish_non_exhaustive(),
        }
    }
}

#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct Open {
    pub system_prompt: String,
    pub tools: Vec<Tool>,
    pub models: Vec<Model>,
    pub model: String,
    pub effort: Effort,
    /// Conversation or run id sent to the gateway as `session-id`.
    pub session: String,
    pub mcp_servers: Vec<McpServer>,
    /// Command timeout in seconds (`--tool-limit`); 0 sets none.
    pub tool_limit: u64,
    /// The most UTF-8 bytes one tool result may take; the engine turns a larger one into the core's block of a preview and a path.
    pub result_max: usize,
    /// Skill variables passed on top of the cleared command environment.
    #[serde(skip_serializing_if = "CommandEnv::is_empty")]
    pub env: CommandEnv,
    /// Prefix count of stored lines belonging to ended turns (deterministically truncated).
    #[serde(skip_serializing_if = "is_zero")]
    pub ended_lines: usize,
    /// What the subagents of a turn may spend (crate::talk::subagent).
    pub subagents: Subagents,
    /// The agents `task` offers beside the engine's own.
    pub agents: Vec<Agent>,
}

/// The engine holds each as a hard stop.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
pub struct Subagents {
    /// How deep subagents nest: a subagent at this depth starts no subagent.
    pub depth: u32,
    /// How many subagents of a turn run at the same time; more wait their turn.
    pub at_once: u32,
    /// How many model requests one subagent may make.
    pub answers: u32,
    /// How many model requests all subagents of one turn may make together.
    pub turn_requests: u32,
}

/// An agent `task` offers by name; its prompt is the role text of the subagent's block.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct Agent {
    pub name: String,
    pub description: String,
    pub prompt: String,
}

fn is_zero(count: &usize) -> bool {
    *count == 0
}

/// Command environment variables; values are secrets, so Debug prints only keys.
#[derive(Clone, Default, PartialEq, Serialize)]
#[serde(transparent)]
pub struct CommandEnv(pub BTreeMap<String, String>);

impl CommandEnv {
    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }
}

impl fmt::Debug for CommandEnv {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_set().entries(self.0.keys()).finish()
    }
}

#[derive(Clone, Debug, PartialEq, Serialize)]
#[serde(tag = "verdict", rename_all = "snake_case")]
#[rustfmt::skip]
pub enum Verdict { Allow, Block { reason: String } }

#[derive(Clone, Debug, PartialEq, Serialize)]
#[serde(tag = "type", rename_all = "snake_case")]
#[rustfmt::skip]
pub enum ToEngine {
    Line { line: String },
    Open { version: u32, #[serde(flatten)] open: Open },
    Say {
        text: String,
        #[serde(skip_serializing_if = "Vec::is_empty")] images: Vec<String>,
        when: When,
        /// Prepended before `text` in the user message on the turn-opening say.
        #[serde(skip_serializing_if = "Option::is_none")] notes: Option<String>,
        /// The turn this say opens may end with no words: the engine does not ask the model again for a reply.
        #[serde(skip_serializing_if = "std::ops::Not::not")] may_end_empty: bool,
    },
    Stop,
    /// `false` drops image parts from this and all later requests of the session.
    Retry {
        #[serde(skip_serializing_if = "Option::is_none")] images: Option<bool>,
        /// As on `say`: a turn run again on a fresh engine may still end with no words.
        #[serde(skip_serializing_if = "std::ops::Not::not")] may_end_empty: bool,
    },
    /// Pause before the next model request and emit `held`; dropped if the turn settles first.
    Hold,
    /// `note` is the core's own text after the result, as a part of its own.
    ToolResult { id: String, text: String, is_error: bool, #[serde(skip_serializing_if = "Option::is_none")] note: Option<String> },
    /// `note` follows the result of an allowed call.
    Verdict { id: String, #[serde(flatten)] verdict: Verdict, #[serde(skip_serializing_if = "Option::is_none")] note: Option<String> },
    Masked { id: String, texts: Vec<String> },
    /// The core counted the call of the subagent's `unasked` frame `id`; the subagent's next model request waits for it.
    Counted { id: String },
}

#[derive(Clone, Debug, PartialEq, Deserialize)]
pub struct Call {
    pub id: String,
    pub call: String,
    pub tool: String,
    pub arguments: Map<String, Value>,
    /// A call of a subagent the `task` tool started, which the core holds to what a subagent may use.
    #[serde(default)]
    pub subagent: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
#[rustfmt::skip]
pub enum Tier { Read, Write, Exec }

/// Engine tool authorization request; targets are resolved by the engine so the core never parses tool args.
#[derive(Clone, Debug, PartialEq, Deserialize)]
pub struct Ask {
    pub id: String,
    pub call: String,
    pub tool: String,
    pub arguments: Map<String, Value>,
    pub tier: Tier,
    pub targets: Option<Vec<String>>,
    pub server: Option<String>,
    /// Asked for a subagent the `task` tool started (crate::talk::subagent).
    #[serde(default)]
    pub subagent: bool,
    /// Asks about the files a running search found, not about a call: the count of repeats leaves it out.
    #[serde(default)]
    pub search: bool,
}

/// A call that failed before any gate asked about it (an unknown tool, arguments its schema refused).
#[derive(Clone, Debug, PartialEq, Deserialize)]
pub struct Unasked {
    pub call: String,
    pub tool: String,
    #[serde(default)]
    pub arguments: Value,
    #[serde(default)]
    pub subagent: bool,
    /// A subagent's frame carries one: the core answers it with `counted` (lina#844).
    #[serde(default)]
    pub id: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Deserialize)]
pub struct Usage {
    pub model: String,
    pub input: u64,
    pub output: u64,
    pub cache_read: u64,
    pub cache_write: u64,
    pub cost: Option<f64>,
    pub started_at: u64,
    pub duration_ms: u64,
    pub first_token_ms: Option<u64>,
    pub failed: bool,
    #[serde(default)]
    pub subagent: bool,
}

/// The first `count` texts of a mask are outside text from `source`: the core quotes them (lina#575).
#[derive(Clone, Debug, PartialEq, Deserialize)]
pub struct Quote {
    pub source: String,
    pub count: usize,
}

#[derive(Clone, Debug, PartialEq, Deserialize)]
pub struct Read {
    pub tool: String,
    pub call: String,
    pub kind: sources::Kind,
    pub source: String,
    #[serde(flatten)]
    pub body: Body,
}

#[derive(Clone, Debug, PartialEq, Deserialize)]
#[serde(untagged)]
#[rustfmt::skip]
pub enum Body { Text { text: String }, Digest { sha256: String, bytes: u64 } }

#[derive(Clone, Debug, PartialEq)]
pub struct Failed {
    pub message: String,
    pub status: Option<u16>,
    pub retry_after: Option<Duration>,
    /// False when no model call ended the turn (nothing to retry).
    pub model_call: bool,
    pub images: bool,
}

#[derive(Clone, Debug, PartialEq)]
#[rustfmt::skip]
pub enum Outcome {
    Completed,
    Stopped,
    Failed(Failed),
    RateLimited { message: String, retry_after: Option<Duration>, model_call: bool },
}

#[derive(Deserialize)]
#[serde(rename_all = "snake_case")]
#[rustfmt::skip]
enum Kind { Completed, Stopped, Failed }

#[derive(Deserialize)]
struct Cause {
    message: String,
    status: Option<u16>,
    retry_after_ms: Option<u64>,
    model_call: Option<bool>,
    images: Option<bool>,
}

#[derive(Deserialize)]
struct RawSettled {
    says: u32,
    outcome: Kind,
    error: Option<Cause>,
}

#[derive(Clone, Debug, PartialEq, Deserialize)]
#[serde(try_from = "RawSettled")]
pub struct Settled {
    pub says: u32,
    pub outcome: Outcome,
}

impl TryFrom<RawSettled> for Settled {
    type Error = &'static str;

    fn try_from(s: RawSettled) -> Result<Self, Self::Error> {
        let outcome = match (s.outcome, s.error) {
            (Kind::Completed, _) => Outcome::Completed,
            (Kind::Stopped, _) => Outcome::Stopped,
            (Kind::Failed, None) => return Err("a failed outcome has no error"),
            (Kind::Failed, Some(c)) => {
                let (retry_after, model_call) = (
                    c.retry_after_ms.map(Duration::from_millis),
                    c.model_call.unwrap_or(true),
                );
                if c.status == Some(429) {
                    Outcome::RateLimited {
                        message: c.message,
                        retry_after,
                        model_call,
                    }
                } else {
                    Outcome::Failed(Failed {
                        message: c.message,
                        status: c.status,
                        retry_after,
                        model_call,
                        images: c.images.unwrap_or(false),
                    })
                }
            }
        };
        Ok(Self {
            says: s.says,
            outcome,
        })
    }
}

#[derive(Clone, Debug, PartialEq, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
#[rustfmt::skip]
pub enum FromEngine {
    Hello { version: u32 },
    Line { line: String },
    Rewrite { from: u64, lines: Vec<String>, size: u64 },
    ToolCall(Call),
    Ask(Ask),
    Unasked(Unasked),
    /// `quote` marks outside texts (lina#575). `files` are where the texts came from (a read's file, the files a
    /// search shows), which the core reads itself into `held` before the session masks the texts (lina#297).
    Mask {
        id: String,
        texts: Vec<String>,
        #[serde(default)]
        quote: Option<Quote>,
        #[serde(default)]
        files: Vec<PathBuf>,
        #[serde(skip)]
        held: redact::Held,
    },
    Piece { answer: String, text: String },
    Usage(Usage),
    Read(Read),
    Settled(Settled),
    Held,
    Error { name: String, message: String },
}

#[derive(Debug, PartialEq, Eq, thiserror::Error)]
pub enum Broken {
    #[error("a line of the engine is not a frame: {0}")]
    Malformed(String),
    #[error("the engine wrote a frame of the unknown type {0:?}")]
    UnknownFrame(String),
    #[error("a line of the engine is over the limit of {FRAME_LIMIT} bytes")]
    Oversize,
}

/// Decode one engine line (without trailing newline); inspects `type` first to distinguish unknown vs malformed frames.
pub fn decode(line: &[u8]) -> Result<FromEngine, Broken> {
    #[rustfmt::skip]
    const KNOWN: [&str; 13] = [
        "hello", "line", "rewrite", "tool_call", "ask", "unasked", "mask",
        "piece", "usage", "read", "settled", "held", "error",
    ];
    if line.len() > FRAME_LIMIT {
        return Err(Broken::Oversize);
    }
    let val: Value = serde_json::from_slice(line).map_err(|e| Broken::Malformed(e.to_string()))?;
    let Some(kind) = val.get("type").and_then(Value::as_str) else {
        return Err(Broken::Malformed("it has no string type".to_owned()));
    };
    if !KNOWN.contains(&kind) {
        return Err(Broken::UnknownFrame(kind.to_owned()));
    }
    serde_json::from_value(val).map_err(|e| Broken::Malformed(e.to_string()))
}

#[cfg(test)]
#[rustfmt::skip]
mod tests {
    use super::*;

    #[test]
    fn an_unasked_call_and_a_search_ask_decode() {
        let Ok(FromEngine::Unasked(u)) = decode(br#"{"type":"unasked","call":"c1","tool":"nope","arguments":{"x":1},"subagent":true}"#) else { panic!("unasked"); };
        assert!(u.tool == "nope" && u.arguments == serde_json::json!({"x": 1}) && u.subagent);
        let Ok(FromEngine::Ask(ask)) = decode(br#"{"type":"ask","id":"a1","call":"c1","tool":"grep","arguments":{},"tier":"read","targets":["/x"],"search":true}"#) else { panic!("search ask"); };
        assert!(ask.search && !ask.subagent);
    }

    #[test]
    fn a_subagents_unasked_call_carries_the_id_the_cores_count_answers() {
        let Ok(FromEngine::Unasked(u)) = decode(br#"{"type":"unasked","call":"c1","tool":"nope","arguments":{},"subagent":true,"id":"u1"}"#) else { panic!("unasked"); };
        assert_eq!(u.id.as_deref(), Some("u1"));
        assert_eq!(serde_json::to_value(ToEngine::Counted { id: "u1".into() }).unwrap(), serde_json::json!({"type": "counted", "id": "u1"}));
    }

    #[test]
    fn secrets_hidden_from_debug_and_ask_decodes() {
        let model = Model {
            id: "example-large".into(), api: "openai-completions".into(), base_url: "http://127.0.0.1:4000/v1".into(),
            api_key: Some("invented-key".into()), context_window: 200_000, max_output: 8192, reasoning: true, images: true,
        };
        assert!(!format!("{model:?}").contains("invented-key"));

        assert!(matches!(decode(br#"{"type":"ask","id":"a1","call":"call_1","tool":"task","arguments":{}}"#), Err(Broken::Malformed(_))));
        let Ok(FromEngine::Ask(ask)) = decode(br#"{"type":"ask","id":"a1","call":"call_1","tool":"task","arguments":{},"tier":"read"}"#) else { panic!("ask"); };
        assert_eq!((ask.tier, ask.targets, ask.server), (Tier::Read, None, None));
        let Ok(FromEngine::Ask(ask)) = decode(br#"{"type":"ask","id":"a1","call":"call_1","tool":"mcp__notes_find","arguments":{},"tier":"write","server":"notes"}"#) else { panic!("served"); };
        assert_eq!(ask.server.as_deref(), Some("notes"));

        let server = McpServer {
            name: "tracker".into(),
            transport: Transport::Http { url: "http://127.0.0.1:4100/mcp".into(), headers: BTreeMap::from([("Authorization".into(), "invented-key".into())]) },
            timeout_ms: None, load_mode: ToolLoadMode::Discoverable, tool_modes: BTreeMap::new(),
        };
        assert_eq!(serde_json::to_value(&server).unwrap(), serde_json::json!({"name":"tracker","url":"http://127.0.0.1:4100/mcp","headers":{"Authorization":"invented-key"},"load_mode":"discoverable"}));
        assert!(!format!("{server:?}").contains("invented-key"));

        let env = CommandEnv(BTreeMap::from([("DEPLOY_TOKEN".into(), "invented-token".into())]));
        assert_eq!(serde_json::to_value(&env).unwrap(), serde_json::json!({"DEPLOY_TOKEN": "invented-token"}));
        let printed = format!("{env:?}");
        assert!(printed.contains("DEPLOY_TOKEN") && !printed.contains("invented-token"));
    }

    #[test]
    fn load_modes_serialize_and_packages_name_their_essentials() {
        let tool = Tool { name: "open".into(), description: "d".into(), parameters: serde_json::json!({}), load_mode: ToolPackage::Goal.load_mode("open") };
        assert_eq!(serde_json::to_value(&tool).unwrap()["load_mode"], "essential");
        let server = McpServer {
            name: "notes".into(),
            transport: Transport::Stdio { command: "prog".into(), args: vec![], env: BTreeMap::new() },
            timeout_ms: None, load_mode: ToolLoadMode::Discoverable,
            tool_modes: BTreeMap::from([("find".into(), ToolLoadMode::Essential)]),
        };
        assert_eq!(serde_json::to_value(&server).unwrap(), serde_json::json!({"name":"notes","command":"prog","load_mode":"discoverable","tool_modes":{"find":"essential"}}));

        let essential = |package: ToolPackage, names: &[&str]| names.iter().filter(|n| package.load_mode(n) == ToolLoadMode::Essential).count();
        assert_eq!(essential(ToolPackage::Conversation, &["clarify", "goal_open", "open", "remember", "search", "todo_open", "plan", "lina_open", "bash"]), 6);
        assert_eq!(essential(ToolPackage::Goal, &["goal_set", "open", "plan", "search", "todo_open", "verify", "clarify", "remember", "lina_recall"]), 6);
        assert_eq!(essential(ToolPackage::Worker, &["lina_recall", "lina_open", "open", "search", "bash"]), 2);
    }
}
