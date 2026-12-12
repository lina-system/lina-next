//! Notices: one-line agent notifications to the person (never a to-do or card, never touching a goal).

use serde_json::Value;
use tokio_postgres::types::ToSql;
use uuid::Uuid;

use crate::events;
use crate::store::{AgentId, StoreError, Transaction};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct NoticeId(pub Uuid);

const EVENT: &str = "INSERT INTO public.events (source, kind, id) VALUES ('goals', 'notice', $1)";

async fn lock(tx: &Transaction<'_>) -> Result<(), StoreError> {
    tx.execute(events::LOCK, &[]).await?;
    Ok(())
}

async fn event(tx: &Transaction<'_>, id: Uuid) -> Result<(), StoreError> {
    tx.execute(EVENT, &[&id.to_string()]).await?;
    Ok(())
}

async fn lock_exec_event(
    tx: &Transaction<'_>,
    sql: &str,
    params: &[&(dyn ToSql + Sync)],
    id: Uuid,
) -> Result<bool, StoreError> {
    lock(tx).await?;
    if tx.execute(sql, params).await? == 0 {
        return Ok(false);
    }
    event(tx, id).await?;
    Ok(true)
}

const ADD: &str = "INSERT INTO talk.notices (notice_id, agent, kind, data, sentence, item_id)
    VALUES ($1, $2, $3, $4, $5, $6)";
/// Claims owed notices (`sentence = ''`), skipping goals with queued/running turns so session requests run first.
const OWED: &str = "UPDATE talk.notices n SET sentence = ''
    WHERE n.agent = $1 AND n.sentence IS NULL
      AND NOT EXISTS (SELECT FROM goals.goals g JOIN talk.turns t ON t.conversation_id = g.conversation_id
                      WHERE g.goal_id = n.item_id AND t.state IN ('queued', 'running'))
    RETURNING n.notice_id, n.kind, n.data,
        (SELECT g.title FROM goals.goals g WHERE g.goal_id = n.item_id),
        (SELECT left(m.content, 300) FROM talk.messages m
             JOIN talk.conversations c ON m.conversation_id = c.conversation_id::text
         WHERE c.agent_id = n.agent AND c.kind = 'app' AND m.role = 'user' AND m.speaker = 'owner'
         ORDER BY m.message_id DESC LIMIT 1)";
const SAY: &str = "UPDATE talk.notices SET sentence = $2 WHERE notice_id = $1 AND sentence = ''";
const REFERENCE_OF: &str = "SELECT coalesce(
    (SELECT g.title FROM goals.goals g WHERE g.goal_id = $1),
    (SELECT left(m.content, 300) FROM talk.messages m
         JOIN talk.conversations c ON m.conversation_id = c.conversation_id::text
     WHERE c.agent_id = $2 AND c.kind = 'app' AND m.role = 'user' AND m.speaker = 'owner'
     ORDER BY m.message_id DESC LIMIT 1), '')";
const READ: &str =
    "UPDATE talk.notices SET read_at = now() WHERE notice_id = $1 AND read_at IS NULL";
/// Aliases target so subquery scans the full table, including same-`at` notices.
const READ_THROUGH: &str = "UPDATE talk.notices AS notice SET read_at = now()
    WHERE notice.read_at IS NULL
      AND notice.at <= (SELECT cursor.at FROM talk.notices AS cursor WHERE cursor.notice_id = $1)";
const KNOWN: &str = "SELECT FROM talk.notices WHERE notice_id = $1";
const DESK_SAVED: &str = "UPDATE talk.notices SET read_at = now()
    WHERE kind = 'desk_failing' AND data ->> 'run' = $1 AND read_at IS NULL RETURNING notice_id";

#[derive(Clone, Copy, Debug)]
pub enum Notice<'a> {
    Word(&'a str),
    SecretWrite(&'a Value),
    ToolFailing(&'a Value),
    ChannelFailing(&'a Value),
    ChannelSilent(&'a Value),
    DeskFailing(&'a Value),
}

impl<'a> Notice<'a> {
    fn row(self) -> (&'static str, Option<&'a Value>, Option<&'a str>) {
        match self {
            Notice::Word(sentence) => ("word", None, Some(sentence)),
            Notice::SecretWrite(data) => ("secret_write", Some(data), None),
            Notice::ToolFailing(data) => ("tool_failing", Some(data), None),
            Notice::ChannelFailing(data) => ("channel_failing", Some(data), None),
            Notice::ChannelSilent(data) => ("channel_silent", Some(data), None),
            Notice::DeskFailing(data) => ("desk_failing", Some(data), None),
        }
    }
}

/// Must run in the notice's agent's transaction so RLS exposes the goal and owner messages.
pub(crate) async fn notice_reference(
    transaction: &Transaction<'_>,
    item: Option<Uuid>,
    agent: &AgentId,
) -> Result<String, StoreError> {
    Ok(transaction
        .query_one(REFERENCE_OF, &[&item, &agent.as_str()])
        .await?
        .get(0))
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Reference {
    Title(String),
    Words(String),
}

#[derive(Clone, Debug)]
pub struct NoticeOwed {
    pub notice: NoticeId,
    pub agent: AgentId,
    pub kind: String,
    pub data: Value,
    pub reference: Reference,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum NoticeRead {
    Marked,
    Already,
    Unknown,
}

pub async fn notice_add(
    transaction: &Transaction<'_>,
    agent: &AgentId,
    notice: Notice<'_>,
    item: Option<Uuid>,
) -> Result<NoticeId, StoreError> {
    let (kind, data, sentence) = notice.row();
    lock(transaction).await?;
    let id = NoticeId(Uuid::new_v4());
    transaction
        .execute(
            ADD,
            &[&id.0, &agent.as_str(), &kind, &data, &sentence, &item],
        )
        .await?;
    event(transaction, id.0).await?;
    Ok(id)
}

/// Claims owed notices without an event (`''` and `NULL` read identically); runs in the agent's transaction.
pub async fn notices_owed(
    transaction: &Transaction<'_>,
    agent: &AgentId,
) -> Result<Vec<NoticeOwed>, StoreError> {
    lock(transaction).await?;
    Ok(transaction
        .query(OWED, &[&agent.as_str()])
        .await?
        .iter()
        .map(|row| NoticeOwed {
            notice: NoticeId(row.get(0)),
            agent: agent.clone(),
            kind: row.get(1),
            data: row.get(2),
            reference: match row.get::<_, Option<String>>(3) {
                Some(title) => Reference::Title(title),
                None => Reference::Words(row.get::<_, Option<String>>(4).unwrap_or_default()),
            },
        })
        .collect())
}

pub async fn notice_say(
    tx: &Transaction<'_>,
    notice: NoticeId,
    sentence: &str,
) -> Result<bool, StoreError> {
    lock_exec_event(tx, SAY, &[&notice.0, &sentence], notice.0).await
}

async fn mark_read(
    tx: &Transaction<'_>,
    sql: &str,
    notice: NoticeId,
) -> Result<NoticeRead, StoreError> {
    if lock_exec_event(tx, sql, &[&notice.0], notice.0).await? {
        return Ok(NoticeRead::Marked);
    }
    Ok(if tx.query_opt(KNOWN, &[&notice.0]).await?.is_some() {
        NoticeRead::Already
    } else {
        NoticeRead::Unknown
    })
}

pub async fn notice_read(tx: &Transaction<'_>, notice: NoticeId) -> Result<NoticeRead, StoreError> {
    mark_read(tx, READ, notice).await
}

/// A run's files reached the Desk, so the notice that said they had not is closed without the person (lina#581).
pub async fn notice_desk_saved(tx: &Transaction<'_>, run: Uuid) -> Result<(), StoreError> {
    lock(tx).await?;
    for row in tx.query(DESK_SAVED, &[&run.to_string()]).await? {
        event(tx, row.get(0)).await?;
    }
    Ok(())
}

pub async fn notices_read_through(
    tx: &Transaction<'_>,
    notice: NoticeId,
) -> Result<NoticeRead, StoreError> {
    mark_read(tx, READ_THROUGH, notice).await
}
