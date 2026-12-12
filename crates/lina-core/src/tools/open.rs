//! open: paged text reader for search-hit references (`msg:`, `sum:`, `line:`, `page:`, `goal:`, `todo:`, `decision:`, `file:`).

use std::path::PathBuf;
use std::sync::Arc;

use serde_json::{Value, json};
use uuid::Uuid;

use super::{Needs, Step, Tools, arg_str, err, refuse, scoped_tx, store_err};
use crate::artifacts;
use crate::forge::Git;
use crate::goals::{self, RunId};
use crate::quoted::{self, Quoted};
use crate::store::{AgentId, Store};

/// A page stays under `RESULT_MAX` bytes at up to 4 bytes a character; a longer one would reach the model as a block, not as the page.
const PAGE_CHARS: i32 = 8_000;

const MESSAGE: &str = "SELECT role, to_char(coalesce(ts, observed_at) AT TIME ZONE 'UTC', 'YYYY-MM-DD\"T\"HH24:MI:SS\"Z\"'),
        coalesce(grade, 'external'), substr(coalesce(content, ''), $2 + 1, $3) AS text,
        length(coalesce(content, '')) AS length,
        concat(coalesce(author, speaker_ref, speaker),
               CASE WHEN source = 'messages' THEN ' in ' || conversation_id END) AS origin
    FROM talk.messages WHERE uid = $1 AND forgotten_at IS NULL";

const SUMMARY: &str = "SELECT s.depth, to_char(s.made_at AT TIME ZONE 'UTC', 'YYYY-MM-DD\"T\"HH24:MI:SS\"Z\"'), s.grade,
        substr(body.text, $2 + 1, $3) AS text, length(body.text) AS length
    FROM talk.summaries AS s, LATERAL (SELECT coalesce(CASE WHEN s.depth = 0 THEN
            (SELECT string_agg('[msg:' || m.uid || '] ' || coalesce(m.role, '') || E'\\n' || coalesce(m.content, '')
                    || coalesce((SELECT string_agg(E'\\ncall ' || (c.call -> 'function' ->> 'name') || ' '
                                                   || (c.call -> 'function' ->> 'arguments'), '')
                                 FROM jsonb_array_elements(m.tool_calls) AS c (call)), ''),
                    E'\\n\\n' ORDER BY t.seq, m.message_id)
             FROM talk.turns AS t JOIN talk.messages AS m ON m.turn_id = t.turn_id
             WHERE t.conversation_id = s.conversation_id AND t.seq BETWEEN s.from_turn AND s.to_turn
                 AND m.forgotten_at IS NULL)
        ELSE
            (SELECT string_agg('[sum:' || d.summary_id || E']\\n' || d.text, E'\\n\\n' ORDER BY d.from_turn)
             FROM talk.summaries AS d
             WHERE d.conversation_id = s.conversation_id AND d.depth = s.depth - 1
                 AND d.from_turn >= s.from_turn AND d.to_turn <= s.to_turn)
        END, '') AS text) AS body
    WHERE s.summary_id = $1";

const LINE: &str = "SELECT l.at::text, l.grade, 'page:' || l.page_slug, substr(l.text, $2 + 1, $3) AS text,
        length(l.text) AS length,
        ARRAY(SELECT 'msg:' || m.uid FROM memory.line_sources AS s JOIN talk.messages AS m USING (message_id)
              WHERE s.line_id = l.line_id AND m.forgotten_at IS NULL ORDER BY m.message_id),
        coalesce('line of page:' || l.page_slug, 'line about ' || l.who) AS origin,
        l.state, l.replaced_by, successor.grade AS successor_grade, left(successor.text, $3) AS successor_text,
        to_char(l.ended_at AT TIME ZONE 'UTC', 'YYYY-MM-DD\"T\"HH24:MI:SS\"Z\"') AS ended_at, l.end_reason,
        l.contested_with
    FROM memory.lines AS l LEFT JOIN memory.lines AS successor ON successor.line_id = l.replaced_by
    WHERE l.line_id = $1";

const PAGE: &str = "SELECT p.title, substr(body.text, $2 + 1, $3) AS text, length(body.text) AS length,
        p.agent_id = '*' AS is_shared,
        (SELECT 'page:' || other.slug FROM memory.pages AS other
         WHERE p.person IS NOT NULL AND other.person = p.person
             AND other.agent_id = CASE WHEN p.agent_id = '*' THEN public.lina_current_agent() ELSE '*' END) AS other
    FROM memory.pages AS p, LATERAL (SELECT concat_ws(E'\\n\\n', nullif(p.compiled_truth, ''),
            (SELECT string_agg('[line:' || l.line_id || '] ' || l.at || ' ' || l.grade
                                   || CASE l.state
                                          WHEN 'replaced' THEN ' replaced' || coalesce(' by line:' || l.replaced_by, '')
                                          WHEN 'ended' THEN ' ended ' || to_char(l.ended_at AT TIME ZONE 'UTC', 'YYYY-MM-DD')
                                                            || ' ' || l.end_reason
                                          ELSE CASE WHEN l.state = 'contested' THEN ' contested with line:' || l.contested_with
                                                    ELSE '' END
                                               || CASE WHEN l.grade = 'external' THEN '' ELSE ' ' || l.text END
                                      END, E'\\n'
                               ORDER BY l.at, l.line_id)
             FROM memory.lines AS l WHERE l.page_slug = p.slug)) AS text) AS body
    WHERE p.slug = $1";

const GOAL: &str = "SELECT to_char(g.changed_at AT TIME ZONE 'UTC', 'YYYY-MM-DD\"T\"HH24:MI:SS\"Z\"'),
        'agent', substr(body.text, $2 + 1, $3) AS text, length(body.text) AS length
    FROM goals.goals AS g, LATERAL (SELECT concat_ws(' ', g.title, g.direction, nullif(g.line, '')) AS text) AS body
    WHERE g.goal_id = $1";

const TODO: &str = "SELECT to_char(t.state_at AT TIME ZONE 'UTC', 'YYYY-MM-DD\"T\"HH24:MI:SS\"Z\"'),
        CASE WHEN t.opened_by = 'person' THEN 'owner' ELSE 'agent' END,
        substr(body.text, $2 + 1, $3) AS text, length(body.text) AS length
    FROM goals.todos AS t, LATERAL (SELECT concat_ws(' ', t.what, nullif(t.why, ''), nullif(t.line, ''),
        nullif(t.note, ''), nullif(t.answer, '')) AS text) AS body
    WHERE t.todo_id = $1";

const DECISION: &str = "SELECT to_char(d.at AT TIME ZONE 'UTC', 'YYYY-MM-DD\"T\"HH24:MI:SS\"Z\"'),
        CASE d.origin WHEN 'person' THEN 'owner' WHEN 'agent' THEN 'agent' ELSE d.origin END,
        substr(body.text, $2 + 1, $3) AS text, length(body.text) AS length
    FROM goals.decisions AS d, LATERAL (SELECT coalesce(d.sentence, d.data::text) AS text) AS body
    WHERE d.decision_id = $1";

const TITLED: &str =
    "SELECT goal_id FROM goals.goals WHERE title = $1 ORDER BY created_at, goal_id";
const REFS: &str =
    "msg:..., sum:..., line:..., page:..., goal:..., todo:..., decision:... or file:<run>/<name>";

#[derive(Clone, Copy)]
enum Target<'a> {
    Message(&'a str),
    Summary(i64),
    Line(i64),
    Page(&'a str),
    Goal(Uuid),
    Title(&'a str),
    Todo(Uuid),
    Decision(i64),
    File(Uuid, &'a str),
}

impl<'a> Target<'a> {
    fn parse(reference: &'a str) -> Option<Self> {
        let (prefix, rest) = reference.split_once(':')?;
        match prefix {
            "msg" => Some(Self::Message(rest)),
            "page" => Some(Self::Page(rest)),
            "line" => rest.parse().ok().map(Self::Line),
            "sum" => rest.parse().ok().map(Self::Summary),
            "decision" => rest.parse().ok().map(Self::Decision),
            "todo" => Uuid::parse_str(rest).ok().map(Self::Todo),
            "goal" => {
                let id = rest.trim();
                Some(Uuid::parse_str(id).map_or(Self::Title(id), Self::Goal))
            }
            "file" => file_ref(rest).map(|(run, name)| Self::File(run, name)),
            _ => None,
        }
    }
}

/// The `<run id>/<name>` that follows `file:` in a reference.
pub(super) fn file_ref(rest: &str) -> Option<(Uuid, &str)> {
    let (run, name) = rest.split_once('/')?;
    Some((Uuid::parse_str(run).ok()?, name))
}

#[derive(Clone)]
struct Disk {
    home: PathBuf,
    forge: Option<Arc<Git>>,
}

pub fn register(tools: &mut Tools, needs: &Needs) {
    let disk = Disk {
        home: needs.services.home.clone(),
        forge: needs.services.forge.clone(),
    };
    let ctx = (needs.turn.agent.clone(), needs.services.store.clone(), disk);
    let desc = format!(
        "Open the whole text behind the ref of a search hit ({REFS}), at most {PAGE_CHARS} characters per call. A sum: ref is a summary of older turns: it opens to the messages it stands for, or to the summaries under it, each behind its own ref. A line: ref is a line of a brain page: it gives its page's ref and the msg: refs of its sources. A page: ref is a brain page: it opens to its text, then its lines, each behind its own ref; a replaced or ended line shows its state in place of its text. A goal, to-do or decision ref is a row of the work record, and every agent may open every one of them. Its text is the text search indexes. A decision's grade says who made it: owner the person, agent the agent's assumption, default the default. A goal ref may carry the goal's title instead of its id: one goal of that title opens, several answer with their refs. A file:<run id>/<name> ref is a file a proven run of a goal of yours handed in, by the name its result gives; its text comes in pages like a message, and only the goal's own agent may open it. When 'next' is a number, call again with at=next for the rest. A person's shared page and your own page about the same person are two pages, and opening one names the other when it exists."
    );
    tools.add(
        "open",
        desc,
        obj!({
            "ref": {"type": "string", "description": format!("The ref of a search hit: {REFS}")},
            "at": {"type": "integer", "minimum": 0, "description": "The character position to start at (default 0); pass the 'next' of the page before."}
        }, "ref"),
        Step::Memory,
        None,
        |args| arg_str(args, "ref").to_owned(),
        ctx,
        |(agent, store, disk), args, _| async move { open(&store, &agent, &disk, &args).await },
    );
}

async fn open(store: &Store, agent: &AgentId, disk: &Disk, args: &Value) -> Result<Value, Value> {
    let reference = arg_str(args, "ref").trim();
    let target = Target::parse(reference).ok_or_else(|| {
        err(format!(
            "{reference:?} is not a reference open knows; pass the ref of a search hit ({REFS})."
        ))
    })?;
    let raw_at = args["at"].as_i64().unwrap_or(0);
    let at = i32::try_from(raw_at)
        .ok()
        .filter(|&n| n >= 0)
        .ok_or_else(|| err("at must be a character position, 0 or more."))?;
    if let Target::File(run, name) = target {
        return file(store, agent, disk, reference, (run, name), at).await;
    }
    Ok(scoped_tx(store, agent, async |tx| {
        let (target, resolved) = match target {
            Target::Title(title) => {
                let goals: Vec<Uuid> = tx.query(TITLED, &[&title]).await?.iter().map(|r| r.get(0)).collect();
                match goals.as_slice() {
                    [] => return refuse(format!("{reference} is not readable.")),
                    [id] => (Target::Goal(*id), Some(format!("goal:{id}"))),
                    _ => return Err(json!({"ref": reference, "goals": goals.iter().map(|id| format!("goal:{id}")).collect::<Vec<_>>()}).into()),
                }
            }
            other => (other, None),
        };
        let reference = resolved.as_deref().unwrap_or(reference);
        let row = match target {
            Target::Message(uid) => tx.query_opt(MESSAGE, &[&uid, &at, &PAGE_CHARS]).await?,
            Target::Summary(id) => tx.query_opt(SUMMARY, &[&id, &at, &PAGE_CHARS]).await?,
            Target::Line(id) => tx.query_opt(LINE, &[&id, &at, &PAGE_CHARS]).await?,
            Target::Page(slug) => tx.query_opt(PAGE, &[&slug, &at, &PAGE_CHARS]).await?,
            Target::Goal(id) => tx.query_opt(GOAL, &[&id, &at, &PAGE_CHARS]).await?,
            Target::Todo(id) => tx.query_opt(TODO, &[&id, &at, &PAGE_CHARS]).await?,
            Target::Decision(id) => tx.query_opt(DECISION, &[&id, &at, &PAGE_CHARS]).await?,
            Target::Title(_) | Target::File(..) => unreachable!("resolved or answered above"),
        }
        .ok_or_else(|| err(format!("{reference} is not readable.")))?;
        let text: String = row.get("text");
        let end = at + text.chars().count() as i32;
        let next = (end < row.get::<_, i32>("length")).then_some(end);
        let mut answer = match target {
            Target::Message(_) => json!({"ref": reference, "kind": "msg", "role": row.get::<_, Option<String>>(0), "date": row.get::<_, String>(1), "grade": row.get::<_, String>(2), "text": text, "next": next}),
            Target::Summary(_) => json!({"ref": reference, "kind": "sum", "depth": row.get::<_, i32>(0), "date": row.get::<_, String>(1), "grade": row.get::<_, String>(2), "text": text, "next": next}),
            Target::Line(_) => line_open(reference, &row, &text, next),
            Target::Page(_) => {
                let mut p = json!({"ref": reference, "kind": "page", "title": row.get::<_, String>(0), "text": text, "next": next});
                if let Some(other) = row.get::<_, Option<String>>("other") {
                    p[if row.get::<_, bool>("is_shared") { "own" } else { "shared" }] = json!(other);
                }
                p
            }
            Target::Goal(_) | Target::Todo(_) | Target::Decision(_) => {
                let kind = match target { Target::Goal(_) => "goal", Target::Todo(_) => "todo", _ => "decision" };
                json!({"ref": reference, "kind": kind, "date": row.get::<_, String>(0), "grade": row.get::<_, String>(1), "text": text, "next": next})
            }
            Target::Title(_) | Target::File(..) => unreachable!("resolved or answered above"),
        };
        let (k, g) = (answer["kind"].as_str().unwrap_or_default(), answer["grade"].as_str().unwrap_or_default());
        if quoted::external(k, g) {
            let date = answer["date"].as_str().unwrap_or_default();
            let q = [Quoted { source: reference, date, origin: row.get("origin"), text: &text }];
            answer["external"] = json!(quoted::block(&q));
            answer.as_object_mut().expect("an answer is an object").remove("text");
        }
        Ok(answer)
    }).await)
}

/// Reads the artifact outside the DB transaction because forge fetches may be slow.
async fn file(
    store: &Store,
    agent: &AgentId,
    disk: &Disk,
    reference: &str,
    (run, name): (Uuid, &str),
    at: i32,
) -> Result<Value, Value> {
    let run = RunId(run);
    let art = store
        .scoped(agent, async |tx| {
            goals::artifact_kept(tx, agent, run, name).await
        })
        .await
        .map_err(store_err)?
        .ok_or_else(|| err(format!("{reference} is not readable.")))?;
    ensure!(
        !art.large,
        format!(
            "{reference} is {} bytes, kept in the large-file store; open reads files up to 8 MiB. It is on the Desk.",
            art.bytes
        )
    );
    let bytes = artifacts::read_settled(store, &disk.home, disk.forge.as_deref(), run, name, &art)
        .await
        .map_err(store_err)?
        .map_err(|u| err(format!("{reference} cannot be read: {u}")))?;
    let whole = String::from_utf8(bytes).map_err(|_| err(format!("{reference} is not text.")))?;
    let text: String = whole
        .chars()
        .skip(at as usize)
        .take(PAGE_CHARS as usize)
        .collect();
    let end = at as usize + text.chars().count();
    let next = (end < whole.chars().count()).then_some(end);
    Ok(
        json!({"ref": reference, "kind": "file", "goal": format!("goal:{}", art.goal), "bytes": art.bytes, "text": text, "next": next}),
    )
}

fn line_open(reference: &str, row: &tokio_postgres::Row, text: &str, next: Option<i32>) -> Value {
    let state: String = row.get("state");
    let mut line = json!({
        "ref": reference, "kind": "line", "date": row.get::<_, String>(0), "grade": row.get::<_, String>(1),
        "page": row.get::<_, Option<String>>(2), "state": state, "text": text, "next": next, "sources": row.get::<_, Vec<String>>(5),
    });
    match state.as_str() {
        "replaced" => {
            if let Some(s) = row.get::<_, Option<i64>>("replaced_by") {
                line["replaced_by"] = json!(format!("line:{s}"));
                if row.get::<_, Option<String>>("successor_grade").as_deref() != Some("external") {
                    line["now"] = json!(row.get::<_, Option<String>>("successor_text"));
                }
            }
        }
        "ended" => {
            line["ended_at"] = json!(row.get::<_, Option<String>>("ended_at"));
            line["end_reason"] = json!(row.get::<_, Option<String>>("end_reason"));
        }
        "contested" => {
            line["contested_with"] = json!(format!("line:{}", row.get::<_, i64>("contested_with")))
        }
        _ => {}
    }
    line
}
