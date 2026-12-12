//! The client contract the core serves (lina#1365, design on lina#1099): the real `lina-core serve`, each turn on the
//! real engine, against a test store and a mock magpie.

#[path = "contract/desk.rs"]
mod desk;
#[path = "contract/every.rs"]
mod every;
#[path = "contract/local.rs"]
mod local;
#[path = "contract/no_node.rs"]
mod no_node;
use lina_mock_magpie as magpie;
#[path = "contract/magpie.rs"]
mod magpie_reads;
#[path = "contract/notices.rs"]
mod notices;
#[path = "contract/secrets.rs"]
mod secrets;
#[path = "contract/seed.rs"]
mod seed;
mod server;
#[path = "contract/store.rs"]
mod store;
pub(crate) use seed::goal;
mod support;

use std::{
    fs,
    future::Future,
    path::Path,
    sync::OnceLock,
    time::{Duration, Instant, UNIX_EPOCH},
};

use futures_util::StreamExt as _;
use lina_core::goals::{
    self, Check, End, GoalId, NewRun, NewTask, NewTodo, OpenedBy, Reading, StartedBy, TaskId,
    TaskKind, TodoId,
};
use lina_core::nodes;
use lina_core::store::{AgentId, Store};
use magpie::{Magpie, Reply};
use reqwest::{Method, RequestBuilder, header::HeaderMap};
use serde_json::{Map, Value, json};
use server::{Core, GOAL_DRIVER_ON, TOKEN};
use support::Database;
use tokio::{net::TcpStream, time::timeout};
use tokio_tungstenite::{
    MaybeTlsStream, WebSocketStream, connect_async,
    tungstenite::{Message, client::IntoClientRequest as _, http::HeaderValue},
};
use uuid::Uuid;

const FILES: [(&str, &str); 5] = [
    ("talk", include_str!("../../../docs/api/talk.yaml")),
    ("goals", include_str!("../../../docs/api/goals.yaml")),
    ("world", include_str!("../../../docs/api/world.yaml")),
    (
        "permissions",
        include_str!("../../../docs/api/permissions.yaml"),
    ),
    ("platform", include_str!("../../../docs/api/platform.yaml")),
];
const NO_ITEM: &str = "00000000-0000-4000-8000-000000000000";
const WAIT: Duration = Duration::from_secs(10);
const ON_ITS_OWN: f64 = 1_893_456_000.0;

#[allow(unused_macros)]
macro_rules! check { ($v:expr; $($k:literal => $e:expr),+ $(,)?) => { { let v = &($v); $(assert_eq!(v[$k], $e, "{}: {v}", $k);)+ } }; }
#[allow(unused_macros)]
macro_rules! eq { ($($l:expr => $r:expr;)+) => { $(assert_eq!($l, $r);)+ }; }
#[allow(unused_macros)]
macro_rules! seq { ($($t:tt)*) => { { $($t)* } }; }
#[allow(unused_macros)]
macro_rules! sh { ($s:expr, |$tx:ident| $($b:tt)*) => { $s.shared(async |$tx| { $($b)* }).await.unwrap() }; }
#[allow(unused_macros)]
macro_rules! table { (|$v:pat_param| $body:block; $($row:expr;)+) => { for $v in [$($row),+] $body }; }
macro_rules! ans_err { ($c:expr; $($id:expr, $body:expr => $st:expr, $code:expr;)+) => { $(assert_err(&answer($c, $id, $body).await, $st, $code);)+ }; }
pub(crate) use {check, eq, seq, sh, table};

#[allow(dead_code)]
fn arr(v: &Value) -> &[Value] {
    v.as_array().unwrap()
}
#[allow(dead_code)]
fn id_s(v: &Value) -> &str {
    v["id"].as_str().unwrap()
}
#[allow(dead_code)]
fn mapv<'a, T, U>(xs: &'a [T], f: impl FnMut(&'a T) -> U) -> Vec<U> {
    xs.iter().map(f).collect()
}

fn json_schema(node: &Value) -> Value {
    match node {
        Value::Array(ns) => mapv(ns, json_schema).into(),
        Value::Object(n) => {
            let mut out = Map::new();
            seq! { for (k, v) in n { if k != "nullable" { out.insert(k.clone(), json_schema(v)); } } if n.get("nullable") == Some(&json!(true)) && let Some(k) = out.get_mut("type") { *k = json!([k.clone(), "null"]); } Value::Object(out) }
        }
        _ => node.clone(),
    }
}

fn contract(file: &str) -> &'static Value {
    static CONTRACTS: OnceLock<Vec<(&str, Value)>> = OnceLock::new();
    let cs = CONTRACTS.get_or_init(|| {
        FILES
            .iter()
            .map(|(n, t)| (*n, json_schema(&serde_norway::from_str(t).unwrap())))
            .collect()
    });
    &cs.iter()
        .find(|(n, _)| *n == file)
        .unwrap_or_else(|| panic!("no contract file {file}"))
        .1
}

fn file_for(op: &str) -> &'static str {
    let (m, path) = op.split_once(' ').unwrap();
    let m = m.to_lowercase();
    for (n, _) in FILES {
        if contract(n)["paths"][path].get(&m).is_some() {
            return n;
        }
    }
    panic!("no file for {op}")
}

fn declared(file: &str, op: &str, status: u16) -> Option<&'static Value> {
    let (c, (m, path)) = (contract(file), op.split_once(' ').unwrap());
    let r = c["paths"][path][m.to_lowercase()]["responses"].get(status.to_string())?;
    let rs = r["$ref"]
        .as_str()
        .and_then(|s| s.strip_prefix("#/components/responses/"));
    Some(rs.map_or(r, |n| &c["components"]["responses"][n]))
}

fn frames(body: &str) -> Vec<Value> {
    let parse = |b: &str| {
        let f = |n: &str| {
            b.lines()
                .find_map(|l| l.strip_prefix(n))
                .unwrap_or_else(|| panic!("no {n:?} in {b:?}"))
        };
        json!({"event": f("event: "), "data": serde_json::from_str::<Value>(f("data: ")).unwrap()})
    };
    body.split("\n\n")
        .filter(|b| !b.trim().is_empty() && !b.starts_with(':'))
        .map(parse)
        .collect()
}

struct Answer {
    status: u16,
    headers: HeaderMap,
    body: String,
}

impl Answer {
    fn json(&self) -> Value {
        serde_json::from_str(&self.body).unwrap()
    }
    fn text(&self) -> String {
        let h: String = self
            .headers
            .iter()
            .map(|(n, v)| format!("{n}: {}\n", String::from_utf8_lossy(v.as_bytes())))
            .collect();
        format!("{}\n{h}\n{}", self.status, self.body)
    }
    fn conforms(&self, file: &str, op: &str) -> &Self {
        let st = self.status;
        let resp = declared(file, op, st)
            .unwrap_or_else(|| panic!("{file}: {op} declares no {st}: {}", self.body));
        let Some(content) = resp.get("content") else {
            return self;
        };
        if content.get("*/*").is_some() {
            return self;
        }
        let ct = self.headers["content-type"].to_str().unwrap();
        let media = ct.split(';').next().unwrap().trim();
        let entry = content
            .get(media)
            .unwrap_or_else(|| panic!("{file}: {op} {st} declares no {media}"));
        if media.starts_with("image/") || media == "application/octet-stream" {
            return self;
        }
        let insts = if media == "text/event-stream" {
            frames(&self.body)
        } else {
            vec![self.json()]
        };
        let mut s = entry["schema"].as_object().unwrap().clone();
        seq! { s.insert("components".into(), contract(file)["components"].clone()); let v = jsonschema::draft7::new(&Value::Object(s)).unwrap(); for inst in insts { if let Err(e) = v.validate(&inst) { panic!("{file}: {op} {st}: {inst} is not valid: {e}"); } } self }
    }
}

fn client() -> reqwest::Client {
    reqwest::Client::builder()
        .no_proxy()
        .default_headers(support::client_headers("web"))
        .build()
        .unwrap()
}
fn url(c: &Core, p: &str) -> String {
    format!("{}{p}", c.agents.strip_suffix("/agents").unwrap())
}
async fn send(req: RequestBuilder) -> Answer {
    let r = req.send().await.unwrap();
    let (status, headers) = (r.status().as_u16(), r.headers().clone());
    Answer {
        status,
        headers,
        body: r.text().await.unwrap(),
    }
}
#[allow(dead_code)]
fn req_get(c: &Core, p: &str) -> RequestBuilder {
    client().get(url(c, p)).header("x-lina-token", TOKEN)
}
async fn call_c(
    m: Method,
    c: &Core,
    op: &str,
    p: &str,
    body: Option<&Value>,
    etag: Option<&str>,
) -> Answer {
    let mut r = client().request(m, url(c, p)).header("x-lina-token", TOKEN);
    if let Some(b) = body {
        r = r.json(b);
    }
    if let Some(t) = etag {
        r = r.header("if-none-match", t);
    }
    let a = send(r).await;
    seq! { a.conforms(file_for(op), op); a }
}
async fn get(c: &Core, op: &str, p: &str) -> Answer {
    call_c(Method::GET, c, op, p, None, None).await
}
#[allow(dead_code)]
async fn get_ok(c: &Core, op: &str, p: &str) -> Value {
    let a = get(c, op, p).await;
    seq! { assert_eq!(a.status, 200, "{}", a.body); a.json() }
}
#[allow(dead_code)]
async fn post(c: &Core, op: &str, p: &str, body: Value) -> Answer {
    call_c(Method::POST, c, op, p, Some(&body), None).await
}
#[allow(dead_code)]
async fn post_empty(c: &Core, op: &str, p: &str) -> Answer {
    call_c(Method::POST, c, op, p, None, None).await
}
#[allow(dead_code)]
async fn again_is_304(c: &Core, op: &str, p: &str, etag: &str) {
    let a = call_c(Method::GET, c, op, p, None, Some(etag)).await;
    eq! { a.status => 304; a.body => ""; }
}
#[allow(dead_code)]
async fn read_twice(c: &Core, op: &str, p: &str) -> Value {
    let first = get(c, op, p).await;
    seq! { assert_eq!(first.status, 200); again_is_304(c, op, p, etag_of(&first)).await; first.json() }
}
#[allow(dead_code)]
fn assert_err(a: &Answer, st: u16, code: &str) {
    eq! { a.status => st; a.json()["error"]["code"] => code; }
}
#[allow(dead_code)]
fn etag_of(a: &Answer) -> &str {
    a.headers["etag"].to_str().unwrap()
}
#[allow(dead_code)]
fn call_reply(id: &str, name: &str, args: Value) -> Reply {
    Reply::Calls(vec![(id.into(), name.into(), args)])
}
#[allow(dead_code)]
fn stream_reply(text: &str) -> Reply {
    Reply::Stream(vec![text.into()], None)
}
#[allow(dead_code)]
async fn until<T, F: FnMut() -> Fut, Fut: Future<Output = Option<T>>>(
    what: &str,
    mut step: F,
) -> T {
    let deadline = Instant::now() + Duration::from_secs(40);
    loop {
        if let Some(v) = step().await {
            return v;
        }
        seq! { assert!(Instant::now() < deadline, "{what}"); tokio::time::sleep(Duration::from_millis(100)).await; }
    }
}
#[allow(dead_code)]
async fn until_call<F: FnMut() -> Fut, Fut: Future<Output = Option<Value>>>(
    what: &str,
    m: &Magpie,
    id: &str,
    mut step: F,
) -> (Value, Value) {
    let deadline = Instant::now() + Duration::from_secs(40);
    loop {
        if let Some(r) = step().await
            && let Some(v) = secrets::result(m, id)
        {
            return (r, v);
        }
        seq! { assert!(Instant::now() < deadline, "{what}"); tokio::time::sleep(Duration::from_millis(100)).await; }
    }
}

fn set_agent(db: &Database, id: &str, model: Option<(&str, &str)>, name: &str, spec: &str) {
    let mut args = vec!["agent", "set", id, "--display-name", name];
    seq! { args.extend(["--specialty", spec]); if let Some((m, e)) = model { args.extend(["--model", m, "--reasoning-effort", e]); } db.lina_core(&args); }
}
#[allow(dead_code)]
async fn setup_store(db_name: &str) -> (Database, Store) {
    let db = support::database(db_name);
    seq! { set_agent(&db, "alpha", Some(("test-model", "medium")), "Alpha", "Keeps the calendar."); set_agent(&db, "beta", Some(("test-model", "medium")), "Beta", "Reviews the code."); }
    let s = Store::connect(&db.app_dsn(), 1).await.unwrap();
    (db, s)
}
#[allow(dead_code)]
async fn setup_core(db_name: &str, replies: Vec<Reply>) -> (Database, Store, Magpie, Core) {
    let (db, s) = setup_store(db_name).await;
    let m = Magpie::start(replies);
    let c = Core::start(&db, &m);
    (db, s, m, c)
}
async fn trip(db_name: &str) -> (Database, Store, Magpie, Core, GoalId, Uuid) {
    setup_goal(db_name, "Plan the trip").await
}
async fn setup_goal(db_name: &str, title: &str) -> (Database, Store, Magpie, Core, GoalId, Uuid) {
    let (db, s, m, c) = setup_core(db_name, vec![]).await;
    let (g, conv) = goal(&s, "alpha", title).await;
    (db, s, m, c, g, conv)
}
fn task(title: &str, doer: Option<&str>) -> NewTask {
    seq! { NewTask { title: title.into(), purpose: title.into(), done_when: format!("{title} is done"), kind: TaskKind::Other { doer: doer.map(AgentId::new) }, brief: format!("do {title}"), skills: vec![], tool: None, after: vec![], needs: Default::default(), secrets: vec![] } }
}
async fn plan(s: &Store, g: GoalId, tasks: &[NewTask]) -> Vec<TaskId> {
    sh! { s, |tx| goals::plan_change(tx, g, tasks, &[]).await }
}
async fn plan_t(s: &Store, g: GoalId, titles: &[&str]) -> Vec<TaskId> {
    plan(s, g, &mapv(titles, |t| task(t, None))).await
}
async fn todo(s: &Store, keeper: &str, g: Option<GoalId>, what: &str) -> TodoId {
    ask(s, keeper, (g, None), what, ("", &[], "", false)).await
}
async fn ask_a(s: &Store, g: Option<GoalId>, what: &str, o: &[&str], r: &str) -> TodoId {
    ask(s, "alpha", (g, None), what, ("", o, r, false)).await
}
async fn ask(
    s: &Store,
    k: &str,
    gt: (Option<GoalId>, Option<TaskId>),
    w: &str,
    meta: (&str, &[&str], &str, bool),
) -> TodoId {
    let (why, o, r, j) = meta;
    let opts = mapv(o, |s| (*s).to_owned());
    sh! { s, |tx| goals::todo_open(tx, &AgentId::new(k), NewTodo { goal: gt.0, task: gt.1, what: w, why, recommend: r, material: "", once_key: None, options: &opts, due: None, judgement: j, held: false, opened_by: OpenedBy::Agent }).await }.unwrap()
}
#[allow(dead_code)]
fn facts_with(
    os: nodes::Os,
    gpus: &[(u32, u64)],
    slots: u32,
    gpu_slots: u32,
    steady: bool,
    fast_link: bool,
) -> nodes::Facts {
    let gpus = mapv(gpus, |&(index, memory)| nodes::Gpu { index, memory });
    seq! { nodes::Facts { os, arch: "x86_64".into(), cpus: 32, memory: 128_000, gpus, permissions: Default::default(), unconfined: vec![], user_setup: vec![], slots, gpu_slots, steady, fast_link, hostname: String::new() } }
}
#[allow(dead_code)]
async fn join_machine(
    s: &Store,
    name: &str,
    code: &str,
    token: &str,
    tools: &[&str],
    facts: nodes::Facts,
) -> nodes::MachineId {
    let tools = mapv(tools, |t| (*t).to_owned());
    sh! { s, |tx| let m = nodes::machine_invite(tx, name, &AgentId::new("alpha"), code, Duration::from_secs(600)).await?.unwrap(); nodes::machine_join(tx, code, token).await?.unwrap(); nodes::machine_seen(tx, m, &tools, &facts).await?; Ok(m) }
}
#[allow(dead_code)]
async fn queue_run(s: &Store, task_id: TaskId, tool: Option<&str>) -> goals::RunId {
    sh! { s, |tx| Ok(goals::run_queue(tx, task_id, NewRun { brief: "go", started_by: StartedBy::Plan, tool }).await?.unwrap()) }
}
#[allow(dead_code)]
async fn claim_run(
    s: &Store,
    m: nodes::MachineId,
    tools: &[&str],
    gpus: &[u32],
    lease: Duration,
) -> Option<goals::Claimed> {
    let tools = mapv(tools, |t| (*t).to_owned());
    sh! { s, |tx| goals::run_claim(tx, m, &tools, gpus, lease).await }
}
async fn items(c: &Core, q: &str) -> Vec<Value> {
    arr(&get_ok(c, "GET /goals/items", &format!("/goals/items{q}")).await["items"]).to_vec()
}
async fn item(c: &Core, id: Uuid) -> Value {
    get_ok(c, "GET /goals/items/{id}", &format!("/goals/items/{id}")).await
}
async fn talk_msgs(c: &Core, agent: &str) -> Vec<Value> {
    let p = format!("/agents/{agent}/talk");
    arr(&get_ok(c, "GET /agents/{agent}/talk", &p).await["messages"]).to_vec()
}
async fn talk(c: &Core, agent: &str, msg: &str) {
    let p = format!("/agents/{agent}/talk");
    let a = post(
        c,
        "POST /agents/{agent}/talk",
        &p,
        json!({"parts": [{"type": "text", "text": msg}]}),
    )
    .await;
    let fs = frames(&a.body);
    let evs = mapv(&fs, |f| f["event"].as_str().unwrap());
    seq! { assert_eq!(a.status, 200); assert!(evs.ends_with(&["run.completed", "done"]), "turn of {agent} incomplete: {fs:?}"); }
}
async fn stand(s: &Store, g: GoalId) -> Value {
    let st = sh! { s, |tx| goals::stand(tx, g).await }.unwrap();
    let name = match st.reading {
        Reading::NotStarted => "not_started",
        Reading::Running => "running",
        Reading::Waiting => "waiting",
        Reading::Stopped => "stopped",
        Reading::Stuck => "stuck",
        Reading::Done => "done",
    };
    json!({"state": name, "detail": st.detail, "since": st.since.duration_since(UNIX_EPOCH).unwrap().as_secs()})
}
async fn add(c: &Core, text: &str) -> Value {
    let b = json!({"agent": "alpha", "text": text});
    let a = post(c, "POST /goals/items", "/goals/items", b).await;
    seq! { assert_eq!(a.status, 201, "{}", a.body); a.json() }
}
async fn answer(c: &Core, id: impl std::fmt::Display, body: Value) -> Answer {
    let p = format!("/goals/items/{id}/answer");
    post(c, "POST /goals/items/{id}/answer", &p, body).await
}
async fn ans_ok(c: &Core, id: impl std::fmt::Display, body: Value) -> Vec<String> {
    let a = answer(c, id, body).await;
    seq! { assert_eq!(a.status, 200, "{}", a.body); mapv(arr(&a.json()["items"]), |i| id_s(i).to_owned()) }
}
type Socket = WebSocketStream<MaybeTlsStream<TcpStream>>;
async fn connect(c: &Core, since: Option<&str>) -> Socket {
    let (q, rest) = (
        since.map_or(String::new(), |s| format!("?since={s}")),
        url(c, ""),
    );
    let base = rest.strip_prefix("http").unwrap();
    let mut req = format!("ws{base}/events{q}").into_client_request().unwrap();
    seq! { req.headers_mut().insert("x-lina-token", HeaderValue::from_static(TOKEN)); timeout(WAIT, connect_async(req)).await.expect("no handshake answer").unwrap().0 }
}
async fn next(s: &mut Socket) -> Value {
    loop {
        let ev = timeout(WAIT, s.next()).await.expect("no message");
        if let Message::Text(t) = ev.expect("the socket ended").unwrap() {
            return serde_json::from_str(t.as_str()).unwrap();
        }
    }
}
async fn next_change(s: &mut Socket) -> Value {
    loop {
        let m = next(s).await;
        seq! { assert!(m.get("resync").is_none(), "{m}"); if m["events"] != json!([]) { return m; } }
    }
}
fn changes(batch: &Value) -> Vec<Value> {
    mapv(arr(&batch["events"]), |e| {
        let mut e = e.clone();
        e.as_object_mut().unwrap().remove("at");
        e
    })
}
fn todo_event(id: impl std::fmt::Display) -> Value {
    json!({"source": "goals", "kind": "todo", "id": id.to_string()})
}
async fn expect_todos(s: &mut Socket, ids: &[&str]) -> Value {
    let batch = next_change(s).await;
    seq! { assert_eq!(changes(&batch), mapv(ids, todo_event)); batch }
}
#[allow(dead_code)]
async fn count_sql(s: &Store, sql: &str) -> i64 {
    sh! { s, |tx| Ok(tx.query_one(sql, &[]).await?.get(0)) }
}
#[allow(dead_code)]
async fn count_scoped(s: &Store, ag: &str, sql: &str) -> i64 {
    s.scoped(&AgentId::new(ag), async |tx| {
        Ok(tx.query_one(sql, &[]).await?.get(0))
    })
    .await
    .unwrap()
}
fn dec(s: &str, tier: Option<i32>) -> Value {
    json!({"sentence": s, "data": null, "origin": "person", "tier": tier})
}

#[tokio::test]
async fn a_goal_and_its_tasks_read_as_items_and_an_unchanged_read_is_304() {
    let (_db, store, _m, core, goal, conv) = trip("contract_goal_items").await;
    let tasks = plan_t(&store, goal, &["Book the train", "Book the hotel"]).await;
    let path = format!("/goals/items?conversation={conv}");
    let read = get(&core, "GET /goals/items", &path).await;
    let items = arr(&read.json()["items"]).to_vec();
    let mut exp = vec![goal.0.to_string()];
    exp.extend(mapv(&tasks, |t| t.0.to_string()));
    let g0 = &items[0];
    seq! {
        eq! { read.status => 200; mapv(&items, id_s) => exp; json!({"state": g0["state"], "detail": g0["detail"], "since": g0["since"]}) => stand(&store, goal).await; }
        for (it, t) in items[1..].iter().zip(["Book the train", "Book the hotel"]) { assert_eq!(it["task"]["done_when"], format!("{t} is done")); }
        again_is_304(&core, "GET /goals/items", &path, etag_of(&read)).await;
    }
}

fn goal_missing_the_counts_fails(item: &Value) {
    let mut broken = item.clone();
    let g = broken.get_mut("goal").unwrap().as_object_mut().unwrap();
    let resp = declared("goals", "GET /goals/items/{id}", 200).unwrap();
    let mut s = resp["content"]["application/json"]["schema"]
        .as_object()
        .unwrap()
        .clone();
    seq! { assert!(g.remove("tasks_verified").is_some() && g.remove("tasks_planned").is_some()); s.insert("components".into(), contract("goals")["components"].clone()); assert!(jsonschema::draft7::new(&Value::Object(s)).unwrap().validate(&broken).is_err()); }
}

fn counts(item: &Value) -> (Option<i64>, Option<i64>) {
    (
        item["goal"]["tasks_verified"].as_i64(),
        item["goal"]["tasks_planned"].as_i64(),
    )
}

#[tokio::test]
async fn a_goal_item_counts_tasks_proven_out_of_those_not_dropped() {
    let (_db, store, _m, core, goal, conv) = trip("contract_goal_ring").await;
    let (lease, q_str) = (Duration::from_secs(600), format!("?conversation={conv}"));
    let read = async |v: Option<i64>, p: Option<i64>| {
        let one = item(&core, goal.0).await;
        let listed = items(&core, &q_str).await;
        let row = listed.iter().find(|r| r["id"] == one["id"]).unwrap();
        seq! { eq! { counts(&one) => (v, p); counts(row) => (v, p); } one }
    };
    goal_missing_the_counts_fails(&read(None, None).await);
    let ts = ["Book the train", "Book the hotel", "Pack the bag"];
    let tasks = plan_t(&store, goal, &ts).await;
    let m = sh! { &store, |tx| Ok(nodes::machine_invite(tx, "box", &AgentId::new("alpha"), "box", lease).await?.unwrap()) };
    let q = queue_run(&store, tasks[0], None).await;
    let c = claim_run(&store, m, &["codex"], &[], lease).await.unwrap();
    seq! {
        read(Some(0), Some(3)).await;
        assert_eq!(c.run, q);
        sh! { &store, |tx| let end = End { cause: "exit", exit_code: Some(0), result: Some("done"), head: None }; assert!(goals::run_end(tx, c.run, c.claim, end).await? && goals::run_check(tx, c.run, Check::Proven).await?); Ok(()) };
        read(Some(1), Some(3)).await;
        sh! { &store, |tx| goals::plan_change(tx, goal, &[], &[(tasks[1], "not needed")]).await };
        read(Some(1), Some(2)).await;
    }
}

#[tokio::test]
async fn each_agent_s_goal_shows_in_the_list_and_each_history_holds_only_its_own_talk() {
    let replies = vec![stream_reply("Alpha here."), stream_reply("Beta here.")];
    let (_db, store, _m, core) = setup_core("contract_two_agents", replies).await;
    let (ag, _) = goal(&store, "alpha", "Plan the trip").await;
    let (bg, _) = goal(&store, "beta", "Review the code").await;
    let all = items(&core, "").await;
    let gs: Vec<_> = all.iter().filter(|i| i["kind"] == "goal").collect();
    let goals = mapv(&gs, |i| (i["id"].clone(), i["agent"].clone()));
    seq! {
        assert_eq!(goals, [(json!(ag.0.to_string()), json!("alpha")), (json!(bg.0.to_string()), json!("beta"))]);
        talk(&core, "alpha", "Hi, Alpha.").await; talk(&core, "beta", "Hi, Beta.").await;
        table! { |(agent, said, reply)| { let msgs = talk_msgs(&core, agent).await; eq! { msgs.len() => 2; msgs[0]["role"] => "user"; } assert!(msgs[0]["content"].as_str().unwrap().ends_with(said), "{agent}: {msgs:?}"); check!(msgs[1]; "role" => "assistant", "content" => reply); }; ("alpha", "Hi, Alpha.", "Alpha here."); ("beta", "Hi, Beta.", "Beta here."); }
    }
}

fn agent_row(id: &str, name: &str, spec: &str, me: Option<(&str, &str)>) -> Value {
    let (m, e) = me.map_or((None, None), |(m, e)| (Some(m), Some(e)));
    json!({"id": id, "name": name, "specialty": spec, "model": m, "reasoning_effort": e, "color": null})
}

#[tokio::test]
async fn the_agents_read_lists_each_agent_with_its_name_and_specialty() {
    let (_db, _s, _m, core) = setup_core("contract_agents", vec![]).await;
    let me = Some(("test-model", "medium"));
    eq! { get_ok(&core, "GET /agents", "/agents").await => json!({"agents": [agent_row("alpha", "Alpha", "Keeps the calendar.", me), agent_row("beta", "Beta", "Reviews the code.", me)]}); }
}

#[tokio::test]
async fn the_agents_read_gives_the_model_and_the_effort_and_null_when_no_model_is_set() {
    let db = support::database("contract_agents_model");
    seq! { set_agent(&db, "alpha", Some(("picky", "high")), "Alpha", "Keeps the calendar."); set_agent(&db, "beta", None, "Beta", "Reviews the code."); }
    let core = Core::start(&db, &Magpie::start(vec![]));
    eq! { get_ok(&core, "GET /agents", "/agents").await => json!({"agents": [agent_row("alpha", "Alpha", "Keeps the calendar.", Some(("picky", "high"))), agent_row("beta", "Beta", "Reviews the code.", None)]}); }
}

fn listed<'a>(body: &'a Value, id: &str) -> &'a Value {
    arr(&body["agents"]).iter().find(|a| a["id"] == id).unwrap()
}

async fn assistant_at(store: &Store, agent: &str, conv: &str, uid: &str, at: &str) {
    let q = "INSERT INTO talk.messages (uid, source, agent_id, session_id, conversation_id, role, scope, content, content_sha256, ts) VALUES ($1, 'agent', $2, $3, $3, 'assistant', 'agent', 'On my own.', encode(sha256(convert_to('On my own.', 'UTF8')), 'hex'), $4::text::timestamptz)";
    store
        .scoped(&AgentId::new(agent), async |tx| {
            tx.execute(q, &[&uid, &agent, &conv, &at]).await?;
            Ok(())
        })
        .await
        .unwrap();
}

#[tokio::test]
async fn the_agents_read_gives_each_conversation_s_last_message_time() {
    let replies = vec![stream_reply("Alpha here.")];
    let (_db, store, _m, core) = setup_core("contract_agents_last_message", replies).await;
    talk(&core, "alpha", "Hi, Alpha.").await;
    let msgs = talk_msgs(&core, "alpha").await;
    let ts = |r: &str| {
        msgs.iter().find(|m| m["role"] == r).unwrap()["timestamp"]
            .as_f64()
            .unwrap()
    };
    let (user_at, agent_at) = (ts("user"), ts("assistant"));
    let check_last = async |exp: Option<f64>| {
        let b = get_ok(&core, "GET /agents", "/agents").await;
        eq! { listed(&b, "alpha")["last_message_at"].as_f64() => exp; listed(&b, "beta").get("last_message_at").is_none() => true; }
    };
    let q = "SELECT conversation_id::text FROM talk.conversations WHERE agent_id = 'alpha' AND kind = 'app'";
    let app: String = store
        .scoped(&AgentId::new("alpha"), async |tx| {
            Ok(tx.query_one(q, &[]).await?.get(0))
        })
        .await
        .unwrap();
    let (_, g_conv) = goal(&store, "alpha", "Plan the trip").await;
    seq! {
        assert!(agent_at > user_at); check_last(Some(agent_at)).await;
        assistant_at(&store, "alpha", &app, "agent:alpha:on-its-own", "2030-01-01 00:00:00+00").await; check_last(Some(ON_ITS_OWN)).await;
        assistant_at(&store, "alpha", &g_conv.to_string(), "agent:alpha:in-a-goal", "2031-01-01 00:00:00+00").await; check_last(Some(ON_ITS_OWN)).await;
    }
}

#[tokio::test]
async fn a_task_handed_to_another_agent_shows_its_agent_and_its_doer() {
    let (_db, store, _m, core, goal, _) = setup_goal("contract_doer", "Ship the release").await;
    let tasks = plan(&store, goal, &[task("Review the diff", Some("beta"))]).await;
    check!(item(&core, tasks[0].0).await; "kind" => "task", "agent" => "alpha", "doer" => "beta");
}

#[tokio::test]
async fn a_task_reads_the_to_do_it_waits_for_and_the_time_of_that_to_do() {
    let (_db, store, _m, core, goal, _) = trip("contract_task_since").await;
    let planned = plan_t(&store, goal, &["Book the train"]).await[0];
    let q = "UPDATE goals.tasks SET state_at = state_at - interval '1 hour' WHERE task_id = $1";
    sh! { &store, |tx| tx.execute(q, &[&planned.0]).await?; Ok(()) };
    let meta = ("", &[][..], "", false);
    let asked = ask(&store, "alpha", (None, Some(planned)), "Which class?", meta).await;
    check!(item(&core, planned.0).await; "state" => "waiting", "detail" => json!(["Which class?"]), "since" => item(&core, asked.0).await["since"]);
}

#[tokio::test]
async fn the_person_s_list_holds_each_agent_s_open_to_do_under_its_agent() {
    let (_db, store, _m, core) = setup_core("contract_person", vec![]).await;
    let a = todo(&store, "alpha", None, "Sign the lease.").await;
    let b = todo(&store, "beta", None, "Approve the budget.").await;
    let rows = items(&core, "?on_person=true").await;
    let held = mapv(&rows, |i| {
        (i["id"].clone(), i["agent"].clone(), i["on_person"].clone())
    });
    eq! { held => [(json!(a.0.to_string()), json!("alpha"), json!(true)), (json!(b.0.to_string()), json!("beta"), json!(true))]; }
}

#[tokio::test]
async fn at_each_moment_of_a_goal_the_item_reads_its_state_what_it_waits_for_and_its_line() {
    let (_db, store, _m, core, goal, _) = trip("contract_moments").await;
    let line = async |l: &str| assert!(sh! { &store, |tx| goals::line_set(tx, goal.0, l).await });
    let read = async |st: &str, l: &str| {
        let (r, s) = (item(&core, goal.0).await, stand(&store, goal).await);
        seq! { assert_eq!(s["state"], st); check!(r; "state" => s["state"], "detail" => s["detail"], "line" => l); r }
    };
    seq! {
        line("Working out a plan.").await; read("running", "Working out a plan.").await;
        plan_t(&store, goal, &["Book the train"]).await; todo(&store, "alpha", Some(goal), "Which day suits you?").await;
        line("Waiting on the day.").await; assert_ne!(read("waiting", "Waiting on the day.").await["detail"], json!([]));
        sh! { &store, |tx| goals::goal_stop(tx, goal, "The trip is off.").await };
        line("Stopped as asked.").await; assert_eq!(read("stopped", "Stopped as asked.").await["detail"], json!(["The trip is off."]));
    }
}

#[tokio::test]
async fn an_added_item_and_its_answer_each_reach_an_open_socket_once_and_a_reconnect_gets_the_missed_ones_in_order()
 {
    let (_db, _s, _m, core) = setup_core("contract_write_events", vec![]).await;
    let mut socket = connect(&core, None).await;
    assert_eq!(next(&mut socket).await["events"], json!([]));
    let added = add(&core, "Buy milk").await;
    let aid = id_s(&added);
    seq! { expect_todos(&mut socket, &[aid]).await; answer(&core, aid, json!({"text": ""})).await; }
    let batch = expect_todos(&mut socket, &[aid]).await;
    drop(socket);
    let first = add(&core, "Call the bank").await;
    let second = add(&core, "Book the train").await;
    let mut missed = connect(&core, batch["cursor"].as_str()).await;
    expect_todos(&mut missed, &[id_s(&first), id_s(&second)]).await;
}

#[tokio::test]
async fn one_added_item_is_one_new_event_that_a_socket_at_the_old_cursor_gets_and_the_person_s_list_shows()
 {
    let (_db, store, _m, core) = setup_core("contract_write_cursor", vec![]).await;
    let cursor = store.last_event().await.unwrap();
    let added = add(&core, "Buy milk").await;
    let mut socket = connect(&core, Some(&cursor.to_string())).await;
    seq! { eq! { store.events_after(cursor).await.unwrap().len() => 1; mapv(&items(&core, "?on_person=true").await, id_s) => [id_s(&added)]; } expect_todos(&mut socket, &[id_s(&added)]).await; }
}

#[tokio::test]
async fn each_write_path_appends_one_event_for_each_to_do_it_changes() {
    let (_db, store, _m, core, goal, _) = trip("contract_write_counts").await;
    let cs = ask_a(&store, Some(goal), "Which colour?", &["Red", "Blue"], "Red").await;
    let g = Some(goal);
    let ss = ask_a(&store, g, "Which size?", &["Small", "Large"], "Large").await;
    let day = todo(&store, "alpha", None, "Which day?").await;
    let note = ask_a(&store, None, "Pick one.", &["A", "B"], "").await;
    let mut cursor = store.last_event().await.unwrap();
    let mut app = async || {
        let a = store.events_after(cursor).await.unwrap().len();
        cursor = store.last_event().await.unwrap();
        a
    };
    seq! {
        add(&core, "Buy milk").await; assert_eq!(app().await, 1); answer(&core, note.0, json!({"option": "B"})).await; assert_eq!(app().await, 1);
        answer(&core, day.0, json!({"text": "Tuesday"})).await; assert_eq!(app().await, 1);
        eq! { ans_ok(&core, cs.0, json!({"rest": "as_recommended"})).await => [cs.0.to_string(), ss.0.to_string()]; app().await => 4; }
    }
}

#[tokio::test]
async fn each_to_do_the_person_s_answer_ends_is_one_decision_of_the_person_on_its_goal() {
    let (_db, store, _m, core, goal, _) = trip("contract_write_decisions").await;
    let day = todo(&store, "alpha", Some(goal), "Which day?").await;
    let cs = ask_a(&store, Some(goal), "Which colour?", &[], "Red").await;
    let ss = ask_a(&store, Some(goal), "Which size?", &[], "Large").await;
    seq! {
        eq! { ans_ok(&core, day.0, json!({"text": "Tuesday"})).await => [day.0.to_string()]; item(&core, goal.0).await["goal"]["decisions"] => json!([dec("Which day? -> Tuesday", None)]); ans_ok(&core, cs.0, json!({"rest": "as_recommended"})).await => [cs.0.to_string(), ss.0.to_string()]; }
        let read = item(&core, goal.0).await;
        let q = "SELECT todo_id FROM goals.decisions WHERE goal_id = $1 ORDER BY decision_id";
        let named: Vec<Uuid> = sh! { &store, |tx| Ok(mapv(&tx.query(q, &[&goal.0]).await?, |r| r.get(0))) };
        eq! { read["goal"]["decisions"] => json!([dec("Which day? -> Tuesday", None), dec("Which colour? -> Red", None), dec("Which size? -> Large", None)]); read["goal"]["decided"] => json!(["Which day? -> Tuesday", "Which colour? -> Red", "Which size? -> Large"]); named => [day.0, cs.0, ss.0]; }
    }
}

#[tokio::test]
async fn a_to_do_the_person_adds_reads_as_opened_by_the_person_with_no_recommendation() {
    let (_db, _s, _m, core) = setup_core("contract_write_opened_by", vec![]).await;
    let added = add(&core, "Buy milk").await;
    eq! { added["todo"]["opened_by"] => "person"; added["todo"].get("recommend").is_none() => true; }
}

#[tokio::test]
async fn an_answered_to_do_reads_as_done_with_the_answer_and_the_person_as_who_answered() {
    let (_db, _s, _m, core) = setup_core("contract_write_answered", vec![]).await;
    let added = add(&core, "Buy milk").await;
    let id: Uuid = id_s(&added).parse().unwrap();
    seq! { eq! { item(&core, id).await["on_person"] => true; ans_ok(&core, id, json!({"text": "Tuesday"})).await => [id.to_string()]; } let read = item(&core, id).await; check!(read; "state" => "done", "on_person" => false); check!(read["todo"]; "answer" => "Tuesday", "answered_by" => "person"); }
}

#[tokio::test]
async fn a_to_do_shows_its_options_and_each_answer_is_one_of_them_or_the_rest_as_recommended() {
    let (_db, store, _m, core, goal, _) = trip("contract_write_options").await;
    let reason = "A night train costs less.";
    let meta = (reason, &["Train", "Plane"][..], "Train", false);
    let g = Some(goal);
    let train = ask(&store, "alpha", (g, None), "How do we travel?", meta).await;
    let hotel = ask_a(&store, g, "Which hotel?", &["Inn", "Resort"], "Inn").await;
    let visa = ask_a(&store, Some(goal), "Which visa?", &["Tourist", "Work"], "").await;
    seq! {
        check!(item(&core, train.0).await["todo"]; "options" => json!(["Train", "Plane"]), "recommend" => "Train", "reason" => reason);
        ans_err! { &core; train.0, json!({"option": "nope"}) => 400, "not_an_option"; visa.0, json!({"rest": "as_recommended"}) => 400, "no_recommendation"; hotel.0, json!({"text": null, "rest": "as_recommended"}) => 400, "invalid_answer"; hotel.0, json!({"rest": "as_recommended", "author": "alpha"}) => 400, "invalid_answer"; hotel.0, json!({"rest": "later"}) => 400, "invalid_answer"; hotel.0, json!({}) => 400, "invalid_answer"; }
        assert_eq!(item(&core, hotel.0).await["state"], "waiting");
        table! { |(id, body, ans)| { eq! { ans_ok(&core, id, body).await => [id.to_string()]; item(&core, id).await["todo"]["answer"] => ans; } }; (train.0, json!({"option": "Plane"}), "Plane"); (hotel.0, json!({"rest": "as_recommended"}), "Inn"); }
        assert_eq!(item(&core, visa.0).await["state"], "waiting"); assert_err(&answer(&core, train.0, json!({"option": "Train"})).await, 409, "not_open");
    }
}

#[tokio::test]
async fn a_to_do_the_agent_opens_as_a_judgement_reads_as_one_and_the_person_s_own_does_not() {
    let args = json!({"what": "Pay the deposit?", "why": "The hall waits on it.", "recommend": "Pay it.", "judgement": true});
    let replies = vec![
        call_reply("call_todo", "todo_open", args),
        stream_reply("Asked."),
    ];
    let (_db, _s, _m, core) = setup_core("contract_write_judgement", replies).await;
    seq! { talk(&core, "alpha", "Book the hall.").await; assert_eq!(add(&core, "Buy milk").await["todo"]["judgement"], false); }
    let listed = items(&core, "?on_person=true").await;
    let row = listed
        .iter()
        .find(|i| i["title"] == "Pay the deposit?")
        .unwrap();
    let id: Uuid = id_s(row).parse().unwrap();
    eq! { item(&core, id).await["todo"]["judgement"] => true; }
}

#[tokio::test]
async fn rest_never_ends_a_judgement_and_the_person_s_answer_to_one_is_a_tier_3_decision() {
    let (_db, store, _m, core, goal, _) = trip("contract_write_judgement_rest").await;
    let meta = ("", &[][..], "Pay", true);
    let dep = ask(
        &store,
        "alpha",
        (Some(goal), None),
        "Pay the deposit?",
        meta,
    )
    .await;
    let cs = ask_a(&store, Some(goal), "Which colour?", &[], "Red").await;
    let ss = ask_a(&store, Some(goal), "Which size?", &[], "Large").await;
    let rest_b = json!({"rest": "as_recommended"});
    eq! {
        { assert_err(&answer(&core, dep.0, rest_b.clone()).await, 400, "judgement"); item(&core, dep.0).await["state"].clone() } => "waiting";
        ans_ok(&core, cs.0, rest_b).await => [cs.0.to_string(), ss.0.to_string()];
        item(&core, dep.0).await["state"] => "waiting"; ans_ok(&core, dep.0, json!({"text": "Hold it."})).await => [dep.0.to_string()];
        item(&core, goal.0).await["goal"]["decisions"][2] => dec("Pay the deposit? -> Hold it.", Some(3));
    }
}

#[tokio::test]
async fn a_revised_to_do_keeps_its_id_and_card_one_event_arrives_and_a_new_option_ends_it() {
    let replies = vec![stream_reply("One.\n[next]\nTwo.\n[next]\nThree.")];
    let (_db, store, _m, core) = setup_core("contract_write_revise", replies).await;
    seq! { talk(&core, "alpha", "Tell me three things.").await; assert_eq!(mapv(&talk_msgs(&core, "alpha").await, |m| m["role"].clone()), ["user", "assistant", "assistant", "assistant"]); }
    let opts = &["Mon", "Tue", "Wed"];
    let asked = ask_a(&store, None, "When do we leave?", opts, "").await;
    ans_ok(&core, asked.0, json!({"text": "Maybe Friday?"})).await;
    let mut socket = connect(&core, None).await;
    let options = ["Thu".to_owned(), "Fri".to_owned()];
    seq! {
        assert_eq!(next(&mut socket).await["events"], json!([]));
        assert!(sh! { &store, |tx| goals::todo_revise(tx, asked, goals::Revision { what: "When do we leave?", why: "Friday was asked for.", recommend: "Fri", material: "", options: &options }).await });
        expect_todos(&mut socket, &[&asked.0.to_string()]).await;
        let read = item(&core, asked.0).await;
        check!(read; "id" => asked.0.to_string(), "state" => "waiting"); check!(read["todo"]; "options" => json!(["Thu", "Fri"]), "answer" => Value::Null);
        assert_eq!(ans_ok(&core, asked.0, json!({"option": "Fri"})).await, [asked.0.to_string()]);
    }
}

#[tokio::test]
async fn a_to_do_added_with_no_agent_is_kept_by_lina_agent() {
    let (db, store, _m, core) = setup_core("contract_lina_agent", vec![]).await;
    let before = count_sql(&store, "SELECT count(*)::bigint FROM goals.todos").await;
    let body = json!({"text": "Buy milk"});
    seq! { assert_err(&post(&core, "POST /goals/items", "/goals/items", body.clone()).await, 400, "no_agent"); assert_eq!(count_sql(&store, "SELECT count(*)::bigint FROM goals.todos").await, before); db.lina_core(&["person", "set", "--lina-agent", "beta"]); }
    let kept = post(&core, "POST /goals/items", "/goals/items", body).await;
    seq! { assert_eq!(kept.status, 201, "{}", kept.body); check!(kept.json(); "kind" => "todo", "agent" => "beta"); }
}

#[tokio::test]
async fn a_write_in_a_goal_session_is_a_tier_2_decision_of_the_agent_that_holds_its_data() {
    let (db, store) = setup_store("contract_secrets_decision").await;
    let (goal, _) = goal(&store, "alpha", "Sign up for the newsletter").await;
    let add_args = json!({"action": "add", "title": "newsletter", "fields": [{"label": "password", "source": "generate"}]});
    let stop_args = json!({"state": "stopped", "why": "enough"});
    let rs = vec![
        call_reply("call_add", "secrets", add_args),
        call_reply("call_stop", "goal_set", stop_args),
        stream_reply("Stopped."),
    ];
    let magpie = Magpie::start(rs);
    let vault = Path::new(env!("CARGO_TARGET_TMPDIR")).join("contract_secrets_decision-vault.json");
    let v_str = vault.to_str().unwrap();
    let args = [GOAL_DRIVER_ON, &["--secrets", "test-vault"]].concat();
    fs::write(&vault, "{}").unwrap();
    let core = Core::launch(&db, &magpie, &[("LINA_CORE_STAND_IN", v_str)], &args);
    let check_fn = || async {
        let r = item(&core, goal.0).await;
        (!arr(&r["goal"]["decisions"]).is_empty()).then_some(r)
    };
    let msg = "the session wrote no decision or sent no result for call_add";
    let (read, added) = until_call(msg, &magpie, "call_add", check_fn).await;
    let data = json!({"action": "add", "title": "newsletter", "fields": ["password"], "vault": "test-vault"});
    let notices = get_ok(&core, "GET /notices", "/notices").await;
    seq! {
        eq! { added => data; read["goal"]["decisions"] => json!([{"sentence": null, "data": data, "origin": "agent", "tier": 2}]); read["goal"]["decided"] => json!([]); }
        check!(notices["notices"][0]; "kind" => "secret_write", "agent" => "alpha", "data" => data, "item_id" => json!(goal.0));
    }
}
