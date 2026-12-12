//! Conversation rows, turn queue, lifecycle state transitions, and history.

pub(crate) mod attempts;
pub(crate) mod awaiting;
mod compact;
pub(crate) mod desk_notice;
pub mod failure;
pub(crate) mod frames;
pub(crate) mod history;
pub(crate) mod input;
mod notice;
pub(crate) mod picture;
pub mod point;
pub(crate) mod references;
pub(crate) mod repeats;
pub(crate) mod run;
pub(crate) mod running;
pub(crate) mod shells;
pub(crate) mod speech;
pub(crate) mod split;
pub(crate) mod steer;
pub mod subagent;
pub(crate) mod tool_notice;

pub(crate) use notice::notice_reference;
pub use notice::{
    Notice, NoticeId, NoticeOwed, NoticeRead, Reference, notice_add, notice_desk_saved,
    notice_read, notice_say, notices_owed, notices_read_through,
};

use std::path::PathBuf;

use serde_json::{Map, Value, json};
use tokio::sync::mpsc::UnboundedSender;
use tokio_postgres::Row;
use uuid::Uuid;

use crate::events;
use crate::goals::session as goal;
use crate::memory::briefing;
use crate::model::{self, with_images};
use crate::permissions::ask::todo;
use crate::prompt;
use crate::store::{AgentId, Store, StoreError, Transaction, report};
use crate::wire::lines::Conversation;
use failure::Failure;
use frames::Frame;
use input::Input;
use point::{Pointer, PointerKind};

const AGENT: &str = "SELECT model, reasoning_effort, persona, timezone, display_name, specialty, workdir, context_window
     FROM world.agents WHERE agent_id = $1 AND model IS NOT NULL AND deleted_at IS NULL";
const CREATE_CONVERSATION: &str =
    "INSERT INTO talk.conversations (conversation_id, agent_id, kind, system_prompt)
     VALUES ($1, $2, 'app', $3) ON CONFLICT (agent_id) WHERE kind = 'app' DO NOTHING";
const CONVERSATION: &str =
    "SELECT conversation_id FROM talk.conversations WHERE agent_id = $1 AND kind = 'app'";
/// Serializes turn `seq` order with commit order within a conversation.
const LOCK_CONVERSATION: &str =
    "SELECT conversation_id FROM talk.conversations WHERE conversation_id = $1 FOR UPDATE";
const QUEUE_TURN: &str =
    "INSERT INTO talk.turns (turn_id, agent_id, conversation_id, state, model, reasoning_effort)
     VALUES ($1, $2, $3, 'queued', $4, $5)";
const FIRST_LINE: &str = "SELECT $1::text || ' ' || to_char(now() AT TIME ZONE $2::text, 'YYYY-MM-DD HH24:MI') || ' ' || $2";
const USER_MESSAGE: &str = "INSERT INTO talk.messages (uid, source, agent_id, session_id, conversation_id, turn_id,
                                 role, speaker, scope, content, content_sha256, ts, native)
     VALUES ($1, 'agent', $2, $3, $3, $4, 'user', $5, 'agent', $6, encode(sha256(convert_to($6, 'UTF8')), 'hex'), now(), $7)";
const PAUSED: &str = "SELECT system_prompt FROM talk.conversations AS c
     WHERE conversation_id = $1 AND NOT EXISTS (SELECT FROM talk.turns AS t
         WHERE t.conversation_id = c.conversation_id AND t.ended_at > now() - make_interval(secs => $2))";
const RENDERED: &str =
    "UPDATE talk.conversations SET system_prompt = $2 WHERE conversation_id = $1";
const UNKNOWN: &str =
    "UPDATE talk.tool_calls SET state = 'unknown' WHERE turn_id = $1 AND state = 'staged'";
const START_TURN: &str =
    "UPDATE talk.turns SET state = 'running' WHERE turn_id = $1 AND state = 'queued'";
const COMPLETE: &str = "UPDATE talk.turns SET state = 'complete', usage = $2, ended_at = now()
     WHERE turn_id = $1 AND state = 'running'";
/// Includes `queued`: a turn can fail or be stopped before starting.
const FAIL: &str = "UPDATE talk.turns SET state = 'failed', error = $2, cause = $3, resets_at = $4, ended_at = now()
     WHERE turn_id = $1 AND state IN ('queued', 'running')";
const INTERRUPT: &str = "UPDATE talk.turns SET state = 'interrupted', ended_at = now()
     WHERE turn_id = $1 AND state IN ('queued', 'running')";
/// Excludes internal notes and goal digests; goal wakes may have none.
const LAST: &str = "SELECT uid FROM talk.messages
     WHERE turn_id = $1 AND (native ?| array['skills', 'machines', 'hook', 'note', 'forwarded']) IS NOT TRUE
         AND (role = 'user' OR (role = 'assistant' AND content <> ''))
     ORDER BY message_id DESC LIMIT 1";
const SEEN: &str = "SELECT (SELECT speaker FROM talk.messages WHERE uid = $1),
         EXISTS (SELECT FROM talk.turns WHERE turn_id = $2)";
const KIND: &str = "SELECT kind FROM talk.conversations WHERE conversation_id = $1";

/// What the store holds under a message id a client made.
pub(crate) enum Seen {
    Fresh,
    /// The owner's message with this id is stored: a repeat of it.
    Owner,
    /// The id names a turn or a message that is not the owner's.
    Other,
}

pub(crate) enum Admission {
    Admitted(Turn),
    UnknownAgent,
    /// The message tries again one this conversation does not hold as the person's.
    UnknownRetry,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum Kind {
    App,
    Goal,
}

#[derive(Clone, Copy)]
pub(crate) struct Target {
    pub(crate) conversation: Option<Uuid>,
    pub(crate) item: Option<Uuid>,
}

pub struct Turn {
    pub agent: AgentId,
    pub conversation: Uuid,
    pub id: Uuid,
    pub message: String,
    pub content: String,
}

impl Turn {
    pub(crate) async fn scoped<R>(
        &self,
        store: &Store,
        work: impl AsyncFnOnce(&Transaction<'_>) -> Result<R, StoreError>,
    ) -> Result<R, StoreError> {
        store.scoped(&self.agent, work).await
    }

    pub(crate) fn session(&self) -> Conversation {
        Conversation {
            agent: self.agent.clone(),
            id: self.conversation,
        }
    }
}

pub(crate) fn uid(agent: &AgentId) -> String {
    opening(agent, Uuid::new_v4())
}

/// Opening message uid of turn `id`, used so steers can name the message before storage.
/// The person's message of this conversation a new try names by its client id (crate::talk::attempts).
const RETRIED: &str = "SELECT message_id FROM talk.messages
    WHERE agent_id = $1 AND uid = $2 AND conversation_id = $3 AND role = 'user' AND speaker = 'owner'";

pub(crate) fn opening(agent: &AgentId, id: Uuid) -> String {
    format!("agent:{}:{}", agent.as_str(), id.simple())
}

/// Dropped receivers do not stop the running turn.
pub(crate) fn send(frames: &UnboundedSender<Frame>, frame: Frame) {
    let _ = frames.send(frame);
}

pub(crate) fn end_frames(frames: &UnboundedSender<Frame>, frame: Frame) {
    send(frames, frame);
    send(frames, Frame::Done);
}

pub(crate) fn pointed(
    frames: &UnboundedSender<Frame>,
    message: String,
    pointer: Pointer,
    content: &str,
    call_id: Option<String>,
) {
    send(
        frames,
        Frame::MessageStarted {
            id: message.clone(),
            pointer: Some(pointer),
            call_id,
        },
    );
    send(
        frames,
        Frame::AssistantCompleted {
            message_id: message,
            content: content.to_owned(),
        },
    );
}

pub(crate) async fn agent(
    tx: &Transaction<'_>,
    agent: &AgentId,
) -> Result<Option<Row>, StoreError> {
    Ok(tx.query_opt(AGENT, &[&agent.as_str()]).await?)
}

pub(crate) async fn app_conversation(
    tx: &Transaction<'_>,
    agent: &AgentId,
    row: &Row,
) -> Result<Uuid, StoreError> {
    if let Some(found) = tx.query_opt(CONVERSATION, &[&agent.as_str()]).await? {
        return Ok(found.get(0));
    }
    let system = system(tx, agent, row).await?;
    tx.execute(
        CREATE_CONVERSATION,
        &[&Uuid::new_v4(), &agent.as_str(), &system],
    )
    .await?;
    Ok(tx.query_one(CONVERSATION, &[&agent.as_str()]).await?.get(0))
}

pub(crate) async fn system(
    tx: &Transaction<'_>,
    agent: &AgentId,
    row: &Row,
) -> Result<String, StoreError> {
    Ok(prompt::system(
        agent.as_str(),
        row.get("display_name"),
        row.get("specialty"),
        row.get("persona"),
        &briefing::render(tx, agent).await?,
    ))
}

/// Who a user-role row is from. The owner's row is written only from an [`Input`], so every owner row keeps its client
/// and its parts; the core writes its own words under an [`Opener`] and never carries images.
#[derive(Clone, Copy)]
pub(crate) enum Said<'a> {
    Owner(&'a Input),
    Core(Opener, &'a str),
}

#[derive(Clone, Copy)]
pub(crate) enum Opener {
    Routine,
    Goal,
    Note,
}

impl Opener {
    fn label(self) -> &'static str {
        match self {
            Self::Routine => "[LINA routine]",
            Self::Goal => "[LINA goal]",
            Self::Note => "[LINA note]",
        }
    }
}

impl<'a> Said<'a> {
    fn label(self) -> &'static str {
        match self {
            Self::Owner(_) => "[LINA app]",
            Self::Core(opener, _) => opener.label(),
        }
    }

    fn speaker(self) -> &'static str {
        match self {
            Self::Owner(_) => "owner",
            Self::Core(..) => "gateway",
        }
    }

    fn words(self) -> &'a str {
        match self {
            Self::Owner(input) => input.words(),
            Self::Core(_, words) => words,
        }
    }

    fn images(self) -> &'a [String] {
        match self {
            Self::Owner(input) => input.images(),
            Self::Core(..) => &[],
        }
    }
}

pub(crate) fn pointing(item: Option<Uuid>) -> Option<Value> {
    item.map(|item| json!({"ref": Pointer::to(PointerKind::Item, item.to_string())}))
}

pub(crate) async fn queue_turn(
    tx: &Transaction<'_>,
    agent: &AgentId,
    row: &Row,
    conversation: Uuid,
    id: Uuid,
) -> Result<Turn, StoreError> {
    tx.execute(LOCK_CONVERSATION, &[&conversation]).await?;
    let (model, effort): (&str, &str) = (row.get("model"), row.get("reasoning_effort"));
    tx.execute(
        QUEUE_TURN,
        &[&id, &agent.as_str(), &conversation, &model, &effort],
    )
    .await?;
    Ok(Turn {
        agent: agent.clone(),
        conversation,
        id,
        message: opening(agent, id),
        content: String::new(),
    })
}

/// `native` holds the members a caller adds to the row (a pointer, the to-dos an answer ended); an owner's row also keeps
/// the client and parts of its input.
pub(crate) async fn queue(
    tx: &Transaction<'_>,
    agent: &AgentId,
    row: &Row,
    conversation: Uuid,
    id: Uuid,
    said: Said<'_>,
    native: Option<Value>,
) -> Result<Turn, StoreError> {
    let mut turn = queue_turn(tx, agent, row, conversation, id).await?;
    let tz = row.get("timezone");
    turn.content = insert_message(tx, &turn, &turn.message, tz, said, native).await?;
    Ok(turn)
}

async fn add_user_msg(
    tx: &Transaction<'_>,
    uid: &str,
    turn: &Turn,
    speaker: &str,
    content: &str,
    native: &Option<Value>,
) -> Result<(), StoreError> {
    let conv = turn.conversation.to_string();
    tx.execute(
        USER_MESSAGE,
        &[
            &uid,
            &turn.agent.as_str(),
            &conv,
            &turn.id,
            &speaker,
            &content,
            native,
        ],
    )
    .await?;
    Ok(())
}

/// The one writer of a user-role row. Its native column is the image parts, then `native`, then an owner's input. An
/// owner's forwarded text is a second row of the turn right after it, spoken by `outside`: the turn's opening joins both
/// for the model.
pub(crate) async fn insert_message(
    tx: &Transaction<'_>,
    turn: &Turn,
    uid: &str,
    timezone: &str,
    said: Said<'_>,
    native: Option<Value>,
) -> Result<String, StoreError> {
    let first: String = tx
        .query_one(FIRST_LINE, &[&said.label(), &timezone])
        .await?
        .get(0);
    let (content, parts) = with_images(
        format!("{first}\n\n{}", said.words()),
        said.images().to_vec(),
    );
    let owner = match said {
        Said::Owner(input) => Some(input.native()),
        Said::Core(..) => None,
    };
    let mut members = Map::new();
    for set in [parts, native, owner] {
        if let Some(Value::Object(set)) = set {
            members.extend(set);
        }
    }
    let native = (!members.is_empty()).then_some(Value::Object(members));
    add_user_msg(tx, uid, turn, said.speaker(), &content, &native).await?;
    if let Said::Owner(input) = said
        && let Some(block) = input.outside()
    {
        let native = Some(json!({"forwarded": input.forwarded()}));
        add_user_msg(
            tx,
            &self::uid(&turn.agent),
            turn,
            "outside",
            &block,
            &native,
        )
        .await?;
    }
    Ok(content)
}

pub(crate) fn words(content: &str) -> &str {
    content
        .split_once("\n\n")
        .map_or(content, |(_, words)| words)
}

pub(crate) async fn insert_note(
    tx: &Transaction<'_>,
    turn: &Turn,
    content: &str,
    native: Value,
) -> Result<(), StoreError> {
    add_user_msg(
        tx,
        &uid(&turn.agent),
        turn,
        "gateway",
        content,
        &Some(native),
    )
    .await
}

/// Looks for a client-made id among the agent's rows. A steer that took the id is found in memory until its row commits,
/// so asking memory first leaves no moment in which neither holds it.
pub(crate) async fn seen(store: &Store, agent: &AgentId, id: Uuid) -> Result<Seen, StoreError> {
    store
        .scoped(agent, async |tx| {
            let row = tx.query_one(SEEN, &[&opening(agent, id), &id]).await?;
            let speaker: Option<&str> = row.get(0);
            Ok(match speaker {
                Some("owner") => Seen::Owner,
                Some(_) => Seen::Other,
                None if row.get(1) => Seen::Other,
                None => Seen::Fresh,
            })
        })
        .await
}

/// Admits an owner turn, settling the open questions of its conversation with the words of `input` (crate::permissions::ask::todo::heard).
pub(crate) async fn admit(
    store: &Store,
    agent: &AgentId,
    target: Target,
    id: Uuid,
    input: &Input,
    retry_of: Option<Uuid>,
) -> Result<Admission, StoreError> {
    store
        .scoped(agent, async |tx| {
            let Some(row) = self::agent(tx, agent).await? else {
                return Ok(Admission::UnknownAgent);
            };
            let conversation = match target.conversation {
                Some(c) => c,
                None => app_conversation(tx, agent, &row).await?,
            };
            let retried = match retry_of {
                Some(earlier) => {
                    let found = tx
                        .query_opt(
                            RETRIED,
                            &[
                                &agent.as_str(),
                                &opening(agent, earlier),
                                &conversation.to_string(),
                            ],
                        )
                        .await?;
                    match found {
                        Some(row) => Some(row.get::<_, i64>(0)),
                        None => return Ok(Admission::UnknownRetry),
                    }
                }
                None => None,
            };
            // Settle open questions before locking the conversation (goals mutations take the events lock first).
            let went = todo::heard(tx, conversation, target.item, input.words()).await?;
            let mut native = pointing(target.item);
            if let Some(earlier) = retried {
                native.get_or_insert_with(|| json!({}))["retry_of"] = json!(earlier);
            }
            let turn = match goal::of_conversation(tx, conversation).await? {
                Some(goal) => goal::admit_words(tx, &goal, &row, id, input, native).await?,
                None => {
                    queue(
                        tx,
                        agent,
                        &row,
                        conversation,
                        id,
                        Said::Owner(input),
                        native,
                    )
                    .await?
                }
            };
            if let Some(note) = todo::went_ahead_note(&went) {
                let ids: Vec<Uuid> = went.iter().map(|w| w.todo.0).collect();
                insert_note(tx, &turn, &note, json!({"went_ahead": ids})).await?;
            }
            Ok(Admission::Admitted(turn))
        })
        .await
}

pub(crate) async fn kind(tx: &Transaction<'_>, turn: &Turn) -> Result<Kind, StoreError> {
    Ok(
        match tx.query_one(KIND, &[&turn.conversation]).await?.get(0) {
            "goal" => Kind::Goal,
            _ => Kind::App,
        },
    )
}

pub(crate) async fn begin(tx: &Transaction<'_>, turn: &Turn) -> Result<(), StoreError> {
    tx.execute(START_TURN, &[&turn.id]).await?;
    Ok(())
}

/// Refreshes the stored system prompt if the conversation has been idle longer than the prompt cache life.
pub(crate) async fn keep_prompt(tx: &Transaction<'_>, turn: &Turn) -> Result<(), StoreError> {
    let life = model::CACHE_LIFE.as_secs_f64();
    let Some(stored) = tx.query_opt(PAUSED, &[&turn.conversation, &life]).await? else {
        return Ok(());
    };
    let Some(row) = agent(tx, &turn.agent).await? else {
        return Ok(());
    };
    let system = system(tx, &turn.agent, &row).await?;
    if system != stored.get::<_, &str>(0) {
        tx.execute(RENDERED, &[&turn.conversation, &system]).await?;
    }
    Ok(())
}

pub(crate) async fn complete(
    tx: &Transaction<'_>,
    turn: &Turn,
    usage: &Option<Value>,
) -> Result<bool, StoreError> {
    Ok(tx.execute(COMPLETE, &[&turn.id, usage]).await? == 1)
}
pub(crate) async fn interrupted(tx: &Transaction<'_>, turn: &Turn) -> Result<bool, StoreError> {
    Ok(tx.execute(INTERRUPT, &[&turn.id]).await? == 1)
}
pub(crate) async fn last(tx: &Transaction<'_>, turn: &Turn) -> Result<Option<String>, StoreError> {
    Ok(tx.query_opt(LAST, &[&turn.id]).await?.map(|r| r.get(0)))
}

pub(crate) async fn fail(store: &Store, turn: &Turn, failure: &Failure) {
    let res = turn
        .scoped(store, async |tx| {
            tx.execute(UNKNOWN, &[&turn.id]).await?;
            if tx
                .execute(
                    FAIL,
                    &[
                        &turn.id,
                        &failure.text,
                        &failure.cause.name(),
                        &failure.cause.resets(),
                    ],
                )
                .await?
                == 1
            {
                events::append(tx, &turn.agent).await?;
            }
            Ok(())
        })
        .await;
    if let Err(error) = res {
        report(&error);
    }
}

pub(crate) async fn conversation(
    store: &Store,
    agent: &AgentId,
) -> Result<Option<Uuid>, StoreError> {
    store
        .scoped(agent, async |tx| {
            let Some(row) = self::agent(tx, agent).await? else {
                return Ok(None);
            };
            Ok(Some(app_conversation(tx, agent, &row).await?))
        })
        .await
}

pub(crate) async fn workspace(
    store: &Store,
    agent: &AgentId,
) -> Result<Option<(Option<PathBuf>, usize)>, StoreError> {
    store
        .scoped(agent, async |tx| {
            Ok(self::agent(tx, agent).await?.map(|r| {
                (
                    r.get::<_, Option<String>>("workdir").map(PathBuf::from),
                    usize::try_from(r.get::<_, i32>("context_window")).unwrap_or(0),
                )
            }))
        })
        .await
}
