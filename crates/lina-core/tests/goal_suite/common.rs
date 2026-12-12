#![allow(dead_code)]

use std::fs;
use std::os::unix::fs::PermissionsExt as _;
use std::path::{Path, PathBuf};
use std::process;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::mpsc::{self, Sender};
use std::time::{Duration, Instant, SystemTime};

pub use crate::magpie::{Magpie, Reply, Request};
use crate::opening;
pub use crate::server::{Core, GOAL_DRIVER_ON, OWNER_ADDRESS, TOKEN, owner_args};
use crate::support;
pub use crate::support::Database;
pub use lina_core::goals::{
    self, Claim, Claimed, End, GoalId, NewRun, NewTask, NewTodo, OpenedBy, Reading, RunId, Stand,
    StartedBy, TaskId, TaskKind, TodoId,
};
pub use lina_core::nodes::{self, Facts, MachineId};
use lina_core::settings;
pub use lina_core::store::{AgentId, Store, StoreError, Transaction};
use reqwest::StatusCode;
pub use serde_json::{Value, json};
use tokio_postgres::Row;
use tokio_postgres::types::{FromSql, ToSql};
pub use uuid::Uuid;

pub type P<'a> = &'a [&'a (dyn ToSql + Sync)];
pub trait Col: for<'a> FromSql<'a> {}
impl<T: for<'a> FromSql<'a>> Col for T {}
pub fn alpha() -> AgentId {
    AgentId::new("alpha")
}
pub fn other() -> TaskKind {
    TaskKind::Other { doer: None }
}

/// Which session sent the request: a subagent carries its session's prompt and tools, and the subagent block after
/// the prompt (engine/lina/subagent-block.md).
pub fn session(req: &Request) -> &'static str {
    let ts = req.body["tools"].as_array();
    if req.body["messages"][0]["content"]
        .as_str()
        .is_some_and(|c| c.contains("You are a subagent. The session whose instructions are above"))
    {
        "sub"
    } else if ts.is_some_and(|t| t.iter().any(|x| x["function"]["name"] == "plan")) {
        "goal"
    } else {
        "app"
    }
}
pub fn asked(m: &Magpie, of: &str) -> Vec<Request> {
    m.requests()
        .into_iter()
        .filter(|r| session(r) == of)
        .collect()
}
pub fn keyed(replies: Vec<(&'static str, Reply)>) -> Magpie {
    Magpie::keyed(session, replies)
}
pub fn messages(req: &Request) -> Vec<Value> {
    req.body["messages"].as_array().unwrap()[1..].to_vec()
}
pub fn content(msg: &Value) -> String {
    opening::text(msg)
}
pub fn joined(req: &Request) -> String {
    messages(req)
        .iter()
        .map(opening::text)
        .collect::<Vec<_>>()
        .join("\n")
}
pub fn digest(m: &Magpie, wake: usize) -> String {
    opening::digest(&asked(m, "goal")[wake].body["messages"][1])
}
pub fn wake_msg(m: &Magpie, wake: usize) -> String {
    content(&messages(&asked(m, "goal")[wake])[0])
}
pub fn tool_results(req: &Request) -> Vec<Value> {
    let ms = req.body["messages"].as_array().unwrap();
    ms.iter()
        .filter(|m| m["role"] == "tool")
        .map(|m| serde_json::from_str(&content(m)).unwrap())
        .collect()
}
pub fn tool_result_text(req: &Request, id: &str) -> String {
    let ms = req.body["messages"].as_array().unwrap();
    let msg = ms
        .iter()
        .find(|m| m["role"] == "tool" && m["tool_call_id"] == id);
    msg.map(opening::text)
        .unwrap_or_else(|| panic!("{}", req.body))
}
pub fn tool_result(req: &Request, id: &str) -> Value {
    serde_json::from_str(&tool_result_text(req, id)).unwrap()
}
pub fn tool_refusal(req: &Request) -> Value {
    messages(req)
        .into_iter()
        .find(|m| m["role"] == "tool")
        .unwrap()
}
pub fn tool(req: &Request, name: &str) -> Value {
    let ts = req.body["tools"].as_array().unwrap();
    ts.iter().find(|t| t["function"]["name"] == name).unwrap()["function"].clone()
}
fn calling(name: &str, args: Value) -> (String, String, Value) {
    static NEXT: AtomicUsize = AtomicUsize::new(0);
    (
        format!("call-{}", NEXT.fetch_add(1, Ordering::Relaxed)),
        name.to_owned(),
        args,
    )
}
pub fn call(name: &str, args: Value) -> Reply {
    Reply::Calls(vec![calling(name, args)])
}
pub fn call_id(id: &str, name: &str, args: Value) -> Reply {
    Reply::Calls(vec![(id.to_owned(), name.to_owned(), args)])
}
pub fn held(name: &str, args: Value) -> (Reply, Sender<()>) {
    let Reply::Calls(calls) = call(name, args) else {
        unreachable!()
    };
    let (open, gate) = mpsc::channel();
    (Reply::GatedCalls(calls, gate), open)
}
pub fn text(words: &str) -> Reply {
    Reply::Stream(vec![words.to_owned()], None)
}
pub fn failed() -> Reply {
    Reply::Status(500, r#"{"error":{"message":"magpie broke"}}"#.to_owned())
}
pub fn gopen(title: &str, purpose: &str, dir: &str) -> Reply {
    call(
        "goal_open",
        json!({"title": title, "purpose": purpose, "direction": dir}),
    )
}
pub fn gset(state: &str, why: &str) -> Reply {
    call("goal_set", json!({"state": state, "why": why}))
}
pub fn ver(task: u32, verdict: &str, note: &str) -> Reply {
    let args = json!({"task": task, "verdict": verdict, "note": note});
    call("verify", args)
}
pub fn goal_tell(g: GoalId) -> Reply {
    call("goal_tell", json!({"goal": g.0.to_string()}))
}
pub fn done(line: &str) -> Reply {
    let worked = ["The rules followed the runs up."];
    call(
        "goal_set",
        json!({"state": "done", "line": line, "worked": worked, "failed": []}),
    )
}
pub fn close_todo(todo: Uuid, ans: &str, src: &str) -> Reply {
    let args = json!({"todo": todo.to_string(), "answer": ans, "source": src});
    call("todo_close", args)
}
pub async fn set_ceiling(s: &Store, ceiling: u32) {
    let by = json!({"kind": "cli", "principal": "owner", "device": "local"});
    let patch = json!({"todos": {"ceiling": ceiling}});
    let w = shared(s, async |tx| {
        let rev = settings::settings_revision(tx, None).await?.unwrap();
        let edit = settings::SettingsEdit::Patch(&patch);
        settings::settings_write(tx, &rev.etag(), edit, &by, false).await
    })
    .await;
    assert!(matches!(w, settings::SettingsWrite::Written { .. }));
}
pub fn assert_contains_all(haystack: &str, needles: &[&str]) {
    for needle in needles {
        assert!(haystack.contains(needle), "{needle}: {haystack}");
    }
}
pub async fn until(what: &str, mut done: impl AsyncFnMut() -> bool) {
    let deadline = Instant::now() + Duration::from_secs(60);
    while !done().await {
        assert!(Instant::now() < deadline, "{what}");
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
}
pub async fn wait_asked(m: &Magpie, of: &str, n: usize) {
    until(&format!("{of} < {n}"), async || asked(m, of).len() >= n).await;
}
pub async fn wait_settled(s: &Store, conv: Uuid) {
    until("the goal turn did not end", async || settled(s, conv).await).await;
}
pub async fn wait_app_complete(s: &Store) {
    until("the end was not told", async || {
        app_turns(s).await == ["complete"]
    })
    .await;
}
pub async fn wait_runs(s: &Store, task: TaskId, len: usize) {
    until("run count mismatch", async || {
        runs(s, task).await.len() == len
    })
    .await;
}
pub async fn wait_id(s: &Store, what: &str, sql: &str, id: Uuid) -> Uuid {
    let mut found = None;
    until(what, async || {
        found = shared(s, async |tx| {
            Ok(tx.query_opt(sql, &[&id]).await?.map(|r| r.get(0)))
        })
        .await;
        found.is_some()
    })
    .await;
    found.unwrap()
}
pub async fn store_agents(name: &str, agents: &[&str]) -> (Database, Store) {
    let db = support::database(name);
    for a in agents {
        db.lina_core(&["agent", "set", a, "--model", "test-model"]);
    }
    let s = Store::connect(&db.app_dsn(), 2).await.unwrap();
    (db, s)
}
pub async fn store(name: &str) -> (Database, Store) {
    store_agents(name, &["alpha"]).await
}
pub async fn shared<R>(
    s: &Store,
    w: impl AsyncFnOnce(&Transaction<'_>) -> Result<R, StoreError>,
) -> R {
    s.shared(w).await.unwrap()
}
pub async fn scoped<R>(
    s: &Store,
    a: &str,
    w: impl AsyncFnOnce(&Transaction<'_>) -> Result<R, StoreError>,
) -> R {
    s.scoped(&AgentId::new(a), w).await.unwrap()
}
async fn rows_by(s: &Store, a: Option<&str>, sql: &str, p: P<'_>) -> Vec<Row> {
    match a {
        Some(a) => scoped(s, a, async |tx| Ok(tx.query(sql, p).await?)).await,
        None => shared(s, async |tx| Ok(tx.query(sql, p).await?)).await,
    }
}
pub async fn query(s: &Store, sql: &str, p: P<'_>) -> Vec<Row> {
    rows_by(s, None, sql, p).await
}
pub async fn squery(s: &Store, a: &str, sql: &str, p: P<'_>) -> Vec<Row> {
    rows_by(s, Some(a), sql, p).await
}
pub async fn q1<T: Col>(s: &Store, sql: &str, p: P<'_>) -> T {
    rows_by(s, None, sql, p).await.swap_remove(0).get(0)
}
pub async fn sq1<T: Col>(s: &Store, a: &str, sql: &str, p: P<'_>) -> T {
    rows_by(s, Some(a), sql, p).await.swap_remove(0).get(0)
}
async fn map_rows<T>(s: &Store, a: Option<&str>, sql: &str, p: P<'_>, f: fn(Row) -> T) -> Vec<T> {
    rows_by(s, a, sql, p).await.into_iter().map(f).collect()
}
pub async fn col1<T: Col>(s: &Store, sql: &str, p: P<'_>) -> Vec<T> {
    map_rows(s, None, sql, p, |r| r.get(0)).await
}
pub async fn scol1<T: Col>(s: &Store, a: &str, sql: &str, p: P<'_>) -> Vec<T> {
    map_rows(s, Some(a), sql, p, |r| r.get(0)).await
}
pub async fn row2<A: Col, B: Col>(s: &Store, sql: &str, p: P<'_>) -> (A, B) {
    let r = rows_by(s, None, sql, p).await.swap_remove(0);
    (r.get(0), r.get(1))
}
pub async fn rows2<A: Col, B: Col>(s: &Store, sql: &str, p: P<'_>) -> Vec<(A, B)> {
    map_rows(s, None, sql, p, |r| (r.get(0), r.get(1))).await
}
pub async fn srows2<A: Col, B: Col>(s: &Store, a: &str, sql: &str, p: P<'_>) -> Vec<(A, B)> {
    map_rows(s, Some(a), sql, p, |r| (r.get(0), r.get(1))).await
}
pub async fn exec(s: &Store, sql: &str, p: P<'_>) -> u64 {
    shared(s, async |tx| Ok(tx.execute(sql, p).await?)).await
}
pub async fn invite_join(s: &Store, name: &str) -> (MachineId, String) {
    let tok = format!("synthetic-token-{name}");
    let id = shared(s, async |tx| {
        let ttl = Duration::from_secs(600);
        nodes::machine_invite(tx, name, &alpha(), name, ttl).await?;
        nodes::machine_join(tx, name, &tok).await
    })
    .await
    .unwrap();
    (id, tok)
}
pub async fn join_machine(
    s: &Store,
    name: &str,
    tools: &[&str],
    unconfined: &[&str],
) -> (MachineId, String) {
    let (id, tok) = invite_join(s, name).await;
    let owned: Vec<String> = tools.iter().map(|t| (*t).to_owned()).collect();
    let f = json!({"os": "linux", "arch": "x86_64", "cpus": 32, "memory": 128_000, "slots": 1, "steady": true, "fast_link": true, "unconfined": unconfined});
    let facts: Facts = serde_json::from_value(f).unwrap();
    shared(s, async |tx| {
        nodes::machine_seen(tx, id, &owned, &facts).await
    })
    .await;
    (id, tok)
}
pub fn new_task(title: &str, kind: TaskKind) -> NewTask {
    NewTask {
        title: title.into(),
        purpose: title.into(),
        done_when: format!("{title}: RESULT.md names notes.md"),
        kind,
        brief: format!("{title}, and upload notes.md."),
        skills: Vec::new(),
        tool: Some("claude".into()),
        after: Vec::new(),
        needs: Default::default(),
        secrets: Vec::new(),
    }
}
pub fn new_todo<'a>(goal: Option<GoalId>, what: &'a str) -> NewTodo<'a> {
    NewTodo {
        goal,
        task: None,
        what,
        why: "the paint waits on it",
        recommend: "",
        material: "",
        once_key: None,
        options: &[],
        due: None,
        judgement: false,
        held: false,
        opened_by: OpenedBy::Agent,
    }
}
pub async fn open_todo(s: &Store, agent: &str, new: NewTodo<'_>) -> TodoId {
    let id = AgentId::new(agent);
    shared(s, async |tx| goals::todo_open(tx, &id, new).await)
        .await
        .unwrap()
}
pub async fn goal_conv(s: &Store, agent: &str) -> Uuid {
    let prompt = format!("You drive one goal of {agent}.");
    let sql = "INSERT INTO talk.conversations (conversation_id, agent_id, kind, system_prompt) VALUES (gen_random_uuid(), $1, 'goal', $2) RETURNING conversation_id";
    sq1(s, agent, sql, &[&agent, &prompt]).await
}
pub async fn open_goal(
    s: &Store,
    a: &str,
    title: &str,
    dir: &str,
    tasks: &[NewTask],
) -> (GoalId, Uuid, Vec<TaskId>) {
    let conv = goal_conv(s, a).await;
    let id = AgentId::new(a);
    shared(s, async |tx| {
        let g = goals::goal_open(tx, &id, conv, title, dir, None, None).await?;
        let ids = if tasks.is_empty() {
            Vec::new()
        } else {
            goals::plan_change(tx, g, tasks, &[]).await?
        };
        Ok((g, conv, ids))
    })
    .await
}
pub async fn reviewed_goal(s: &Store, title: &str) -> (GoalId, Uuid) {
    let (machine, _) = invite_join(s, "box").await;
    let task = new_task(title, other());
    let (goal, conv, tasks) = open_goal(s, "alpha", title, "do it well", &[task]).await;
    let cl = shared(s, async |tx| {
        let new = NewRun {
            brief: title,
            started_by: StartedBy::Plan,
            tool: None,
        };
        goals::run_queue(tx, tasks[0], new).await?;
        Ok(goals::run_claim(
            tx,
            machine,
            &["claude".into()],
            &[],
            Duration::from_secs(600),
        )
        .await?
        .unwrap())
    })
    .await;
    let report = "result: done\nstands: Work complete.\nnext: Review the work.";
    assert!(end_run(s, cl.run, cl.claim, Some(report)).await);
    goals::verify::one(s, cl.run).await.unwrap();
    assert!(
        shared(s, async |tx| {
            goals::run_verdict(
                tx,
                cl.run,
                &alpha(),
                goals::Verdict::Accepted,
                "Checked the work",
            )
            .await
        })
        .await
    );
    (goal, conv)
}

pub const NOTES_CONDITION: &str = r#"{"nonempty_files":["notes.md"]}"#;

pub async fn one_task(s: &Store) -> (GoalId, Uuid, TaskId) {
    let tasks = [NewTask {
        done_when: NOTES_CONDITION.into(),
        ..new_task("Collect vendors", other())
    }];
    let (g, c, t) = open_goal(s, "alpha", "Find chair vendors", "do it well", &tasks).await;
    (g, c, t[0])
}
pub async fn task_state(s: &Store, task: TaskId) -> String {
    let sql = "SELECT state FROM goals.tasks WHERE task_id = $1";
    q1(s, sql, &[&task.0]).await
}
pub async fn todo_state(s: &Store, todo: Uuid) -> String {
    let sql = "SELECT state FROM goals.todos WHERE todo_id = $1";
    q1(s, sql, &[&todo]).await
}
pub async fn stand(s: &Store, goal: GoalId) -> Stand {
    shared(s, async |tx| goals::stand(tx, goal).await)
        .await
        .unwrap()
}
pub async fn reads(s: &Store, goal: GoalId, reading: Reading, detail: &[&str]) -> Stand {
    let deadline = Instant::now() + Duration::from_secs(40);
    loop {
        let now = stand(s, goal).await;
        if now.reading == reading && now.detail == detail {
            return now;
        }
        let msg = format!("the goal reads {now:?}, not {reading:?} {detail:?}");
        assert!(Instant::now() < deadline, "{msg}");
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
}
#[derive(Debug)]
pub struct Run {
    pub id: RunId,
    pub attempt: i32,
    pub state: String,
    pub started_by: String,
    pub verified_by: Option<String>,
    pub cause: String,
    pub brief: String,
    pub not_before: SystemTime,
    pub claim: Option<Uuid>,
}
async fn runs_where(s: &Store, col: &str, id: Uuid) -> Vec<Run> {
    let sql = format!(
        "SELECT r.run_id, r.attempt, r.state, r.started_by, r.verified_by, r.cause, r.brief, r.not_before, r.claim FROM goals.runs r JOIN goals.tasks t USING (task_id) WHERE t.{col} = $1 ORDER BY t.n, r.attempt"
    );
    let to_run = |r: Row| Run {
        id: RunId(r.get(0)),
        attempt: r.get(1),
        state: r.get(2),
        started_by: r.get(3),
        verified_by: r.get(4),
        cause: r.get(5),
        brief: r.get(6),
        not_before: r.get(7),
        claim: r.get(8),
    };
    query(s, &sql, &[&id])
        .await
        .into_iter()
        .map(to_run)
        .collect()
}
pub async fn runs(s: &Store, task: TaskId) -> Vec<Run> {
    runs_where(s, "task_id", task.0).await
}
pub async fn goal_runs(s: &Store, goal: GoalId) -> Vec<Run> {
    runs_where(s, "goal_id", goal.0).await
}
pub async fn goal_state(s: &Store, goal: GoalId) -> String {
    let sql = "SELECT state FROM goals.goals WHERE goal_id = $1";
    q1(s, sql, &[&goal.0]).await
}
pub async fn settled(s: &Store, conv: Uuid) -> bool {
    let sql = "SELECT NOT EXISTS (SELECT FROM talk.turns WHERE conversation_id = $1 AND state IN ('queued', 'running'))";
    sq1(s, "alpha", sql, &[&conv]).await
}
pub async fn app_turns(s: &Store) -> Vec<String> {
    let sql = "SELECT t.state FROM talk.turns t JOIN talk.conversations c USING (conversation_id) WHERE c.kind <> 'goal' ORDER BY t.seq";
    scol1(s, "alpha", sql, &[]).await
}
pub async fn pointing(s: &Store, item: Uuid) -> i64 {
    let sql = "SELECT count(*) FROM talk.messages WHERE native #>> '{ref,id}' = $1::uuid::text";
    sq1(s, "alpha", sql, &[&item]).await
}
pub fn api(core: &Core) -> &str {
    core.agents.strip_suffix("/agents").unwrap()
}
pub fn http() -> reqwest::Client {
    reqwest::Client::builder()
        .no_proxy()
        .default_headers(crate::support::client_headers("web"))
        .build()
        .unwrap()
}
fn req_api(m: reqwest::Method, url: String) -> reqwest::RequestBuilder {
    http().request(m, url).header("x-lina-token", TOKEN)
}
async fn send(q: reqwest::RequestBuilder) -> reqwest::Response {
    q.send().await.unwrap()
}
pub async fn get_json(core: &Core, path: &str) -> Value {
    let url = format!("{}{path}", api(core));
    let r = send(req_api(reqwest::Method::GET, url)).await;
    assert_eq!(r.status(), StatusCode::OK, "{path}");
    r.json().await.unwrap()
}
pub async fn item(core: &Core, id: Uuid) -> Value {
    get_json(core, &format!("/goals/items/{id}")).await
}
pub async fn item_talk(core: &Core, id: Uuid) -> Vec<Value> {
    history(core, &format!("/goals/items/{id}/talk")).await
}
pub async fn post_json(core: &Core, path: &str, body: Option<&Value>, owner: bool) -> (u16, Value) {
    let mut q = req_api(reqwest::Method::POST, format!("{}{path}", api(core)));
    if owner {
        q = q.header("x-forwarded-for", OWNER_ADDRESS);
    }
    if let Some(b) = body {
        q = q.json(b);
    }
    let r = send(q).await;
    let status = r.status().as_u16();
    let text = r.text().await.unwrap();
    (status, serde_json::from_str(&text).unwrap())
}
pub async fn post_err(core: &Core, path: &str, body: Value, status: u16, code: &str) {
    let (got, ans) = post_json(core, path, Some(&body), true).await;
    assert_eq!(
        (got, ans["error"]["code"].as_str()),
        (status, Some(code)),
        "{body} {ans}"
    );
}
pub async fn passes() {
    tokio::time::sleep(Duration::from_secs(3)).await;
}
pub async fn answer_item(core: &Core, id: Uuid, words: &str) {
    let url = format!("{}/goals/items/{id}/answer", api(core));
    let r = send(req_api(reqwest::Method::POST, url).json(&json!({"text": words}))).await;
    assert_eq!(r.status(), StatusCode::OK);
}
pub async fn talk_agent(core: &Core, agent: &str, msg: &str) -> Vec<(String, Value)> {
    talk_parts(core, agent, json!([{"type": "text", "text": msg}])).await
}
pub async fn talk_parts(core: &Core, agent: &str, parts: Value) -> Vec<(String, Value)> {
    let url = format!("{}/{agent}/talk", core.agents);
    let r = send(req_api(reqwest::Method::POST, url).json(&json!({"parts": parts}))).await;
    assert_eq!(r.status(), StatusCode::OK);
    let body = r.text().await.unwrap();
    assert!(body.contains("event: run.completed"), "{body}");
    let ev = |b: &str| {
        let f = |k: &str| b.lines().find_map(|l| l.strip_prefix(k));
        Some((
            f("event: ")?.to_owned(),
            serde_json::from_str(f("data: ")?).unwrap(),
        ))
    };
    body.split("\n\n").filter_map(ev).collect()
}
pub async fn talk(core: &Core, msg: &str) -> Vec<(String, Value)> {
    talk_agent(core, "alpha", msg).await
}
pub async fn history(core: &Core, path: &str) -> Vec<Value> {
    get_json(core, path).await["messages"]
        .as_array()
        .unwrap()
        .clone()
}
pub async fn cards(core: &Core, item: Uuid) -> usize {
    let card = json!({"kind": "item", "id": item.to_string()});
    history(core, "/agents/alpha/talk")
        .await
        .iter()
        .filter(|m| m["ref"] == card)
        .count()
}
pub fn driver(db: &Database, m: &Magpie) -> Core {
    Core::start_with_args(db, m, GOAL_DRIVER_ON)
}
pub fn driver_home(db: &Database, m: &Magpie, home: &Path) -> Core {
    let env = [("LINA_HOME", home.to_str().unwrap())];
    Core::launch(db, m, &env, GOAL_DRIVER_ON)
}
pub async fn end_run(s: &Store, run: RunId, claim: Claim, result: Option<&str>) -> bool {
    let e = End {
        cause: "exit",
        exit_code: Some(0),
        result,
        head: None,
    };
    shared(s, async |tx| goals::run_end(tx, run, claim, e).await).await
}
pub struct GoalBox {
    pub db: Database,
    pub store: Store,
    pub token: String,
    pub goal: GoalId,
    pub conv: Uuid,
    pub task: TaskId,
    pub magpie: Magpie,
    pub core: Core,
    pub runner: Runner,
}
pub async fn boot(name: &str, r: Vec<(&'static str, Reply)>) -> (Database, Store, Magpie, Core) {
    let (db, s) = store(name).await;
    let m = keyed(r);
    let c = driver(&db, &m);
    (db, s, m, c)
}
pub async fn boot_talk(
    name: &str,
    replies: Vec<(&'static str, Reply)>,
    msg: &str,
    of: &str,
    n: usize,
) -> (Database, Store, Magpie, Core) {
    let (db, s, m, core) = boot(name, replies).await;
    talk(&core, msg).await;
    wait_asked(&m, of, n).await;
    (db, s, m, core)
}
pub async fn goal_box(name: &str, replies: Vec<(&'static str, Reply)>) -> GoalBox {
    let (db, store) = store(name).await;
    let (_, token) = invite_join(&store, "box").await;
    let (goal, conv, task) = one_task(&store).await;
    let magpie = keyed(replies);
    let core = driver(&db, &magpie);
    let runner = Runner::new(&core, &token);
    GoalBox {
        db,
        store,
        token,
        goal,
        conv,
        task,
        magpie,
        core,
        runner,
    }
}
pub fn temp_dir(name: &str) -> PathBuf {
    let dir = Path::new(env!("CARGO_TARGET_TMPDIR")).join(name);
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).unwrap();
    dir
}
pub fn sha256_hex(bytes: &[u8]) -> String {
    lina_core::artifacts::sha256(bytes)
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}
pub fn owner_core(db: &Database, m: &Magpie, tag: &str, driver_on: bool) -> Core {
    let dir = temp_dir(&format!("{tag}-{}", process::id()));
    let owner = owner_args(&dir);
    let mut args = if driver_on {
        GOAL_DRIVER_ON.to_vec()
    } else {
        Vec::new()
    };
    args.extend(owner.iter().map(String::as_str));
    Core::start_with_args(db, m, &args)
}
pub fn stand_in_engine(home: &Path) -> PathBuf {
    let script = home.join("stand-in-engine");
    let exe = env!("CARGO_BIN_EXE_engine-stand-in");
    let d = home.display();
    let body = format!("#!/bin/sh\nexec '{exe}' '{d}/env' '{d}/pids' hello '{d}/record'\n");
    fs::write(&script, body).unwrap();
    fs::set_permissions(&script, fs::Permissions::from_mode(0o755)).unwrap();
    script
}
pub struct Runner {
    client: reqwest::Client,
    base: String,
    token: String,
}
pub struct Given {
    pub run: RunId,
    pub claim: Uuid,
    pub task: TaskId,
    pub brief: String,
    pub repo: Option<String>,
}
impl Runner {
    pub fn new(core: &Core, token: &str) -> Self {
        Self {
            client: http(),
            base: format!("{}/node", api(core)),
            token: token.to_owned(),
        }
    }
    fn req(&self, m: reqwest::Method, path: &str) -> reqwest::RequestBuilder {
        self.client
            .request(m, format!("{}{path}", self.base))
            .bearer_auth(&self.token)
    }
    pub async fn poll(&self) -> Option<Given> {
        let facts = json!({"os": "linux", "arch": "x86_64", "cpus": 32, "memory": 128000, "gpus": [], "permissions": [], "slots": 1, "gpu_slots": 1, "steady": true, "fast_link": true});
        let body = json!({"room": 1, "tools": ["claude"], "claims": [], "facts": facts});
        let r = send(self.req(reqwest::Method::POST, "/poll").json(&body)).await;
        assert_eq!(r.status(), StatusCode::OK);
        let run = &r.json::<Value>().await.unwrap()["run"];
        let id = |k: &str| run[k].as_str().unwrap().parse::<Uuid>().unwrap();
        (!run.is_null()).then(|| Given {
            run: RunId(id("run")),
            claim: id("claim"),
            task: TaskId(id("task")),
            brief: run["brief"].as_str().unwrap().into(),
            repo: run["repo"].as_str().map(str::to_owned),
        })
    }
    pub async fn take(&self) -> Given {
        let mut given = None;
        until("no run is given", async || {
            given = self.poll().await;
            given.is_some()
        })
        .await;
        given.unwrap()
    }
    pub async fn end(&self, given: &Given, mut report: Value) -> StatusCode {
        report["claim"] = json!(given.claim);
        let u = format!("/runs/{}/end", given.run.0);
        send(self.req(reqwest::Method::POST, &u).json(&report))
            .await
            .status()
    }
    pub async fn exit(&self, given: &Given, result: &str) {
        let report = json!({"cause": "exit", "exit_code": 0, "result": result, "head": null});
        assert_eq!(self.end(given, report).await, StatusCode::NO_CONTENT);
    }
    pub async fn take_exit(&self, result: &str) -> Given {
        let g = self.take().await;
        self.exit(&g, result).await;
        g
    }
    pub async fn upload(&self, given: &Given, name: &str, bytes: &'static [u8]) {
        let path = format!("/runs/{}/artifacts/{name}", given.run.0);
        let (sha, c) = (sha256_hex(bytes), given.claim.to_string());
        let q = self
            .req(reqwest::Method::PUT, &path)
            .header("x-lina-claim", c);
        let r = send(q.header("x-lina-sha256", sha).body(bytes)).await;
        assert_eq!(r.status(), StatusCode::NO_CONTENT);
    }
}
