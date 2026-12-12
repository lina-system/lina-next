//! What `lina-core migrate` makes of a store that starts empty and of one restored from a dump of v0.0.1-alpha.1: the
//! tables no code reads and the roles honcho and lina_refiner are gone (migrations 0204 and 0205), and every table
//! that stays is in the schema of its domain with its rows (migration 0206). And what it makes of a store that stopped
//! at an earlier migration with rows of that time: each of those migrations rewrites the rows it was written for.

use std::collections::BTreeMap;
use std::fs;
use std::path::Path;
use std::time::Duration;

use lina_core::goals::{self, NewTodo, OpenedBy};
use lina_core::store::{AgentId, Store};
use serde_json::Value;
use tokio_postgres::Client;
use uuid::Uuid;

use crate::{cli_ok, connect_pg, db_init, lina_cli, read_json, shared, store, support};

/// The last migration of v0.0.1-alpha.1.
const ALPHA_1: &str = "0203";

/// What the first-start script of v0.0.1-alpha.1 made and today's does not.
const ALPHA_1_FIRST_START: &str = "CREATE ROLE honcho LOGIN PASSWORD 'p';
    CREATE SCHEMA ltm AUTHORIZATION honcho; GRANT CREATE ON DATABASE lina TO honcho; GRANT USAGE ON SCHEMA ltm TO lina_app;";

/// Rows of an alpha.1 store: in tables that stay, and in tables that go while a staying row points at them or
/// they point at a staying row.
const ROWS: &str = "
    INSERT INTO memory.agents (agent_id, model) VALUES ('ada', 'test-model'), ('ben', 'test-model');
    INSERT INTO memory.conversations (conversation_id, agent_id, kind, system_prompt)
        SELECT gen_random_uuid(), agent, 'app', 'You are ' || agent || ', a LINA agent.' FROM unnest(ARRAY['ada', 'ben']) AS agent;
    INSERT INTO memory.messages (uid, source, agent_id, role, content, content_sha256)
        VALUES ('agent:ada:u1', 'agent', 'ada', 'user', 'We met at the station.', 'x'), ('agent:ada:a1', 'agent', 'ada', 'assistant', 'Lunch at noon.', 'x');
    INSERT INTO work.settings (rev, by, base, settings) VALUES (1, '{\"agent\": \"ada\"}', 0, '{\"theme\": \"dark\"}');
    INSERT INTO work.settings (rev, by, base, settings, changes) VALUES (2, '{\"agent\": \"ada\"}', 1, '{\"theme\": \"dark\", \"devices\": {\"workers\": {\"box\": {\"cap\": 2}}}}',
        '[{\"path\": \"devices.workers.box.cap\", \"from\": 1, \"to\": 2}, {\"path\": \"devices\", \"from\": null, \"to\": {\"workers\": {\"box\": {\"cap\": 1}}}}, {\"path\": \"theme\", \"from\": null, \"to\": \"dark\"}]');
    INSERT INTO work.machines (machine_id, name, keeper) VALUES (gen_random_uuid(), 'box', 'ada');
    INSERT INTO reports.report (report_id, agent_id, title, summary) VALUES ('rep_000000000001', 'ada', 'Weekly review', 'What moved this week.');
    INSERT INTO vec.chunks (source, agent_id, message_ids, text) VALUES ('messages', 'ada', '{1,2}', 'We met at the station.');
    INSERT INTO brain.pages (slug, type, title, compiled_truth, content_sha256) VALUES ('peach', 'concept', 'Peach', 'A fruit.', 'x');
    INSERT INTO brain.atoms (page_slug, claim) VALUES ('peach', 'A peach is a fruit.');
    INSERT INTO roster.people (name) VALUES ('Ada');
    INSERT INTO channel.accounts (channel, key) VALUES ('talk', 'a-1');
    INSERT INTO brain.roots (path, mapping) VALUES ('wiki', '{}');
    INSERT INTO brain.pages (slug, page_id, root_id, path, type, title, compiled_truth, content_sha256)
        SELECT 'plum', 7, root_id, 'plum.md', 'concept', 'Plum', 'A fruit.', 'x' FROM brain.roots;
    INSERT INTO memory.word_list (avoid_word, use_word, reason) VALUES ('slot', 'place', 'calque');
    INSERT INTO memory.word_pairs (entry_id, flagged, fixed) SELECT entry_id, 'A flagged sentence.', 'A fixed sentence.' FROM memory.word_list;
    INSERT INTO work.actor VALUES ('o', 'human', 'O'), ('a', 'agent', 'A');
    INSERT INTO work.area (id, title, agent_id, created_by) VALUES ('A1', 'A', 'a', 'o');
    INSERT INTO work.goal (id, area_id, title, agent_id, created_by, created_at) VALUES ('G1', 'A1', 'G1', 'a', 'o', '2026-01-01');
    INSERT INTO ctx.metadata (agent_id, key, value) VALUES ('ada', 'k1', 'one'), ('ben', 'k1', 'two');
    INSERT INTO ctx.lcm_messages (agent_id, store_id, session_id, text_uid, content_sha256, timestamp) VALUES ('ada', 1000, 's', 'agent:ada:u1', 'x', 0);";

/// The tables and views migrations 0204 and 0205 drop outside schema ctx, which goes whole.
#[rustfmt::skip]
pub(crate) const DROPPED: &[&str] = &[
    "brain.atoms", "brain.dream_inputs", "brain.dream_pages_seen", "brain.edges", "brain.merges", "brain.search_docs", "brain.search_terms",
    "memory.identity_links", "memory.personal_job_events", "memory.personal_job_sessions", "memory.personal_marks", "memory.taste_consumed", "memory.taste_voice_claims",
    "reports.desk_alias", "reports.desk_image", "vec.reembed_progress",
    "work.actor", "work.area", "work.artifact", "work.decision", "work.event", "work.goal", "work.link", "work.outbox", "work.project",
    "work.repo", "work.run", "work.run_todo", "work.setting", "work.status_label", "work.todo", "work.todo_repo", "work.wait",
    "brain.cycle_lock", "brain.dream_cycles", "brain.proposals", "brain.roots", "brain.timeline", "brain.dream_metrics", "brain.proposal_acceptance",
    "memory.identities", "memory.identity_keys", "memory.korean_eval_baselines", "memory.korean_eval_texts", "memory.rule_offers", "memory.word_list", "memory.word_pairs",
    "memory.message_source_speakers", "work.corrections", "work.goal_retro",
];

/// Where migration 0206 moved a table of v0.0.1-alpha.1, or its own name when it stays where it was.
fn moved(table: &str) -> String {
    include_str!(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../../services/store/renames.tsv"
    ))
    .lines()
    .map(|line| line.split('\t').collect::<Vec<_>>())
    .find(|fields| fields[0] == "table" && fields[1] == table)
    .map_or(table, |fields| fields[2])
    .to_owned()
}

/// What must be gone after migrations 0204 to 0206 and is still there.
async fn left(c: &Client) -> Vec<String> {
    let dropped: Vec<String> = DROPPED.iter().map(|t| (*t).to_owned()).collect();
    rows! { c, "SELECT 'schema ' || nspname FROM pg_namespace WHERE nspname IN ('ctx', 'ltm', 'brain', 'channel', 'reports', 'roster', 'vec', 'work')
        UNION ALL SELECT 'role ' || rolname FROM pg_roles WHERE rolname IN ('honcho', 'lina_refiner')
        UNION ALL SELECT 'table ' || n.nspname || '.' || c.relname FROM pg_class AS c JOIN pg_namespace AS n ON n.oid = c.relnamespace
            WHERE n.nspname || '.' || c.relname = ANY ($1)
        UNION ALL SELECT 'column memory.pages.' || attname FROM pg_attribute WHERE attrelid = 'memory.pages'::regclass AND attname = 'root_id' AND NOT attisdropped
        UNION ALL SELECT 'function ' || oid::regprocedure FROM pg_proc WHERE proname ~ 'rule_offer'
        ORDER BY 1", dropped }
}

async fn counts(c: &Client) -> BTreeMap<String, i64> {
    let tables: Vec<(String, String)> = rows! { c, "SELECT n.nspname || '.' || c.relname, format('SELECT count(*) FROM %I.%I', n.nspname, c.relname)
        FROM pg_class AS c JOIN pg_namespace AS n ON n.oid = c.relnamespace
        WHERE c.relkind = 'r' AND n.nspname NOT IN ('pg_catalog', 'information_schema') AND n.nspname NOT LIKE 'pg\\_%'" => |r| (r.get(0), r.get(1)) };
    let mut counts = BTreeMap::new();
    for (table, count) in tables {
        let rows: i64 = q1! { c, &count };
        counts.insert(table, rows);
    }
    counts
}

fn migrations() -> Vec<(String, String)> {
    let dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../services/store/migrations");
    let mut files: Vec<String> = fs::read_dir(&dir)
        .unwrap()
        .map(|entry| entry.unwrap().file_name().into_string().unwrap())
        .filter(|name| name.ends_with(".sql"))
        .collect();
    files.sort();
    files
        .into_iter()
        .map(|name| {
            let sql = fs::read_to_string(dir.join(&name)).unwrap();
            (name, sql)
        })
        .collect()
}

pub(crate) fn after_alpha_1() -> usize {
    migrations()
        .iter()
        .filter(|(name, _)| &name[..4] > ALPHA_1)
        .count()
}

/// Applies the migrations below `next`, as the `lina-core migrate` of that time did.
async fn migrate_below(c: &Client, next: &str) {
    batch! { c, "CREATE TABLE memory.schema_migrations (version text PRIMARY KEY, name text NOT NULL, applied_at timestamptz NOT NULL DEFAULT now())" };
    for (name, sql) in migrations() {
        if &name[..4] < next {
            batch! { c, &format!("BEGIN;\n{sql}\n;INSERT INTO memory.schema_migrations (version, name) VALUES ('{}', '{name}'); COMMIT; RESET ALL", &name[..4]) };
        }
    }
}

/// Applies the migrations v0.0.1-alpha.1 shipped, as its `lina-core migrate` did: 0204 is the first after them.
async fn migrate_as_alpha_1(c: &Client) {
    migrate_below(c, "0204").await;
}

/// A store as the `lina-core migrate` of a release left it: the migrations below `next`, and no rows.
pub(crate) async fn store_below(next: &str) -> (support::Unmigrated, Client) {
    let store = support::unmigrated();
    let c = connect_pg(&store.owner_dsn("lina")).await;
    batch! { c, ALPHA_1_FIRST_START };
    migrate_below(&c, next).await;
    (store, c)
}

pub(crate) async fn alpha_1_store() -> (support::Unmigrated, Client) {
    let store = support::unmigrated();
    let c = connect_pg(&store.owner_dsn("lina")).await;
    batch! { c, ALPHA_1_FIRST_START };
    migrate_as_alpha_1(&c).await;
    batch! { c, ROWS };
    (store, c)
}

/// A store that stopped just below migration `next` and holds `rows`, migrated to the end. With `again`, migration
/// `next` has also run once outside the ledger, so that the migrate runs it a second time.
async fn migrated_from_below(next: &str, rows: &str, again: bool) -> (support::Unmigrated, Client) {
    let store = support::unmigrated();
    let c = connect_pg(&store.owner_dsn("lina")).await;
    batch! { c, ALPHA_1_FIRST_START };
    migrate_below(&c, next).await;
    batch! { c, rows };
    if again {
        let all = migrations();
        let (_, sql) = all.iter().find(|(name, _)| &name[..4] == next).unwrap();
        batch! { c, &format!("{sql}\n;RESET ALL") };
    }
    store.migrate("lina");
    (store, c)
}

const EXTERNAL_MESSAGE: &str = "INSERT INTO memory.messages (uid, source, agent_id, scope, role, content, content_sha256)
    VALUES ('messages:shared', 'messages', NULL, 'agents', 'user', 'the parcel is at the neighbour', 'x');";
const VECTOR: &str = "(SELECT array_agg(0.1)::vector FROM generate_series(1, 1024))";

#[tokio::test]
async fn the_external_messages_migration_applied_twice_leaves_one_shared_select_policy() {
    let (_store, c) = migrated_from_below("0005", "", true).await;
    let policies: i64 = q1! { c, "SELECT count(*) FROM pg_policy WHERE polrelid = 'talk.messages'::regclass AND polname = 'lina_shared_messages' AND polcmd = 'r'" };
    eq! { policies, 1 };
}

#[tokio::test]
async fn the_shared_vectors_migration_gives_vectors_written_with_the_none_owner_the_shared_owner() {
    let rows = format!("{EXTERNAL_MESSAGE}
        WITH chunk AS (INSERT INTO vec.chunks (source, agent_id, message_ids, text) SELECT 'messages', 'None', ARRAY[message_id], content FROM memory.messages RETURNING chunk_id)
        INSERT INTO vec.embeddings (kind, item_id, agent_id, model, dim, embedding) SELECT 'chunk', chunk_id, 'None', 'm', 1024, {VECTOR} FROM chunk");
    let (_store, c) = migrated_from_below("0009", &rows, true).await;
    let owners: Vec<(String, String)> = rows! { c, "SELECT (SELECT string_agg(agent_id, ',') FROM memory.chunks), (SELECT string_agg(agent_id, ',') FROM memory.embeddings)" => |r| (r.get(0), r.get(1)) };
    eq! { owners, [("*".to_owned(), "*".to_owned())] };
}

#[tokio::test]
async fn the_speaker_migration_backfills_old_rows_by_their_stored_fields_alone_and_runs_again() {
    let rows = "INSERT INTO memory.messages (uid, source, agent_id, role, tool_name, author, native, content, content_sha256) VALUES
        ('agent:p:u1', 'agent', 'p', 'user', NULL, NULL, '{}', 'x', 'x'), ('agent:p:a1', 'agent', 'p', 'assistant', NULL, NULL, '{}', 'x', 'x'),
        ('agent:p:t1', 'agent', 'p', 'tool', 'web_search', NULL, '{}', 'x', 'x'), ('agent:p:s1', 'agent', 'p', 'user', NULL, NULL, '{\"_compressed_summary\": true}', 'x', 'x'),
        ('messages:x1', 'messages', NULL, 'user', NULL, 'kakao:k-1', '{}', 'x', 'x'),
        ('heart:p:h1', 'heart', 'p', NULL, NULL, NULL, '{\"evidence\": [\"agent:p:u1\", \"agent:p:a1\"]}', 'x', 'x'),
        ('honcho:w:m1', 'agent', 'w', 'user', NULL, NULL, '{}', 'x', 'x')";
    let (_store, c) = migrated_from_below("0013", rows, true).await;
    let speakers: Vec<(String, String, Option<String>)> = rows! { c, "SELECT uid, speaker, speaker_ref FROM talk.messages ORDER BY uid" => |r| (r.get(0), r.get(1), r.get(2)) };
    let want = [
        ("agent:p:a1", "agent", Some("agent:p")),
        ("agent:p:s1", "agent", Some("agent:p")),
        ("agent:p:t1", "outside", Some("tool:web_search")),
        ("agent:p:u1", "unknown", None),
        ("heart:p:h1", "agent", Some("agent:p")),
        ("honcho:w:m1", "unknown", None),
        ("messages:x1", "outside", Some("kakao:k-1")),
    ]
    .map(|(uid, kind, reference)| {
        (
            uid.to_owned(),
            kind.to_owned(),
            reference.map(str::to_owned),
        )
    });
    eq! { speakers, want };
}

#[tokio::test]
async fn migration_0014_applies_on_a_store_holding_memory_and_vector_rows_keeps_them_and_runs_again()
 {
    let rows = format!("INSERT INTO memory.messages (uid, source, agent_id, role, content, content_sha256) VALUES ('agent:alpha:1', 'agent', 'alpha', 'user', 'hello', encode(sha256(convert_to('hello', 'UTF8')), 'hex'));
        INSERT INTO vec.embeddings (kind, item_id, agent_id, model, dim, embedding) VALUES ('chunk', 1, 'alpha', 'm', 1024, {VECTOR})");
    let (_store, c) = migrated_from_below("0014", &rows, true).await;
    let kept: String = q1! { c, "SELECT (SELECT string_agg(uid || '|' || content, ',') FROM talk.messages) || ' ' || (SELECT string_agg(kind || '|' || agent_id, ',') FROM memory.embeddings)
    || ' pages ' || (SELECT count(*) FROM memory.pages)" };
    eq! { kept, "agent:alpha:1|hello chunk|alpha pages 0" };
}

#[tokio::test]
async fn migration_0025_runs_again_and_every_reports_table_forces_the_agent_row_policy() {
    let (_store, c) = migrated_from_below("0025", "", true).await;
    let forced: Vec<(String, bool, bool)> = rows! { c, "SELECT c.relname::text, c.relrowsecurity, c.relforcerowsecurity FROM pg_policy p JOIN pg_class c ON c.oid = p.polrelid
    WHERE c.oid IN ('goals.reports'::regclass, 'goals.report_versions'::regclass) AND p.polname = 'lina_agent_rows' ORDER BY 1" => |r| (r.get(0), r.get(1), r.get(2)) };
    eq! { forced, ["report_versions", "reports"].map(|t| (t.to_owned(), true, true)) };
}

const AGENT: &str = "INSERT INTO memory.agents (agent_id, model) VALUES ('alpha', 'test-model');";

#[tokio::test]
async fn the_migration_ends_an_open_tool_todo_as_the_cores_with_no_answer() {
    let rows = format!("{AGENT} INSERT INTO work.todos (todo_id, keeper, what, why, recommend, once_key)
        VALUES (gen_random_uuid(), 'alpha', 'claude on machine box failed its proof run', 'why', 'recommend', 'tool:box:claude')");
    let (_store, c) = migrated_from_below("0115", &rows, false).await;
    let ended: Vec<(String, Option<String>, Option<String>)> = rows! { c, "SELECT state, ended_by, answer FROM goals.todos" => |r| (r.get(0), r.get(1), r.get(2)) };
    eq! { ended, [("done".to_owned(), Some("core".to_owned()), None)] };
}

#[tokio::test]
async fn the_migration_marks_the_to_dos_an_agent_or_the_core_opened() {
    let rows = format!("{AGENT} INSERT INTO work.todos (todo_id, keeper, what, why, once_key) VALUES (gen_random_uuid(), 'alpha', 'persons', '', NULL),
        (gen_random_uuid(), 'alpha', 'agents', 'The plan waits on it.', NULL), (gen_random_uuid(), 'alpha', 'cores', '', 'drive:ask')");
    let (_store, c) = migrated_from_below("0122", &rows, false).await;
    let marks: Vec<(String, String)> = rows! { c, "SELECT what, opened_by FROM goals.todos ORDER BY what" => |r| (r.get(0), r.get(1)) };
    eq! { marks, [("agents", "agent"), ("cores", "agent"), ("persons", "person")].map(|(w, m)| (w.to_owned(), m.to_owned())) };
}

const OPEN_TODO: Uuid = Uuid::from_u128(0x7f0c4a2e_1b6d_4c8a_9a35_2d1f6e8b9c01);

async fn item_read(s: &Store, todo: Uuid) -> Value {
    let item = shared(s, async |tx| goals::item(tx, todo, Duration::ZERO).await).await;
    let mut read = serde_json::to_value(item.expect("the to-do reads")).unwrap();
    for own in ["id", "since"] {
        read.as_object_mut().unwrap().remove(own);
    }
    read
}

#[tokio::test]
async fn migration_0255_keeps_an_open_to_do_and_reads_it_as_a_new_one_does() {
    let (old, c) = store_below("0255").await;
    batch! { c, &format!("INSERT INTO world.agents (agent_id, model) VALUES ('alpha', 'test-model');
        INSERT INTO goals.todos (todo_id, keeper, what, why, opened_by, shown_at)
        VALUES ('{OPEN_TODO}', 'alpha', 'Review the draft', 'It waits on it.', 'agent', now())") };
    let row = "SELECT to_jsonb(w) - 'assigned_agent' - 'prepared' FROM goals.todos w";
    let before: Value = q1! { c, row };
    old.migrate("lina");
    let after: Value = q1! { c, row };
    eq! { after, before, "the row is as it was" };
    let bare: bool =
        q1! { c, "SELECT assigned_agent IS NULL AND prepared IS NULL FROM goals.todos" };
    ok! { bare };
    let migrated = Store::connect(&old.app_dsn("lina"), 1).await.unwrap();

    let db = db_init("migrate_0255_fresh", &["alpha"]);
    let fresh = store(&db, 1).await;
    let opened = NewTodo {
        goal: None,
        task: None,
        what: "Review the draft",
        why: "It waits on it.",
        recommend: "",
        material: "",
        once_key: None,
        options: &[],
        due: None,
        judgement: false,
        held: false,
        opened_by: OpenedBy::Agent,
    };
    let todo = shared(&fresh, async |tx| {
        goals::todo_open(tx, &AgentId::new("alpha"), opened).await
    })
    .await;
    eq! { item_read(&migrated, OPEN_TODO).await, item_read(&fresh, todo.unwrap().0).await };
}

#[tokio::test]
async fn the_events_migration_renames_the_source_work_to_goals_and_leaves_other_sources_and_the_order_alone()
 {
    let rows = "INSERT INTO public.events (source, kind, id) VALUES ('work', 'goal', 'g1'), ('talk', 'message', 'ada'), ('work', 'notice', 'n1'), ('settings', 'revised', '3')";
    let (_store, c) = migrated_from_below("0212", rows, false).await;
    let events: Vec<(String, String, String)> = rows! { c, "SELECT source, kind, id FROM public.events ORDER BY seq" => |r| (r.get(0), r.get(1), r.get(2)) };
    let want = [
        ("goals", "goal", "g1"),
        ("talk", "message", "ada"),
        ("goals", "notice", "n1"),
        ("settings", "revised", "3"),
    ]
    .map(|(source, kind, id)| (source.to_owned(), kind.to_owned(), id.to_owned()));
    eq! { events, want };
}

/// Two goals of an agent. The first holds a plain subagent task each in the states a run can be left in, a task of a
/// machine's tool with a run waiting, and a finished plain task. The second holds only plain subagent tasks.
const PLAIN_RUNS: &str = "INSERT INTO world.agents (agent_id, model) VALUES ('alpha', 'test-model');
    INSERT INTO talk.conversations (conversation_id, agent_id, kind, system_prompt) VALUES
        ('00000000-0000-0000-0000-0000000000c1', 'alpha', 'goal', 'You drive one goal.'),
        ('00000000-0000-0000-0000-0000000000c2', 'alpha', 'goal', 'You drive one goal.');
    INSERT INTO goals.goals (goal_id, agent, conversation_id, title, direction) VALUES
        ('00000000-0000-0000-0000-0000000000a1', 'alpha', '00000000-0000-0000-0000-0000000000c1', 'Mixed', 'd'),
        ('00000000-0000-0000-0000-0000000000a2', 'alpha', '00000000-0000-0000-0000-0000000000c2', 'Plain only', 'd');
    INSERT INTO goals.tasks (task_id, goal_id, n, title, done_when, kind, brief, tool, state, state_why) VALUES
        ('00000000-0000-0000-0000-000000000b01', '00000000-0000-0000-0000-0000000000a1', 1, 'Queued look-up', 'w', 'other', 'b', 'subagent', 'planned', ''),
        ('00000000-0000-0000-0000-000000000b02', '00000000-0000-0000-0000-0000000000a1', 2, 'Running look-up', 'w', 'other', 'b', 'subagent', 'planned', ''),
        ('00000000-0000-0000-0000-000000000b03', '00000000-0000-0000-0000-0000000000a1', 3, 'Unstarted look-up', 'w', 'other', 'b', 'subagent', 'planned', ''),
        ('00000000-0000-0000-0000-000000000b04', '00000000-0000-0000-0000-0000000000a1', 4, 'Chairs', 'w', 'other', 'b', 'claude', 'planned', ''),
        ('00000000-0000-0000-0000-000000000b05', '00000000-0000-0000-0000-0000000000a1', 5, 'Finished look-up', 'w', 'other', 'b', 'subagent', 'done', ''),
        ('00000000-0000-0000-0000-000000000b06', '00000000-0000-0000-0000-0000000000a2', 1, 'Only look-up', 'w', 'other', 'b', 'subagent', 'planned', '');
    INSERT INTO goals.runs (run_id, task_id, attempt, brief, started_by, tool, state, claim, lease_until, verified_by) VALUES
        ('00000000-0000-0000-0000-000000000d01', '00000000-0000-0000-0000-000000000b01', 1, 'b', 'plan', NULL, 'queued', NULL, NULL, NULL),
        ('00000000-0000-0000-0000-000000000d02', '00000000-0000-0000-0000-000000000b02', 1, 'b', 'plan', 'subagent', 'running', gen_random_uuid(), now() + interval '1 minute', NULL),
        ('00000000-0000-0000-0000-000000000d04', '00000000-0000-0000-0000-000000000b04', 1, 'b', 'plan', 'claude', 'queued', NULL, NULL, NULL),
        ('00000000-0000-0000-0000-000000000d05', '00000000-0000-0000-0000-000000000b05', 1, 'b', 'plan', 'subagent', 'proven', NULL, NULL, 'core'),
        ('00000000-0000-0000-0000-000000000d06', '00000000-0000-0000-0000-000000000b06', 1, 'b', 'plan', 'subagent', 'queued', NULL, NULL, NULL);
    INSERT INTO public.events (source, kind, id) VALUES ('goals', 'run', 'before');";

#[tokio::test]
async fn the_migration_ends_the_plain_subagent_runs_and_tasks_and_leaves_the_goal_the_move() {
    let (_store, c) = migrated_from_below("0217", PLAIN_RUNS, false).await;
    let runs: Vec<(String, String, String, Option<String>, bool)> = rows! { c, "SELECT task.title, r.state, r.cause, r.verified_by, r.claim IS NULL AND r.lease_until IS NULL
    FROM goals.runs r JOIN goals.tasks task USING (task_id) ORDER BY task.title" => |r| (r.get(0), r.get(1), r.get(2), r.get(3), r.get(4)) };
    let lost = |title: &str| {
        (
            title.to_owned(),
            "rejected".to_owned(),
            "lost".to_owned(),
            Some("core".to_owned()),
            true,
        )
    };
    let kept = |title: &str, state: &str, by: Option<&str>| {
        (
            title.to_owned(),
            state.to_owned(),
            String::new(),
            by.map(str::to_owned),
            true,
        )
    };
    eq! { runs, [kept("Chairs", "queued", None), kept("Finished look-up", "proven", Some("core")), lost("Only look-up"), lost("Queued look-up"), lost("Running look-up")] };

    let tasks: Vec<(String, String, bool)> = rows! { c, "SELECT title, state, state_why <> '' FROM goals.tasks ORDER BY title" => |r| (r.get(0), r.get(1), r.get(2)) };
    let task = |title: &str, state: &str, why: bool| (title.to_owned(), state.to_owned(), why);
    eq! { tasks, [task("Chairs", "planned", false), task("Finished look-up", "done", false), task("Only look-up", "dropped", true),
    task("Queued look-up", "dropped", true), task("Running look-up", "dropped", true), task("Unstarted look-up", "dropped", true)] };

    let live: i64 = q1!(
        c,
        "SELECT count(*) FROM goals.runs WHERE state IN ('queued', 'running') AND tool = 'subagent'"
    );
    eq! { live, 0 };

    let readings: Vec<(String, String, Vec<String>)> = rows! { c, "SELECT g.title, s.reading, s.detail FROM goals.goal_stand s JOIN goals.goals g USING (goal_id) ORDER BY g.title"
    => |r| (r.get(0), r.get(1), r.get(2)) };
    let stand = |title: &str, reading: &str, detail: &[&str]| {
        (
            title.to_owned(),
            reading.to_owned(),
            detail.iter().map(|d| (*d).to_owned()).collect(),
        )
    };
    eq! { readings, [stand("Mixed", "waiting", &["queued: Chairs"]), stand("Plain only", "running", &["decide what is next"])] };

    let events: Vec<(String, String)> = rows! { c, "SELECT kind, id FROM public.events WHERE id <> 'before' ORDER BY kind, id" => |r| (r.get(0), r.get(1)) };
    let said = |kind: &str, n: u8| {
        (
            kind.to_owned(),
            format!(
                "00000000-0000-0000-0000-000000000{}{n:02}",
                if kind == "run" { "d" } else { "b" }
            ),
        )
    };
    eq! { events, [said("run", 1), said("run", 2), said("run", 6), said("task", 1), said("task", 2), said("task", 3), said("task", 6)] };
}

#[tokio::test]
async fn a_store_migrated_from_empty_has_the_domain_schemas_and_none_of_the_dropped_objects() {
    let store = support::unmigrated();
    let c = connect_pg(&store.owner_dsn("lina")).await;
    let honcho: i64 = q1! { c, "SELECT count(*) FROM pg_roles WHERE rolname = 'honcho'" };
    eq! { honcho, 0, "the first start makes no role honcho" };
    store.migrate("lina");
    eq! { left(&c).await, Vec::<String>::new() };
    let schemas: Vec<String> = rows! { c, "SELECT DISTINCT n.nspname::text FROM pg_class AS c JOIN pg_namespace AS n ON n.oid = c.relnamespace
    WHERE c.relkind = 'r' AND n.nspname NOT IN ('pg_catalog', 'information_schema') AND n.nspname NOT LIKE 'pg\\_%' ORDER BY 1" };
    eq! { schemas, ["goals", "memory", "permissions", "public", "talk", "world"] };
}

/// ARCHITECTURE.md (core domain rules): event streams, the model usage ledger, install settings, push notifications,
/// the scheduler and the node registry are the shared core platform, not a domain.
const PLATFORM_TABLES: [&str; 9] = [
    "events",
    "fires",
    "model_calls",
    "node_asks",
    "nodes",
    "push_subscriptions",
    "pushes",
    "routines",
    "settings",
];

#[tokio::test]
async fn a_store_migrated_from_empty_keeps_the_shared_platform_tables_in_public() {
    let store = support::unmigrated();
    let c = connect_pg(&store.owner_dsn("lina")).await;
    store.migrate("lina");
    let names: Vec<String> = PLATFORM_TABLES.iter().map(|t| (*t).to_owned()).collect();
    let placed: Vec<String> = rows! { c, "SELECT n.nspname || '.' || c.relname FROM pg_class AS c
    JOIN pg_namespace AS n ON n.oid = c.relnamespace WHERE c.relkind = 'r' AND c.relname = ANY ($1) ORDER BY c.relname", names };
    let expected: Vec<String> = PLATFORM_TABLES
        .iter()
        .map(|t| format!("public.{t}"))
        .collect();
    eq! { placed, expected };
}

#[tokio::test]
async fn a_restored_alpha_1_dump_keeps_every_row_in_its_tables_new_place_and_loses_the_dropped_objects()
 {
    let store = support::unmigrated();
    let c = connect_pg(&store.owner_dsn("lina")).await;
    batch! { c, ALPHA_1_FIRST_START };
    migrate_as_alpha_1(&c).await;
    batch! { c, ROWS };
    drop(c);
    // As a person restores a backup: into a database the dump itself creates, with its owners and grants.
    store.sh(r#"dump=$(mktemp) && pg_dump --format=custom --file "$dump" lina && dropdb --force lina && pg_restore --create --exit-on-error --dbname postgres "$dump" && rm "$dump""#);

    let c = connect_pg(&store.owner_dsn("lina")).await;
    let before = counts(&c).await;
    eq! { (before["work.setting"], before["brain.atoms"], before["ctx.metadata"], before["work.goal"]), (2, 1, 2, 1), "the restored store holds the rows of the tables that go" };
    eq! { (before["brain.roots"], before["memory.word_list"], before["memory.word_pairs"]), (1, 1, 1), "and of the tables that only tests read" };
    let ledger = "SELECT version FROM memory.schema_migrations ORDER BY version";
    let ran: Vec<String> = rows! { c, ledger };
    store.migrate("lina");
    let after = counts(&c).await;

    // The ledger is the one table a migration run writes: it moved with its rows and gained the later migrations.
    let ledger: Vec<String> = rows! { c, &ledger.replace("memory.", "public.") };
    eq! { ledger[..ran.len()], ran[..] };
    ok! { ledger.len() > ran.len() && ledger.last().map(String::as_str) > Some(ALPHA_1) };
    let rest = |counts: BTreeMap<String, i64>| -> BTreeMap<String, i64> {
        counts
            .into_iter()
            .filter(|(table, _)| !table.ends_with(".schema_migrations"))
            .collect()
    };
    let stays: BTreeMap<String, i64> = rest(before)
        .into_iter()
        .filter(|(table, _)| !table.starts_with("ctx.") && !DROPPED.contains(&table.as_str()))
        .map(|(table, rows)| (moved(&table), rows))
        .collect();
    // A table made by a migration after alpha.1 has nothing to carry: it starts empty.
    let (after, made): (BTreeMap<String, i64>, BTreeMap<String, i64>) = rest(after)
        .into_iter()
        .partition(|(table, _)| stays.contains_key(table));
    ok! { made.values().all(|&rows| rows == 0), "{made:?}" };
    eq! { after, stays };
    eq! { (after["talk.messages"], after["memory.pages"], after["public.settings"], after["talk.conversations"], after["public.nodes"]), (2, 2, 2, 2, 1) };
    eq! { (after["goals.reports"], after["memory.chunks"], after["memory.people"], after["memory.channel_accounts"], after["world.agents"]), (1, 1, 2, 1, 2) };
    // The settings keep their revisions, and each names the machines as nodes: in the settings and in its changes.
    let settings: Vec<String> = rows! { c, "SELECT jsonb_build_array(settings, changes)::text FROM public.settings ORDER BY rev" };
    eq! { settings, [
        r#"[{"theme": "dark"}, []]"#,
        r#"[{"theme": "dark", "devices": {"nodes": {"box": {"cap": 2}}}}, [{"to": 2, "from": 1, "path": "devices.nodes.box.cap"}, {"to": {"nodes": {"box": {"cap": 1}}}, "from": null, "path": "devices"}, {"to": "dark", "from": null, "path": "theme"}]]"#,
    ] };
    eq! { left(&c).await, Vec::<String>::new() };
}

/// A node, its ask, a routine and its fire, as a store held them before migration 0220 moved them out of goals.
const PLATFORM_ROWS: &str = "
    INSERT INTO world.agents (agent_id, model) VALUES ('ada', 'test-model');
    INSERT INTO talk.conversations (conversation_id, agent_id, kind, system_prompt)
        VALUES ('00000000-0000-4000-8000-000000000001', 'ada', 'app', '');
    INSERT INTO goals.nodes (node_id, name, keeper) VALUES ('00000000-0000-4000-8000-000000000002', 'box', 'ada');
    INSERT INTO goals.node_asks (ask_id, node_id, action, target)
        VALUES ('00000000-0000-4000-8000-000000000003', '00000000-0000-4000-8000-000000000002', 'restart', 'codex');
    INSERT INTO goals.routines (routine_id, keeper, conversation_id, name, cron, zone, prompt, next_due)
        VALUES ('00000000-0000-4000-8000-000000000004', 'ada', '00000000-0000-4000-8000-000000000001', 'tea', '0 9 * * *',
            'UTC', 'Tea?', '2026-12-01T09:00:00Z');
    INSERT INTO goals.fires (routine_id, slot, turn_id)
        SELECT routine_id, next_due, '00000000-0000-4000-8000-000000000005' FROM goals.routines WHERE name = 'tea';";

/// Each scheduler and node table in `schema`: its rows, the digest of its rows, its constraints, indexes and grants.
async fn platform_tables(c: &Client, schema: &str) -> Vec<String> {
    let mut tables = Vec::new();
    for table in ["fires", "node_asks", "nodes", "routines"] {
        let shape: String = q1! { c, "SELECT concat_ws(' | ', c.relname,
                (SELECT string_agg(conname || ' ' || contype::text, ', ' ORDER BY conname) FROM pg_constraint WHERE conrelid = c.oid),
                (SELECT string_agg(i.relname, ', ' ORDER BY i.relname) FROM pg_index AS x JOIN pg_class AS i ON i.oid = x.indexrelid
                    WHERE x.indrelid = c.oid),
                c.relacl::text, 'row security ' || c.relrowsecurity)
            FROM pg_class AS c WHERE c.relnamespace = $1::text::regnamespace AND c.relname = $2", schema, table };
        let rows: String = q1! { c, &format!("SELECT count(*) || ' rows ' || coalesce(md5(string_agg(t::text, '|' ORDER BY t::text)), '')
        FROM {schema}.{table} AS t") };
        tables.push(format!("{shape} | {rows}"));
    }
    tables
}

#[tokio::test]
async fn the_platform_migration_moves_the_scheduler_and_node_tables_to_public_with_every_row_key_and_grant()
 {
    let store = support::unmigrated();
    let c = connect_pg(&store.owner_dsn("lina")).await;
    batch! { c, ALPHA_1_FIRST_START };
    migrate_below(&c, "0220").await;
    // Where `lina-core migrate` keeps its ledger since 0206, so the binary below runs only what follows 0219.
    batch! { c, &format!("ALTER TABLE memory.schema_migrations SET SCHEMA public; {PLATFORM_ROWS}") };
    let before = platform_tables(&c, "goals").await;
    let reports = Path::new(env!("CARGO_TARGET_TMPDIR")).join("platform_migration");
    fs::create_dir_all(&reports).unwrap();
    let (taken, compared) = (reports.join("before.json"), reports.join("after.json"));
    for report in [&taken, &compared] {
        let _ = fs::remove_file(report);
    }
    let dsn = store.owner_dsn("lina");
    cli_ok(&lina_cli(
        &[("LINA_STORE_OWNER_DSN", &dsn)],
        &["data", "report", taken.to_str().unwrap()],
    ));

    store.migrate("lina");

    eq! { platform_tables(&c, "public").await, before };
    let left: i64 = q1! { c, "SELECT count(*) FROM pg_class WHERE relnamespace = 'goals'::regnamespace
    AND relname IN ('nodes', 'node_asks', 'routines', 'fires')" };
    eq! { left, 0 };
    let stand: i64 = q1! { c, "SELECT count(*) FROM goals.goal_stand" };
    eq! { stand, 0, "the goal stand view reads the node table where it is now" };
    let out = cli_ok(&lina_cli(
        &[("LINA_STORE_OWNER_DSN", &dsn)],
        &[
            "data",
            "report",
            compared.to_str().unwrap(),
            "--before",
            taken.to_str().unwrap(),
        ],
    ));
    ok! { out.contains("verdict: only additions"), "{out}" };
    let cmp = &read_json(&compared)["compared"];
    eq! { (&cmp["missing"], &cmp["changed"]), (&serde_json::json!([]), &serde_json::json!([])) };
}

#[test]
fn clusters_started_together_in_one_process_get_no_shared_folder() {
    let threads: Vec<_> = (0..64)
        .map(|_| std::thread::spawn(|| (0..64).map(|_| support::store_name()).collect::<Vec<_>>()))
        .collect();
    let names: Vec<String> = threads
        .into_iter()
        .flat_map(|t| t.join().unwrap())
        .collect();
    let distinct: std::collections::BTreeSet<_> = names.iter().collect();
    eq! { distinct.len(), names.len(), "two clusters were given one folder" };
}
