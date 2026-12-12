//! What the history of a conversation shows: its stored messages in the order they were said, the questions its calls
//! put to the person, and the messages of its running turn that those do not show yet.

use std::collections::HashSet;

use serde::{Deserialize, Serialize};
use serde_json::Value;
use tokio_postgres::types::Json;
use uuid::Uuid;

use super::attempts;
use super::run::tool_call;
use super::{AGENT, CONVERSATION};
use crate::goals;
use crate::model::Call;
use crate::permissions::words::{self, Words};
use crate::services::Services;
use crate::store::{AgentId, StoreError, Transaction};
use crate::talk::frames::Found;
use crate::talk::point::{Pointer, PointerKind};
use crate::talk::references::Kind;
use crate::talk::running::Running;
use crate::tools::Tools;

/// The history's rows of the conversation `$2`, whose rows the core writes with `session_id` = the conversation: the
/// user rows but the core's notes and digests, what complete and interrupted turns said with text, and every row of no
/// turn, which is a message that points. A turn's row sorts by its turn's `seq`, and so does the card of a call that
/// asked the person, by the turn it names (`native.asked_in`): the engine's answer that carries the call is stored
/// after the card. Any other row of no turn sorts after the reply stored last before it: turns of a conversation run
/// one at a time and their replies are stored while they run, so replies are in `seq` order by `message_id`, while the
/// owner's message of a waiting turn is stored early and does not count. A turn's notes, its skills note
/// (crate::skills::note) and what the core's former hooks told the model (a `hook` row), are for the model only and
/// stay out, as does the material that opens the turn of a goal's end (crate::goals::end) and the opener of the turn that
/// follows messages no reply has followed (crate::talk::awaiting).
/// The messages the history shows, and each question a call put to the person (`talk.tool_calls`), after the message that
/// carries its call: its words and options, and its answer, `open` while its turn runs and `unanswered` once the turn
/// ended without one. Only the person answers a question, in the app or in words on the talk route. The owner's message
/// carries the state of its turn, of a failed one its cause and when its usage limit resets, and the one of a to-do's
/// answer turn the item it answers.
const HISTORY: &str = "SELECT message_id, turn_id, uid, role, content, ts, pointer, question, state, target, code, data, answers,
        cause, resets_at, forwarded, input
    FROM (
        SELECT place, message_id, turn_id, NULL::timestamptz AS asked_at, uid, role, content, ts, pointer, NULL::jsonb AS question,
            CASE WHEN role = 'user' THEN state END AS state, NULL::text AS target, NULL::text AS code,
            NULL::jsonb AS data, answers,
            CASE WHEN role = 'user' THEN cause END AS cause, CASE WHEN role = 'user' THEN resets_at END AS resets_at,
            forwarded, input
        FROM (
            SELECT messages.message_id, messages.uid, messages.role, messages.content, messages.turn_id, turns.state,
                turns.cause, floor(extract(epoch FROM turns.resets_at))::bigint AS resets_at,
                extract(epoch FROM messages.ts)::float8 AS ts, messages.native -> 'ref' AS pointer,
                messages.native ->> 'answers' AS answers, messages.native -> 'forwarded' AS forwarded,
                messages.native -> 'input' AS input,
                coalesce(messages.native ? 'note', false) AS note,
                coalesce(turns.seq, asked.seq,
                         max(turns.seq) FILTER (WHERE messages.role <> 'user') OVER (ORDER BY messages.message_id),
                         0) AS place
            FROM talk.messages LEFT JOIN talk.turns ON turns.turn_id = messages.turn_id
                LEFT JOIN talk.turns AS asked ON asked.turn_id = (messages.native ->> 'asked_in')::uuid
            WHERE messages.agent_id = $1 AND messages.session_id = $2
                AND (messages.native ?| array['skills', 'machines', 'hook', 'ended', 'awaiting']) IS NOT TRUE) AS said
        WHERE (role = 'user' AND NOT note) OR turn_id IS NULL
            OR (role = 'assistant' AND state IN ('complete', 'interrupted') AND content <> '')
        UNION ALL
        SELECT turns.seq, carrier.message_id, calls.turn_id, calls.asked_at, calls.call_id, calls.question ->> 'kind',
            calls.question ->> 'what', extract(epoch FROM calls.asked_at)::float8, NULL,
            jsonb_build_object(
                'options', calls.question -> 'options',
                'recommend', calls.question -> 'recommend',
                'state', CASE WHEN calls.answered_at IS NOT NULL THEN 'answered'
                              WHEN turns.state IN ('queued', 'running') THEN 'open'
                              ELSE 'unanswered' END,
                'answer', calls.answer,
                'answered_by', CASE WHEN calls.answered_at IS NOT NULL THEN 'person' END,
                'answered_at', extract(epoch FROM calls.answered_at)::float8),
            NULL, calls.question ->> 'target', calls.question ->> 'code', calls.question -> 'data', NULL,
            NULL, NULL, NULL, NULL
        FROM talk.tool_calls AS calls JOIN talk.turns ON turns.turn_id = calls.turn_id
            CROSS JOIN LATERAL (SELECT message_id FROM talk.messages
                WHERE messages.turn_id = calls.turn_id AND messages.role = 'assistant'
                    AND messages.tool_calls @> jsonb_build_array(jsonb_build_object('id', calls.call_id))
                ORDER BY message_id LIMIT 1) AS carrier
        WHERE calls.agent_id = $1 AND calls.conversation_id = $2::uuid AND calls.question IS NOT NULL) AS history
    ORDER BY place, message_id, asked_at NULLS FIRST";

/// The calls the conversation's ended turns made, each in the assistant row that made it, and their results, in the
/// order they were stored: a call row is stored when the engine makes the call and its result row when the result
/// comes back, so the two times give how long the call took.
const USED: &str = "SELECT messages.message_id, messages.turn_id, messages.role, messages.tool_calls, messages.tool_call_id,
        coalesce((messages.native ->> 'failed')::boolean, false) AS failed, messages.native -> 'found' AS found,
        extract(epoch FROM messages.ts)::float8 AS ts
    FROM talk.messages JOIN talk.turns ON turns.turn_id = messages.turn_id
    WHERE messages.agent_id = $1 AND messages.session_id = $2 AND turns.state IN ('complete', 'interrupted')
        AND ((messages.role = 'assistant' AND messages.tool_calls IS NOT NULL) OR messages.role = 'tool')
    ORDER BY messages.message_id";

/// Assistant text of the conversation's running turn. [`HISTORY`] hides it until the turn ends.
const RUNNING_REPLY: &str = "SELECT messages.uid, messages.content
    FROM talk.messages
    JOIN talk.turns ON turns.turn_id = messages.turn_id
    WHERE messages.session_id = $1
        AND messages.role = 'assistant'
        AND messages.content <> ''
        AND turns.state = 'running'
        AND (messages.native ?| array['skills', 'hook', 'note']) IS NOT TRUE
    ORDER BY messages.message_id";

/// Whether that conversation's turn is still running. The history reads again when the messages say it is and this
/// finds none.
const STILL_RUNNING: &str =
    "SELECT 1 FROM talk.turns WHERE conversation_id = $1 AND state = 'running' LIMIT 1";

/// One assistant message a running turn has said that [`History`]'s `messages` do not show yet.
#[derive(Serialize)]
struct Draft {
    id: String,
    content: String,
}

#[derive(Serialize)]
pub struct History {
    agent: String,
    session_id: Option<String>,
    messages: Vec<Entry>,
    /// Absent when the running turn has said nothing `messages` does not already show.
    #[serde(skip_serializing_if = "Option::is_none")]
    reply: Option<Vec<Draft>>,
}

/// A tool call an ended turn made before a message, as the live `tool.started` frame named it, and how it ended.
#[derive(Serialize)]
struct Used {
    call_id: String,
    tool_name: String,
    step: &'static str,
    preview: String,
    /// `done`, or `failed` when the call failed or its turn ended before its result came back.
    state: &'static str,
    /// How long the call took, when its result came back.
    #[serde(skip_serializing_if = "Option::is_none")]
    ms: Option<u64>,
    /// What a web search or a page read found, untrusted (lina#686).
    #[serde(skip_serializing_if = "Option::is_none")]
    found: Option<Found>,
}

/// A part of the owner's message as its row keeps it (`input::Input::native`) and as the history shows it: a picture
/// is fetched by its position among the pictures (`talk::picture`), and a file is never handed out.
#[derive(Deserialize, Serialize)]
#[serde(tag = "type", rename_all = "snake_case")]
enum Part {
    Text {
        text: Option<String>,
    },
    Forwarded,
    Image,
    ScreenCapture,
    File {
        name: String,
        media_type: String,
        size: u64,
    },
    Reference {
        kind: Kind,
        target: String,
    },
}

/// What the history shows of the input a row kept.
struct Sent {
    text: String,
    parts: Vec<Part>,
}

impl Sent {
    /// None for a row stored before its text parts kept their text, whose words cannot be told from what the core added.
    fn of(input: Value) -> Option<Self> {
        #[derive(Deserialize)]
        struct Kept {
            parts: Vec<Part>,
        }
        let Kept { parts } = serde_json::from_value(input).ok()?;
        let mut typed = Vec::new();
        let mut shown = Vec::new();
        for part in parts {
            match part {
                Part::Text { text: Some(text) } => typed.push(text),
                Part::Text { text: None } => return None,
                Part::Forwarded => {}
                part => shown.push(part),
            }
        }
        Some(Self {
            text: typed.join("\n\n"),
            parts: shown,
        })
    }
}

#[derive(Serialize)]
pub(crate) struct Entry {
    #[serde(skip)]
    message_id: i64,
    #[serde(skip)]
    turn_id: Option<Uuid>,
    id: String,
    pub(crate) role: String,
    pub(crate) content: String,
    timestamp: f64,
    #[serde(rename = "ref", skip_serializing_if = "Option::is_none")]
    pointer: Option<Pointer>,
    /// On a question or approval only: its options and its answer.
    #[serde(skip_serializing_if = "Option::is_none")]
    question: Option<Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    target: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    code: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    data: Option<Value>,
    /// On an approval only: what it asks, in the owner's words (lina#323).
    #[serde(skip_serializing_if = "Option::is_none")]
    words: Option<Words>,
    /// On the owner's message only: the state of the turn it opened or steered.
    #[serde(skip_serializing_if = "Option::is_none")]
    state: Option<String>,
    /// On the message of a to-do's answer turn only: the to-do's item id.
    #[serde(skip_serializing_if = "Option::is_none")]
    answers: Option<String>,
    /// On the owner's message of a failed turn only: why it failed, as [`Cause::name`] names it.
    #[serde(skip_serializing_if = "Option::is_none")]
    cause: Option<String>,
    /// With a usage limit whose end is known: that time, in Unix seconds.
    #[serde(skip_serializing_if = "Option::is_none")]
    resets_at: Option<i64>,
    /// On the row of a message's forwarded text only: where each piece came from. Its `content` is the quoted block the
    /// model reads, which a client shows from these instead.
    #[serde(skip_serializing_if = "Option::is_none")]
    forwarded: Option<Value>,
    /// On the owner's message only, and not on one stored before the core kept its text: what the person typed, masked,
    /// without the first line and what the core added.
    #[serde(skip_serializing_if = "Option::is_none")]
    text: Option<String>,
    /// With `text`: the pictures, files and references of the message in the order sent.
    #[serde(skip_serializing_if = "Option::is_none")]
    parts: Option<Vec<Part>>,
    /// On an assistant message only: the tool calls its turn made before it, which the history shows as steps.
    #[serde(skip_serializing_if = "Option::is_none")]
    tools: Option<Vec<Used>>,
    /// On the owner's message a goal's turn read: what came of it in that goal (crate::talk::attempts::outcome).
    #[serde(skip_serializing_if = "Option::is_none")]
    outcome: Option<Value>,
}

/// The app conversation's messages in the order they were said, or None when the core serves no such agent: the
/// owner's, what complete and interrupted turns said, the messages that point, and each question a call put to the
/// person in its place; a call row with no text and the tool rows stay out. `reply` is what the running turn has said
/// that this list does not show yet.
pub async fn history(services: &Services, agent: &AgentId) -> Result<Option<History>, StoreError> {
    let tools = Tools::described(services, agent);
    services
        .store
        .scoped(agent, async |transaction| {
            if transaction
                .query_opt(AGENT, &[&agent.as_str()])
                .await?
                .is_none()
            {
                return Ok(None);
            }
            let conversation: Option<Uuid> = transaction
                .query_opt(CONVERSATION, &[&agent.as_str()])
                .await?
                .map(|row| row.get(0));
            let (session_id, messages, reply) = match conversation {
                Some(id) => {
                    let (messages, reply) =
                        shown(transaction, agent, id, &tools, &services.running).await?;
                    (Some(id.to_string()), messages, reply)
                }
                None => (None, entries(transaction, agent, None).await?, None),
            };
            Ok(Some(History {
                agent: agent.as_str().to_owned(),
                session_id,
                messages,
                reply,
            }))
        })
        .await
}

pub async fn history_of(
    services: &Services,
    agent: &AgentId,
    conversation: Uuid,
) -> Result<History, StoreError> {
    let tools = Tools::described(services, agent);
    services
        .store
        .scoped(agent, async |transaction| {
            let (messages, reply) =
                shown(transaction, agent, conversation, &tools, &services.running).await?;
            Ok(History {
                agent: agent.as_str().to_owned(),
                session_id: Some(conversation.to_string()),
                messages,
                reply,
            })
        })
        .await
}

/// The messages, with the steps of their turns, and `reply` of one conversation. When the messages say the turn is
/// running and it has ended before `reply` was read, the read is done once more and that read sees the stored rows.
/// What the turn streamed and has not stored is read before the store, so a bubble whose rows are stored in between is
/// in both and [`draft`] shows it once.
async fn shown(
    transaction: &Transaction<'_>,
    agent: &AgentId,
    conversation: Uuid,
    tools: &Tools,
    running: &Running,
) -> Result<(Vec<Entry>, Option<Vec<Draft>>), StoreError> {
    let session = conversation.to_string();
    let mut streamed = running.said(conversation);
    let mut messages = entries(transaction, agent, Some(&session)).await?;
    let mut reply = draft(transaction, &session, &messages, streamed).await?;
    if says_running(&messages)
        && transaction
            .query_opt(STILL_RUNNING, &[&conversation])
            .await?
            .is_none()
    {
        streamed = running.said(conversation);
        messages = entries(transaction, agent, Some(&session)).await?;
        reply = draft(transaction, &session, &messages, streamed).await?;
    }
    with_tools(transaction, agent, &session, tools, &mut messages).await?;
    with_outcomes(transaction, agent, conversation, &mut messages).await?;
    Ok((messages, reply))
}

/// Puts on each of the owner's messages a goal's turn may have read what came of it (lina#827): every one in a goal's
/// conversation, and those of the chat that point at a goal.
async fn with_outcomes(
    transaction: &Transaction<'_>,
    agent: &AgentId,
    conversation: Uuid,
    messages: &mut [Entry],
) -> Result<(), StoreError> {
    let of_goal = goals::session::of_conversation(transaction, conversation)
        .await?
        .is_some();
    for entry in messages
        .iter_mut()
        .filter(|e| e.role == "user" && e.text.is_some())
    {
        let points = entry
            .pointer
            .as_ref()
            .is_some_and(|p| p.kind == PointerKind::Item);
        if of_goal || points {
            entry.outcome = attempts::outcome(transaction, agent, entry.message_id).await?;
        }
    }
    Ok(())
}

fn says_running(messages: &[Entry]) -> bool {
    messages
        .iter()
        .any(|entry| entry.state.as_deref() == Some("running"))
}

/// The stored text of the running turn, then what it has streamed since, which is shown only while `messages` say the
/// turn runs: a failed turn shows no text, and a turn that has ended has stored what it kept.
async fn draft(
    transaction: &Transaction<'_>,
    session: &str,
    messages: &[Entry],
    streamed: Vec<(String, String)>,
) -> Result<Option<Vec<Draft>>, StoreError> {
    let mut reply: Vec<Draft> = transaction
        .query(RUNNING_REPLY, &[&session])
        .await?
        .iter()
        .map(|row| Draft {
            id: row.get("uid"),
            content: row.get("content"),
        })
        .collect();
    if says_running(messages) {
        let shown: HashSet<String> = reply
            .iter()
            .map(|draft| draft.id.clone())
            .chain(messages.iter().map(|entry| entry.id.clone()))
            .collect();
        reply.extend(
            streamed
                .into_iter()
                .filter(|(id, _)| !shown.contains(id))
                .map(|(id, content)| Draft { id, content }),
        );
    }
    Ok((!reply.is_empty()).then_some(reply))
}

pub(crate) async fn entries(
    transaction: &Transaction<'_>,
    agent: &AgentId,
    session_id: Option<&str>,
) -> Result<Vec<Entry>, StoreError> {
    Ok(transaction
        .query(HISTORY, &[&agent.as_str(), &session_id])
        .await?
        .iter()
        .map(|row| {
            let sent = row
                .get::<_, Option<Json<Value>>>("input")
                .and_then(|Json(input)| Sent::of(input));
            let (role, target, code): (String, Option<String>, Option<String>) =
                (row.get("role"), row.get("target"), row.get("code"));
            let data = row
                .get::<_, Option<Json<Value>>>("data")
                .map(|Json(data)| data);
            let words = target
                .as_deref()
                .filter(|_| role == "approval")
                .map(|target| {
                    words::words(
                        code.as_deref(),
                        target,
                        data.as_ref().unwrap_or(&Value::Null),
                    )
                });
            Entry {
                message_id: row.get("message_id"),
                turn_id: row.get("turn_id"),
                id: row.get("uid"),
                role,
                content: row.get("content"),
                timestamp: row.get("ts"),
                pointer: row
                    .get::<_, Option<Json<Pointer>>>("pointer")
                    .map(|Json(pointer)| pointer),
                question: row
                    .get::<_, Option<Json<Value>>>("question")
                    .map(|Json(question)| question),
                target,
                code,
                data,
                words,
                state: row.get("state"),
                answers: row.get("answers"),
                cause: row.get("cause"),
                resets_at: row.get("resets_at"),
                forwarded: row
                    .get::<_, Option<Json<Value>>>("forwarded")
                    .map(|Json(forwarded)| forwarded),
                text: sent.as_ref().map(|sent| sent.text.clone()),
                parts: sent.map(|sent| sent.parts),
                tools: None,
                outcome: None,
            }
        })
        .collect())
}

/// Puts each call an ended turn made on the first message of that turn after it, else on the turn's last message
/// up to it, which may be the message that made the call. A call that asked the person is left out: its question is shown in its place.
async fn with_tools(
    transaction: &Transaction<'_>,
    agent: &AgentId,
    session: &str,
    tools: &Tools,
    messages: &mut [Entry],
) -> Result<(), StoreError> {
    let asked: HashSet<&str> = messages
        .iter()
        .filter(|m| m.role != "user" && m.role != "assistant")
        .map(|m| m.id.as_str())
        .collect();
    let mut made: Vec<(i64, Uuid, f64, Used)> = Vec::new();
    for row in transaction
        .query(USED, &[&agent.as_str(), &session])
        .await?
    {
        let (message_id, turn_id, at): (i64, Uuid, f64) =
            (row.get("message_id"), row.get("turn_id"), row.get("ts"));
        if row.get::<_, String>("role") == "tool" {
            let call: Option<String> = row.get("tool_call_id");
            if let Some((.., started, used)) = made
                .iter_mut()
                .find(|(.., used)| Some(&used.call_id) == call.as_ref() && used.ms.is_none())
            {
                used.state = if row.get("failed") { "failed" } else { "done" };
                used.ms = Some(((at - *started).max(0.0) * 1000.0).round() as u64);
                used.found = row
                    .get::<_, Option<Json<Found>>>("found")
                    .map(|Json(found)| found);
            }
            continue;
        }
        let Some(Json(calls)) = row.get::<_, Option<Json<Vec<Call>>>>("tool_calls") else {
            continue;
        };
        for call in calls
            .iter()
            .filter(|call| !asked.contains(call.id.as_str()))
        {
            let named = tool_call(tools, call);
            made.push((
                message_id,
                turn_id,
                at,
                Used {
                    call_id: named.call_id,
                    tool_name: named.tool_name,
                    step: named.step.as_str(),
                    preview: named.preview,
                    state: "failed",
                    ms: None,
                    found: None,
                },
            ));
        }
    }
    for (message_id, turn_id, _, used) in made {
        let said = |m: &Entry| m.role == "assistant" && m.turn_id == Some(turn_id);
        let at = messages
            .iter()
            .position(|m| said(m) && m.message_id > message_id)
            .or_else(|| {
                messages
                    .iter()
                    .rposition(|m| said(m) && m.message_id <= message_id)
            });
        if let Some(at) = at {
            messages[at].tools.get_or_insert_with(Vec::new).push(used);
        }
    }
    Ok(())
}
