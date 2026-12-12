use lina_core::goals::{self as cg, EndedBy, NewTodo, OpenedBy, Prepared, Source, TodoId};
use lina_core::store::{AgentId, Store};
use reqwest::Method;
use serde_json::{Value, json};
use uuid::Uuid;

use crate::magpie::Magpie;
use crate::server::{Core, OTHER_ADDRESS, OWNER_ADDRESS};
use crate::{
    api_get, api_json, close_todo, db_init, events_after, new_task, new_todo, open_goal, open_todo,
    plan, start_gated, store,
};

async fn detail(s: &Store, id: Uuid) -> Vec<String> {
    q1! { s, "SELECT detail FROM goals.items WHERE item_id = $1", id }
}

#[tokio::test]
async fn an_open_to_do_s_detail_carries_no_awaited_value() {
    let db = db_init("todo_detail", &["alpha"]);
    let s = store(&db, 1).await;
    let alone = open_todo(&s, "alpha", new_todo(None, None, "Sign the lease"))
        .await
        .unwrap()
        .0;
    eq! { detail(&s, alone).await, Vec::<String>::new() };
    let goal = open_goal(&s, "alpha", "Plan the trip", None).await;
    let task = plan(&s, goal, &[new_task("Book the train", &[])]).await[0];
    let asked = open_todo(
        &s,
        "alpha",
        new_todo(Some(goal), Some(task), "Which class?"),
    )
    .await
    .unwrap()
    .0;
    let waiting = vec!["Which class?".to_owned()];
    eq! { (detail(&s, asked).await, detail(&s, task.0).await, detail(&s, goal.0).await), (vec![], waiting.clone(), waiting) };
}

async fn open_key(s: &Store, what: &str, key: Option<&str>, by: Option<EndedBy>) -> TodoId {
    let todo = open_todo(
        s,
        "alpha",
        NewTodo {
            once_key: key,
            ..new_todo(None, None, what)
        },
    )
    .await
    .expect("opens");
    if let Some(by) = by {
        ok! { close_todo(s, todo, Some("done"), by).await };
    }
    todo
}
async fn todo_row(s: &Store, todo: TodoId) -> (String, Option<String>, Option<String>) {
    sh! { s, |tx| { let r = tx.query_one("SELECT state, answer, ended_by FROM goals.todos WHERE todo_id = $1", &[&todo.0]).await?; Ok((r.get(0), r.get(1), r.get(2))) } }
}
async fn cursor(s: &Store) -> i64 {
    q1! { s, "SELECT coalesce(max(seq), 0) FROM public.events" }
}
async fn post_reopen(core: &Core, id: Uuid, from: Option<&str>) -> (u16, Value) {
    api_json(
        core,
        Method::POST,
        &format!("/goals/items/{id}/reopen"),
        from,
        None,
    )
    .await
}
async fn assert_refused(s: &Store, core: &Core, todo: TodoId, want: u16, code: &str) {
    let (before, seq) = (todo_row(s, todo).await, cursor(s).await);
    let (st, body) = post_reopen(core, todo.0, Some(OWNER_ADDRESS)).await;
    eq! { (st, &body["error"]["code"], todo_row(s, todo).await), (want, &json!(code), before), "{body}" };
    ok! { events_after(s, seq).await.is_empty() };
}
async fn ends_and_opens_again(s: &Store, core: &Core, from: Option<&str>) {
    let todo = open_key(s, "Buy stamps", None, None).await;
    let (st, body) = api_json(
        core,
        Method::POST,
        &format!("/goals/items/{}/answer", todo.0),
        from,
        Some(&json!({"text": "done"})),
    )
    .await;
    eq! { (st, todo_row(s, todo).await.0.as_str()), (200, "done"), "{from:?} {body}" };
    let (st, body) = post_reopen(core, todo.0, from).await;
    eq! { (st, todo_row(s, todo).await), (200, ("open".into(), None, None)), "{from:?} {body}" };
}

#[tokio::test]
async fn the_person_opens_again_a_to_do_they_ended() {
    let db = db_init("reopen_person", &["alpha"]);
    let (s, magpie) = (store(&db, 1).await, Magpie::start(Vec::new()));
    let todo = open_key(&s, "Buy stamps", None, Some(EndedBy::Person)).await;
    let (core, _) = start_gated(&db, &magpie, "reopen-person");
    let before = cursor(&s).await;
    let (st, item) = post_reopen(&core, todo.0, Some(OWNER_ADDRESS)).await;
    eq! { (st, &item["state"], &item["on_person"], &item["todo"]["answer"], &item["todo"]["answered_by"]), (200, &json!("waiting"), &json!(true), &Value::Null, &Value::Null), "{item}" };
    eq! { (todo_row(&s, todo).await, events_after(&s, before).await), (("open".into(), None, None), vec![("goals".into(), "todo".into(), todo.0.to_string())]) };
    let open: Value = api_get(&core, "/goals/items?on_person=true")
        .await
        .json()
        .await
        .unwrap();
    let ids: Vec<String> = open["items"]
        .as_array()
        .unwrap()
        .iter()
        .map(|i| i["id"].as_str().unwrap().into())
        .collect();
    let finished: Value = api_get(&core, "/goals/items?final=true")
        .await
        .json()
        .await
        .unwrap();
    eq! { (ids, &finished["items"]), (vec![todo.0.to_string()], &json!([])) };
}

#[tokio::test]
async fn an_answer_the_core_and_an_open_to_do_are_refused_and_an_unknown_id_is_missing() {
    let db = db_init("reopen_refused", &["alpha"]);
    let (s, magpie) = (store(&db, 1).await, Magpie::start(Vec::new()));
    let answer = open_key(
        &s,
        "Which day",
        None,
        Some(EndedBy::Agent(Source::Evidence)),
    )
    .await;
    let core_ended = open_key(&s, "The tool passed", None, Some(EndedBy::Core)).await;
    let open = open_key(&s, "Still open", None, None).await;
    let (core, _) = start_gated(&db, &magpie, "reopen-refused");
    for todo in [answer, core_ended, open] {
        assert_refused(&s, &core, todo, 409, "not_reopenable").await;
    }
    let seq = cursor(&s).await;
    let (st, body) = post_reopen(&core, Uuid::nil(), Some(OWNER_ADDRESS)).await;
    eq! { (st, &body["error"]["code"]), (404, &json!("unknown_item")), "{body}" };
    ok! { events_after(&s, seq).await.is_empty() };
}

#[tokio::test]
async fn ending_and_opening_again_follow_one_rule_whether_or_not_owner_devices_are_set() {
    let db = db_init("reopen_one_rule", &["alpha"]);
    let s = store(&db, 1).await;
    {
        let m = Magpie::start(Vec::new());
        let plain = Core::start(&db, &m);
        ends_and_opens_again(&s, &plain, None).await;
    }
    let m = Magpie::start(Vec::new());
    let (with_devices, _) = start_gated(&db, &m, "reopen-devices");
    for from in [Some(OWNER_ADDRESS), Some(OTHER_ADDRESS), None] {
        ends_and_opens_again(&s, &with_devices, from).await;
    }
}

#[tokio::test]
async fn reopening_a_closed_once_key_to_do_is_refused_while_another_open_to_do_holds_that_key() {
    let db = db_init("reopen_once_key_conflict", &["alpha"]);
    let (s, magpie) = (store(&db, 1).await, Magpie::start(Vec::new()));
    let first = open_key(
        &s,
        "First stuck notice",
        Some("stuck:goal-1"),
        Some(EndedBy::Person),
    )
    .await;
    let second = open_key(&s, "Second stuck notice", Some("stuck:goal-1"), None).await;
    let (core, _) = start_gated(&db, &magpie, "reopen-once-key");
    assert_refused(&s, &core, first, 409, "not_reopenable").await;
    ok! { close_todo(&s, second, Some("done"), EndedBy::Person).await };
    let (st, item) = post_reopen(&core, first.0, Some(OWNER_ADDRESS)).await;
    eq! { (st, todo_row(&s, first).await), (200, ("open".into(), None, None)), "{item}" };
}

async fn assign(s: &Store, todo: TodoId, agent: &str) -> bool {
    sh! { s, |tx| cg::todo_assign(tx, todo, &AgentId::new(agent)).await }
}
async fn prepare(s: &Store, todo: TodoId, by: &str, line: &str, needs: Option<&str>) -> bool {
    let prepared = Prepared {
        line,
        file: None,
        needs,
    };
    sh! { s, |tx| cg::todo_prepare(tx, todo, &AgentId::new(by), prepared).await }
}
async fn item_of(core: &Core, todo: TodoId) -> Value {
    let path = format!("/goals/items/{}", todo.0);
    let (st, item) = api_json(core, Method::GET, &path, Some(OWNER_ADDRESS), None).await;
    eq! { st, 200, "{item}" };
    item
}
async fn stand(s: &Store, todo: TodoId, goal: cg::GoalId) -> (bool, std::time::SystemTime, i64) {
    let sql = "SELECT w.shown_at IS NULL, g.changed_at, (SELECT count(*) FROM public.pushes)
        FROM goals.todos w JOIN goals.goals g ON g.goal_id = $2 WHERE w.todo_id = $1";
    sh! { s, |tx| { let r = tx.query_one(sql, &[&todo.0, &goal.0]).await?; Ok((r.get(0), r.get(1), r.get(2))) } }
}
fn record(item: &Value) -> Value {
    let mut record = item["todo"]["prepared"].clone();
    ok! { record["at"].is_i64(), "{item}" };
    record.as_object_mut().unwrap().remove("at");
    record
}

#[tokio::test]
async fn an_item_reads_its_assigned_agent_and_prepared_record_and_keeps_the_agent_that_asked() {
    let db = db_init("todo_prepared", &["alpha", "beta", "gamma"]);
    let (s, magpie) = (store(&db, 1).await, Magpie::start(Vec::new()));
    let todo = open_todo(&s, "alpha", new_todo(None, None, "Review the draft"))
        .await
        .unwrap();
    let (core, _) = start_gated(&db, &magpie, "todo-prepared");
    let plain = item_of(&core, todo).await;
    eq! { (plain["todo"].get("assignedAgent"), plain["todo"].get("prepared")), (Some(&Value::Null), Some(&Value::Null)), "{plain}" };

    let seq = cursor(&s).await;
    ok! { assign(&s, todo, "beta").await };
    ok! { !assign(&s, todo, "beta").await };
    eq! { events_after(&s, seq).await, vec![("goals".to_owned(), "todo".to_owned(), todo.0.to_string())] };
    ok! { prepare(&s, todo, "beta", "The draft is read.", Some("Your sign-off.")).await };
    let read = item_of(&core, todo).await;
    eq! { (&read["agent"], &read["todo"]["assignedAgent"]), (&json!("alpha"), &json!("beta")), "{read}" };
    eq! { record(&read), json!({"line": "The draft is read.", "results": null, "needs": "Your sign-off.", "by": "beta"}), "{read}" };

    ok! { prepare(&s, todo, "beta", "The draft is read twice.", None).await };
    let replaced = item_of(&core, todo).await;
    eq! { record(&replaced), json!({"line": "The draft is read twice.", "results": null, "needs": null, "by": "beta"}), "{replaced}" };

    let seq = cursor(&s).await;
    ok! { !prepare(&s, todo, "gamma", "Not mine.", None).await };
    eq! { (item_of(&core, todo).await, events_after(&s, seq).await), (replaced.clone(), vec![]) };

    ok! { assign(&s, todo, "gamma").await };
    ok! { !prepare(&s, todo, "beta", "Too late.", None).await };
    let handed = item_of(&core, todo).await;
    eq! { (&handed["todo"]["assignedAgent"], &handed["agent"], record(&handed)), (&json!("gamma"), &json!("alpha"), record(&replaced)), "{handed}" };

    let listed: Value = api_get(&core, "/goals/items?on_person=true")
        .await
        .json()
        .await
        .unwrap();
    let entry = listed["items"]
        .as_array()
        .unwrap()
        .iter()
        .find(|i| i["id"] == json!(todo.0.to_string()))
        .unwrap();
    eq! { &entry["todo"], &handed["todo"] };

    ok! { sh! { &s, |tx| cg::todo_close(tx, todo, Some("Signed."), EndedBy::Person, None).await } };
    ok! { !prepare(&s, todo, "gamma", "After the end.", None).await };
    eq! { record(&item_of(&core, todo).await), record(&handed) };
}

#[tokio::test]
async fn a_prepare_leaves_a_held_to_do_that_went_ahead_held_and_wakes_nobody() {
    let db = db_init("todo_prepared_held", &["alpha", "beta"]);
    let (s, magpie) = (store(&db, 1).await, Magpie::start(Vec::new()));
    let goal = open_goal(&s, "alpha", "Build the table", None).await;
    let task = plan(&s, goal, &[new_task("Cut the wood", &[])]).await[0];
    let options = ["Oak".to_owned(), "Pine".to_owned()];
    let asked = NewTodo {
        why: "The cut waits on it.",
        recommend: "Oak",
        options: &options,
        judgement: true,
        held: true,
        opened_by: OpenedBy::Agent,
        ..new_todo(Some(goal), Some(task), "Which wood?")
    };
    let todo = open_todo(&s, "alpha", asked).await.unwrap();
    sh! { &s, |tx| cg::went_ahead(tx, goal, todo, "Which wood?", "Oak", true).await };
    let (core, _) = start_gated(&db, &magpie, "todo-prepared-held");
    let before = item_of(&core, todo).await;
    eq! { (&before["state"], &before["on_person"], &before["todo"]["went_ahead"]), (&json!("waiting"), &json!(false), &json!(true)), "{before}" };
    let held = stand(&s, todo, goal).await;
    eq! { held.0, true };

    ok! { assign(&s, todo, "beta").await };
    ok! { prepare(&s, todo, "beta", "The oak is priced.", None).await };
    let after = item_of(&core, todo).await;
    eq! { (&after["state"], &after["on_person"], &after["todo"]["went_ahead"], &after["todo"]["assignedAgent"]), (&json!("waiting"), &json!(false), &json!(true), &json!("beta")), "{after}" };
    eq! { record(&after)["line"], json!("The oak is priced."), "{after}" };
    eq! { stand(&s, todo, goal).await, held, "the to-do stays held, its goal unchanged and nothing pushed" };
}
