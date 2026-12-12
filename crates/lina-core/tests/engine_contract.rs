#[allow(dead_code)]
mod conversations;
mod server;
mod support;

use lina_mock_magpie as magpie;

use std::time::{Duration, Instant};
use std::{fs, path::PathBuf};

use lina_core::store::{AgentId, Store};
use lina_core::wire::frame::{
    Call, CommandEnv, Effort, McpServer, Model, Open, Outcome, Tool, ToolLoadMode, ToolPackage,
    Transport, When,
};
use lina_core::wire::lines::{self, Conversation, Derived};
use lina_core::wire::pump::{Handle, Launch, Report, start};
use lina_core::wire::session::{End, Event};
use lina_core::wire::{before, kept};
use magpie::{Magpie, Reply, Request};
use reqwest::Client as Http;
use rustix::process::{Pid, Signal, kill_process, test_kill_process};
use serde_json::{Value, json};
use support::Database;
use tokio::sync::mpsc::UnboundedReceiver;
use tokio_postgres::{Client, NoTls, types::FromSql};
use uuid::Uuid;

const PROMPT: &str = "Be brief.  \n\tIndented ünï ✓ line   \nNo final newline";
const OLDEST: &str = "plum dumpling";
const SUMMARY: &str = "The person asked the agent to remember a snack, and it agreed.";
const HDR: (&str, &str) = ("x-lina-token", server::TOKEN);

type Sess = (Handle, UnboundedReceiver<Report>);

async fn until(what: &str, mut done: impl AsyncFnMut() -> bool) {
    let deadline = Instant::now() + Duration::from_secs(60);
    while !done().await {
        assert!(Instant::now() < deadline, "{what}");
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}
fn launch(name: &str) -> Launch {
    let dir = PathBuf::from(env!("CARGO_TARGET_TMPDIR")).join(format!("engine-contract-{name}"));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).unwrap();
    let mut l = Launch::new(server::engine(), dir.clone(), dir.join("home"));
    l.args = vec!["lina".into()];
    l
}
fn open(magpie: &Magpie) -> Open {
    let p = json!({"type": "object", "properties": {"query": {"type": "string"}}, "required": ["query"]});
    Open {
        system_prompt: PROMPT.into(),
        tools: vec![Tool {
            name: "search".into(),
            description: "Searches the notes.".into(),
            parameters: p,
            load_mode: ToolLoadMode::Essential,
        }],
        models: vec![Model {
            id: "scripted".into(),
            api: "openai-completions".into(),
            base_url: magpie.base_url(),
            api_key: Some("invented-key".into()),
            context_window: 32_000,
            max_output: 4096,
            reasoning: false,
            images: false,
        }],
        model: "scripted".into(),
        effort: Effort::None,
        session: "conversation-1".into(),
        mcp_servers: Vec::new(),
        tool_limit: 0,
        result_max: lina_core::RESULT_MAX,
        env: CommandEnv::default(),
        ended_lines: 0,
        subagents: lina_core::talk::subagent::LIMITS,
        agents: Vec::new(),
    }
}
fn session(name: &str, magpie: &Magpie) -> (Handle, UnboundedReceiver<Report>, Duration) {
    let l = launch(name);
    let stop = l.stop_time;
    let (h, r) = start(open(magpie), Vec::new(), l).unwrap();
    (h, r, stop)
}
async fn kept_start(s: &Store, ag: &str, id: Uuid, n: &str, m: &Magpie) -> Sess {
    let conv = Conversation {
        agent: AgentId::new(ag),
        id,
    };
    let r = kept::start(s, conv, None, open(m), launch(n)).await;
    r.unwrap()
}
async fn event(reports: &mut UnboundedReceiver<Report>) -> Event {
    match reports.recv().await.expect("the session reports its end") {
        Report::Event(e) => e,
        Report::End(end) => panic!("the session ended: {}", end.name()),
    }
}
async fn next_call(reports: &mut UnboundedReceiver<Report>, evs: &mut Vec<Event>) -> Call {
    loop {
        match event(reports).await {
            Event::ToolCall(c) => return c,
            e => evs.push(e),
        }
    }
}
async fn until_settled(reports: &mut UnboundedReceiver<Report>) -> Vec<Event> {
    let mut evs = Vec::new();
    loop {
        let next = event(reports).await;
        let done = matches!(next, Event::Settled { .. });
        evs.push(next);
        if done {
            return evs;
        }
    }
}
async fn finish(reports: &mut UnboundedReceiver<Report>) -> (Vec<Event>, String) {
    let mut evs = Vec::new();
    while let Some(msg) = reports.recv().await {
        match msg {
            Report::Event(e) => evs.push(e),
            Report::End(end) => return (evs, end.name().to_owned()),
        }
    }
    (evs, String::new())
}
fn settled(outcome: Outcome) -> Event {
    Event::Settled { says: 1, outcome }
}
fn text_of(m: &Value) -> String {
    if let Some(t) = m["content"].as_str() {
        return t.into();
    }
    let a = m["content"].as_array().unwrap();
    a.iter().map(|p| p["text"].as_str().unwrap()).collect()
}
fn pieces(evs: &[Event]) -> String {
    fn f(e: &Event) -> Option<&str> {
        match e {
            Event::Piece { text, .. } => Some(text),
            _ => None,
        }
    }
    evs.iter().filter_map(f).collect()
}
fn usage() -> Value {
    json!({"prompt_tokens": 11, "completion_tokens": 3, "total_tokens": 14})
}
fn stream_ok(t: &str) -> Reply {
    Reply::Stream(vec![t.into()], Some(usage()))
}
fn call_reply(id: &str, tool: &str, args: Value) -> Reply {
    Reply::Calls(vec![(id.into(), tool.into(), args)])
}
fn msgs(r: &Request) -> Vec<Value> {
    r.body["messages"].as_array().unwrap().clone()
}
fn body_text(r: &Request) -> String {
    msgs(r).iter().map(text_of).collect::<Vec<_>>().join("\n")
}
fn tool_results(r: &Request) -> Vec<String> {
    let f = |m: Value| (m["role"] == "tool").then(|| text_of(&m));
    msgs(r).into_iter().filter_map(f).collect()
}
async fn owner_of(db: &Database) -> Client {
    let dsn = db.owner_dsn();
    let (owner, conn) = tokio_postgres::connect(&dsn, NoTls).await.unwrap();
    tokio::spawn(conn);
    owner
}
fn auth(b: reqwest::RequestBuilder) -> reqwest::RequestBuilder {
    b.header(HDR.0, HDR.1)
}
async fn talk_req(http: &Http, agents: &str, body: Value) -> Vec<(String, Value)> {
    let url = format!("{agents}/alpha/talk");
    let r = auth(http.post(url)).json(&body).send().await.unwrap();
    assert_eq!(r.status(), 200);
    let raw = r.text().await.unwrap();
    let mut out = Vec::new();
    for b in raw.split("\n\n") {
        let Some(ev) = b.lines().find_map(|l| l.strip_prefix("event: ")) else {
            continue;
        };
        let d = b.lines().find_map(|l| l.strip_prefix("data: ")).unwrap();
        out.push((ev.into(), serde_json::from_str(d).unwrap()));
    }
    out
}

#[allow(dead_code)]
struct Served {
    db: Database,
    m: Magpie,
    core: server::Core,
    owner: Client,
    http: Http,
}
impl Served {
    async fn start(name: &str, m: Magpie, extra: &[&str]) -> Self {
        let db = support::database(name);
        db.lina_core(&["agent", "set", "alpha", "--model", "test-model"]);
        let core = server::Core::start_with_args(&db, &m, extra);
        let owner = owner_of(&db).await;
        let http = Http::builder()
            .no_proxy()
            .default_headers(support::client_headers("web"))
            .build()
            .unwrap();
        Self {
            db,
            m,
            core,
            owner,
            http,
        }
    }
    fn api(&self) -> &str {
        self.core.agents.strip_suffix("/agents").unwrap()
    }
    async fn items_on(&self) -> Vec<Value> {
        let u = format!("{}/goals/items?on_person=true", self.api());
        let r = auth(self.http.get(u)).send().await.unwrap();
        let v: Value = r.json().await.unwrap();
        v["items"].as_array().unwrap().clone()
    }
    async fn say(&self, msg: &str) -> Vec<(String, Value)> {
        talk_req(
            &self.http,
            &self.core.agents,
            json!({"parts": [{"type": "text", "text": msg}]}),
        )
        .await
    }
    async fn say_done(&self, msg: &str) {
        assert_eq!(self.say(msg).await.last().unwrap().0, "done");
    }
    async fn ended(&self, count: usize) -> Vec<(Uuid, String)> {
        let sql = "SELECT turn_id, state FROM talk.turns WHERE agent_id = 'alpha' ORDER BY seq";
        let mut turns = Vec::new();
        let check = async || {
            let rows = self.owner.query(sql, &[]).await.unwrap();
            turns = rows.iter().map(|r| (r.get(0), r.get(1))).collect();
            turns.len() == count && turns.iter().all(|(_, s)| s != "queued" && s != "running")
        };
        until("the turns never ended", check).await;
        turns
    }
    async fn said(&self, turn: Uuid, role: &str) -> Vec<(String, String)> {
        let sql = "SELECT uid, content FROM talk.messages WHERE turn_id = $1 AND role = $2 \
            AND (native ?| array['skills', 'note']) IS NOT TRUE AND content <> '' ORDER BY message_id";
        let rows = self.owner.query(sql, &[&turn, &role]).await.unwrap();
        rows.iter().map(|r| (r.get(0), r.get(1))).collect()
    }
    async fn said_texts(&self, turn: Uuid, role: &str) -> Vec<String> {
        let r = self.said(turn, role).await;
        r.into_iter().map(|p| p.1).collect()
    }
    async fn one<T: for<'a> FromSql<'a>>(&self, sql: &str) -> T {
        self.owner.query_one(sql, &[]).await.unwrap().get(0)
    }
}

#[tokio::test]
async fn the_worker_package_lists_its_two_reads_and_can_find_another_tool() {
    let magpie = Magpie::start(vec![stream_ok("Ready.")]);
    let mut worker = open(&magpie);
    worker.tools = ["lina_recall", "lina_open", "check_notes"]
        .into_iter()
        .map(|name| Tool {
            name: name.into(),
            description: format!("Run {name}."),
            parameters: json!({"type": "object", "properties": {}}),
            load_mode: ToolPackage::Worker.load_mode(name),
        })
        .collect();
    let (handle, mut reports) = start(worker, vec![], launch("worker-tools")).unwrap();
    handle.say("Read the notes.", When::Now, None);
    assert_eq!(
        until_settled(&mut reports).await.last(),
        Some(&settled(Outcome::Completed))
    );
    let requests = magpie.requests();
    let tools = requests[0].body["tools"].as_array().unwrap();
    let offered = |name: &str| tools.iter().find(|t| t["function"]["name"] == name);
    assert!(offered("lina_recall").is_some() && offered("lina_open").is_some());
    assert!(offered("check_notes").is_none());
    assert!(
        offered("tool_search").unwrap()["function"]["description"]
            .as_str()
            .unwrap()
            .contains("check_notes")
    );
    drop(handle);
    assert_eq!(finish(&mut reports).await.1, "closed");
}

#[tokio::test]
async fn a_turn_with_a_host_tool_crosses_the_real_engine() {
    let args = json!({"query": "build status"});
    let ask = Reply::Asked(vec![("call_1".into(), "search".into(), args)], usage());
    let stream = Reply::Stream(vec!["The build ".into(), "passed.".into()], Some(usage()));
    let magpie = Magpie::start(vec![ask, stream]);
    let (handle, mut reports, _) = session("turn", &magpie);
    handle.say("Is the build green?", When::Now, None);
    let mut events = Vec::new();
    let call = next_call(&mut reports, &mut events).await;
    assert!(call.tool == "search" && call.arguments["query"] == "build status");
    handle.tool_result(call.id.clone(), "The last build passed.", false, None);
    events.extend(until_settled(&mut reports).await);
    assert!(events.iter().any(|e| matches!(e, Event::Line(_))));
    assert!(events.iter().any(|e| matches!(e, Event::Usage(_))));
    let done = settled(Outcome::Completed);
    assert!(pieces(&events) == "The build passed." && events.last() == Some(&done));

    let reqs = magpie.requests();
    assert_eq!(reqs.len(), 2);
    let first = msgs(&reqs[0]);
    assert!(first[0]["role"] == "system" && text_of(&first[0]) == PROMPT);
    let res = msgs(&reqs[1]).pop().unwrap();
    assert!(res["role"] == "tool" && text_of(&res) == "The last build passed.");

    let tmp = PathBuf::from(env!("CARGO_TARGET_TMPDIR"));
    assert!(tmp.join("engine-contract-turn/home/natives").is_dir());
    drop(handle);
    assert_eq!(finish(&mut reports).await.1, "closed");
}

#[tokio::test]
async fn a_stop_ends_a_turn_that_does_not_end_and_the_next_say_runs() {
    let hold = Reply::Hold(vec!["working".into()]);
    let magpie = Magpie::start(vec![hold, stream_ok("Done.")]);
    let (handle, mut reports, stop_time) = session("stop", &magpie);
    handle.say("take your time", When::Now, None);
    while !matches!(event(&mut reports).await, Event::Piece { .. }) {}
    let stopped = Instant::now();
    handle.stop();
    let ev1 = until_settled(&mut reports).await;
    assert!(ev1.last() == Some(&settled(Outcome::Stopped)) && stopped.elapsed() < stop_time);

    handle.say("again", When::Now, None);
    let ev2 = until_settled(&mut reports).await;
    let has_done = ev2
        .iter()
        .any(|e| matches!(e, Event::Piece { text, .. } if text == "Done."));
    assert!(has_done && ev2.last() == Some(&settled(Outcome::Completed)));
}

#[tokio::test]
async fn an_answer_that_repeats_itself_is_one_request_and_completes() {
    let repeated = "The same line again, ok. ".repeat(1_000);
    let magpie = Magpie::start(vec![stream_ok(&repeated), stream_ok("Unasked.")]);
    let (handle, mut reports, _) = session("repeats", &magpie);
    handle.say("repeat after me", When::Now, None);
    let events = until_settled(&mut reports).await;
    assert!(magpie.requests().len() == 1 && pieces(&events) == repeated);
    assert_eq!(events.last(), Some(&settled(Outcome::Completed)));
}

#[tokio::test]
async fn an_engine_the_core_kills_takes_its_mcp_server_and_what_that_started() {
    let gone = |pid: i32| {
        let stat = fs::read_to_string(format!("/proc/{pid}/stat"));
        let z = stat.is_ok_and(|s| s.rsplit(')').next().is_some_and(|r| r.starts_with('Z')));
        z || test_kill_process(Pid::from_raw(pid).unwrap()).is_err()
    };
    let magpie = Magpie::start(vec![stream_ok("Hello.")]);
    let launch = launch("mcp-killed");
    let record = launch.dir.join("pids");
    let d = env!("CARGO_MANIFEST_DIR");
    let fix = format!("{d}/../../engine/lina/test/mcp-fixture.ts");
    let rec: String = record.to_str().unwrap().into();
    let args = vec![fix, "stubborn".into(), rec];
    let tr = Transport::Stdio {
        command: "bun".into(),
        args,
        env: Default::default(),
    };
    let mut op = open(&magpie);
    let srv = McpServer {
        name: "stubborn".into(),
        transport: tr,
        timeout_ms: None,
        load_mode: ToolLoadMode::Discoverable,
        tool_modes: Default::default(),
    };
    op.mcp_servers = vec![srv];
    let (handle, mut reports) = start(op, vec![], launch).unwrap();
    handle.say("Hello.", When::Now, None);
    until_settled(&mut reports).await;
    let raw = fs::read_to_string(&record).unwrap();
    let pids: Vec<i32> = raw.lines().map(|p| p.parse().unwrap()).collect();
    assert!(pids.len() == 2 && !pids.iter().any(|&p| gone(p)));

    handle.ender().end(End::Store);
    finish(&mut reports).await;
    let by = Instant::now() + Duration::from_secs(5);
    while !pids.iter().all(|&p| gone(p)) && Instant::now() < by {
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    let left: Vec<i32> = pids.into_iter().filter(|&p| !gone(p)).collect();
    for &p in &left {
        let _ = kill_process(Pid::from_raw(p).unwrap(), Signal::KILL);
    }
    assert_eq!(left, Vec::<i32>::new());
}

#[tokio::test]
async fn an_engine_killed_mid_turn_keeps_every_line_and_reopened_session_continues() {
    let db = support::database("contract_killed_reopened");
    db.lina_core(&["agent", "set", "a", "--model", "test-model"]);
    let owner = owner_of(&db).await;
    let id = Uuid::new_v4();
    let ins = "INSERT INTO talk.conversations (conversation_id, agent_id, kind, system_prompt) VALUES ($1, 'a', 'app', '')";
    owner.execute(ins, &[&id]).await.unwrap();
    let store = Store::connect(&db.app_dsn(), 4).await.unwrap();

    let args = json!({"query": "build status"});
    let ask = Reply::Asked(vec![("call_1".into(), "search".into(), args)], usage());
    let m1 = Magpie::start(vec![ask]);
    let (h1, mut rep1) = kept_start(&store, "a", id, "kept-first", &m1).await;
    h1.say("Is the build green?", When::Now, None);
    let mut events = Vec::new();
    assert_eq!(next_call(&mut rep1, &mut events).await.tool, "search");
    let raw_pid = i32::try_from(h1.pid().unwrap()).unwrap();
    kill_process(Pid::from_raw(raw_pid).unwrap(), Signal::KILL).unwrap();
    let (rest, end) = finish(&mut rep1).await;
    events.extend(rest);
    assert_eq!(end, "exited");
    let mut told = Vec::new();
    for e in &events {
        if let Event::Line(l) = e {
            told.push(l.clone());
        } else if let Event::Rewrite { from, lines, .. } = e {
            told.truncate(usize::try_from(*from).unwrap());
            told.extend(lines.iter().cloned());
        }
    }
    let sql = "SELECT line FROM talk.session_lines WHERE conversation_id = $1 ORDER BY seq";
    let sl = async || -> Vec<String> {
        let rows = owner.query(sql, &[&id]).await.unwrap();
        rows.iter().map(|r| r.get(0)).collect()
    };
    let rows = sl().await;
    assert_eq!(rows, told);
    let shape: Vec<&str> = rows
        .iter()
        .filter_map(|l| {
            if l.contains("\"type\":\"title\"") {
                Some("title")
            } else if l.contains("\"type\":\"session\"") {
                Some("header")
            } else if l.contains("\"role\":\"user\"") {
                Some("user")
            } else if l.contains("\"role\":\"assistant\"") && l.contains("call_1") {
                Some("assistant call")
            } else {
                None
            }
        })
        .collect();
    assert_eq!(shape, ["title", "header", "user", "assistant call"]);
    assert!(
        rows.iter()
            .any(|l| l.contains("Is the build green?") && l.contains("\"user\""))
    );
    assert!(!rows.iter().any(|l| l.contains("toolResult")));

    let m2 = Magpie::start(vec![stream_ok("Still here.")]);
    let (h2, mut rep2) = kept_start(&store, "a", id, "kept-second", &m2).await;
    h2.say("And now?", When::Now, None);
    let ev2 = until_settled(&mut rep2).await;
    assert!(!ev2.iter().any(|e| matches!(e, Event::ToolCall(_))));
    assert_eq!(ev2.last(), Some(&settled(Outcome::Completed)));
    let reqs = m2.requests();
    assert_eq!(reqs.len(), 1);
    let ms = msgs(&reqs[0]);
    let u_ok = |m: &Value| m["role"] == "user" && text_of(m) == "Is the build green?";
    assert!(ms.iter().any(u_ok));
    for m in &ms {
        for c in m["tool_calls"].as_array().into_iter().flatten() {
            let cid = c["id"].as_str().unwrap();
            let t_ok = |t: &Value| t["role"] == "tool" && t["tool_call_id"].as_str() == Some(cid);
            assert!(ms.iter().any(t_ok));
        }
    }
    let after = sl().await;
    assert!(after.len() > rows.len() && after[..rows.len()] == rows[..]);
    assert!(after[rows.len()..].iter().any(|l| l.contains("And now?")));
}

#[tokio::test]
async fn a_seeded_title_slot_and_header_are_the_ones_the_engine_writes() {
    let magpie = Magpie::start(Vec::new());
    let (_h, mut reports, _) = session("title", &magpie);
    let written = loop {
        if let Event::Rewrite { lines, .. } = event(&mut reports).await {
            break lines;
        }
    };
    let slot: Value = serde_json::from_str(&written[0]).unwrap();
    let want = before::title_slot(slot["updatedAt"].as_str().unwrap());
    assert_eq!(want, written[0]);
    let header: Value = serde_json::from_str(&written[1]).unwrap();
    let keys: Vec<_> = header.as_object().unwrap().keys().collect();
    assert_eq!(keys, ["type", "version", "id", "timestamp", "cwd"]);
}

#[tokio::test]
async fn backfilled_conversations_read_back_through_the_real_engine() {
    let db = support::database("contract_read_back");
    conversations::seed(&db).await;
    db.lina_core(&["data", "lines"]);
    let eng_p = server::engine();
    let eng = eng_p.to_str().unwrap();
    let log = db.lina_core(&["data", "read-back", "--engine", eng]);
    for a in ["ko", "long", "stale"] {
        assert!(log.contains(&format!("\n{a}: pass\n")), "{log}");
    }
    assert!(log.starts_with("ko: ") && log.contains("none: no app conversation\n"));
    assert!(log.ends_with("read-back: 4 agents, 0 checks failed\n"));
}

#[tokio::test]
async fn a_backfilled_long_conversation_takes_a_whole_turn() {
    let db = support::database("contract_backfilled_turn");
    let seeded = conversations::seed(&db).await;
    let owner = &seeded.owner;
    let q_last = "SELECT max(message_id) FROM talk.messages";
    let last: i64 = owner.query_one(q_last, &[]).await.unwrap().get(0);
    db.lina_core(&["data", "lines"]);
    let seeded_lines = conversations::lines(owner, seeded.long).await;
    let store = Store::connect(&db.app_dsn(), 4).await.unwrap();
    let magpie = Magpie::start(vec![stream_ok("Friday it is.")]);
    let (h, mut rep) = kept_start(&store, "long", seeded.long, "backfilled", &magpie).await;
    h.say("Is Friday still the date?", When::Now, None);
    let ev = until_settled(&mut rep).await;
    assert_eq!(ev.last(), Some(&settled(Outcome::Completed)));
    drop(h);
    finish(&mut rep).await;

    let after = conversations::lines(owner, seeded.long).await;
    assert_eq!(after[..seeded_lines.len()], seeded_lines[..]);
    let mut derived = Vec::new();
    for l in &after[seeded_lines.len()..] {
        for r in lines::derive(l, None) {
            let (id, idx) = match r {
                Derived::Assistant { id, bubble, .. } => (id, bubble),
                Derived::Tool { id, .. } => (id, 0),
            };
            derived.push(lines::uid(&AgentId::new("long"), seeded.long, &id, idx));
        }
    }
    let sql = "SELECT uid FROM talk.messages WHERE message_id > $1 ORDER BY message_id";
    let q = owner.query(sql, &[&last]).await.unwrap();
    let added: Vec<String> = q.iter().map(|r| r.get(0)).collect();
    assert!(added == derived && added.len() == 1);
    let reqs = magpie.requests();
    assert_eq!(reqs.len(), 1);
    let body = body_text(&reqs[0]);
    for s in [conversations::BLOCK, seeded.first_after_cut, seeded.newest] {
        assert!(body.contains(s), "lacks {s:?}");
    }
    assert!(body.contains("Is Friday still the date?") && !body.contains("Open item 1 is"));
}

#[tokio::test]
async fn three_turns_keep_the_prompt_bytes_and_each_turns_notes_stay_in_its_message() {
    let m = Magpie::start(["First.", "Second.", "Third."].map(stream_ok).into());
    let s = Served::start("contract_three_turns", m, &[]).await;
    for m in ["one", "two", "three"] {
        s.say_done(m).await;
    }
    let turns = s.ended(3).await;
    assert!(turns.iter().all(|(_, st)| st == "complete"));
    let reqs = s.m.requests();
    assert_eq!(reqs.len(), 3);
    let q_sys = "SELECT system_prompt FROM talk.conversations WHERE agent_id = 'alpha'";
    let stored: String = s.one(q_sys).await;
    for (req, (turn, _)) in reqs.iter().zip(&turns) {
        let ms = msgs(req);
        assert!(ms[0]["role"] == "system" && text_of(&ms[0]) == stored);
        let opening = s.said(*turn, "user").await.remove(0).1;
        let asked = ms.last().unwrap();
        assert_eq!(asked["role"], "user");
        let full = text_of(asked);
        let notes = full.strip_suffix(&format!("\n\n{opening}")).unwrap();
        assert!(notes.starts_with("Today is ") && notes.contains("Model: test-model."));
    }
    for pair in reqs.windows(2) {
        let (earlier, later) = (msgs(&pair[0]), msgs(&pair[1]));
        assert_eq!(later[..earlier.len()], earlier[..]);
    }
}

#[tokio::test]
async fn a_steer_joins_the_running_turn_and_a_message_after_this_waits_for_its_end() {
    let (release, gate) = std::sync::mpsc::channel();
    let gated = Reply::Gated(vec!["Working on it.".into()], gate);
    let m = Magpie::start(vec![gated, stream_ok("Steered."), stream_ok("Afterwards.")]);
    let s = Served::start("contract_steer", m, &[]).await;
    let spawn_talk = |msg: &'static str, after: bool| {
        let (h, u) = (s.http.clone(), s.core.agents.clone());
        let mut body = json!({"parts": [{"type": "text", "text": msg}]});
        if after {
            body["after_this"] = json!(true);
        }
        tokio::spawn(async move { talk_req(&h, &u, body).await })
    };
    let first = spawn_talk("Start the work.", false);
    let called = async || !s.m.requests().is_empty();
    until("the turn never called the model", called).await;
    let after = spawn_talk("Then tidy up.", true);
    let q_sql = "SELECT count(*) FROM talk.turns WHERE agent_id = 'alpha'";
    let queued = async || s.one::<i64>(q_sql).await == 2;
    until("the message after this was not queued", queued).await;

    let steered = s.say("Use the blue folder.").await;
    release.send(()).unwrap();
    let (first, after) = (first.await.unwrap(), after.await.unwrap());
    let events: Vec<&str> = steered.iter().map(|(e, _)| e.as_str()).collect();
    assert!(events == ["talk.started", "done"] && steered[0].1["delivery"] == "steered");
    assert_eq!(after[0].1["delivery"], "queued");
    let turns = s.ended(2).await;
    assert!(turns.iter().all(|(_, st)| st == "complete"));
    let users = s.said_texts(turns[0].0, "user").await;
    assert!(users.len() == 2 && users[1].ends_with("Use the blue folder."));
    let asst = s.said_texts(turns[0].0, "assistant").await;
    assert_eq!(asst, ["Working on it.", "Steered."]);
    let done = |ev: &[(String, Value)], t: &str| {
        ev.iter()
            .any(|(e, d)| e == "assistant.completed" && d["content"] == t)
    };
    assert!(done(&first, "Steered.") && done(&after, "Afterwards."));
    let reqs = s.m.requests();
    assert!(reqs.len() == 3 && text_of(msgs(&reqs[1]).last().unwrap()) == users[1]);
}

#[tokio::test]
async fn an_answer_streams_in_bubbles_named_as_their_rows_and_its_call_is_a_usage_row() {
    let rep = Reply::Stream(vec!["One.\n\nT".into(), "wo.".into()], Some(usage()));
    let s = Served::start("contract_bubbles", Magpie::start(vec![rep]), &[]).await;
    let stream = s.say("Say two things.").await;
    let turns = s.ended(1).await;
    assert_eq!(turns[0].1, "complete");
    let rows = s.said(turns[0].0, "assistant").await;
    let contents: Vec<&str> = rows.iter().map(|(_, c)| c.as_str()).collect();
    assert_eq!(contents, ["One.", "Two."]);
    fn id_of(p: &(String, Value)) -> &str {
        p.1["message"]["id"].as_str().unwrap()
    }
    let st = stream.iter().filter(|p| p.0 == "message.started");
    let started: Vec<_> = st.map(id_of).collect();
    let uids: Vec<&str> = rows.iter().map(|(u, _)| u.as_str()).collect();
    assert_eq!(started, uids);
    let pos = |k| stream.iter().position(|(e, _)| e == k);
    assert!(pos("assistant.delta") < pos("assistant.completed"));

    let sql = "SELECT purpose, failed, usage FROM public.model_calls WHERE turn_id = $1";
    let c = &s.owner.query(sql, &[&turns[0].0]).await.unwrap();
    assert_eq!(c.len(), 1);
    let (p, f, u): (String, bool, Value) = (c[0].get(0), c[0].get(1), c[0].get(2));
    assert!(p == "turn" && !f);
    assert!(u["prompt_tokens"] == 11 && u["completion_tokens"] == 3 && u["total_tokens"] == 14);
    let tid = turns[0].0;
    let t_sql = format!("SELECT usage FROM talk.turns WHERE turn_id = '{tid}'");
    assert_eq!(s.one::<Value>(&t_sql).await, u);
}

#[tokio::test]
async fn a_command_that_asks_ends_the_turn_with_one_card_and_runs_once_in_the_turn_after_the_yes() {
    use std::process::Command;
    let bash = json!({"command": "chmod 777 no-such-file; echo approved-run"});
    let c = || call_reply("call-1", "bash", bash.clone());
    let k = stream_ok;
    let (a, d) = (k("I asked."), k("Done."));
    let rep = vec![c(), a, c(), d, c(), k("I asked again.")];
    let s = Served::start("contract_card", Magpie::start(rep), &[]).await;
    let yes = "This call did not run: it needs the person's yes.";

    s.say_done("Clean up the folder.").await;
    assert!(s.ended(1).await[0].1 == "complete");
    let r1 = s.m.requests();
    let res1 = tool_results(&r1[1]);
    assert!(r1.len() == 2 && res1.len() == 1 && res1[0].contains(yes));
    let pid = s.core.pid().to_string();
    let pg = || Command::new("pgrep").args(["-P", &pid]).output().unwrap();
    until("engine still runs", async || pg().stdout.is_empty()).await;
    let items = s.items_on().await;
    assert!(items.len() == 1);
    let id = items[0]["id"].as_str().unwrap();
    let u = format!("{}/goals/items/{id}/answer", s.api());
    let body = json!({"option": "approve"});
    let r = auth(s.http.post(u)).json(&body);
    assert_eq!(r.send().await.unwrap().status(), 200);

    assert!(s.ended(2).await[1].1 == "complete");
    let r2 = s.m.requests();
    let t2 = tool_results(&r2[3]);
    assert!(r2.len() == 4 && t2.last().unwrap().contains("approved-run"));

    s.say_done("Clean up the folder again.").await;
    let r3 = s.m.requests();
    assert!(r3.len() == 6 && tool_results(&r3[5]).last().unwrap().contains(yes));
    let again = s.items_on().await;
    assert!(again.len() == 1 && again[0]["id"] != items[0]["id"]);
}

/// Whether the request is a subagent's: the turn's prompt is in both, the subagent block only in a subagent's.
fn subagent(r: &Request) -> bool {
    r.body
        .to_string()
        .contains("You are a subagent. The session whose instructions are above")
}

#[tokio::test]
async fn a_subagents_hardline_command_is_blocked_with_the_cores_reason() {
    let mkfs = json!({"command": "mkfs.linanone /no-such-device"});
    let m = Magpie::answering(move |req| {
        let n = tool_results(req).len();
        if !subagent(req) {
            let t = json!({"context": "Check the build.", "tasks": [{"task": "Look.", "solutionSpace": "one look", "name": "Looker"}]});
            match n {
                0 => call_reply("call-task", "task", t),
                1 => call_reply("call-wait", "wait", json!({})),
                _ => stream_ok("Done."),
            }
        } else if n == 0 {
            call_reply("call-format", "bash", mkfs.clone())
        } else {
            stream_ok("It was refused.")
        }
    });
    let s = Served::start("contract_subagent", m, &[]).await;
    let stream = s.say("Have a helper look.").await;
    assert!(stream.last().unwrap().0 == "done");
    let reqs = s.m.requests();
    let main = |r: &Request| !subagent(r);
    let sr: Vec<_> = reqs.iter().filter(|r| !main(r)).collect();
    let sub: Vec<_> = sr.into_iter().flat_map(tool_results).collect();
    assert!(sub.iter().any(|r| r.contains("format filesystem (mkfs)")));
    let conv = &stream[0].1["session_id"];
    for r in &reqs {
        assert!(r.headers["session-id"] == *conv && !r.headers.contains_key("x-session-id"));
    }
}

#[tokio::test]
async fn the_core_compacts_a_long_conversation_before_the_engine_opens_it() {
    let ans = |t: &str, pt: u64| {
        let u = json!({"prompt_tokens": pt, "completion_tokens": 3, "total_tokens": pt + 3});
        Reply::Stream(vec![t.into()], Some(u))
    };
    let f = |n: u64| format!("w{:06x}", n * 2_654_435_761 % 0xff_ffff);
    let words: Vec<_> = (1..700_u64).map(f).collect();
    let oldest = format!("I will remember the {OLDEST}. {}", words.join(" "));
    let r1 = ans(&oldest, 500);
    let r2 = ans("Second answer.", 3_500);
    let r3 = Reply::Stream(vec![SUMMARY.into()], None);
    let r4 = ans("Third answer.", 500);
    let s = Served::start("contract_compact", Magpie::start(vec![r1, r2, r3, r4]), &[]).await;
    let upd = "UPDATE world.agents SET context_window = 4000 WHERE agent_id = 'alpha'";
    s.owner.execute(upd, &[]).await.unwrap();
    let m1 = format!("Please remember the {OLDEST}.");
    for msg in [m1.as_str(), "A second request.", "A third request."] {
        s.say(msg).await;
    }
    let turns = s.ended(3).await;
    assert!(turns.iter().all(|(_, st)| st == "complete"));
    let mut reqs = s.m.requests();
    reqs.retain(|r| r.path.ends_with("/chat/completions"));
    assert_eq!(reqs.len(), 4);
    let last = reqs.last().unwrap();
    let body = body_text(last);
    assert!(body.contains("## Earlier in this conversation") && body.contains(SUMMARY));
    assert!(body.contains("A second request.") && body.contains("Second answer."));
    let last_msg = text_of(msgs(last).last().unwrap());
    assert!(!body.contains(OLDEST) && last_msg.ends_with("A third request."));
    assert_eq!(body.matches("A third request.").count(), 1);
    let q_sys = "SELECT system_prompt FROM talk.conversations WHERE agent_id = 'alpha'";
    let stored: String = s.one(q_sys).await;
    for req in &reqs {
        let sys = text_of(&msgs(req)[0]);
        assert!(sys == stored || sys.starts_with("You summarise one part of a conversation"));
    }
    let oldest_rows = s.said_texts(turns[0].0, "assistant").await;
    assert!(oldest_rows.len() == 1 && oldest_rows[0].contains(OLDEST));
}

#[tokio::test]
async fn woken_goal_plans_and_refuses_unknown_needs() {
    async fn goal_run(db: &str, tp: (&str, &str), args: Value, fb: &'static str) -> Served {
        let m = Magpie::answering(move |req| {
            let goals = req.body.to_string().contains("\"name\":\"plan\"");
            match (goals, tool_results(req).len()) {
                (true, 0) => call_reply("call-plan", "plan", args.clone()),
                (true, 1) => call_reply("find-note", "tool_search", json!({"query": "run_note"})),
                _ => stream_ok(fb),
            }
        });
        let s = Served::start(db, m, server::GOAL_DRIVER_ON).await;
        let ins = "INSERT INTO talk.conversations (conversation_id, agent_id, kind, system_prompt) \
            VALUES (gen_random_uuid(), 'alpha', 'goal', 'You drive one goal of alpha.') RETURNING conversation_id";
        let conv: Uuid = s.one(ins).await;
        let store = Store::connect(&s.db.app_dsn(), 2).await.unwrap();
        let ag = AgentId::new("alpha");
        let (t, p) = tp;
        use lina_core::goals::goal_open;
        let r =
            store.shared(async |tx| goal_open(tx, &ag, conv, t, p, None, None).await.map(|_| ()));
        r.await.unwrap();
        s
    }
    let a1 = json!({"add": [{"title": "Collect vendors", "purpose": "Vendors to choose from",
        "done_when": "RESULT.md names vendors.md, which lists five vendors", "kind": "other", "brief": "Collect vendors."}]});
    let a2 = json!({"add": [{"title": "Render the clip", "purpose": "A clip to show",
        "done_when": "RESULT.md names clip.md", "kind": "other", "brief": "Render one.", "tool": "claude", "needs": {"cpus": 8}}]});
    let p1 = ("Find vendors", "Five vendors.");
    let s1 = goal_run("contract_goal_plan", p1, a1, "Planned.").await;
    let q = "SELECT count(*) FROM goals.tasks WHERE title = 'Collect vendors'";
    let ok = async || s1.one::<i64>(q).await == 1;
    until("the goal did not plan", ok).await;
    until("the goal did not find run_note", async || {
        s1.m.requests().iter().any(|r| tool_results(r).len() == 2)
    })
    .await;
    let requests = s1.m.requests();
    let tools = requests[0].body["tools"].as_array().unwrap();
    let offered = |name: &str| tools.iter().find(|t| t["function"]["name"] == name);
    for name in ["goal_set", "open", "plan", "search", "todo_open", "verify"] {
        assert!(offered(name).is_some(), "{name}");
    }
    let catalog = offered("tool_search").unwrap()["function"]["description"]
        .as_str()
        .unwrap();
    assert!(offered("run_note").is_none() && catalog.contains("run_note"));
    assert!(offered("skills_list").is_none() && !catalog.contains("skills_list"));
    let after = requests
        .iter()
        .find(|r| tool_results(r).len() == 2)
        .unwrap();
    assert_eq!(after.body["tools"], requests[0].body["tools"]);
    let schema: Value = serde_json::from_str(&tool_results(after)[1]).unwrap();
    assert_eq!(schema["name"], "run_note");
    assert!(schema["parameters"].is_object());

    let p2 = ("Render a clip", "A clip to watch.");
    let s2 = goal_run("contract_goal_needs", p2, a2, "Nothing.").await;
    let tr = || s2.m.requests().iter().flat_map(tool_results).next();
    until("the goal did not fail", async || tr().is_some()).await;
    assert!(tr().unwrap().contains("cpus"));
    assert!(s2.one::<i64>("SELECT count(*) FROM goals.tasks").await == 0);
}

#[tokio::test]
async fn gateway_retries_and_failures_follow_contract() {
    let busy = Reply::Status(503, json!({"error": {"message": "busy"}}).to_string());
    let refused = Reply::Status(400, json!({"error": {"message": "no"}}).to_string());
    let b = json!({"query": "build"});
    let c = ("call-cut".into(), "search".into(), b);
    let cut = Reply::BrokenCalls(vec![c]);
    let hi = || stream_ok("Hi.");
    let b3: Vec<_> = (0..3).map(|_| Reply::Busy(0)).collect();
    let c5 = vec![cut, hi()];
    type Case<'a> = (&'a str, Vec<Reply>, Option<&'a [bool]>, u8);
    let cases: [Case<'_>; 5] = [
        ("contract_retry", vec![busy, hi()], Some(&[true, false]), 1),
        ("contract_retry_spent", b3, Some(&[true, true, true]), 0),
        ("contract_retry_refused", vec![refused], None, 0),
        ("contract_retry_limited", vec![Reply::Limited(60)], None, 0),
        ("contract_retry_cut_call", c5, Some(&[true, false]), 2),
    ];
    for (db, rep, want, check) in cases {
        let s = Served::start(db, Magpie::start(rep), &[]).await;
        s.say_done("Hello.").await;
        let (turn, state) = s.ended(1).await.remove(0);
        let sql = "SELECT failed FROM public.model_calls WHERE turn_id = $1 ORDER BY started_at";
        let q = s.owner.query(sql, &[&turn]).await.unwrap();
        let failed: Vec<bool> = q.iter().map(|r| r.get(0)).collect();
        let reqs = s.m.requests();
        let ok = want.is_some_and(|w| w.last() == Some(&false));
        assert!(state == if ok { "complete" } else { "failed" });
        assert!(reqs.len() == want.map_or(1, |w| w.len()));
        if let Some(w) = want {
            assert!(failed == w);
        }
        if check == 1 {
            assert!(msgs(&reqs[1]) == msgs(&reqs[0]));
        }
        if check == 2 {
            let m_sql =
                "SELECT role, content FROM talk.messages WHERE role <> 'user' ORDER BY message_id";
            let rows = s.owner.query(m_sql, &[]).await.unwrap();
            let (r, c): (String, String) = (rows[0].get(0), rows[0].get(1));
            assert!(rows.len() == 1 && r == "assistant" && c == "Hi.");
        }
    }
}
