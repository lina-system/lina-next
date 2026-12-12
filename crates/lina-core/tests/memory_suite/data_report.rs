use std::fs;
use std::path::{Path, PathBuf};
use std::process::Output;

use serde_json::{Value, json};

use crate::{cli_ok, connect_pg, db_init, lina_cli, read_json, support};

const SEED: &str = "
    INSERT INTO talk.conversations (conversation_id, agent_id, kind, system_prompt)
        SELECT gen_random_uuid(), agent, 'app', 'You are ' || agent || ', a LINA agent.' FROM unnest(ARRAY['ada', 'ben', 'cy']) AS agent;
    INSERT INTO public.settings (rev, by, base, settings)
        SELECT coalesce(max(rev), 0) + 1, '{\"agent\": \"ada\"}', coalesce(max(rev), 0), '{\"theme\": \"dark\"}' FROM public.settings;
    INSERT INTO goals.reports (report_id, agent_id, title, summary, card)
        VALUES ('rep_000000000001', 'ada', 'Weekly review', 'What moved this week.', 'card-1'), ('rep_000000000002', 'ben', 'Trip plan', 'Trains and a ferry.', NULL);
    CREATE SCHEMA sample;
    CREATE TABLE sample.metadata (agent_id text NOT NULL, key text NOT NULL, value text NOT NULL, PRIMARY KEY (agent_id, key));
    INSERT INTO sample.metadata (agent_id, key, value) VALUES ('ada', 'k1', 'one'), ('ben', 'k1', 'two'), ('cy', 'k1', 'three'), ('cy', 'k2', 'four');
    INSERT INTO memory.chunks (source, agent_id, message_ids, text) VALUES ('messages', 'ada', '{1,2}', 'We met at the station.'), ('messages', 'ben', '{3}', 'Lunch at noon.');
    CREATE TABLE sample.documents (id bigint GENERATED ALWAYS AS IDENTITY PRIMARY KEY, agent_id text NOT NULL, content text NOT NULL, weight real NOT NULL, created_at timestamptz NOT NULL DEFAULT now());
    INSERT INTO sample.documents (agent_id, content, weight) VALUES ('ada', 'Likes tea.', 0.1), ('ben', 'Runs on Sundays.', 2.5), ('cy', 'Moved in May.', 1e-7);";

fn file(name: &str) -> PathBuf {
    let dir = Path::new(env!("CARGO_TARGET_TMPDIR")).join("data_report");
    fs::create_dir_all(&dir).unwrap();
    let f = dir.join(format!("{name}.json"));
    let _ = fs::remove_file(&f);
    f
}
fn in_store(dsn: &str, name: &str) -> String {
    format!("{} dbname={name}", dsn.rsplit_once(" dbname=").unwrap().0)
}
fn report(dsn: &str, path: &Path, before: Option<&Path>) -> Output {
    let mut args = vec!["data", "report", path.to_str().unwrap()];
    if let Some(b) = before {
        args.extend(["--before", b.to_str().unwrap()]);
    }
    lina_cli(&[("LINA_STORE_OWNER_DSN", dsn)], &args)
}
async fn seeded(name: &str) -> (support::Database, PathBuf) {
    let db = db_init(name, &["ada", "ben", "cy"]);
    let open = connect_pg(&db.owner_dsn()).await;
    batch! { open, "BEGIN; SELECT pg_current_xact_id()" };
    batch! { connect_pg(&db.owner_dsn()).await, SEED };
    let before = file(&format!("{name}_before"));
    cli_ok(&report(&db.owner_dsn(), &before, None));
    batch! { open, "COMMIT" };
    (db, before)
}

#[tokio::test]
async fn new_tables_columns_and_rows_are_only_additions() {
    let (db, before) = seeded("data_report_add").await;
    let rec = read_json(&before);
    let doc = rec["tables"]
        .as_array()
        .unwrap()
        .iter()
        .find(|t| t["schema"] == "sample" && t["table"] == "documents")
        .unwrap();
    eq! { (&doc["rows"], &doc["columns"]), (&json!(3), &json!(["agent_id", "content", "created_at", "id", "weight"])) };
    let c = connect_pg(&db.owner_dsn()).await;
    batch! { c, "CREATE TABLE goals.extra (id int, note text); INSERT INTO goals.extra VALUES (1, 'new'); ALTER TABLE goals.reports ADD COLUMN note text;
    INSERT INTO sample.metadata (agent_id, key, value) VALUES ('ada', 'k2', 'five'), ('ben', 'k2', 'six'); INSERT INTO sample.documents (agent_id, content, weight) VALUES ('cy', 'Has a cat.', 3);" };
    let after = file("data_report_add_after");
    ok! { cli_ok(&report(&db.owner_dsn(), &after, Some(&before))).contains("verdict: only additions") };
    let cmp = &read_json(&after)["compared"];
    eq! { (&cmp["verdict"], &cmp["missing"], &cmp["changed"], &cmp["added_tables"]), (&json!("only additions"), &json!([]), &json!([]), &json!(["goals.extra"])) };
    eq! { cmp["added_columns"], json!([{"table": "goals.reports", "columns": ["note"]}]) };
    eq! { cmp["added_rows"], json!([{"table": "sample.documents", "rows": 1}, {"table": "sample.metadata", "rows": 2}]) };
}

#[tokio::test]
async fn a_report_taken_before_the_tables_moved_compares_each_table_with_the_one_it_became() {
    let (db, before) = seeded("data_report_moved").await;
    // The report as a store wrote it before migration 0206: the same tables under their earlier names.
    let mut report_before = read_json(&before);
    for t in report_before["tables"].as_array_mut().unwrap() {
        let was = match (t["schema"].as_str().unwrap(), t["table"].as_str().unwrap()) {
            ("public", "settings") => ("work", "settings"),
            ("goals", "reports") => ("reports", "report"),
            ("memory", "chunks") => ("vec", "chunks"),
            _ => continue,
        };
        (t["schema"], t["table"]) = (json!(was.0), json!(was.1));
    }
    let earlier = file("data_report_moved_earlier");
    fs::write(&earlier, report_before.to_string()).unwrap();
    let c = connect_pg(&db.owner_dsn()).await;
    batch! { c, "INSERT INTO sample.metadata (agent_id, key, value) VALUES ('ada', 'k2', 'five')" };
    let after = file("data_report_moved_after");
    ok! { cli_ok(&report(&db.owner_dsn(), &after, Some(&earlier))).contains("verdict: only additions") };
    let cmp = &read_json(&after)["compared"];
    eq! { (&cmp["missing"], &cmp["changed"], &cmp["added_tables"]), (&json!([]), &json!([]), &json!([])) };

    batch! { c, "UPDATE goals.reports SET title = 'Another title' WHERE report_id = 'rep_000000000001'" };
    let changed = file("data_report_moved_changed");
    let out = report(&db.owner_dsn(), &changed, Some(&earlier));
    eq! { out.status.code(), Some(1), "{out:?}" };
    eq! { read_json(&changed)["compared"]["changed"], json!([{"table": "goals.reports", "before_rows": 2, "rows": 2}]) };
}

#[tokio::test]
async fn a_report_taken_before_the_nodes_took_their_name_pairs_renamed_columns_and_passes_the_rewritten_settings()
 {
    let db = db_init("data_report_nodes", &["ada"]);
    let c = connect_pg(&db.owner_dsn()).await;
    // The tables as migration 0207 found them: the machine's id column and the settings key under their earlier names.
    batch! { c, "INSERT INTO public.nodes (node_id, name, keeper) VALUES (gen_random_uuid(), 'box', 'ada');
        INSERT INTO public.settings (rev, by, base, settings)
            SELECT coalesce(max(rev), 0) + 1, '{\"agent\": \"ada\"}', coalesce(max(rev), 0), '{\"devices\": {\"workers\": {\"box\": {\"cap\": 2}}}}' FROM public.settings;
        ALTER TABLE public.nodes RENAME COLUMN node_id TO machine_id; ALTER TABLE goals.runs RENAME COLUMN node_id TO machine_id" };
    let taken = file("data_report_nodes_taken");
    cli_ok(&report(&db.owner_dsn(), &taken, None));
    // The same report under the names of the last release, and under those a store had between 0206 and 0207.
    let named = |settings: (&str, &str), nodes: (&str, &str), name: &str| {
        let mut report = read_json(&taken);
        for t in report["tables"].as_array_mut().unwrap() {
            let was = match (t["schema"].as_str().unwrap(), t["table"].as_str().unwrap()) {
                ("public", "settings") => settings,
                ("public", "nodes") => nodes,
                _ => continue,
            };
            (t["schema"], t["table"]) = (json!(was.0), json!(was.1));
        }
        let before = file(name);
        fs::write(&before, report.to_string()).unwrap();
        before
    };
    let before = named(
        ("work", "settings"),
        ("work", "machines"),
        "data_report_nodes_before",
    );
    let between = named(
        ("public", "settings"),
        ("goals", "machines"),
        "data_report_nodes_between",
    );
    batch! { c, "ALTER TABLE public.nodes RENAME COLUMN machine_id TO node_id; ALTER TABLE goals.runs RENAME COLUMN machine_id TO node_id" };
    let paired = file("data_report_nodes_paired");
    ok! { cli_ok(&report(&db.owner_dsn(), &paired, Some(&between))).contains("verdict: only additions") };
    let cmp = &read_json(&paired)["compared"];
    eq! { (&cmp["missing"], &cmp["changed"], &cmp["added_columns"], &cmp["added_tables"]), (&json!([]), &json!([]), &json!([]), &json!([])) };

    batch! { c, "UPDATE public.settings SET settings = '{\"devices\": {\"nodes\": {\"box\": {\"cap\": 2}}}}' WHERE settings ? 'devices'" };
    let settings = cnt!(c, "public.settings");

    let after = file("data_report_nodes_after");
    ok! { cli_ok(&report(&db.owner_dsn(), &after, Some(&before))).contains("verdict: only additions") };
    let cmp = &read_json(&after)["compared"];
    eq! { (&cmp["missing"], &cmp["changed"], &cmp["added_columns"]), (&json!([]), &json!([]), &json!([])) };
    eq! { cmp["rewritten"], json!([{"table": "public.settings", "rows": settings}]) };

    batch! { c, "UPDATE public.nodes SET name = 'other'; DELETE FROM public.settings WHERE settings ? 'devices'" };
    let lost = file("data_report_nodes_lost");
    let out = report(&db.owner_dsn(), &lost, Some(&before));
    eq! { out.status.code(), Some(1), "{out:?}" };
    eq! { read_json(&lost)["compared"]["changed"], json!([
        {"table": "public.nodes", "before_rows": 1, "rows": 1},
        {"table": "public.settings", "before_rows": settings, "rows": settings - 1},
    ]) };
}

#[tokio::test]
async fn a_report_of_an_alpha_1_store_compares_after_the_upgrade_with_only_the_dropped_tables_missing()
 {
    let (store, c) = crate::migrate::alpha_1_store().await;
    let dsn = store.owner_dsn("lina");
    let before = file("data_report_upgrade_before");
    cli_ok(&report(&dsn, &before, None));
    let dropped: Vec<String> = read_json(&before)["tables"]
        .as_array()
        .unwrap()
        .iter()
        .map(|t| {
            format!(
                "{}.{}",
                t["schema"].as_str().unwrap(),
                t["table"].as_str().unwrap()
            )
        })
        .filter(|t| t.starts_with("ctx.") || crate::migrate::DROPPED.contains(&t.as_str()))
        .collect();
    ok! { dropped.len() > 20, "{dropped:?}" };
    drop(c);
    store.migrate("lina");

    let after = file("data_report_upgrade_after");
    let out = report(&dsn, &after, Some(&before));
    // A table that is gone makes the verdict "changed": the person reads the list against the reviewed drops.
    eq! { out.status.code(), Some(1), "{out:?}" };
    let cmp = &read_json(&after)["compared"];
    // Gone: the tables migrations 0204 and 0205 drop, and the one column 0205 drops from a table that stays.
    let mut missing: Vec<(String, Value)> = cmp["missing"]
        .as_array()
        .unwrap()
        .iter()
        .map(|m| {
            (
                m["table"].as_str().unwrap().to_owned(),
                m["columns"].clone(),
            )
        })
        .collect();
    let mut gone: Vec<(String, Value)> = dropped.into_iter().map(|t| (t, json!([]))).collect();
    gone.push(("memory.pages".to_owned(), json!(["root_id"])));
    missing.sort_by(|a, b| a.0.cmp(&b.0));
    gone.sort_by(|a, b| a.0.cmp(&b.0));
    let only = |a: &[(String, Value)], b: &[(String, Value)]| -> Vec<(String, Value)> {
        a.iter().filter(|x| !b.contains(x)).cloned().collect()
    };
    eq! { (only(&missing, &gone), only(&gone, &missing)), (vec![], vec![]) };
    eq! { (&cmp["changed"], &cmp["rewritten"]), (&json!([]), &json!([{"table": "public.settings", "rows": 2}])) };
    eq! { cmp["added_rows"], json!([{"table": "public.schema_migrations", "rows": crate::migrate::after_alpha_1()}]) };
}

#[rustfmt::skip]
const LOSS: &[(&str, &str, &str, &str)] = &[
    ("update", "UPDATE sample.metadata SET value = 'ONE' WHERE agent_id = 'ada' AND key = 'k1'", "changed", r#"[{"table":"sample.metadata","before_rows":4,"rows":4}]"#),
    ("swap", "DELETE FROM memory.chunks WHERE agent_id = 'ben'; INSERT INTO memory.chunks (source, agent_id, message_ids, text) VALUES ('messages', 'ben', '{4}', 'Dinner at eight.')", "changed", r#"[{"table":"memory.chunks","before_rows":2,"rows":2}]"#),
    ("delete", "DELETE FROM sample.documents WHERE agent_id = 'cy'", "changed", r#"[{"table":"sample.documents","before_rows":3,"rows":2}]"#),
    ("drop_column", "ALTER TABLE goals.reports DROP COLUMN card", "missing", r#"[{"table":"goals.reports","columns":["card"]}]"#),
    ("drop_table", "DROP TABLE sample.documents", "missing", r#"[{"table":"sample.documents","columns":[]}]"#),
];

#[tokio::test]
async fn a_changed_or_lost_row_column_or_table_is_reported_and_fails() {
    let (db, before) = seeded("data_report_loss").await;
    let owner = db.owner_dsn();
    let server = connect_pg(&in_store(&owner, "postgres")).await;
    for &(case, change, list, entries) in LOSS {
        let copy = format!("data_report_loss_{case}");
        batch! { server, &format!("CREATE DATABASE {copy} TEMPLATE data_report_loss") };
        let dsn = in_store(&owner, &copy);
        batch! { connect_pg(&dsn).await, change };
        let after = file(&copy);
        let out = report(&dsn, &after, Some(&before));
        eq! { out.status.code(), Some(1), "{case}: {out:?}" };
        ok! { String::from_utf8_lossy(&out.stdout).contains("verdict: changed"), "{case}" };
        let cmp = &read_json(&after)["compared"];
        let want: Value = serde_json::from_str(entries).unwrap();
        eq! { (&cmp["verdict"], &cmp[list]), (&json!("changed"), &want), "{case}" };
        eq! { cmp[if list == "missing" { "changed" } else { "missing" }], json!([]), "{case}" };
    }
}

/// As a person does it: with the tools of the store that holds the databases.
fn dump_and_restore(db: &support::Database, from: &str, into: &str) {
    db.sh(&format!(
        r#"dump=$(mktemp) && pg_dump --format=custom --file "$dump" {from} && pg_restore --exit-on-error --dbname {into} "$dump" && rm "$dump""#
    ));
}

#[tokio::test]
async fn a_dump_restored_into_another_database_holds_the_same_data() {
    let (db, before) = seeded("data_report_restore").await;
    let owner = db.owner_dsn();
    let srv = connect_pg(&in_store(&owner, "postgres")).await;
    batch! { srv, "CREATE DATABASE data_report_restored TEMPLATE template0" };
    dump_and_restore(&db, "data_report_restore", "data_report_restored");
    let after = file("data_report_restored");
    cli_ok(&report(
        &in_store(&owner, "data_report_restored"),
        &after,
        Some(&before),
    ));
    let cmp = &read_json(&after)["compared"];
    eq! { (&cmp["verdict"], &cmp["before_database"]), (&json!("only additions"), &json!("data_report_restore")) };
    for list in [
        "missing",
        "changed",
        "added_tables",
        "added_columns",
        "added_rows",
    ] {
        eq! { cmp[list], json!([]), "{list}" };
    }
    eq! { cmp["same"], read_json(&before)["tables"].as_array().unwrap().len() };
}

#[tokio::test]
async fn a_role_under_row_level_security_is_refused() {
    let db = support::database("data_report_app");
    let refused = file("data_report_app");
    let out = report(&db.app_dsn(), &refused, None);
    let said = String::from_utf8_lossy(&out.stderr);
    eq! { out.status.code(), Some(1), "{out:?}" };
    ok! { said.contains("lina_app is neither a superuser nor bypasses row-level security") && !refused.exists(), "{said}" };
}

/// Change events as a store below migration 0212 holds them: the goals domain's under `work`, beside other sources.
const EVENTS: &str = "(source, kind, id) VALUES ('work', 'goal', 'g-1'), ('work', 'task', 't-1'), ('talk', 'turn', 'u-1'), ('agents', 'agent', 'ada')";

/// A store of v0.0.1-alpha.1.1 (migrations up to 0208) with `EVENTS`, its report, and the store migrated to the end.
async fn events_upgraded(name: &str) -> (support::Unmigrated, tokio_postgres::Client, PathBuf) {
    let (store, c) = crate::migrate::store_below("0209").await;
    batch! { c, &format!("INSERT INTO public.events {EVENTS}") };
    let before = file(&format!("{name}_before"));
    cli_ok(&report(&store.owner_dsn("lina"), &before, None));
    store.migrate("lina");
    (store, c, before)
}

fn compared(dsn: &str, name: &str, before: &Path) -> (Option<i32>, Value) {
    let after = file(name);
    let out = report(dsn, &after, Some(before));
    (out.status.code(), read_json(&after)["compared"].clone())
}

#[tokio::test]
async fn the_event_sources_0212_renames_after_the_report_are_rewritten_rows_not_a_change() {
    let (store, c, before) = events_upgraded("data_report_0212").await;
    let dsn = store.owner_dsn("lina");
    eq! { rows! { c, "SELECT source FROM public.events ORDER BY seq" => |r| r.get::<_, String>(0) }, ["goals", "goals", "talk", "agents"] };
    let (code, cmp) = compared(&dsn, "data_report_0212_after", &before);
    eq! { (code, &cmp["changed"], &cmp["rewritten"]), (Some(0), &json!([]), &json!([{"table": "public.events", "rows": 2}])) };
    // An event the upgraded core appends is an addition beside them.
    batch! { c, "INSERT INTO public.events (source, kind, id) VALUES ('goals', 'goal', 'g-2')" };
    let (code, cmp) = compared(&dsn, "data_report_0212_added", &before);
    eq! { (code, &cmp["changed"], &cmp["rewritten"]), (Some(0), &json!([]), &json!([{"table": "public.events", "rows": 2}])) };
    ok! { cmp["added_rows"].as_array().unwrap().contains(&json!({"table": "public.events", "rows": 1})), "{cmp}" };

    // A report of v0.0.1-alpha.1, when the table was memory.events, pairs the same way.
    let (old, c) = crate::migrate::store_below("0204").await;
    batch! { c, &format!("INSERT INTO memory.events {EVENTS}") };
    let before = file("data_report_0212_alpha_1_before");
    cli_ok(&report(&old.owner_dsn("lina"), &before, None));
    old.migrate("lina");
    let (_, cmp) = compared(
        &old.owner_dsn("lina"),
        "data_report_0212_alpha_1_after",
        &before,
    );
    eq! { (&cmp["changed"], &cmp["rewritten"]), (&json!([]), &json!([{"table": "public.events", "rows": 2}])) };
}

#[tokio::test]
async fn any_other_change_to_the_events_stays_a_change() {
    let changed =
        |table_rows: i64| json!([{"table": "public.events", "before_rows": 4, "rows": table_rows}]);
    for (case, sql, rows) in [
        ("another column", "UPDATE public.events SET kind = 'moved' WHERE id = 't-1'", 4),
        ("another source", "UPDATE public.events SET source = 'goals' WHERE source = 'talk'", 4),
        ("a renamed row deleted and written again", "CREATE TEMP TABLE e AS SELECT * FROM public.events WHERE id = 'g-1';
            DELETE FROM public.events WHERE id = 'g-1'; INSERT INTO public.events OVERRIDING SYSTEM VALUE SELECT * FROM e", 4),
        ("a renamed row written again in place", "UPDATE public.events SET source = 'goals' WHERE id = 'g-1'", 4),
        ("a row gone", "DELETE FROM public.events WHERE id = 'u-1'", 3),
    ] {
        let (store, c, before) = events_upgraded(&format!("data_report_0212_{}", case.replace(' ', "_"))).await;
        batch! { c, sql };
        let (code, cmp) = compared(&store.owner_dsn("lina"), &format!("data_report_0212_{}_after", case.replace(' ', "_")), &before);
        eq! { (code, &cmp["changed"]), (Some(1), &changed(rows)), "{case}" };
    }
}

#[tokio::test]
async fn the_rename_of_0212_once_reported_is_no_excuse_for_a_later_one() {
    // 0212 ran before this report: the same statement run again afterwards is a change like any other.
    let (store, c, _) = events_upgraded("data_report_0212_seen").await;
    batch! { c, "INSERT INTO public.events (source, kind, id) VALUES ('work', 'goal', 'g-3')" };
    let before = file("data_report_0212_seen_before");
    cli_ok(&report(&store.owner_dsn("lina"), &before, None));
    batch! { c, "UPDATE public.events SET source = 'goals' WHERE source = 'work'" };
    let (code, cmp) = compared(
        &store.owner_dsn("lina"),
        "data_report_0212_seen_after",
        &before,
    );
    eq! { (code, &cmp["changed"], &cmp["rewritten"]), (Some(1), &json!([{"table": "public.events", "before_rows": 5, "rows": 5}]), &Value::Null) };
}
