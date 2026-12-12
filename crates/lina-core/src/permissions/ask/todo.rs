//! To-dos opened from unanswered questions (`question:<conv>:<kind>:<version>[:<secret>]`) and decisions on the approval floor.

use std::time::SystemTime;

use serde::Serialize;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use uuid::Uuid;

use super::Question;
use crate::events;
use crate::goals::{self, EndedBy, NewTodo, OpenedBy};
use crate::store::{AgentId, StoreError, Transaction};
use crate::talk::point;
use crate::talk::shells::Shells;

pub const APPROVE: &str = "approve";
pub const REJECT: &str = "reject";
pub const KEEP: &str = "keep";
pub const CHANGE: &str = "change";

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Kind {
    Approval,
    Clarify,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Key {
    Question {
        kind: Kind,
        conversation: Uuid,
        content_version: String,
        secret: Option<String>,
    },
    Decision {
        id: i64,
    },
}

pub struct Todo {
    what: String,
    options: Vec<String>,
    recommend: String,
    judgement: bool,
    approval: Option<Value>,
    /// The question asks whether to do one act (lina#610).
    act: bool,
    key: Key,
}

pub fn secret(once_key: &str) -> Option<String> {
    match Key::parse(once_key)? {
        Key::Question { secret, .. } => secret,
        Key::Decision { .. } => None,
    }
}

pub struct Setting {
    pub conversation: Uuid,
    pub variable: String,
    pub value: Option<String>,
}

impl Setting {
    pub fn of(once_key: &str, words: &str) -> Option<Self> {
        let value = words.trim();
        if value.is_empty() {
            return None;
        }
        Some(Self {
            value: Some(value.to_owned()),
            ..Self::declined(once_key)?
        })
    }

    pub fn long_enough(&self) -> bool {
        self.value
            .as_ref()
            .is_none_or(|v| v.chars().count() >= crate::permissions::secrets::SHORTEST)
    }

    pub fn declined(once_key: &str) -> Option<Self> {
        let Key::Question {
            conversation,
            secret: Some(variable),
            ..
        } = Key::parse(once_key)?
        else {
            return None;
        };
        Some(Self {
            conversation,
            variable,
            value: None,
        })
    }

    pub fn set(self, shells: &Shells) {
        match &self.value {
            Some(value) => shells.set(self.conversation, &self.variable, value),
            None => shells.decline(self.conversation, &self.variable),
        }
    }
}

pub fn content_version(name: &str, arguments: &Value) -> String {
    let body = sorted(&json!({"name": name, "args": arguments})).to_string();
    format!("{:x}", Sha256::digest(body))
}

pub fn prefix(conversation: Uuid) -> String {
    format!("question:{conversation}:")
}

impl Kind {
    fn as_str(self) -> &'static str {
        match self {
            Kind::Approval => "approval",
            Kind::Clarify => "clarify",
        }
    }
}

impl Key {
    pub fn parse(once_key: &str) -> Option<Self> {
        if let Some(suffix) = once_key.strip_prefix("decision:") {
            return decision_id(suffix).map(|id| Self::Decision { id });
        }
        let rest = once_key.strip_prefix("question:")?;
        let (conversation, rest) = rest.split_once(':')?;
        let (kind, rest) = rest.split_once(':')?;
        // Content version is hex, so the first colon after it starts the variable (which may itself contain colons).
        let (content_version, secret) = match rest.split_once(':') {
            Some((cv, var)) => (cv, Some(var.to_owned())),
            None => (rest, None),
        };
        let kind = match kind {
            "approval" => Kind::Approval,
            "clarify" => Kind::Clarify,
            _ => return None,
        };
        Some(Self::Question {
            kind,
            conversation: conversation.parse().ok()?,
            content_version: content_version.to_owned(),
            secret,
        })
    }

    fn once_key(&self) -> String {
        match self {
            Self::Question {
                kind,
                conversation,
                content_version,
                secret,
            } => {
                let key = format!(
                    "{}{}:{content_version}",
                    prefix(*conversation),
                    kind.as_str()
                );
                secret
                    .as_ref()
                    .map_or(key.clone(), |var| format!("{key}:{var}"))
            }
            Self::Decision { id } => format!("decision:{id}"),
        }
    }
}

fn decision_id(s: &str) -> Option<i64> {
    (!s.is_empty()
        && s.bytes().all(|b| b.is_ascii_digit())
        && (s.len() == 1 || !s.starts_with('0')))
    .then(|| s.parse().ok())
    .flatten()
}

impl Todo {
    pub fn new(conversation: Uuid, name: &str, arguments: &Value, question: &Question) -> Self {
        let asked = question.asked();
        let approval = asked.target.map(|target| {
            let mut a = json!({"target": target});
            if let Some(c) = asked.code {
                a["code"] = json!(c);
            }
            if let Some(d) = asked.data {
                a["data"] = d;
            }
            a
        });
        Self {
            what: asked.what,
            options: asked.options,
            recommend: asked.recommend.unwrap_or_default(),
            judgement: asked.judgement,
            approval,
            act: asked.act.is_some(),
            key: Key::Question {
                kind: asked.kind,
                conversation,
                content_version: content_version(name, arguments),
                secret: asked.secret,
            },
        }
    }

    pub async fn open(
        &self,
        tx: &Transaction<'_>,
        keeper: &AgentId,
        asked_in: Uuid,
    ) -> Result<(), StoreError> {
        let Key::Question { conversation, .. } = &self.key else {
            return Ok(());
        };
        let once_key = self.key.once_key();
        // One question card at a time in a conversation: a second waits until the first ends (lina#112).
        let asking = matches!(
            &self.key,
            Key::Question {
                kind: Kind::Clarify,
                secret: None,
                ..
            }
        );
        // Under the goals lock, so a question asked at the same time sees this one's card (crate::goals::todo_open).
        tx.execute(events::LOCK, &[]).await?;
        let held = asking && query_bool(tx, CARD_OPEN, &[&prefix(*conversation)]).await?;
        let new = NewTodo {
            goal: None,
            task: None,
            what: &self.what,
            why: "",
            recommend: &self.recommend,
            material: "",
            once_key: Some(&once_key),
            options: &self.options,
            due: None,
            judgement: self.judgement,
            held,
            opened_by: OpenedBy::Agent,
        };
        if let Some(todo) = goals::todo_open(tx, keeper, new).await? {
            if let Some(approval) = &self.approval {
                goals::todo_approval(tx, todo, approval).await?;
            }
            if held {
                return Ok(());
            }
            // Outside the gate the question goes ahead on its recommendation when nobody answers in time (lina#112).
            let secret = matches!(
                &self.key,
                Key::Question {
                    secret: Some(_),
                    ..
                }
            );
            if self.approval.is_none() && !secret && !self.recommend.is_empty() {
                goals::todo_wait(tx, todo, SystemTime::now() + goals::question_wait()).await?;
            }
            point::card_asked_in(tx, *conversation, todo.0, asked_in).await?;
        }
        Ok(())
    }
}

/// `$3` is NULL for a secret answer, which is never stored.
const ANSWERED: &str = "UPDATE talk.tool_calls SET answer = $3, answered_at = now()
    WHERE conversation_id = $1 AND question ->> 'version' = $2 AND asked_at >= $4 AND answered_at IS NULL";
const ASKED_IN: &str =
    "SELECT DISTINCT conversation_id, question ->> 'kind', question ->> 'version'
    FROM talk.tool_calls WHERE turn_id = $1 AND question IS NOT NULL AND answered_at IS NULL";
const WITHDRAWN: &str = "SELECT calls.question ->> 'what'
    FROM talk.turns AS mine
        JOIN talk.turns AS stopped ON stopped.conversation_id = mine.conversation_id
            AND stopped.seq < mine.seq AND stopped.state = 'interrupted'
        JOIN talk.tool_calls AS calls ON calls.turn_id = stopped.turn_id
    WHERE mine.turn_id = $1 AND calls.question IS NOT NULL AND calls.answered_at IS NULL
        AND NOT EXISTS (SELECT FROM talk.turns AS later
            WHERE later.conversation_id = mine.conversation_id AND later.seq > stopped.seq
                AND later.seq < mine.seq AND later.state <> 'interrupted')
    ORDER BY stopped.seq, calls.asked_at, calls.call_id";

pub async fn answered(
    tx: &Transaction<'_>,
    once_key: &str,
    made: SystemTime,
    answer: &str,
) -> Result<(), StoreError> {
    if let Some(Key::Question {
        conversation,
        content_version,
        secret,
        ..
    }) = Key::parse(once_key)
    {
        let answer = secret.is_none().then_some(answer);
        tx.execute(ANSWERED, &[&conversation, &content_version, &answer, &made])
            .await?;
    }
    Ok(())
}

/// The person's earlier answer to this question in this conversation, when it is asked again (lina#766). A question
/// at the gate is always asked: a judgement, a question about an act (its yes grants the act only from the card), and
/// a secret.
pub async fn answered_before(
    tx: &Transaction<'_>,
    todo: &Todo,
) -> Result<Option<String>, StoreError> {
    let Key::Question {
        kind: Kind::Clarify,
        conversation,
        secret: None,
        ..
    } = &todo.key
    else {
        return Ok(None);
    };
    if todo.judgement || todo.approval.is_some() || todo.act {
        return Ok(None);
    }
    goals::question_answered_before(
        tx,
        &prefix(*conversation),
        &todo.key.once_key(),
        &todo.what,
        &todo.options,
    )
    .await
}

/// An open clarification card of the conversation is shown (`$1` its question prefix); a secret's card is not one.
const CARD_OPEN: &str = "SELECT EXISTS (SELECT FROM goals.todos WHERE state = 'open' AND shown_at IS NOT NULL
    AND starts_with(once_key, $1 || 'clarify:') AND split_part(substr(once_key, length($1) + 9), ':', 2) = '')";
const NEXT_HELD: &str = "UPDATE goals.todos SET shown_at = now() WHERE todo_id = (
        SELECT todo_id FROM goals.todos WHERE state = 'open' AND shown_at IS NULL
            AND starts_with(once_key, $1 || 'clarify:')
        ORDER BY created_at, todo_id LIMIT 1)
    RETURNING todo_id, recommend";

async fn query_bool(
    tx: &Transaction<'_>,
    sql: &str,
    params: &[&(dyn tokio_postgres::types::ToSql + Sync)],
) -> Result<bool, StoreError> {
    Ok(tx.query_one(sql, params).await?.get(0))
}

/// Once a clarification card of a conversation ends, shows the question held behind it, if any, and starts its wait
/// (lina#112: one question card at a time, and its wait counts from when it is shown).
pub async fn show_next(tx: &Transaction<'_>, once_key: &str) -> Result<(), StoreError> {
    let Some(Key::Question {
        kind: Kind::Clarify,
        conversation,
        secret: None,
        ..
    }) = Key::parse(once_key)
    else {
        return Ok(());
    };
    let questions = prefix(conversation);
    if query_bool(tx, CARD_OPEN, &[&questions]).await? {
        return Ok(());
    }
    let Some(row) = tx.query_opt(NEXT_HELD, &[&questions]).await? else {
        return Ok(());
    };
    let (todo, recommend): (Uuid, String) = (row.get(0), row.get(1));
    if !recommend.is_empty() {
        goals::todo_wait(
            tx,
            goals::TodoId(todo),
            SystemTime::now() + goals::question_wait(),
        )
        .await?;
    }
    point::card(tx, conversation, todo).await?;
    Ok(())
}

const OPEN_HERE: &str = "SELECT todo_id, once_key, options, recommend, shown_at IS NOT NULL, what
    FROM goals.todos WHERE state = 'open' AND starts_with(once_key, $1) ORDER BY created_at, todo_id";

/// A question that went ahead on its recommendation when the person's next message did not answer it.
pub struct WentAhead {
    pub todo: goals::TodoId,
    pub what: String,
    pub recommend: String,
}

/// The person's next message in `conversation`, against its open questions (lina#112, the explicit answers of
/// lina#134). A clarification question shown on a card is answered only by a message sent as a reply to it (`item`)
/// or one whose whole text is one of its options, by label or number, when no other open card has that option. Any
/// other message ends its wait: it goes ahead on its recommendation, which the turn is told. An approval card, a
/// secret's card and one not shown yet are left as they are: an approval card ends only on its own approve or reject
/// (lina#772), whatever the message says or whichever card it replies to.
pub async fn heard(
    tx: &Transaction<'_>,
    conversation: Uuid,
    item: Option<Uuid>,
    words: &str,
) -> Result<Vec<WentAhead>, StoreError> {
    let rows = tx.query(OPEN_HERE, &[&prefix(conversation)]).await?;
    let said = words.trim();
    let matches = |options: &[String]| -> Option<String> {
        let by_number = said
            .parse::<usize>()
            .ok()
            .filter(|n| (1..=options.len()).contains(n));
        by_number
            .map(|n| options[n - 1].clone())
            .or_else(|| options.iter().find(|o| o.as_str() == said).cloned())
    };
    let shown_clarify = |r: &tokio_postgres::Row| {
        r.get::<_, bool>(4)
            && matches!(
                Key::parse(r.get(1)),
                Some(Key::Question {
                    kind: Kind::Clarify,
                    secret: None,
                    ..
                })
            )
    };
    let labelled = rows
        .iter()
        .filter(|r| shown_clarify(r) && matches(&r.get::<_, Vec<String>>(2)).is_some())
        .count();
    let mut went = Vec::new();
    for r in &rows {
        let todo = goals::TodoId(r.get(0));
        match Key::parse(r.get(1)) {
            Some(Key::Question {
                secret: Some(_), ..
            })
            | Some(Key::Question {
                kind: Kind::Approval,
                ..
            }) => continue,
            _ if !shown_clarify(r) => continue,
            _ => {}
        }
        let option = matches(&r.get::<_, Vec<String>>(2)).filter(|_| labelled == 1);
        let answer = match (item == Some(todo.0), option) {
            (true, _) => Some(words.to_owned()),
            (false, Some(option)) => Some(option),
            (false, None) => None,
        };
        if let Some(answer) = answer {
            goals::todo_close(tx, todo, Some(&answer), EndedBy::Person, None).await?;
        } else if goals::todo_default(tx, todo, goals::Ending::Heard)
            .await?
            .is_some()
        {
            went.push(WentAhead {
                todo,
                what: r.get(5),
                recommend: r.get(3),
            });
        }
    }
    Ok(went)
}

/// What the turn after a message that did not answer an open question is told about it.
pub fn went_ahead_note(went: &[WentAhead]) -> Option<String> {
    let lines: Vec<String> = went
        .iter()
        .map(|w| {
            format!(
                "\"{}\" went ahead on your recommendation: {}.",
                w.what, w.recommend
            )
        })
        .collect();
    (!lines.is_empty()).then(|| {
        format!(
            "The person's message did not answer your open question, so {} If the message means another answer, follow \
             the message.",
            lines.join(" ")
        )
    })
}

/// Closes open to-dos from an interrupted turn so later answers cannot fire or grant.
pub async fn withdraw(tx: &Transaction<'_>, turn: Uuid) -> Result<(), StoreError> {
    for asked in tx.query(ASKED_IN, &[&turn]).await? {
        let (kind, version): (&str, &str) = (asked.get(1), asked.get(2));
        let once_key = format!("{}{kind}:{version}", prefix(asked.get(0)));
        for todo in goals::todos_raised(tx, &once_key).await? {
            goals::todo_close(tx, todo, None, EndedBy::Core, None).await?;
        }
    }
    Ok(())
}

pub async fn withdrawn(tx: &Transaction<'_>, turn: Uuid) -> Result<Option<String>, StoreError> {
    let asked = tx.query(WITHDRAWN, &[&turn]).await?;
    if asked.is_empty() {
        return Ok(None);
    }
    let mut note = "The person stopped the turn while these questions were open, so they are withdrawn, no answer \
                    to them will come, and their calls did not run. Do not ask them again unless the person brings \
                    them up:"
        .to_owned();
    for row in &asked {
        note.push_str("\n- ");
        note.push_str(row.get(0));
    }
    Ok(Some(note))
}

fn sorted(value: &Value) -> Value {
    match value {
        Value::Object(map) => {
            let mut keys: Vec<&String> = map.keys().collect();
            keys.sort();
            Value::Object(
                keys.into_iter()
                    .map(|k| (k.clone(), sorted(&map[k])))
                    .collect(),
            )
        }
        Value::Array(items) => Value::Array(items.iter().map(sorted).collect()),
        other => other.clone(),
    }
}
