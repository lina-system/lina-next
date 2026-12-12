//! What the core answers one engine session of a conversation's turn (docs/core/engine.md): the result of each host
//! tool it runs, and the verdict on each call of the engine's own tools. A call that needs the person never waits: its
//! question becomes a card, the person's to-do (crate::permissions::ask::todo), and their answer comes as a new turn
//! (crate::serve::items). An approval given there is a stored grant (crate::permissions::ask::grant) that lets the call through
//! once when it comes again.
//!
//! Before a command it lets run deletes or writes over files, or a file tool writes an instruction file or a file in
//! `.git` or `.ssh`, the core keeps a copy and writes a decision row whose undo handle names it (crate::permissions::keep, crate::permissions::decision). When the call's result line comes,
//! the row records how the kept paths looked then, which an undo compares with.
//!
//! Each host tool call and each engine call that opened a card or used a grant has a row of `talk.tool_calls`
//! under the model's call id: the history reads its question from it (crate::talk::history) and the record of secret
//! uses its agent (crate::permissions::secret_use). A row never says `writes`: the engine closes a cut-off call with a line
//! of its own, so recovery (talk.recover_turns) must add none.

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::Mutex;

use serde_json::{Value, json};
use tokio_postgres::types::{Json, ToSql};
use uuid::Uuid;

use crate::permissions::ask::todo::{self, Todo, content_version};
use crate::permissions::ask::{Question, act_key, grant};
use crate::permissions::decision;
use crate::permissions::floor;
use crate::permissions::keep::{self, Place, Unkept};
use crate::permissions::policy::{self, Roots, Rule, command, write};
use crate::permissions::redact;
use crate::store::{AgentId, Store, StoreError, Transaction, report};
use crate::talk::subagent;
use crate::tools::Tools;
use crate::wire::frame::{Ask, Call, Verdict};
use crate::wire::landlock;
use crate::wire::lines::{self, Derived};
use crate::wire::servers::Access;

pub const CARD: &str = "This call did not run: it needs the person's yes. A card now asks them, and their answer \
                        comes as a new message. Do not ask again, and do not try another way to the same end. End \
                        the turn now.";

/// The result of a question the person already answered in this conversation (lina#766).
pub const ANSWERED_BEFORE: &str = "The person already answered this question in this conversation, and no card was opened: go on with \
their answer.";

pub const ASKED: &str = "The question is now a card for the person, and their answer comes as a new message. Do not \
                         ask again. End the turn now.";

const UNKEPT: &str = "This call did not run: the core could not store its record of it.";

/// A call id comes from the model. One the conversation has already keeps its first row.
const STAGE: &str =
    "INSERT INTO talk.tool_calls (conversation_id, call_id, agent_id, turn_id, state, tool_name)
    VALUES ($1, $2, $3, $4, 'staged', $5) ON CONFLICT DO NOTHING";

const STAGE_APPROVED: &str = "INSERT INTO talk.tool_calls
        (conversation_id, call_id, agent_id, turn_id, state, tool_name)
    VALUES ($1, CASE WHEN EXISTS (
        SELECT FROM talk.tool_calls WHERE conversation_id = $1 AND call_id = $2 AND turn_id <> $4
            AND question ->> 'version' = $6 AND question ->> 'kind' = 'approval'
        ) THEN $2 || ':' || $4::uuid::text ELSE $2 END, $3, $4, 'staged', $5)
    RETURNING call_id";

/// What the call asked the person, with the content version its to-do is keyed by (crate::permissions::ask::todo::answered). A call
/// of the engine's own tools has no row yet and gets one that is done: it did not run. The time is the statement's,
/// never before the creation of the to-do that was open for it.
const QUESTION: &str = "INSERT INTO talk.tool_calls AS calls
        (conversation_id, call_id, agent_id, turn_id, state, tool_name, question, asked_at)
    VALUES ($1, $2, $3, $4, 'done', $5, $6, clock_timestamp())
    ON CONFLICT (conversation_id, call_id)
        DO UPDATE SET question = excluded.question, asked_at = excluded.asked_at
        WHERE calls.turn_id = excluded.turn_id";

const DONE: &str = "UPDATE talk.tool_calls SET state = 'done'
    WHERE conversation_id = $1 AND call_id = $2 AND turn_id = $3 AND state = 'staged'";

/// A call a stopped or failed turn left with no result.
const UNKNOWN: &str =
    "UPDATE talk.tool_calls SET state = 'unknown' WHERE turn_id = $1 AND state = 'staged'";

pub struct Host<'a> {
    pub store: &'a Store,
    pub agent: &'a AgentId,
    pub conversation: Uuid,
    pub turn: Uuid,
    pub tools: Tools,
    /// The folder the engine runs in, against which its relative paths resolve.
    pub workdir: PathBuf,
    /// The LINA home, whose credential stores no tool reads.
    pub home: PathBuf,
    /// The access of each MCP server the turn was given.
    pub servers: BTreeMap<String, Access>,
    /// The conversation's scratch folder, the one folder its commands may write to; None for a turn that has none.
    pub scratch: Option<PathBuf>,
    /// The agent's role, whose skills are the ones the engine's tools may read.
    pub role: String,
    /// Granted calls and kept copies that await the engine's result line.
    pub settling: Mutex<Vec<Settling>>,
}

pub struct Settling {
    call: String,
    pending: Pending,
}

enum Pending {
    Granted(String),
    Kept(i64, keep::Handle),
}

impl Host<'_> {
    /// The `tool_result` of a host tool call: its result object as JSON, and whether it has a top-level `error`.
    /// The call's row is stored before the tool runs, which a secret use needs, and is done after its result.
    pub async fn tool_call(&self, call: &Call) -> (String, bool) {
        if call.subagent {
            let result = self.subagent_answer(call).await;
            let is_error = result.get("error").is_some();
            return (self.tools.fit(&call.tool, result.to_string()), is_error);
        }
        let arguments = Value::Object(call.arguments.clone());
        let question = self.tools.question(&call.tool, &arguments);
        let staged = match &question {
            Some(q @ Question::Approval { .. }) => {
                self.stage_or_ask(&call.call, &call.tool, &arguments, &[], q)
                    .await
            }
            _ => {
                self.scoped(async |tx| {
                    tx.execute(
                        STAGE,
                        &[
                            &self.conversation,
                            &call.call,
                            &self.agent.as_str(),
                            &self.turn,
                            &call.tool,
                        ],
                    )
                    .await?;
                    Ok(Some(call.call.clone()))
                })
                .await
            }
        };
        let result = match staged {
            Ok(None) => json!({"error": CARD}),
            Ok(Some(record)) => {
                let result = match question {
                    Some(q @ Question::Clarify { .. }) => self.clarify(call, &arguments, &q).await,
                    _ => self.tools.run(&call.tool, &arguments, &record).await,
                };
                self.write(DONE, &[&self.conversation, &record, &self.turn])
                    .await;
                result
            }
            Err(error) => unkept(&error),
        };
        let is_error = result.get("error").is_some();
        (self.tools.fit(&call.tool, result.to_string()), is_error)
    }

    pub async fn close(&self) {
        self.write(UNKNOWN, &[&self.turn]).await;
        let mut rest =
            std::mem::take(&mut *self.settling.lock().expect("settling is never poisoned"));
        rest.retain(|s| matches!(s.pending, Pending::Kept(..)));
        self.settle(rest).await;
    }

    /// Records the engine's result and the final state of any paths the call changed.
    pub async fn ended(&self, line: &str) {
        if self
            .settling
            .lock()
            .expect("settling is never poisoned")
            .is_empty()
        {
            return;
        }
        let calls: Vec<String> = lines::derive(line, None)
            .into_iter()
            .filter_map(|d| match d {
                Derived::Tool { call_id, .. } => Some(call_id),
                Derived::Assistant { .. } => None,
            })
            .collect();
        let due: Vec<Settling> = {
            let mut settling = self.settling.lock().expect("settling is never poisoned");
            let (due, wait) = std::mem::take(&mut *settling)
                .into_iter()
                .partition(|s| calls.contains(&s.call));
            *settling = wait;
            due
        };
        self.settle(due).await;
    }

    async fn settle(&self, due: Vec<Settling>) {
        for s in due {
            let (decision, handle) = match s.pending {
                Pending::Granted(record) => {
                    self.write(DONE, &[&self.conversation, &record, &self.turn])
                        .await;
                    continue;
                }
                Pending::Kept(decision, handle) => (decision, handle),
            };
            let kept = self.home.join(keep::FOLDER);
            let after = tokio::task::spawn_blocking(move || keep::prints(&kept, &handle))
                .await
                .unwrap_or_default();
            if let Err(error) = self
                .scoped(async |tx| decision::settle(tx, decision, &after).await)
                .await
            {
                report(&error);
            }
        }
    }

    /// Keeps a snapshot of what `text` may change and writes its decision row (lina#609). Nothing is kept for a
    /// command that only reads, or where the terminal is held to its scratch folder, which is disposable. An error is
    /// a command whose snapshot could not be kept, which then asks.
    async fn keep(&self, call: &str, text: &str) -> Result<(), Unkept> {
        if (landlock::available() && self.scratch.is_some()) || command::scope::read_only(text) {
            return Ok(());
        }
        let owned = text.to_owned();
        let made = self.kept(move |place| keep::command(&owned, place)).await;
        self.record(call, text, &command::asked_codes(text), made)
            .await
    }

    /// Keeps the files a call of a file tool writes over and writes its decision row (lina#613). The hold of a terminal
    /// does not reach a file tool, so it keeps them on every machine.
    async fn keep_files(&self, call: &str, tool: &str, targets: &[String]) -> Result<(), Unkept> {
        let paths: Vec<PathBuf> = targets.iter().map(PathBuf::from).collect();
        // Unlike a command's, a kept file write runs with no card only on a copy, so one with nothing to keep asks.
        let made = self
            .kept(move |place| keep::files(&paths, place))
            .await
            .and_then(|h| {
                h.map(Some)
                    .ok_or_else(|| Unkept::Failed("nothing it writes could be kept".into()))
            });
        let mut rules: Vec<&str> = targets
            .iter()
            .filter_map(|t| match write::gate(t, Some(&self.workdir)) {
                Some(write::Gate::Kept(why)) => Some(why),
                _ => None,
            })
            .collect();
        rules.dedup();
        let shown: Vec<String> = targets
            .iter()
            .map(|t| redact::file_content(t, false))
            .collect();
        self.record(call, &format!("{tool} {}", shown.join(" ")), &rules, made)
            .await
    }

    async fn kept(
        &self,
        take: impl FnOnce(&Place) -> Result<Option<keep::Handle>, Unkept> + Send + 'static,
    ) -> Result<Option<keep::Handle>, Unkept> {
        let (workdir, scratch, store) = (
            self.workdir.clone(),
            self.scratch.clone(),
            self.home.join(keep::FOLDER),
        );
        tokio::task::spawn_blocking(move || {
            let home = std::env::home_dir();
            take(&Place {
                workdir: &workdir,
                home: home.as_deref(),
                scratch: scratch.as_deref(),
                kept: &store,
            })
        })
        .await
        .unwrap_or_else(|e| Err(Unkept::Failed(e.to_string())))
    }

    /// Writes the decision row of a kept snapshot, to be settled when the call's result comes.
    async fn record(
        &self,
        call: &str,
        what: &str,
        rules: &[&str],
        made: Result<Option<keep::Handle>, Unkept>,
    ) -> Result<(), Unkept> {
        let Some(handle) = made? else {
            return Ok(());
        };
        match self
            .scoped(async |tx| {
                decision::kept(tx, self.agent, self.conversation, what, rules, &handle).await
            })
            .await
        {
            Ok(id) => {
                self.settling
                    .lock()
                    .expect("settling is never poisoned")
                    .push(Settling {
                        call: call.to_owned(),
                        pending: Pending::Kept(id, handle),
                    });
                Ok(())
            }
            Err(error) => {
                report(&error);
                keep::discard(&self.home.join(keep::FOLDER), &handle);
                Err(Unkept::Failed(
                    "its decision row could not be written".into(),
                ))
            }
        }
    }

    /// The verdict on a call of the engine's own tools, by the rule table (crate::permissions::policy::rule), or on a call of an MCP
    /// server's tool, by the server's trust (crate::permissions::policy::served).
    pub async fn ask(&self, ask: &Ask) -> Verdict {
        // Only a command over `ssh` (lina#614) or a copy with `scp` or `rsync` (lina#574) needs the person's own machines.
        let over_ssh = (ask.server.is_none() && ask.tool == "bash")
            .then(|| ask.arguments.get("command").and_then(Value::as_str))
            .flatten()
            .and_then(|text| command::ssh_host(text).or_else(|| command::copy_host(text)));
        let own = match over_ssh {
            Some(_) => self
                .store
                .shared(async |tx| crate::nodes::own_hosts(tx).await)
                .await
                .unwrap_or_else(|error| {
                    report(&error);
                    Vec::new()
                }),
            None => Vec::new(),
        };
        let roots = Roots {
            workdir: &self.workdir,
            home: &self.home,
            scratch: self.scratch.as_deref(),
            role: &self.role,
            own: &own,
        };
        let rule = match &ask.server {
            Some(server) => policy::served(ask, server, &self.servers),
            None => policy::rule(ask, &roots),
        };
        let text = (ask.server.is_none() && ask.tool == "bash")
            .then(|| ask.arguments.get("command").and_then(Value::as_str))
            .flatten();
        let question = match rule {
            Rule::Allow => None,
            Rule::Block(reason) => return Verdict::Block { reason },
            Rule::Refused(reason) => {
                let what = text.map_or_else(
                    || {
                        let targets = ask.targets.as_deref().unwrap_or_default();
                        format!("{} {}", ask.tool, targets.join(" "))
                    },
                    str::to_owned,
                );
                if let Err(error) = self
                    .scoped(async |tx| {
                        decision::refused(tx, self.agent, self.conversation, &what, &reason).await
                    })
                    .await
                {
                    report(&error);
                }
                return Verdict::Block { reason };
            }
            Rule::Card(question) => Some(question),
            Rule::Keep(question) => {
                let kept = match text {
                    Some(text) => self.keep(&ask.call, text).await,
                    None => {
                        let targets = ask.targets.as_deref().unwrap_or_default();
                        self.keep_files(&ask.call, &ask.tool, targets).await
                    }
                };
                if kept.is_ok() {
                    return Verdict::Allow;
                }
                Some(question)
            }
        };
        let Some(text) = text else {
            return match question {
                Some(question) => self.asked(ask, &question).await,
                None => Verdict::Allow,
            };
        };
        if let Some(question) = question {
            let verdict = self.asked(ask, &question).await;
            if matches!(verdict, Verdict::Allow) {
                // The person said yes to the act itself, so it runs even where no copy can be kept.
                let _ = self.keep(&ask.call, text).await;
            }
            return verdict;
        }
        match self.keep(&ask.call, text).await {
            Ok(()) => Verdict::Allow,
            Err(unkept) => {
                self.asked(ask, &policy::unkept_card(text, &unkept.why()))
                    .await
            }
        }
    }

    /// The person's answer to `question` for this call: a grant lets it run, and none yet opens its card.
    async fn asked(&self, ask: &Ask, question: &Question) -> Verdict {
        let args = Value::Object(ask.arguments.clone());
        let targets = ask.targets.as_deref().unwrap_or_default();
        match self
            .stage_or_ask(&ask.call, &ask.tool, &args, targets, question)
            .await
        {
            Ok(Some(record)) => {
                self.settling
                    .lock()
                    .expect("settling is never poisoned")
                    .push(Settling {
                        call: ask.call.clone(),
                        pending: Pending::Granted(record),
                    });
                Verdict::Allow
            }
            Ok(None) => Verdict::Block {
                reason: CARD.to_owned(),
            },
            Err(error) => {
                report(&error);
                Verdict::Block {
                    reason: UNKEPT.to_owned(),
                }
            }
        }
    }

    /// A subagent's call has no row: its lines are not the conversation's, and its call ids are not unique in it. Its
    /// tool is one a subagent may use, checked here whether or not the engine asked first, and it asks the person nothing.
    async fn subagent_answer(&self, call: &Call) -> Value {
        if !subagent::TOOLS.contains(&call.tool.as_str()) {
            return json!({"error": subagent::NOT_AVAILABLE});
        }
        let arguments = Value::Object(call.arguments.clone());
        match self.tools.question(&call.tool, &arguments) {
            None => self.tools.run(&call.tool, &arguments, &call.call).await,
            Some(_) => json!({"error": subagent::NO_QUESTION}),
        }
    }

    async fn clarify(&self, call: &Call, arguments: &Value, question: &Question) -> Value {
        let asked = self.scoped(async |tx| {
            let same = Todo::new(self.conversation, &call.tool, arguments, question);
            if let Some(answer) = todo::answered_before(tx, &same).await? {
                return Ok(Some(answer));
            }
            self.card(tx, &call.call, &call.tool, arguments, question)
                .await?;
            Ok(None)
        });
        match asked.await {
            Ok(Some(answer)) => json!({"answered": answer, "note": ANSWERED_BEFORE}),
            Ok(None) => json!({"asked": ASKED}),
            Err(error) => unkept(&error),
        }
    }

    async fn scoped<R>(
        &self,
        work: impl AsyncFnOnce(&Transaction<'_>) -> Result<R, StoreError>,
    ) -> Result<R, StoreError> {
        self.store.scoped(self.agent, work).await
    }

    /// A change of call rows after their result is decided. One that cannot be written is only reported.
    async fn write(&self, statement: &str, parameters: &[&(dyn ToSql + Sync)]) {
        if let Err(error) = self
            .scoped(async |tx| {
                tx.execute(statement, parameters).await?;
                Ok(())
            })
            .await
        {
            report(&error);
        }
    }

    async fn stage_or_ask(
        &self,
        call: &str,
        name: &str,
        arguments: &Value,
        targets: &[String],
        question: &Question,
    ) -> Result<Option<String>, StoreError> {
        let exact = (content_version(name, arguments), question.asked().what);
        let command = (name == "bash")
            .then(|| arguments["command"].as_str())
            .flatten();
        let acts: Vec<(String, String)> = match command {
            _ if floor::on_floor(question, command) => Vec::new(),
            Some(text) => vec![act_key("bash", text)],
            None => std::iter::once(act_key(name, ""))
                .chain(targets.iter().map(|t| act_key(name, t)))
                .collect(),
        };
        self.scoped(async |tx| {
            for (key, what) in std::iter::once(&exact).chain(&acts) {
                if grant::take(tx, self.conversation, key, what).await? {
                    let row = tx
                        .query_one(
                            STAGE_APPROVED,
                            &[
                                &self.conversation,
                                &call,
                                &self.agent.as_str(),
                                &self.turn,
                                &name,
                                &key,
                            ],
                        )
                        .await?;
                    return Ok(Some(row.get(0)));
                }
            }
            self.card(tx, call, name, arguments, question).await?;
            Ok(None)
        })
        .await
    }

    /// The card and the question on the call's row, which commit together.
    async fn card(
        &self,
        tx: &Transaction<'_>,
        call: &str,
        name: &str,
        arguments: &Value,
        question: &Question,
    ) -> Result<(), StoreError> {
        Todo::new(self.conversation, name, arguments, question)
            .open(tx, self.agent, self.turn)
            .await?;
        let mut asked = json!(question.asked());
        asked["version"] = json!(content_version(name, arguments));
        tx.execute(
            QUESTION,
            &[
                &self.conversation,
                &call,
                &self.agent.as_str(),
                &self.turn,
                &name,
                &Json(asked),
            ],
        )
        .await?;
        Ok(())
    }
}

fn unkept(error: &StoreError) -> Value {
    report(error);
    json!({"error": UNKEPT})
}
