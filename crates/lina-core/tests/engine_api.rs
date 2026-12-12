use std::fs;
use std::path::Path;
use std::sync::OnceLock;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use chrono::{DateTime, Utc};
use futures_util::StreamExt as _;
use lina_core::scheduler::cron;
use lina_core::scheduler::tick::tick;
use lina_core::scheduler::{RoutineChange, RoutineId};
use lina_core::store::{AgentId, OwnerStore, Store};
use lina_mock_magpie as magpie;
use magpie::{Magpie, Reply, Request};
use reqwest::Method;
use serde_json::{Value, json};
use tokio::net::{TcpListener, TcpStream};
use tokio::time::timeout;
use tokio_postgres::types::FromSql;
use tokio_tungstenite::tungstenite::client::IntoClientRequest as _;
use tokio_tungstenite::tungstenite::http::HeaderValue;
use tokio_tungstenite::tungstenite::{Error as WsError, Message};
use tokio_tungstenite::{MaybeTlsStream, WebSocketStream, connect_async};
use uuid::Uuid;

#[allow(dead_code)]
mod server;
#[allow(dead_code)]
mod support;

use server::{Core, KEY, OTHER_ADDRESS, OWNER_ADDRESS, TOKEN, owner_args};
use support::Database;

type Socket = WebSocketStream<MaybeTlsStream<TcpStream>>;

const WAIT: Duration = Duration::from_secs(10);
const MODELS: &[(&str, &[&str])] = &[
    ("picky", &["low", "high", "xhigh"]),
    ("plain", &[]),
    ("other", &["low", "medium"]),
];
const PROMPT: &str = "Write down what changed.";
const PYTHON_CURSOR: &str = "c6.MC4wLjAuMC4wLjAuMC4wLi0uLS4tLi0uLS4tLi0uLQ";
const CARD: &str = "This call did not run: it needs the person's yes.";
const WHY: &str = "world/other-writable permissions";
fn asked_once() -> Vec<&'static str> {
    "talk.started run.started message.started assistant.delta assistant.completed run.completed done".split(' ').collect()
}

fn client() -> reqwest::Client {
    reqwest::Client::builder()
        .no_proxy()
        .default_headers(support::client_headers("web"))
        .build()
        .unwrap()
}
fn says(text: &str) -> Reply {
    Reply::Stream(vec![text.to_owned()], None)
}
fn calls(id: &str, tool: &str, args: Value) -> Reply {
    Reply::Calls(vec![(id.into(), tool.into(), args)])
}
fn bash(id: &str, cmd: &str) -> Reply {
    calls(id, "bash", json!({"command": cmd}))
}
fn asking() -> String {
    r#"chmod 777 no-such-file; echo run >> "$TMPDIR/log""#.into()
}
fn text_of(msg: &Value) -> String {
    if let Some(t) = msg["content"].as_str() {
        return t.into();
    }
    let arr = msg["content"]
        .as_array()
        .unwrap_or_else(|| panic!("{msg} has no text"));
    arr.iter().map(|p| p["text"].as_str().unwrap()).collect()
}
async fn until<T>(what: &str, secs: u64, mut f: impl AsyncFnMut() -> Option<T>) -> T {
    let deadline = Instant::now() + Duration::from_secs(secs);
    loop {
        if let Some(v) = f().await {
            return v;
        }
        assert!(Instant::now() < deadline, "{what}");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}
fn validator(yaml: &str, r: &str) -> jsonschema::Validator {
    let c: Value = serde_norway::from_str(yaml).unwrap();
    jsonschema::draft7::new(&json!({"$ref": r, "components": c["components"]})).unwrap()
}
fn board_val() -> &'static jsonschema::Validator {
    static V: OnceLock<jsonschema::Validator> = OnceLock::new();
    let y = include_str!("../../../docs/api/platform.yaml");
    V.get_or_init(|| validator(y, "#/components/schemas/ChangeMessage"))
}
fn talk_val() -> &'static jsonschema::Validator {
    static V: OnceLock<jsonschema::Validator> = OnceLock::new();
    let y = include_str!("../../../docs/api/talk.yaml");
    V.get_or_init(|| validator(y, "#/components/schemas/AgentTalkEvent"))
}
async fn req_raw(
    m: Method,
    url: &str,
    tok: Option<&str>,
    from: Option<&str>,
    body: Option<&Value>,
) -> (u16, String) {
    let mut b = client().request(m, url);
    if let Some(t) = tok {
        b = b.header("x-lina-token", t);
    }
    if let Some(a) = from {
        b = b.header("x-forwarded-for", a);
    }
    if let Some(v) = body {
        b = b.json(v);
    }
    let r = b.send().await.unwrap();
    (r.status().as_u16(), r.text().await.unwrap())
}
async fn req_json(m: Method, url: &str, from: Option<&str>, body: Option<&Value>) -> (u16, Value) {
    let (st, raw) = req_raw(m, url, Some(TOKEN), from, body).await;
    (st, serde_json::from_str(&raw).unwrap_or(Value::Null))
}
fn parse_frames(body: &str) -> Vec<(String, Value)> {
    let mut out = Vec::new();
    for b in body
        .split("\n\n")
        .filter(|b| !b.trim().is_empty() && !b.starts_with(':'))
    {
        let f = |n: &str| b.lines().find_map(|l| l.strip_prefix(n)).unwrap();
        let (ev, data): (String, Value) = (
            f("event: ").into(),
            serde_json::from_str(f("data: ")).unwrap(),
        );
        let inst = json!({"event": ev, "data": data});
        if let Err(err) = talk_val().validate(&inst) {
            panic!("{inst} is not an AgentTalkEvent: {err}");
        }
        out.push((ev, data));
    }
    assert_eq!(out[0].0, "talk.started");
    for (seq, (_, d)) in out.iter().enumerate().skip(1) {
        assert!(
            d["session_id"] == out[0].1["session_id"]
                && d["run_id"] == out[1].1["run_id"]
                && d["seq"] == seq
        );
    }
    out
}
fn events(frames: &[(String, Value)]) -> Vec<&str> {
    let mut evs: Vec<&str> = frames.iter().map(|f| f.0.as_str()).collect();
    evs.dedup_by(|next, prev| *next == "assistant.delta" && next == prev);
    evs
}
async fn read_frames(
    resp: &mut reqwest::Response,
    body: &mut String,
    until_ev: Option<&str>,
) -> Vec<(String, Value)> {
    let marker = until_ev.map(|e| format!("event: {e}\n"));
    loop {
        if let Some(m) = marker.as_deref()
            && let Some(s) = body.find(m)
            && let Some(e) = body[s..].find("\n\n")
        {
            return parse_frames(&body[..s + e + 2]);
        }
        let Some(chunk) = resp.chunk().await.unwrap() else {
            assert!(until_ev.is_none(), "ended early: {body}");
            return parse_frames(body);
        };
        body.push_str(&String::from_utf8_lossy(&chunk));
    }
}
async fn handshake(url: String, token: Option<&str>) -> Result<Socket, WsError> {
    let mut req = url.into_client_request().unwrap();
    if let Some(t) = token {
        req.headers_mut()
            .insert("x-lina-token", HeaderValue::from_str(t).unwrap());
    }
    let (socket, _) = timeout(WAIT, connect_async(req))
        .await
        .expect("no handshake answer")?;
    Ok(socket)
}
async fn next_ws(socket: &mut Socket) -> Value {
    loop {
        let msg = timeout(WAIT, socket.next())
            .await
            .expect("no msg")
            .expect("ended")
            .unwrap();
        if let Message::Text(text) = msg {
            let v: Value = serde_json::from_str(text.as_str()).unwrap();
            if let Err(err) = board_val().validate(&v) {
                panic!("{v} is not a ChangeMessage: {err}");
            }
            return v;
        }
    }
}
async fn next_change(socket: &mut Socket) -> Value {
    let fut = async {
        loop {
            let msg = next_ws(socket).await;
            assert!(msg.get("resync").is_none(), "{msg}");
            if msg["events"] != json!([]) {
                return msg;
            }
        }
    };
    timeout(WAIT, fut).await.expect("no change")
}
fn assert_change(batch: &Value, src: &str, kind: &str, id: &str) {
    let evs = batch["events"].as_array().unwrap();
    assert_eq!(evs.len(), 1);
    let mut ev = evs[0].clone();
    assert!(ev.as_object_mut().unwrap().remove("at").unwrap().is_i64());
    assert_eq!(ev, json!({"source": src, "kind": kind, "id": id}));
}

async fn db_turns(db: &Database) -> Vec<String> {
    let store = Store::connect(&db.app_dsn(), 1).await.unwrap();
    let ag = AgentId::new("alpha");
    let r = store.scoped(&ag, async |tx| {
        let rows = tx
            .query("SELECT state FROM talk.turns ORDER BY seq", &[])
            .await?;
        Ok(rows.iter().map(|r| r.get(0)).collect())
    });
    r.await.unwrap()
}
async fn db_completed(db: &Database, count: usize) {
    let done = async || {
        let s = db_turns(db).await;
        (s.len() == count && s.iter().all(|v| v == "complete")).then_some(())
    };
    until("turns did not complete", 60, done).await;
}
async fn api_talk_stream(api: &str, msg: &str) -> reqwest::Response {
    let u = format!("{api}/agents/alpha/talk");
    let b = client().post(u).header("x-lina-token", TOKEN);
    let r = b
        .json(&json!({"parts": [{"type": "text", "text": msg}]}))
        .send()
        .await
        .unwrap();
    assert!(r.status() == 200 && r.headers()["content-type"] == "text/event-stream");
    r
}
async fn api_item_talk(api: &str, item: &str, msg: &str) -> reqwest::Response {
    let u = format!("{api}/goals/items/{item}/talk");
    let b = client().post(u).header("x-lina-token", TOKEN);
    let r = b
        .json(&json!({"parts": [{"type": "text", "text": msg}]}))
        .send()
        .await
        .unwrap();
    assert!(r.status() == 200, "{}", r.status());
    r
}
async fn api_card(api: &str) -> Value {
    let u = format!("{api}/goals/items?on_person=true");
    let items = req_json(Method::GET, &u, None, None).await.1["items"]
        .as_array()
        .unwrap()
        .clone();
    assert_eq!(items.len(), 1, "{items:?}");
    items.into_iter().next().unwrap()
}
async fn api_answer(api: &str, card: &Value, body: Value) -> u16 {
    let u = format!("{api}/goals/items/{}/answer", card["id"].as_str().unwrap());
    req_json(Method::POST, &u, None, Some(&body)).await.0
}

#[allow(dead_code)]
struct Env {
    db: Database,
    m: Magpie,
    core: Core,
}
impl Env {
    fn alpha(name: &str, replies: Vec<Reply>, extra: &[&str]) -> Self {
        let db = support::database(name);
        db.lina_core(&["agent", "set", "alpha", "--model", "test-model"]);
        let m = Magpie::start(replies);
        let core = Core::start_with_args(&db, &m, extra);
        Self { db, m, core }
    }
    fn owner(name: &str, agents: &[&str], replies: Vec<Reply>, picky: bool) -> Self {
        let db = support::database(name);
        if picky {
            let a = "--model picky --reasoning-effort high --display-name Alpha --persona Calm.";
            let sp = "Keeps the calendar.";
            let mut args: Vec<_> = ["agent", "set", "alpha", "--specialty", sp].into();
            args.extend(a.split_whitespace());
            db.lina_core(&args);
        } else {
            for a in agents {
                db.lina_core(&["agent", "set", a, "--model", "test-model"]);
            }
        }
        let m = Magpie::start(replies);
        if picky {
            m.models_with_levels(MODELS);
        }
        let dir =
            Path::new(env!("CARGO_TARGET_TMPDIR")).join(format!("{name}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let args = owner_args(&dir);
        let refs: Vec<&str> = args.iter().map(String::as_str).collect();
        let core = Core::start_with_args(&db, &m, &refs);
        Self { db, m, core }
    }
    fn api(&self) -> &str {
        self.core.agents.strip_suffix("/agents").unwrap()
    }
    fn ws_url(&self, q: &str) -> String {
        format!("ws{}/events{q}", self.api().strip_prefix("http").unwrap())
    }
    fn ev_url(&self, q: &str) -> String {
        format!("{}/events{q}", self.api())
    }
    async fn ws(&self, since: Option<&str>) -> Socket {
        let q = since.map_or(String::new(), |s| format!("?since={s}"));
        handshake(self.ws_url(&q), Some(TOKEN)).await.unwrap()
    }
    async fn call(&self, m: Method, p: &str, a: Option<&str>, b: Option<&Value>) -> (u16, Value) {
        req_json(m, &format!("{}{p}", self.api()), a, b).await
    }
    async fn ocall(&self, m: Method, p: &str, b: Option<&Value>) -> (u16, Value) {
        self.call(m, p, Some(OWNER_ADDRESS), b).await
    }
    async fn get(&self, path: &str) -> Value {
        let (st, v) = self.call(Method::GET, path, None, None).await;
        assert_eq!(st, 200);
        v
    }
    async fn talk_raw(&self, msg: &str) -> String {
        let u = format!("{}/agents/alpha/talk", self.api());
        let b = client().post(u).header("x-lina-token", TOKEN);
        let r = b
            .json(&json!({"parts": [{"type": "text", "text": msg}]}))
            .send()
            .await
            .unwrap();
        assert_eq!(r.status(), 200);
        r.text().await.unwrap()
    }
    async fn talk_stream(&self, msg: &str) -> reqwest::Response {
        api_talk_stream(self.api(), msg).await
    }
    async fn post(&self, msg: &str) -> Vec<(String, Value)> {
        read_frames(&mut self.talk_stream(msg).await, &mut String::new(), None).await
    }
    async fn card(&self) -> Value {
        api_card(self.api()).await
    }
    async fn answer(&self, card: &Value, body: Value) -> u16 {
        api_answer(self.api(), card, body).await
    }
    async fn completed(&self, count: usize) {
        db_completed(&self.db, count).await;
    }
    async fn item(&self, card: &Value) -> Value {
        let id = card["id"].as_str().unwrap();
        self.get(&format!("/goals/items/{id}")).await
    }
    async fn autos(&self, a: &str) -> Vec<Value> {
        let v = self.get(&format!("/agents/{a}/automations")).await;
        v["automations"].as_array().unwrap().clone()
    }
    async fn opost(&self, p: &str) -> (u16, Value) {
        self.ocall(Method::POST, p, None).await
    }
    async fn patch(&self, v: Value) -> (u16, Value) {
        self.ocall(Method::PATCH, "/agents/alpha", Some(&v)).await
    }
    async fn alpha_shown(&self) -> Value {
        let b = self.ocall(Method::GET, "/agents", None).await.1;
        let a = b["agents"].as_array().unwrap();
        a.iter().find(|a| a["id"] == "alpha").unwrap().clone()
    }
}

#[tokio::test]
async fn a_patch_of_any_subset_and_owner_gate_work_without_adding_agents() {
    let e = Env::owner("agent_settings_subset", &[], Vec::new(), true);
    let init = json!({"id": "alpha", "name": "Alpha", "specialty": "Keeps the calendar.",
        "model": "picky", "reasoning_effort": "high", "color": null});
    assert!(e.alpha_shown().await == init);

    let (st, body) = e.patch(json!({"color": "#1a2B3c"})).await;
    assert!(st == 200 && body["color"] == "#1a2B3c" && body["name"] == "Alpha");
    assert!(body["model"] == "picky" && e.alpha_shown().await == body);

    let upd = json!({"display_name": "Al", "specialty": "Reads the mail.", "timezone": "Asia/Seoul",
        "model": "other", "reasoning_effort": "low"});
    let (st, body) = e.patch(upd).await;
    let want = json!({"id": "alpha", "name": "Al", "specialty": "Reads the mail.",
        "model": "other", "reasoning_effort": "low", "color": "#1a2B3c"});
    assert!(st == 200 && body == want && e.alpha_shown().await == body);

    let (st, same) = e.patch(json!({})).await;
    assert!(st == 200 && same == body);

    let spec = json!({"specialty": "Changed."});
    let (p, a) = ("/agents/alpha", Some(OTHER_ADDRESS));
    let (st, _) = e.call(Method::PATCH, p, a, Some(&spec)).await;
    assert!(st == 403 && e.alpha_shown().await == body);

    let (st, ans) = e.ocall(Method::PATCH, "/agents/nobody", Some(&spec)).await;
    assert!(st == 404 && ans["error"]["code"] == "unknown_agent");
    let agents = e.ocall(Method::GET, "/agents", None).await.1;
    assert!(agents["agents"].as_array().unwrap().len() == 1);
}

#[tokio::test]
async fn a_bad_value_is_refused_naming_its_field_and_nothing_is_written() {
    let e = Env::owner("agent_settings_refused", &[], Vec::new(), true);
    let refused = |ans: (u16, Value), f: &str| {
        assert_eq!(ans.0, 400, "{}", ans.1);
        assert_eq!(ans.1["error"]["code"], "invalid_agent");
        assert!(ans.1["error"]["message"].as_str().unwrap().contains(f));
    };
    let before = e.alpha_shown().await;
    let eff = e.patch(json!({"reasoning_effort": "max"})).await;
    let msg = eff.1["error"]["message"].as_str().unwrap().to_owned();
    assert!(msg.contains("low, high, xhigh"));
    refused(eff, "reasoning_effort");

    for (k, v) in [
        ("model", json!("missing")),
        ("reasoning_effort", json!("bogus")),
        ("timezone", json!("Mars/Base")),
        ("display_name", json!("")),
        ("specialty", json!(3)),
        ("color", json!(null)),
    ] {
        refused(e.patch(json!({k: v})).await, k);
    }
    let mix = json!({"specialty": "Changed.", "timezone": "Mars/Base"});
    refused(e.patch(mix).await, "timezone");
    for c in ["red", "#12345", "#1234567", "1a2b3c", "#12345g", ""] {
        refused(e.patch(json!({"color": c})).await, "color");
    }
    for k in ["persona", "workdir", "role", "context_window", "id"] {
        refused(e.patch(json!({"specialty": "Changed.", k: "x"})).await, k);
    }
    assert!(e.alpha_shown().await == before);
}

#[tokio::test]
async fn the_next_turn_runs_on_written_settings_and_emits_one_agents_event() {
    let e = Env::owner("agent_settings_turn", &[], vec![says("Done.")], true);
    let mut first = e.ws(None).await;
    let mut second = e.ws(None).await;
    let (e1, e2) = (next_ws(&mut first).await, next_ws(&mut second).await);
    assert!(e1["events"] == json!([]) && e2["events"] == json!([]));

    let upd = json!({"model": "other", "reasoning_effort": "medium"});
    assert!(e.patch(upd).await.0 == 200);
    for socket in [&mut first, &mut second] {
        assert_change(&next_change(socket).await, "agents", "agents", "alpha");
    }
    let bad = e.patch(json!({"color": "nope"})).await;
    assert!(bad.0 == 400 && bad.1["error"]["code"] == "invalid_agent");
    assert!(
        e.patch(json!({})).await.0 == 200 && e.patch(json!({"color": "#00ff00"})).await.0 == 200
    );
    let ev = next_change(&mut first).await;
    assert!(ev["events"].as_array().unwrap().len() == 1);

    e.talk_raw("Hello.").await;
    let reqs = e.m.requests();
    assert!(reqs.len() == 1 && reqs[0].body["model"] == "other");
    let sys = reqs[0].body["messages"][0]["content"].as_str().unwrap();
    assert!(reqs[0].body["reasoning_effort"] == "medium" && sys.contains("Calm."));
}

fn instant(text: &str) -> DateTime<Utc> {
    DateTime::parse_from_rfc3339(text).unwrap().to_utc()
}
async fn scalar<T: for<'a> FromSql<'a> + Send + 'static>(store: &Store, sql: &str) -> T {
    store
        .shared(async |tx| Ok(tx.query_one(sql, &[]).await?.get(0)))
        .await
        .unwrap()
}
async fn auto_changes(store: &Store, cursor: i64) -> (Vec<Uuid>, i64) {
    let evs = store.events_after(cursor).await.unwrap();
    let next = evs.last().map_or(cursor, |e| e.seq);
    let ids = evs
        .iter()
        .filter(|e| e.source == "goals" && e.kind == "routine");
    (ids.map(|e| e.id.parse().unwrap()).collect(), next)
}
async fn set_routine(store: &Store, agent: &str, name: &str, at: &str) -> RoutineId {
    let ch = RoutineChange {
        cron: Some("0 0 1 1 *"),
        zone: Some("UTC"),
        prompt: Some(PROMPT),
        on: None,
    };
    cron::set(store, &AgentId::new(agent), name, ch, instant(at))
        .await
        .unwrap()
        .unwrap()
}

#[tokio::test]
async fn pause_resume_and_the_list_of_an_agents_routines() {
    let e = Env::owner("automations_list", &["alpha", "beta"], Vec::new(), false);
    let store = Store::connect(&e.db.app_dsn(), 2).await.unwrap();
    let yearly = set_routine(&store, "alpha", "yearly", "2030-06-01T00:00:00Z").await;
    set_routine(&store, "beta", "other", "2030-06-01T00:00:00Z").await;
    assert_eq!(tick(&store, instant("2031-01-01T00:00:00Z")).await.len(), 2);
    let yid = yearly.0;
    let fsql = format!("SELECT turn_id FROM public.fires WHERE routine_id = '{yid}'");
    let fired: Uuid = scalar(&store, &fsql).await;

    let listed = e.autos("alpha").await;
    let line = &listed[0];
    assert!(listed.len() == 1 && line["id"] == yearly.0.to_string() && line["kind"] == "routine");
    assert!(line["name"] == "yearly" && line["when"] == "0 0 1 1 * UTC" && line["state"] == "on");
    let ts = |s: &str| instant(s).timestamp();
    assert_eq!(line["next_run"], ts("2032-01-01T00:00:00Z"));
    let fires = line["fires"].as_array().unwrap();
    assert!(fires.len() == 1 && fires[0]["slot"] == ts("2031-01-01T00:00:00Z"));
    assert!(fires[0]["missed"] == 0 && fires[0]["turn"] == fired.to_string());
    assert!(fires[0]["at"].as_i64().unwrap() > 0 && e.autos("beta").await[0]["name"] == "other");
    let u = "/agents/nobody/automations";
    let (st, body) = e.call(Method::GET, u, None, None).await;
    assert!(st == 404 && body["error"]["code"] == "unknown_agent");

    let act = async |v: &str, a: &str, id: Uuid| {
        e.opost(&format!("/agents/{a}/automations/{id}/{v}")).await
    };
    let cursor = store.last_event().await.unwrap();
    let (st, paused) = act("pause", "alpha", yearly.0).await;
    assert!(st == 200 && paused["state"] == "off" && paused["next_run"].is_null());
    assert!(act("pause", "alpha", yearly.0).await.1 == paused);
    assert!(auto_changes(&store, cursor).await.0 == [yearly.0]);
    assert_eq!(tick(&store, instant("2100-01-01T00:00:00Z")).await.len(), 1);
    let csql = format!("SELECT count(*) FROM public.fires WHERE routine_id = '{yid}'");
    assert_eq!(scalar::<i64>(&store, &csql).await, 1);

    let cursor = store.last_event().await.unwrap();
    let before = DateTime::<Utc>::from(SystemTime::now()).timestamp();
    let (st, resumed) = act("resume", "alpha", yearly.0).await;
    assert!(st == 200 && resumed["state"] == "on");
    assert!(resumed["next_run"].as_i64().unwrap() > before && resumed["fires"] == line["fires"]);
    assert!(act("resume", "alpha", yearly.0).await.1 == resumed);
    assert_eq!(auto_changes(&store, cursor).await.0, [yearly.0]);

    let q = "SELECT routine_id FROM public.routines WHERE job = 'keep'";
    let job: Uuid = scalar(&store, q).await;
    for p in [
        format!("/agents/beta/automations/{}/pause", yearly.0),
        format!("/agents/alpha/automations/{job}/pause"),
        "/agents/alpha/automations/not-a-uuid/pause".into(),
    ] {
        let (st, body) = e.opost(&p).await;
        assert!(st == 404 && body["error"]["code"] == "unknown_automation");
    }
}

#[tokio::test]
async fn run_now_queues_one_turn_and_remove_keeps_the_fires() {
    let rep = vec![says("Nothing changed.")];
    let e = Env::owner("automations_run", &["alpha", "beta"], rep, false);
    let store = Store::connect(&e.db.app_dsn(), 2).await.unwrap();
    let yearly = set_routine(&store, "alpha", "yearly", "2030-06-01T00:00:00Z").await;
    let next_run = e.autos("alpha").await[0]["next_run"].clone();

    let yid = yearly.0;
    let p = format!("/agents/alpha/automations/{yid}");
    let cursor = store.last_event().await.unwrap();
    let (st, line) = e.opost(&format!("{p}/run")).await;
    assert!(st == 200);
    let fires = line["fires"].as_array().unwrap();
    let [fire] = &fires[..] else { panic!() };
    assert!(fire["missed"] == 0 && line["next_run"] == next_run);
    let turn: Uuid = fire["turn"].as_str().unwrap().parse().unwrap();
    let (events, cursor) = auto_changes(&store, cursor).await;
    assert!(events == [yearly.0]);

    let sql = "SELECT m.content, t.state FROM talk.turns t
        JOIN public.routines r ON r.conversation_id = t.conversation_id
        JOIN talk.messages m ON m.turn_id = t.turn_id AND m.role = 'user'
        WHERE t.turn_id = $1 AND r.routine_id = $2";
    let ag = AgentId::new("alpha");
    let check = async || {
        let f = store.scoped(&ag, async |tx| {
            let r = tx.query_opt(sql, &[&turn, &yearly.0]).await?;
            Ok(r.map(|r| (r.get(0), r.get(1))))
        });
        f.await.unwrap()
    };
    let (opener, state): (String, String) = until("turn never queued", 30, check).await;
    assert!(opener.starts_with("[LINA routine] ") && opener.ends_with(PROMPT));
    assert!(["queued", "running", "complete"].contains(&state.as_str()));

    let (st, _) = e.call(Method::DELETE, &p, Some(OWNER_ADDRESS), None).await;
    assert!(st == 204 && auto_changes(&store, cursor).await.0 == [yearly.0]);
    assert!(e.autos("alpha").await.is_empty());
    let csql = format!("SELECT count(*) FROM public.fires WHERE routine_id = '{yid}'");
    assert!(scalar::<i64>(&store, &csql).await == 1);
    let (st, body) = e.call(Method::DELETE, &p, Some(OWNER_ADDRESS), None).await;
    assert!(st == 404 && body["error"]["code"] == "unknown_automation");
    for verb in ["pause", "resume", "run"] {
        assert!(e.opost(&format!("{p}/{verb}")).await.0 == 404);
    }

    let again = set_routine(&store, "alpha", "yearly", "2030-06-01T00:00:00Z").await;
    let listed = e.autos("alpha").await;
    assert!(again != yearly && listed.len() == 1);
    assert!(listed[0]["id"] == again.0.to_string() && listed[0]["fires"] == json!([]));
    assert!(scalar::<i64>(&store, &csql).await == 1);
}

fn assert_refused(hs: Result<Socket, WsError>) {
    match hs {
        Err(WsError::Http(r)) => assert!(r.status() == 401),
        Err(e) => panic!("{e}"),
        Ok(_) => panic!("opened"),
    }
}
async fn issue(e: &Env) -> (String, u64) {
    let (st, v) = e.call(Method::POST, "/events/ticket", None, None).await;
    assert!(st == 200);
    (
        v["ticket"].as_str().unwrap().into(),
        v["expires_in"].as_u64().unwrap(),
    )
}

#[tokio::test]
async fn every_path_needs_the_token() {
    let e = Env::alpha("events_token", Vec::new(), &[]);
    let talk = format!("{}/alpha/talk", e.core.agents);
    for token in [None, Some("wrong-token")] {
        for (m, u, b) in [
            (
                Method::POST,
                talk.as_str(),
                Some(json!({"parts": [{"type": "text", "text": "Hi."}]})),
            ),
            (Method::GET, talk.as_str(), None),
            (Method::GET, &e.ev_url(""), None),
            (Method::POST, &e.ev_url("/ticket"), None),
        ] {
            let (st, raw) = req_raw(m, u, token, None, b.as_ref()).await;
            let v: Value = serde_json::from_str(&raw).unwrap();
            assert!(st == 401 && v["error"]["code"] == "unauthorized");
        }
        assert_refused(handshake(e.ws_url(""), token).await);
    }
    assert_refused(handshake(e.ws_url("?token=wrong-token"), None).await);
    let in_q = format!("{talk}?token={TOKEN}");
    for (m, b) in [
        (
            Method::POST,
            Some(json!({"parts": [{"type": "text", "text": "Hi."}]})),
        ),
        (Method::GET, None),
    ] {
        assert!(req_raw(m, &in_q, None, None, b.as_ref()).await.0 == 401);
    }
    let mut by_header = e.ws(None).await;
    assert!(next_ws(&mut by_header).await["events"] == json!([]));
    assert_refused(handshake(e.ws_url(&format!("?token={TOKEN}")), None).await);
}

#[tokio::test]
async fn ticket_handshake_single_use_and_expiry() {
    let ws_t = async |e: &Env, t: &str| handshake(e.ws_url(&format!("?ticket={t}")), None).await;
    let e = Env::alpha("events_ticket", Vec::new(), &[]);
    let (ticket, expires_in) = issue(&e).await;
    assert!(expires_in == 30);
    let mut s = ws_t(&e, &ticket).await.unwrap();
    assert!(next_ws(&mut s).await["events"] == json!([]));
    assert_refused(ws_t(&e, &ticket).await);
    assert_refused(handshake(e.ws_url(""), None).await);
    assert_refused(handshake(e.ws_url(&format!("?token={TOKEN}")), None).await);

    let e2 = Env::alpha("events_ticket_life", Vec::new(), &["--ticket-life", "1"]);
    let (fresh, expires_in) = issue(&e2).await;
    assert!(expires_in == 1);
    let mut s2 = ws_t(&e2, &fresh).await.unwrap();
    assert!(next_ws(&mut s2).await["events"] == json!([]));
    let (stale, _) = issue(&e2).await;
    tokio::time::sleep(Duration::from_secs(2)).await;
    assert_refused(ws_t(&e2, &stale).await);
}

#[tokio::test]
async fn a_socket_gets_each_ended_turn_and_a_reconnect_gets_what_it_missed() {
    let err = Reply::Status(400, json!({"error": {"message": "refused"}}).to_string());
    let e = Env::alpha("events_changes", vec![says("Done."), err], &[]);
    let mut socket = e.ws(None).await;
    let tail = next_ws(&mut socket).await;
    assert!(tail["events"] == json!([]));

    let done_raw = e.talk_raw("Finish this.").await;
    assert!(done_raw.contains("event: run.completed"));
    let completed = next_change(&mut socket).await;
    assert_change(&completed, "talk", "message", "alpha");
    assert!(e.talk_raw("Fail this.").await.contains("event: error"));
    let failed = next_change(&mut socket).await;
    assert_change(&failed, "talk", "message", "alpha");

    let mut missed = e.ws(tail["cursor"].as_str()).await;
    let replayed = next_ws(&mut missed).await;
    let both = json!([completed["events"][0], failed["events"][0]]);
    assert!(replayed["events"] == both && replayed["cursor"] == failed["cursor"]);

    let mut caught_up = e.ws(failed["cursor"].as_str()).await;
    assert!(next_ws(&mut caught_up).await == json!({"cursor": failed["cursor"], "events": []}));
}

#[tokio::test]
async fn an_unreadable_cursor_gets_one_resync_and_the_stream_goes_on() {
    let rep = (0..3).map(|_| says("Done.")).collect();
    let e = Env::alpha("events_resync", rep, &[]);
    for (round, since) in ["abc", "99", PYTHON_CURSOR].into_iter().enumerate() {
        let before = round + 1;
        let mut socket = e.ws(Some(since)).await;
        let want = json!({"cursor": before.to_string(), "resync": true});
        assert!(next_ws(&mut socket).await == want);
        e.talk_raw("Finish this.").await;
        let batch = next_change(&mut socket).await;
        assert_change(&batch, "talk", "message", "alpha");
        assert!(batch["cursor"] == json!((before + 1).to_string()));
    }
}

#[tokio::test]
async fn a_cursor_more_than_500_events_behind_gets_a_resync_not_the_backlog() {
    let e = Env::alpha("events_backlog", Vec::new(), &[]);
    let store = Store::connect(&e.db.app_dsn(), 1).await.unwrap();
    let add = "INSERT INTO public.events (source, kind, id) SELECT 'talk', 'message', 'alpha' FROM generate_series(1, 501)";
    let alpha = AgentId::new("alpha");
    let r = store.scoped(&alpha, async |tx| {
        tx.execute(add, &[]).await.map_err(Into::into)
    });
    r.await.unwrap();
    let last: i64 = scalar(&store, "SELECT max(seq) FROM public.events").await;

    let mut behind = e.ws(Some(&(last - 501).to_string())).await;
    assert!(next_ws(&mut behind).await == json!({"cursor": last.to_string(), "resync": true}));
    let mut within = e.ws(Some(&(last - 500).to_string())).await;
    let batch = next_ws(&mut within).await;
    assert!(
        batch["cursor"] == json!(last.to_string())
            && batch["events"].as_array().unwrap().len() == 500
    );
}

#[tokio::test]
async fn a_report_is_one_reports_event_among_its_turns_talk_events() {
    let plan = json!({
        "title": "Plan for the calendar move", "summary": "Three steps move the calendar to the new server.",
        "body": "# Plan\n\n1. Copy.\n2. Check.\n3. Switch.", "line": "Read the plan and tell me yes or no.",
    });
    let rep = vec![calls("call_report", "report", plan), says("Done.")];
    let e = Env::alpha("events_report", rep, &[]);
    let mut socket = e.ws(None).await;
    let tail = next_ws(&mut socket).await;
    assert!(tail["events"] == json!([]));

    let body = e.talk_raw("Write the plan.").await;
    let report = body
        .lines()
        .filter_map(|l| l.strip_prefix("data: "))
        .map(|d| serde_json::from_str::<Value>(d).unwrap())
        .find_map(|d| d["message"]["ref"]["id"].as_str().map(str::to_owned))
        .unwrap();

    let mut evs: Vec<Value> = Vec::new();
    while evs.iter().filter(|e| e["source"] == "talk").count() < 2 {
        let batch = next_change(&mut socket).await;
        evs.extend(batch["events"].as_array().unwrap().iter().cloned());
    }
    let chg: Vec<Value> = evs
        .iter()
        .map(|e| json!([e["source"], e["kind"], e["id"]]))
        .collect();
    let t_ev = json!(["talk", "message", "alpha"]);
    let exp = [json!(["reports", "created", report]), t_ev.clone(), t_ev];
    assert!(chg == exp);
    let mut missed = e.ws(tail["cursor"].as_str()).await;
    assert!(next_ws(&mut missed).await["events"] == json!(evs));
}

fn runs(home: &Path) -> usize {
    let Some(d) = fs::read_dir(home.join("scratch"))
        .ok()
        .and_then(|mut d| d.next())
    else {
        return 0;
    };
    let log = fs::read_to_string(d.unwrap().path().join("log")).unwrap_or_default();
    log.lines().filter(|x| *x == "run").count()
}
fn now() -> f64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_secs_f64()
}
fn answered_words(what: &str, said: &str) -> String {
    format!(
        "My answer to \"{what}\": {said}\n\nThe to-do is done. Say nothing about the to-do itself; act on the answer."
    )
}
fn last<'a>(req: &'a Request, role: &str) -> &'a Value {
    let ms = req.body["messages"].as_array().unwrap();
    ms.iter().rfind(|m| m["role"] == role).unwrap()
}
fn result(req: &Request) -> (String, String) {
    let r = last(req, "tool");
    (r["tool_call_id"].as_str().unwrap().into(), text_of(r))
}
fn assert_carded(req: &Request, call: &str) {
    let (answered, text) = result(req);
    assert!(answered == call && text.contains(CARD));
}

#[tokio::test]
async fn approval_gate_approves_or_rejects_and_rechecks_next_call() {
    let cmd = asking();
    let other = format!("{cmd}; echo other");
    for approve in [true, false] {
        let (db_name, prompt, opt) = if approve {
            ("questions_approve", "Send the report.", "approve")
        } else {
            ("questions_reject", "Clean up.", "reject")
        };
        let mut rep = vec![bash("call_run", &cmd), says("I asked.")];
        if approve {
            rep.push(bash("call_other", &other));
        }
        rep.push(bash("call_again", &cmd));
        rep.push(says(if approve { "Sent." } else { "I left them." }));
        let e = Env::alpha(db_name, rep, &[]);

        let asked = e.post(prompt).await;
        let waiting = e.card().await;
        if approve {
            assert!(events(&asked) == asked_once());
            assert!(waiting["state"] == "waiting" && waiting["agent"] == "alpha");
            assert!(waiting["title"] == WHY && runs(&e.core.home) == 0);
            assert_eq!(waiting["todo"]["options"], json!(["approve", "reject"]));
            assert_carded(&e.m.requests()[1], "call_run");
        } else {
            let id = waiting["id"].as_str().unwrap();
            let u1 = format!("{}/goals/items?on_person=true", e.api());
            let u2 = format!("{}/goals/items/{id}/answer", e.api());
            let body = json!({"option": "approve"});
            assert!(req_raw(Method::GET, &u1, None, None, None).await.0 == 401);
            assert!(req_raw(Method::POST, &u2, None, None, Some(&body)).await.0 == 401);
            assert!(e.card().await == waiting);
        }

        assert!(e.answer(&waiting, json!({"option": opt})).await == 200);
        if !approve {
            assert!(e.answer(&waiting, json!({"option": "approve"})).await == 409);
        }
        e.completed(2).await;
        let sent = e.m.requests();
        assert!(sent.len() == if approve { 5 } else { 4 });
        assert!(text_of(last(&sent[2], "user")).ends_with(&answered_words(WHY, opt)));
        assert!(runs(&e.core.home) == usize::from(approve));
        if approve {
            assert_carded(&sent[3], "call_other");
            assert!(result(&sent[4]).0 == "call_again");
            let done = e.item(&waiting).await;
            assert!(done["state"] == "done" && done["todo"]["answer"] == "approve");
            assert!(done["todo"]["answered_by"] == "person");
            assert!(e.card().await["id"] != waiting["id"]);
        } else {
            assert_carded(&sent[3], "call_again");
        }
    }
}

#[tokio::test]
async fn a_call_that_becomes_a_card_or_is_blocked_does_not_show_as_a_tool() {
    let calls = Reply::Calls(vec![
        (
            "call_card".into(),
            "bash".into(),
            json!({"command": asking()}),
        ),
        (
            "call_blocked".into(),
            "bash".into(),
            json!({"command": "cat $LINA_HOME/kept/objects/ab/cd"}),
        ),
    ]);
    let e = Env::alpha("questions_not_started", vec![calls, says("I asked.")], &[]);

    let stream = e.post("Send the report.").await;
    assert!(events(&stream) == asked_once());
    let waiting = e.card().await;
    assert!(waiting["title"] == WHY && runs(&e.core.home) == 0);

    e.completed(1).await;
    let sent = e.m.requests();
    let results: Vec<_> = sent[1].body["messages"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|m| m["role"] == "tool")
        .collect();
    let said = |id: &str| {
        results
            .iter()
            .find(|m| m["tool_call_id"] == id)
            .map(|m| text_of(m))
            .unwrap()
    };
    assert!(said("call_card").contains(CARD) && said("call_blocked").contains("LINA_HOME/kept"));
}

fn entries(history: &Value) -> Vec<Value> {
    let mut out = Vec::new();
    for e in history["messages"].as_array().unwrap() {
        let mut e = e.clone();
        assert!(e["timestamp"].is_f64());
        let fields = e.as_object_mut().unwrap();
        fields.remove("timestamp");
        fields.remove("id");
        if e["role"] == "user" {
            e["content"] = json!(e["content"].as_str().unwrap().split_once("\n\n").unwrap().1);
        }
        out.push(e);
    }
    out
}

#[tokio::test]
async fn clarify_answers_reach_model_and_return_in_history() {
    let txt = "Whichever day the room is free.";
    for (suf, ch, opt, said, hist, reply) in [
        (
            "clarify_choices",
            true,
            Some("Friday"),
            "Friday",
            false,
            false,
        ),
        ("clarify_free", false, None, "The slides.", false, false),
        (
            "history_option",
            true,
            Some("Friday"),
            "Friday",
            true,
            false,
        ),
        ("history_typed", true, None, "Friday", true, false),
        ("history_reply", true, None, txt, true, true),
    ] {
        run_clarify(&format!("questions_{suf}"), ch, opt, said, hist, reply).await;
    }
}
async fn run_clarify(name: &str, ch: bool, opt: Option<&str>, said: &str, hist: bool, reply: bool) {
    let day =
        json!({"question": "Which day?", "choices": ["Monday", "Friday"], "recommend": "Monday"});
    let free = json!({"question": "Anything to bring?", "recommend": "Nothing."});
    let (args, opts) = if ch {
        (day, json!(["Monday", "Friday"]))
    } else {
        (free, json!([]))
    };
    let q = args["question"].as_str().unwrap().to_owned();
    let (s1, s2) = (says("I asked."), says("Booked."));
    let rep = vec![calls("call_clarify", "clarify", args), s1, s2];
    let e = Env::alpha(name, rep, &[]);

    let asked = e.post("Book the room.").await;
    assert!(!events(&asked).contains(&"clarify.request"));
    if hist {
        e.completed(1).await;
    }
    let waiting = e.card().await;
    assert!(waiting["title"] == q && waiting["state"] == "waiting");
    let got_opts = waiting["todo"].get("options").cloned().unwrap_or(json!([]));
    assert!(got_opts == opts);
    let (call, text) = result(&e.m.requests()[1]);
    let ans_v: Value = serde_json::from_str(&text).unwrap();
    assert!(call == "call_clarify" && ans_v["asked"].is_string());

    let user = json!({"role": "user", "content": "Book the room.", "text": "Book the room.", "parts": [], "state": "complete"});
    let q_row = |state: &str, ans: Value, by: Value| {
        let q = json!({"options": ["Monday", "Friday"], "recommend": "Monday", "state": state, "answer": ans, "answered_by": by, "answered_at": null});
        json!({"role": "clarify", "content": "Which day?", "question": q})
    };
    let card_rows = [
        json!({"role": "assistant", "content": "", "ref": {"kind": "item", "id": waiting["id"]}}),
        json!({"role": "assistant", "content": "I asked."}),
    ];
    if hist {
        let shown = entries(&e.get("/agents/alpha/talk").await);
        assert!(shown.len() == 4 && shown[0] == user && shown[2..] == card_rows);
        assert!(shown[1] == q_row("unanswered", json!(null), json!(null)));
    }

    let before = now();
    if reply {
        let id = waiting["id"].as_str().unwrap();
        let mut r = api_item_talk(e.api(), id, said).await;
        read_frames(&mut r, &mut String::new(), None).await;
    } else if opt.is_none() && hist {
        e.post(said).await;
    } else {
        let b = opt.map_or_else(|| json!({"text": said}), |o| json!({"option": o}));
        assert!(e.answer(&waiting, b).await == 200);
    }
    e.completed(2).await;
    let after = now();

    if hist {
        let aw = answered_words(&q, said);
        let heard = opt.map_or(said, |_| &aw);
        let done = e.item(&waiting).await;
        assert!(done["state"] == "done" && done["todo"]["answer"] == said);
        assert!(done["todo"]["answered_by"] == "person");
        let answered = done["since"].as_f64().unwrap();
        assert!(before.floor() <= answered && answered <= after);
        let mut shown = entries(&e.get("/agents/alpha/talk").await);
        let at = shown[1]["question"]["answered_at"].take();
        assert!(shown.len() == 6 && at.as_f64().map(f64::floor) == Some(answered));
        assert!(shown[0] == user && shown[2..4] == card_rows);
        assert!(shown[1] == q_row("answered", json!(said), json!("person")));
        assert!(shown[4]["role"] == "user" && shown[4]["content"] == heard);
        assert!(shown[5] == json!({"role": "assistant", "content": "Booked."}));
    } else {
        let sent = e.m.requests();
        let last_u = text_of(last(&sent[2], "user"));
        assert!(sent.len() == 3 && last_u.ends_with(&answered_words(&q, said)));
        assert!(e.get("/goals/items?on_person=true").await["items"] == json!([]));
    }
}

#[tokio::test]
async fn an_approvals_card_stays_open_while_ten_minutes_of_timers_fire() {
    let db = support::database("questions_card_stays");
    db.lina_core(&["agent", "set", "alpha", "--model", "test-model"]);
    let cmd = asking();
    let (s1, s2) = (says("I asked."), says("Sent."));
    let rep = vec![bash("call_run", &cmd), s1, bash("call_again", &cmd), s2];
    let magpie = Magpie::start(rep);
    let store = Store::connect(&db.app_dsn(), 8).await.unwrap();
    let model = lina_core::model::Magpie::new(&magpie.base_url(), KEY).unwrap();
    let home = Path::new(env!("CARGO_TARGET_TMPDIR")).join("questions_card_stays");
    let _ = fs::remove_dir_all(&home);
    fs::create_dir_all(&home).unwrap();
    let scratch = home.clone();
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let api = format!("http://{}/api/lina", listener.local_addr().unwrap());
    let dsn = db.owner_dsn().parse().unwrap();
    let owner_store = OwnerStore::connect(dsn, 2).await.unwrap();
    let owner = lina_core::serve::Owner::local();
    let core = lina_core::serve::Core {
        app: None,
        cors: None,
        engine: server::engine(),
        forge: None,
        forge_sync: None,
        goal_driver: false,
        hold: Duration::from_secs(1800),
        large_files: lina_core::large_files::LargeFiles::built_in(home.join("large-files")),
        home,
        lease: Duration::from_secs(90),
        model,
        owner,
        owner_store,
        secrets: None,
        spool: None,
        store,
        ticket_life: Duration::from_secs(30),
        tool_limit: Duration::from_secs(60),
        token: TOKEN.into(),
    };
    tokio::spawn(lina_core::serve::serve(listener, core));

    let mut s = api_talk_stream(&api, "Send the report.").await;
    read_frames(&mut s, &mut String::new(), None).await;
    db_completed(&db, 1).await;
    let waiting = api_card(&api).await;

    tokio::time::pause();
    tokio::time::advance(Duration::from_secs(601)).await;
    tokio::time::resume();

    assert!(api_card(&api).await["id"] == waiting["id"]);
    assert!(api_answer(&api, &waiting, json!({"option": "approve"})).await == 200);
    db_completed(&db, 2).await;
    assert!(runs(&scratch) == 1);
    let _ = magpie;
}

#[tokio::test]
async fn a_stop_leaves_the_call_unrun_and_ends_its_card() {
    let cmd = asking();
    let (h, s) = (Reply::Hold(vec!["I asked.".into()]), says("Left as it is."));
    let r = vec![bash("call_run", &cmd), h, bash("call_again", &cmd), s];
    let e = Env::alpha("questions_stop", r, &[]);
    let mut stream = e.talk_stream("Archive it.").await;
    let mut body = String::new();
    read_frames(&mut stream, &mut body, Some("assistant.delta")).await;
    let waiting = e.card().await;

    let stop_u = format!("{}/agents/alpha/talk/stop", e.api());
    let (st, _) = req_raw(Method::POST, &stop_u, Some(TOKEN), None, None).await;
    assert!(st == 204);
    let frames = read_frames(&mut stream, &mut body, None).await;
    let mut ended = asked_once()[..4].to_vec();
    ended.extend(["run.cancelled", "done"]);
    assert!(events(&frames) == ended && db_turns(&e.db).await == ["interrupted"]);

    let store = Store::connect(&e.db.app_dsn(), 1).await.unwrap();
    let sql = "SELECT role, jsonb_array_length(tool_calls), tool_call_id
        FROM talk.messages JOIN talk.turns USING (turn_id) ORDER BY seq, message_id";
    let ag = AgentId::new("alpha");
    let q = store.scoped(&ag, async |tx| {
        let rs = tx.query(sql, &[]).await?;
        Ok(rs.iter().map(|r| (r.get(0), r.get(1), r.get(2))).collect())
    });
    let rows: Vec<(String, Option<i32>, Option<String>)> = q.await.unwrap();
    let want = [
        ("user".into(), None, None),
        ("assistant".into(), Some(1), None),
        ("tool".into(), None, Some("call_run".into())),
        ("assistant".into(), None, None),
    ];
    assert!(rows == want && runs(&e.core.home) == 0);

    e.post("Never mind.").await;
    let sent = e.m.requests();
    assert!(sent.len() == 4);
    let ms = sent[2].body["messages"].as_array().unwrap();
    let cid = |m: &Value| m["tool_calls"][0]["id"] == "call_run";
    let at = ms.iter().position(cid).expect("call_run");
    assert!(ms[at + 1]["role"] == "tool" && ms[at + 1]["tool_call_id"] == "call_run");
    assert!(text_of(&ms[at + 1]).contains(CARD));
    assert_carded(&sent[3], "call_again");
    let done = e.item(&waiting).await;
    assert!(done["state"] == "done" && done["todo"]["answered_by"] == "core");
    assert!(done["todo"]["answer"].is_null());
    let ans = e.answer(&waiting, json!({"option": "approve"})).await;
    assert!(ans == 409 && runs(&e.core.home) == 0);
}

#[tokio::test]
async fn a_secret_in_an_approval_is_masked_on_the_stream_and_in_the_list() {
    let db = support::database("questions_redact");
    db.lina_core(&["agent", "set", "alpha", "--model", "test-model"]);
    let workdir = Path::new(env!("CARGO_TARGET_TMPDIR")).join("questions_redact");
    let _ = fs::remove_dir_all(&workdir);
    fs::create_dir_all(workdir.join(".git")).unwrap();
    let w = workdir.to_str().unwrap();
    db.lina_core(&["agent", "set", "alpha", "--workdir", w]);
    let token = format!("ghp_{}", "a1B2c3".repeat(6));
    let bearer = "s3cr3t-bearer-0123456789";
    let path = format!(".git/Push with {token}, sending Authorization: Bearer {bearer}");
    let args = json!({"path": path, "content": "x"});
    let magpie = Magpie::start(vec![calls("call_write", "write", args), says("I asked.")]);
    let core = Core::start(&db, &magpie);
    let api = core.agents.strip_suffix("/agents").unwrap();
    let mut stream = api_talk_stream(api, "Push it.").await;
    let mut body = String::new();
    read_frames(&mut stream, &mut body, None).await;

    let u = format!("{api}/goals/items?on_person=true");
    let listed = req_raw(Method::GET, &u, Some(TOKEN), None, None).await.1;
    let hu = format!("{api}/agents/alpha/talk");
    let hist = req_json(Method::GET, &hu, None, None).await.1.to_string();
    for secret in [token.as_str(), bearer] {
        assert!(!body.contains(secret) && !listed.contains(secret) && !hist.contains(secret));
    }
    let canon = workdir.canonicalize().unwrap();
    let m = canon.display();
    let masked = format!(
        "write: create {m}/.git/Push with «redacted:ghp_…», sending Authorization: Bearer «redacted-secret»"
    );
    assert!(api_card(api).await["title"] == json!(masked));
}
