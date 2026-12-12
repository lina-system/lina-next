//! Notices (lina#1655): one line an agent tells the person, never a to-do and never a card.

use lina_core::nodes;
use lina_core::store::{AgentId, Store};
use lina_core::talk::{self, Notice};
use serde_json::{Value, json};

use super::server::{Core, GOAL_DRIVER_ON};
use super::{
    Answer, Duration, Magpie, NO_ITEM, Reply, arr, assert_err, call_reply, check, client,
    count_scoped, count_sql, eq, get_ok, goal, mapv, post, post_empty, seq, setup_core,
    setup_store, sh, stream_reply, table, until, until_call, url,
};

async fn notices(c: &Core) -> Value {
    get_ok(c, "GET /notices", "/notices").await
}
async fn mark(c: &Core, id: &str) -> Answer {
    let p = format!("/notices/{id}/read");
    post_empty(c, "POST /notices/{id}/read", &p).await
}
async fn events(s: &Store, notice: &str) -> i64 {
    sh! { s, |tx| Ok(tx.query_one("SELECT count(*) FROM public.events WHERE source = 'goals' AND kind = 'notice' AND id = $1", &[&notice]).await?.get(0)) }
}
fn notice_ids(r: &Value) -> Vec<String> {
    mapv(arr(&r["notices"]), |n| n["id"].as_str().unwrap().to_owned())
}
fn failing(tool: &str, kind: &str) -> Value {
    json!({"tool": tool, "kind": kind, "exit_code": 1, "tail": "not signed in"})
}
fn asked(m: &Magpie) -> String {
    mapv(&m.requests(), |r| r.body.to_string()).join("\n")
}
fn check_words(text: &str, exp: &[&str], bad: &[&str]) {
    seq! { for s in exp { assert!(text.contains(s), "{text}"); } for s in bad { assert!(!text.contains(s), "{text}"); } }
}

async fn start_box(
    db: &str,
    replies: Vec<Reply>,
) -> (super::support::Database, Store, Magpie, Core) {
    let (db, s) = setup_store(db).await;
    sh! { s, |tx| nodes::machine_invite(tx, "box", &AgentId::new("alpha"), "box", Duration::from_secs(600)).await?; nodes::machine_join(tx, "box", "box-token").await?; Ok(()) };
    let m = Magpie::start(replies);
    let c = Core::start_with_args(&db, &m, GOAL_DRIVER_ON);
    (db, s, m, c)
}

async fn poll(c: &Core, tools: &[&str], failing: Value) {
    let facts = json!({"os": "linux", "arch": "x86_64", "cpus": 1, "memory": 1, "slots": 1, "steady": true, "fast_link": true});
    let body = json!({"room": 0, "tools": tools, "claims": [], "facts": facts, "failing": failing});
    let res = client()
        .post(url(c, "/node/poll"))
        .bearer_auth("box-token")
        .json(&body)
        .send()
        .await
        .unwrap();
    assert_eq!(res.status(), 200, "{}", res.text().await.unwrap());
}

struct FailBox {
    _db: super::support::Database,
    store: Store,
    magpie: Magpie,
    core: Core,
    read: Value,
    day: String,
}

async fn box_fail(
    db: &str,
    lines: &[&str],
    talk: Option<&str>,
    ok: &[&str],
    fail: Value,
    sub: &str,
) -> FailBox {
    let (db, s, m, c) = start_box(db, mapv(lines, |t| stream_reply(t))).await;
    seq! { if let Some(msg) = talk { super::talk(&c, "alpha", msg).await; } poll(&c, ok, json!([])).await; poll(&c, &[], fail).await; }
    let read = until("the notice never came", || async {
        let r = notices(&c).await;
        let ns = arr(&r["notices"]);
        (ns.len() == 1 && ns[0]["sentence"].as_str().unwrap_or("").contains(sub)).then_some(r)
    })
    .await;
    let since = read["notices"][0]["data"]["tools"][0]["since"]
        .as_i64()
        .unwrap() as f64;
    let day: String = sh! { s, |tx| Ok(tx.query_one("SELECT to_char(to_timestamp($1) AT TIME ZONE 'UTC', 'YYYY-MM-DD')", &[&since]).await?.get(0)) };
    FailBox {
        _db: db,
        store: s,
        magpie: m,
        core: c,
        read,
        day,
    }
}

#[tokio::test]
async fn a_goal_session_s_notice_is_its_agent_s_word_and_never_a_to_do_or_a_card() {
    let (db, store) = setup_store("contract_notice_word").await;
    let (goal, _) = goal(&store, "alpha", "Book the train").await;
    let line = "I took the earlier train, which is easy to change.";
    let nr = call_reply("call_notice", "notice", json!({"line": line}));
    let sr = call_reply(
        "call_stop",
        "goal_set",
        json!({"state": "stopped", "why": "booked"}),
    );
    let rs = vec![nr, sr, stream_reply("Stopped.")];
    let magpie = Magpie::start(rs);
    let core = Core::start_with_args(&db, &magpie, GOAL_DRIVER_ON);
    let wait_fn = || async {
        let r = notices(&core).await;
        (!arr(&r["notices"]).is_empty()).then_some(r)
    };
    let msg = "the session wrote no notice or sent no result for call_notice";
    let (read, told) = until_call(msg, &magpie, "call_notice", wait_fn).await;
    let n = &read["notices"][0];
    let id = n["id"].as_str().unwrap();
    let chat_q = "SELECT count(*) FROM talk.messages m JOIN talk.conversations c ON m.conversation_id = c.conversation_id::text WHERE c.agent_id = 'alpha' AND c.kind = 'app' AND NOT (coalesce(m.native, '{}') ?| ARRAY['ended', 'note'])";
    seq! {
        check!(n; "kind" => "word", "agent" => "alpha", "sentence" => line, "item_id" => json!(goal.0), "data" => Value::Null, "read" => false);
        eq! { told => json!({"notice_id": id}); read["unread"] => 1; events(&store, id).await => 1; count_sql(&store, "SELECT count(*) FROM goals.todos").await => 0; count_scoped(&store, "alpha", chat_q).await => 0; }
    }
}

#[tokio::test]
async fn a_tool_never_proven_on_the_machine_writes_no_notice() {
    let rs = vec![stream_reply("claude on box stopped working.")];
    let (_db, _s, magpie, core) = start_box("contract_notice_tool_never", rs).await;
    seq! { poll(&core, &[], json!([failing("claude", "no_token")])).await; eq! { arr(&notices(&core).await["notices"]).len() => 0; magpie.requests().is_empty() => true; } }
}

#[tokio::test]
async fn a_tool_that_worked_and_then_stopped_is_one_notice_in_the_persons_words() {
    let s = "claude on box stopped working, so sign in again.";
    let (c, f) = (&["claude"], json!([failing("claude", "no_token")]));
    let b = box_fail("contract_notice_tool_stopped", &[s], None, c, f, s).await;
    let (n, body) = (&b.read["notices"][0], asked(&b.magpie));
    seq! {
        assert_eq!(b.magpie.requests().len(), 1, "{body}");
        check_words(&body, &["claude", "box", &b.day, "sign in again"], &["exit_code", "no_token", "sandbox", "not signed in", "`", "You are Alpha"]);
        check!(n; "kind" => "tool_failing", "agent" => "alpha", "item_id" => Value::Null);
        assert_eq!(events(&b.store, n["id"].as_str().unwrap()).await, 2);
        poll(&b.core, &[], json!([failing("claude", "no_token")])).await;
        eq! { arr(&notices(&b.core).await["notices"]).len() => 1; b.magpie.requests().len() => 1; }
    }
}

#[tokio::test]
async fn one_poll_names_every_tool_that_stopped_in_one_notice() {
    let s = "claude and codex on box both stopped working.";
    let f = json!([failing("codex", "sandbox"), failing("claude", "no_token")]);
    let ok = &["claude", "codex"];
    let b = box_fail("contract_notice_tool_poll", &[s], None, ok, f, s).await;
    let tools = mapv(arr(&b.read["notices"][0]["data"]["tools"]), |t| {
        t["tool"].as_str().unwrap()
    });
    seq! { assert_eq!(tools, ["claude", "codex"]); assert_eq!(b.magpie.requests().len(), 1); check_words(&asked(&b.magpie), &["claude", "codex", "sign in again"], &["sandbox", "exit_code", "`"]); }
}

#[tokio::test]
async fn a_notice_whose_sentence_was_not_kept_reads_as_the_cores_sentence() {
    let (ls, c) = (&["Stopped.\nSign in."][..], &["claude"]);
    let f = json!([failing("claude", "sandbox")]);
    let b = box_fail(
        "contract_notice_tool_owed",
        ls,
        None,
        c,
        f,
        "stopped working",
    )
    .await;
    let sentence = b.read["notices"][0]["sentence"].as_str().unwrap();
    seq! { assert_eq!(sentence, format!("claude on box stopped working on {}.", b.day)); check_words(sentence, &[], &["sandbox", "`", "sign in"]); }
}

#[tokio::test]
async fn a_tool_notice_with_no_kept_sentence_reads_in_the_persons_language() {
    let (ls, c) = (&["네.", "Stopped.\nSign in."][..], &["claude"]);
    let f = json!([failing("claude", "sandbox")]);
    let db = "contract_notice_tool_language";
    let b = box_fail(db, ls, Some("기차표"), c, f, "작동이").await;
    eq! { b.read["notices"][0]["sentence"] => format!("box에서 {}부터 claude 작동이 멈췄습니다.", b.day); }
}

#[tokio::test]
async fn a_desk_notice_reads_that_the_files_are_not_saved_yet_and_why() {
    let (_db, store, _m, core) = setup_core("contract_notice_desk", vec![]).await;
    let (goal, _) = goal(&store, "alpha", "Plan the trip").await;
    let data = json!({"run": "6f1d2c3a-0000-4000-8000-000000000581", "task": "Write it", "cause": "git push: no space left on device"});
    sh! { store, |tx| talk::notice_add(tx, &AgentId::new("alpha"), Notice::DeskFailing(&data), Some(goal.0)).await };
    let read = notices(&core).await;
    let said =
        "The files of Write it are not saved to the Desk yet: git push: no space left on device.";
    check!(&read["notices"][0]; "kind" => "desk_failing", "agent" => "alpha", "sentence" => said, "item_id" => json!(goal.0), "data" => data, "read" => false);
}

#[tokio::test]
async fn the_read_is_newest_first_and_a_read_mark_is_one_event_once() {
    let (_db, store, _m, core) = setup_core("contract_notice_read", vec![]).await;
    let (goal, _) = goal(&store, "alpha", "Plan the trip").await;
    let data = json!({"machine": "box", "tools": [{"tool": "codex", "kind": "version", "exit_code": null}]});
    let written: Vec<String> = sh! { store, |tx|
        let (a, b) = (AgentId::new("alpha"), AgentId::new("beta"));
        let rows = [talk::notice_add(tx, &a, Notice::Word("I picked the window seat."), Some(goal.0)).await?, talk::notice_add(tx, &a, Notice::ToolFailing(&data), None).await?, talk::notice_add(tx, &b, Notice::Word("The code review is in."), None).await?];
        Ok(mapv(&rows, |n| n.0.to_string()))
    };
    let read = notices(&core).await;
    let marked = mark(&core, &written[1]).await;
    let mut expected = read["notices"][1].clone();
    expected["read"] = json!(true);
    seq! {
        eq! { notice_ids(&read) => [written[2].as_str(), written[1].as_str(), written[0].as_str()]; read["unread"] => 3; read["notices"][1]["sentence"] => "codex on box stopped working."; (marked.status, marked.json()) => (200, expected.clone()); }
        let after = notices(&core).await; check!(after; "unread" => 2);
        eq! { after["notices"][1]["read"] => true; after["notices"][0]["read"] => false; events(&store, &written[1]).await => 2; }
        let again = mark(&core, &written[1]).await;
        eq! { (again.status, again.json()) => (200, expected); events(&store, &written[1]).await => 2; notices(&core).await["unread"] => 2; }
        table! { |u| { assert_err(&mark(&core, u).await, 404, "unknown_notice"); }; NO_ITEM; "not-a-uuid"; }
    }
}

async fn seed_paged(s: &Store) -> (Vec<uuid::Uuid>, uuid::Uuid) {
    sh! { s, |tx|
        let alpha = AgentId::new("alpha");
        let mut ids = Vec::with_capacity(120);
        for _ in 0..120 { ids.push(talk::notice_add(tx, &alpha, Notice::Word("Noted."), None).await?.0); }
        let mut sorted = ids.clone(); sorted.sort();
        let (lo, hi) = (sorted[0], sorted[1]);
        let rest: Vec<_> = ids.into_iter().filter(|id| *id != lo && *id != hi).collect();
        let q = "UPDATE talk.notices SET at = timestamptz '2020-01-01 00:00:00+00' + make_interval(secs => $2) WHERE notice_id = $1";
        seq! { for (i, id) in rest.iter().enumerate().take(99) { tx.execute(q, &[id, &(199.0 - i as f64)]).await?; } tx.execute(q, &[&hi, &100_f64]).await?; tx.execute(q, &[&lo, &100_f64]).await?; for (i, id) in rest.iter().skip(99).enumerate() { tx.execute(q, &[id, &(99.0 - i as f64)]).await?; } }
        let mut exp = rest[..99].to_vec(); seq! { exp.extend([hi, lo]); exp.extend_from_slice(&rest[99..]); }
        Ok((exp, hi))
    }
}

#[tokio::test]
async fn reading_through_the_newest_clears_unread_and_before_pages_past_a_shared_time() {
    let (_db, store, _m, core) = setup_core("contract_notice_through", vec![]).await;
    let (expected, hi) = seed_paged(&store).await;
    let (read, exp_text) = (notices(&core).await, mapv(&expected, ToString::to_string));
    let p = json!({"through": exp_text[0]});
    let marked = post(&core, "POST /notices/read", "/notices/read", p).await;
    let older = get_ok(&core, "GET /notices", &format!("/notices?before={hi}")).await;
    let older_ids = notice_ids(&older);
    let mut walked = notice_ids(&read);
    walked.extend(older_ids.clone());
    let added = sh! { store, |tx| talk::notice_add(tx, &AgentId::new("alpha"), Notice::Word("A later line."), None).await };
    let after = notices(&core).await;
    seq! {
        eq! { read["unread"] => 120; notice_ids(&read) => exp_text[..100]; marked.status => 200; marked.json() => json!({"unread": 0}); events(&store, &exp_text[0]).await => 2; events(&store, &exp_text[1]).await => 1; older["unread"] => 0; older_ids => exp_text[100..]; walked => exp_text; after["unread"] => 1; }
        check!(after["notices"][0]; "id" => added.0.to_string(), "read" => false); check!(after["notices"][1]; "id" => exp_text[0], "read" => true);
    }
}
