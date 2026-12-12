//! App conversation turns on the engine (lina#106).

use std::fs;
use std::path::Path;
use std::time::{Duration, Instant};

use serde_json::{Value, json};
use tokio_postgres::Client;
use uuid::Uuid;

use super::magpie::{Magpie, Reply};
use super::server::{Core, TOKEN};
use super::support::{self, Database};
use super::{
    StandIn, WAIT, alpha, answer_frame, api, assistant_line, busy_frame, client, col, line_frame,
    owner_client, scalar, skill_md, wait_until,
};

#[path = "turn/source_dates.rs"]
mod source_dates;

const CARD: &str = "This call did not run: it needs the person's yes.";
const MISSING: &str = "does not exist";

struct TurnCtx {
    database: Database,
    magpie: Magpie,
    stand_in: StandIn,
    core: Core,
    owner: Client,
}

impl TurnCtx {
    async fn new(name: &str) -> Self {
        Self::with_args(name, &[]).await
    }

    async fn with_args(name: &str, setup: &[&str]) -> Self {
        let database = support::database(&format!("engine_turn_{name}"));
        if setup.is_empty() {
            alpha(&database);
        } else {
            database.lina_core(setup);
        }
        let magpie = Magpie::start(Vec::new());
        let stand_in = StandIn::new("engine-turn", name);
        let core = stand_in.core_default(&database, &magpie);
        let owner = owner_client(&database).await;
        Self {
            database,
            magpie,
            stand_in,
            core,
            owner,
        }
    }

    async fn post(&self, msg: &str) -> Vec<(String, Value)> {
        post(&self.core, msg).await
    }
    async fn on_person(&self) -> Vec<Value> {
        on_person(&self.core).await
    }
    async fn history(&self) -> Value {
        history(&self.core).await
    }
    fn answer(&self, id: &str) -> Value {
        self.stand_in.answer(id)
    }
    fn of(&self, kind: &str) -> Vec<Value> {
        self.stand_in.of(kind)
    }

    async fn turns(&self) -> Vec<(Uuid, String)> {
        turns(&self.owner).await
    }
    async fn settled(&self, count: usize) -> Vec<(Uuid, String)> {
        settled(&self.owner, count).await
    }
    async fn scalar<T: tokio_postgres::types::FromSqlOwned>(
        &self,
        sql: &str,
        params: &[&(dyn tokio_postgres::types::ToSql + Sync)],
    ) -> T {
        scalar(&self.owner, sql, params).await
    }
    async fn col<T: tokio_postgres::types::FromSqlOwned>(
        &self,
        sql: &str,
        params: &[&(dyn tokio_postgres::types::ToSql + Sync)],
    ) -> Vec<T> {
        col(&self.owner, sql, params).await
    }

    async fn stop_after(&self, msg: &str, pause: Duration) -> Vec<(String, Value)> {
        let talking = self.post(msg);
        tokio::pin!(talking);
        wait_talking(
            &mut talking,
            || !self.of("say").is_empty(),
            "the turn never reached the engine",
        )
        .await;
        if !pause.is_zero() {
            tokio::time::sleep(pause).await;
        }
        let stopped = client()
            .post(format!("{}/alpha/talk/stop", self.core.agents))
            .header("x-lina-token", TOKEN)
            .send()
            .await
            .unwrap();
        assert_eq!(stopped.status(), 204);
        talking.await
    }

    async fn assert_stopped_after(&self, msg: &str, pause: Duration) {
        let stream = self.stop_after(msg, pause).await;
        let ev = events(&stream);
        assert_eq!(ev[ev.len() - 2..], ["run.cancelled", "done"], "{ev:?}");
        assert_eq!(self.settled(1).await[0].1, "interrupted");
    }

    async fn assert_one_card(&self, id: &str) {
        assert_card(&self.stand_in, id);
        let todos = self.on_person().await;
        assert_eq!(todos.len(), 1, "{todos:?}");
        assert_eq!(todos[0]["todo"]["options"], json!(["approve", "reject"]));
    }
}

impl StandIn {
    fn core_default(&self, db: &Database, magpie: &Magpie) -> Core {
        Core::start_with_args(db, magpie, &["--engine", self.script.to_str().unwrap()])
    }
}

async fn post(core: &Core, message: &str) -> Vec<(String, Value)> {
    post_body(
        core.agents.clone(),
        json!({"parts": [{"type": "text", "text": message}]}),
    )
    .await
}

async fn post_body(agents: String, body: Value) -> Vec<(String, Value)> {
    let r = client()
        .post(format!("{agents}/alpha/talk"))
        .header("x-lina-token", TOKEN)
        .json(&body)
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 200);
    let text = tokio::time::timeout(WAIT, r.text())
        .await
        .expect("the stream ended")
        .unwrap();
    text.split("\n\n")
        .filter(|b| !b.trim().is_empty() && !b.starts_with(':'))
        .map(|b| {
            let f = |n: &str| {
                b.lines()
                    .find_map(|l| l.strip_prefix(n))
                    .unwrap_or_else(|| panic!("no {n:?} in {b:?}"))
                    .to_owned()
            };
            (f("event: "), serde_json::from_str(&f("data: ")).unwrap())
        })
        .collect()
}

fn awaiting(frames: &Value) -> String {
    format!("await:{frames}")
}
fn replying(id: &str) -> String {
    awaiting(&json!([answer_frame(id, None, "Done.")]))
}
fn sending(frames: &[Value]) -> String {
    let mut f = frames.to_vec();
    f.push(json!({"type": "settled", "says": 1, "outcome": "completed"}));
    format!("send:{}", Value::Array(f))
}

async fn exchange(req: reqwest::RequestBuilder) -> (u16, Value) {
    let r = req.header("x-lina-token", TOKEN).send().await.unwrap();
    (r.status().as_u16(), r.json().await.unwrap())
}

async fn on_person(core: &Core) -> Vec<Value> {
    let (status, listed) =
        exchange(client().get(format!("{}/goals/items?on_person=true", api(core)))).await;
    assert_eq!(status, 200);
    listed["items"].as_array().unwrap().clone()
}

async fn history(core: &Core) -> Value {
    let (status, hist) = exchange(client().get(format!("{}/alpha/talk", core.agents))).await;
    assert_eq!(status, 200);
    hist
}

async fn turns(owner: &Client) -> Vec<(Uuid, String)> {
    owner
        .query(
            "SELECT turn_id, state FROM talk.turns WHERE agent_id = 'alpha' ORDER BY seq",
            &[],
        )
        .await
        .unwrap()
        .iter()
        .map(|r| (r.get(0), r.get(1)))
        .collect()
}

async fn settled(owner: &Client, count: usize) -> Vec<(Uuid, String)> {
    wait_until("the turns never settled", async || {
        let t = turns(owner).await;
        (t.len() == count && t.iter().all(|(_, s)| s != "queued" && s != "running")).then_some(t)
    })
    .await
}

async fn wait_talking<F: Future>(
    talking: &mut std::pin::Pin<&mut F>,
    mut ready: impl FnMut() -> bool,
    msg: &str,
) {
    let deadline = Instant::now() + WAIT;
    while !ready() {
        assert!(Instant::now() < deadline, "{msg}");
        tokio::select! {
            _ = &mut *talking => panic!("the turn ended before ready: {msg}"),
            () = tokio::time::sleep(Duration::from_millis(50)) => {}
        }
    }
}

fn ask(id: &str, tool: &str, arguments: Value, tier: &str, targets: Option<&[&Path]>) -> Value {
    let mut f = json!({"type": "ask", "id": id, "call": id, "tool": tool, "arguments": arguments, "tier": tier});
    if let Some(t) = targets {
        f["targets"] = json!(t);
    }
    f
}

fn command(id: &str, text: &str) -> Value {
    ask(id, "bash", json!({"command": text}), "exec", None)
}
fn tool_call(id: &str, tool: &str, arguments: Value) -> Value {
    json!({"type": "tool_call", "id": id, "call": id, "tool": tool, "arguments": arguments})
}
fn events(stream: &[(String, Value)]) -> Vec<&str> {
    stream.iter().map(|(e, _)| e.as_str()).collect()
}
fn result_line(id: &str, call: &str, tool: &str, error: bool) -> String {
    json!({"type": "message", "id": id, "message": {"role": "toolResult", "toolCallId": call, "toolName": tool, "content": [{"type": "text", "text": "result"}], "isError": error}}).to_string()
}

fn assert_card(stand_in: &StandIn, id: &str) {
    let a = stand_in.answer(id);
    assert_eq!(a["verdict"], "block");
    assert!(a["reason"].as_str().unwrap().starts_with(CARD), "{a}");
}

#[tokio::test]
async fn a_message_is_answered_by_a_turn_on_the_engine() {
    let c = TurnCtx::new("answer").await;
    let frames = json!([
        {"type": "line", "line": assistant_line("e1", None, "The build is green.")},
        {"type": "settled", "says": 1, "outcome": "completed"},
    ]);
    let stream = c.post(&format!("send:{frames}")).await;
    assert_eq!(
        events(&stream),
        [
            "talk.started",
            "run.started",
            "message.started",
            "assistant.delta",
            "assistant.completed",
            "run.completed",
            "done"
        ],
        "{stream:?}"
    );
    let (_, completed) = &stream[4];
    assert_eq!(completed["content"], "The build is green.");
    assert_eq!(stream[5].1["message_id"], completed["message_id"]);
    let hist = c.history().await;
    let said: Vec<&Value> = hist["messages"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|m| m["role"] == "assistant")
        .collect();
    assert_eq!(said.len(), 1, "{hist}");
    assert_eq!(
        (&said[0]["content"], &said[0]["id"]),
        (&json!("The build is green."), &completed["message_id"])
    );
    let t = c.settled(1).await;
    assert_eq!(t[0].1, "complete");
    let rows: Vec<Option<Uuid>> = c
        .col(
            "SELECT turn_id FROM talk.messages WHERE agent_id = 'alpha' AND role = 'assistant'",
            &[],
        )
        .await;
    assert_eq!(rows, [Some(t[0].0)]);
    let say = c.of("say").into_iter().next().unwrap();
    let opening: String = c
        .scalar(
            "SELECT content FROM talk.messages WHERE turn_id = $1 AND role = 'user'",
            &[&t[0].0],
        )
        .await;
    assert_eq!(
        say["text"], opening,
        "the say is the stored message as it is"
    );
}

#[tokio::test]
async fn the_engine_opens_at_the_turns_effort() {
    let c = TurnCtx::with_args(
        "effort",
        &[
            "agent",
            "set",
            "alpha",
            "--model",
            "test-model",
            "--reasoning-effort",
            "low",
        ],
    )
    .await;
    c.post(&format!(
        "send:{}",
        json!([{"type": "settled", "says": 1, "outcome": "completed"}])
    ))
    .await;
    assert_eq!(c.of("open")[0]["effort"], "low");
}

fn arguments(tool: &str) -> Value {
    match tool {
        "clarify" => {
            json!({"question": "Which day?", "choices": ["Monday", "Friday"], "recommend": "Monday"})
        }
        "goal_open" => {
            json!({"title": "Tidy the notes", "purpose": "Keep the notes short", "direction": "Cut old entries"})
        }
        "goal_tell" => json!({"goal": "no-such-goal"}),
        "open" => json!({"ref": "no-such-ref"}),
        "remember" => json!({"text": "The person likes short notes."}),
        "report" => {
            json!({"title": "Notes", "summary": "Short", "body": "The notes are short.", "line": "Short notes"})
        }
        "routine_set" => json!({"name": "daily-notes"}),
        "search" => json!({"query": "notes"}),
        "secrets" => json!({"action": "list"}),
        "skill_view" => json!({"name": "no-such-skill"}),
        "skills_list" => json!({}),
        "todo_close" => json!({"todo": "no-such-todo", "answer": "done", "source": "the notes"}),
        "todo_open" => json!({"what": "Read the notes"}),
        "todo_prepare" => json!({"todo": "no-such-todo", "line": "The notes are read."}),
        "view" => json!({"do": "guide"}),
        "work_list" => json!({}),
        other => panic!("no arguments for the host tool {other}: add a line for it"),
    }
}

#[tokio::test]
async fn each_host_tool_answers_through_the_boundary() {
    let c = TurnCtx::new("host-tools").await;
    c.post(&replying("h0")).await;
    let tools = c.stand_in.tools();
    assert!(
        tools.contains(&"search".to_owned()) && !tools.contains(&"terminal".to_owned()),
        "{tools:?}"
    );
    let mut calls: Vec<Value> = tools
        .iter()
        .map(|t| tool_call(&format!("h-{t}"), t, arguments(t)))
        .collect();
    calls.push(tool_call(
        "h-terminal",
        "terminal",
        json!({"command": "ls"}),
    ));

    c.post(&awaiting(&Value::Array(calls))).await;

    for tool in &tools {
        let a = c.answer(&format!("h-{tool}"));
        assert_eq!(a["type"], "tool_result");
        let text = a["text"].as_str().unwrap();
        assert!(!text.contains(MISSING), "{tool}: {text}");
        let res: Value = serde_json::from_str(text).unwrap();
        assert_eq!(a["is_error"], res.get("error").is_some(), "{tool}");
    }
    let refused = c.answer("h-terminal");
    assert!(
        refused["text"].as_str().unwrap().contains(MISSING),
        "{refused}"
    );
    assert_eq!(refused["is_error"], true);
}

#[tokio::test]
async fn a_hardline_command_and_a_credential_write_are_blocked_with_the_rules_reason() {
    let c = TurnCtx::new("blocked").await;
    let cred = c.core.home.join(".env");
    let asks = json!([
        command("b-rm", "rm -rf /"),
        ask(
            "b-env",
            "write",
            json!({"path": "@~/.env", "content": "TOKEN=x"}),
            "write",
            Some(&[&cred])
        ),
        ask(
            "b-none",
            "write",
            json!({"path": "notes.md"}),
            "write",
            None
        ),
    ]);
    c.post(&awaiting(&asks)).await;
    let rm = c.answer("b-rm");
    assert_eq!(
        (&rm["verdict"], &rm["reason"]),
        (
            &json!("block"),
            &json!("recursive delete of root filesystem")
        )
    );
    let env = c.answer("b-env");
    assert_eq!(env["verdict"], "block");
    let reason = env["reason"].as_str().unwrap();
    assert!(
        reason.starts_with("Write denied:")
            && reason.ends_with("is a protected system/credential file."),
        "{reason}"
    );
    let none = c.answer("b-none");
    assert_eq!(none["verdict"], "block");
    assert!(
        none["reason"]
            .as_str()
            .unwrap()
            .contains("not available here"),
        "{none}"
    );
    assert!(c.on_person().await.is_empty(), "a block opens no card");
}

#[tokio::test]
async fn a_command_that_asks_is_a_card_whose_approval_lets_it_run_once_after_a_restart() {
    let mut c = TurnCtx::new("card").await;
    let push = "git push --force origin main";
    c.post(&awaiting(&json!([
        command("c-1", push),
        command("c-2", push)
    ])))
    .await;
    for id in ["c-1", "c-2"] {
        assert_card(&c.stand_in, id);
    }
    let todos = c.on_person().await;
    assert_eq!(
        todos.len(),
        1,
        "the same call asked twice is one to-do: {todos:?}"
    );
    assert_eq!(todos[0]["todo"]["options"], json!(["approve", "reject"]));
    let hist = c.history().await;
    let cards: Vec<&Value> = hist["messages"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|m| m["ref"]["kind"] == "item")
        .collect();
    assert_eq!(cards.len(), 1, "{hist}");
    assert_eq!(cards[0]["ref"]["id"], todos[0]["id"]);

    c.stand_in.next(&[answer_frame("k2", None, "Done.")]);
    let url = format!(
        "{}/goals/items/{}/answer",
        api(&c.core),
        todos[0]["id"].as_str().unwrap()
    );
    let (status, _) = exchange(client().post(url).json(&json!({"option": "approve"}))).await;
    assert_eq!(status, 200);
    let t = c.settled(2).await;
    let answered: i64 = c
        .scalar(
            "SELECT count(*) FROM talk.messages WHERE turn_id = $1 AND native ? 'answers'",
            &[&t[1].0],
        )
        .await;
    assert_eq!(answered, 1, "the answer queued a turn that carries it");

    c.core.terminate();
    let core = c.stand_in.core_default(&c.database, &c.magpie);
    post(
        &core,
        &awaiting(&json!([
            command("c-3", push),
            answer_frame("k3", None, "Done.")
        ])),
    )
    .await;
    post(&core, &awaiting(&json!([command("c-4", push)]))).await;
    assert_eq!(c.answer("c-3")["verdict"], "allow");
    assert_card(&c.stand_in, "c-4");
}

#[tokio::test]
async fn an_approval_survives_failed_writes_and_lets_only_one_racing_call_through() {
    let c = TurnCtx::new("approval_race").await;
    let ask = |id| command(id, "chmod 777 example");
    c.post(&awaiting(&json!([
        tool_call("occupied", "work_list", json!({})),
        ask("original")
    ])))
    .await;
    let card = &c.on_person().await[0];
    let url = format!(
        "{}/goals/items/{}/answer",
        api(&c.core),
        card["id"].as_str().unwrap()
    );
    let approve = || exchange(client().post(&url).json(&json!({"option": "approve"})));
    c.owner
        .batch_execute(
            "ALTER TABLE permissions.call_grants ADD CONSTRAINT fail_answer CHECK (false)",
        )
        .await
        .unwrap();
    assert_eq!(approve().await.0, 500);
    assert_eq!(c.on_person().await[0]["id"], card["id"]);
    c.owner
        .batch_execute(
            "ALTER TABLE permissions.call_grants DROP CONSTRAINT fail_answer;
             ALTER TABLE talk.tool_calls ADD CONSTRAINT fail_stage CHECK (call_id <> 'failed')",
        )
        .await
        .unwrap();
    c.stand_in.next(&[answer_frame("noted", None, "Noted.")]);
    assert_eq!(approve().await.0, 200);
    c.settled(2).await;
    let mut reused = ask("reused");
    reused["call"] = json!("occupied");
    c.post(&awaiting(&json!([
        reused,
        ask("failed"),
        answer_frame("retry", None, "Try again.")
    ])))
    .await;
    assert_eq!(c.answer("reused")["verdict"], "block");
    assert_eq!(c.answer("failed")["verdict"], "block");
    assert!(c.on_person().await.is_empty());

    c.owner
        .batch_execute("BEGIN; LOCK TABLE permissions.call_grants IN ACCESS EXCLUSIVE MODE")
        .await
        .unwrap();
    let both = awaiting(&json!([ask("first"), ask("second")]));
    tokio::join!(c.post(&both), async {
        wait_until("both calls must be waiting for the grant", async || {
            let waiting: i64 = c
                .scalar(
                    "SELECT count(DISTINCT pid) FROM pg_locks
                     WHERE database = (SELECT oid FROM pg_database WHERE datname = current_database())
                       AND relation = 'permissions.call_grants'::regclass AND NOT granted",
                    &[],
                )
                .await;
            (waiting == 2).then_some(())
        })
        .await;
        c.owner.batch_execute("COMMIT").await.unwrap();
    });
    let (winner, other) = if c.answer("first")["verdict"] == "allow" {
        ("first", "second")
    } else {
        ("second", "first")
    };
    assert_eq!(c.answer(winner)["verdict"], "allow");
    c.assert_one_card(other).await;
}

#[tokio::test]
async fn a_write_to_a_git_config_is_a_card_named_by_the_file_the_engine_resolved() {
    let c = TurnCtx::new("write_card").await;
    let dir = c.stand_in.record.parent().unwrap();
    let (config, notes) = (dir.join(".git/config"), dir.join("notes.md"));
    let asks = json!([
        ask(
            "w-config",
            "write",
            json!({"path": "[.git/config]", "content": "[core]"}),
            "write",
            Some(&[&config])
        ),
        ask(
            "w-notes",
            "write",
            json!({"path": "notes.md", "content": "hello"}),
            "write",
            Some(&[&notes])
        ),
    ]);
    c.post(&awaiting(&asks)).await;
    assert_eq!(c.answer("w-notes")["verdict"], "allow");
    c.assert_one_card("w-config").await;
}

#[tokio::test]
async fn a_read_of_an_address_on_this_machine_is_a_card() {
    let c = TurnCtx::new("private_read").await;
    let addr = Path::new("http://127.0.0.1:8080/x");
    c.post(&awaiting(&json!([ask(
        "p-1",
        "read",
        json!({"path": addr}),
        "read",
        Some(&[addr])
    )])))
    .await;
    c.assert_one_card("p-1").await;
}

#[tokio::test]
async fn a_stop_ends_the_turn_on_the_engine_as_interrupted() {
    let c = TurnCtx::new("stop").await;
    c.assert_stopped_after("stoppable", Duration::ZERO).await;
    assert!(!c.of("stop").is_empty(), "the engine was told to stop");
    assert!(c.of("hold").is_empty(), "a person's stop holds nothing");
}

#[tokio::test]
async fn no_line_of_an_engine_reaches_the_store_after_the_next_turn_read_the_lines() {
    let c = TurnCtx::new("linger").await;
    c.post(&format!(
        "linger:{}",
        json!([{"type": "line", "line": "held"}])
    ))
    .await;
    let talking = c.post("stoppable");
    tokio::pin!(talking);
    let first = fs::read_to_string(format!("{}.linger", c.stand_in.record.display())).unwrap();
    let gone = || {
        !std::process::Command::new("kill")
            .args(["-0", &first])
            .stderr(std::process::Stdio::null())
            .status()
            .unwrap()
            .success()
    };
    wait_talking(
        &mut talking,
        || c.of("say").len() >= 2 && gone(),
        "the second turn never ran beside an ended first engine",
    )
    .await;
    let stopped = client()
        .post(format!("{}/alpha/talk/stop", c.core.agents))
        .header("x-lina-token", TOKEN)
        .send()
        .await
        .unwrap();
    assert_eq!(stopped.status(), 204);
    talking.await;
    c.settled(2).await;

    let stored: Vec<String> = c
        .col("SELECT line FROM talk.session_lines ORDER BY seq", &[])
        .await;
    let opened: Vec<String> =
        serde_json::from_str(&fs::read_to_string(&c.stand_in.record).unwrap()).unwrap();
    assert_eq!(
        stored[..opened.len()],
        opened,
        "the session changed a line the engine of its last turn was opened with"
    );
    assert!(
        !stored.iter().any(|l| l == "held"),
        "the session holds the line the first engine wrote after the next turn read the lines"
    );
}

#[tokio::test]
async fn a_busy_gateway_is_sent_retry_after_the_named_wait_and_a_refusal_is_not() {
    let c = TurnCtx::new("retry").await;
    let asked = Instant::now();
    c.post("refused:503").await;
    assert!(asked.elapsed() >= Duration::from_secs(3), "the named wait");
    assert_eq!(c.of("retry").len(), 1);
    let stream = c.post("refused:400").await;
    assert!(events(&stream).contains(&"error"), "{stream:?}");
    assert_eq!(c.of("retry").len(), 1, "a refusal is final");
    let states: Vec<String> = c.settled(2).await.into_iter().map(|(_, s)| s).collect();
    assert_eq!(states, ["complete", "failed"]);
}

#[tokio::test]
async fn a_stop_while_a_retry_waits_ends_the_turn_as_interrupted() {
    let c = TurnCtx::new("retry_stop").await;
    c.assert_stopped_after("refused:503", Duration::from_millis(500))
        .await;
    assert!(c.of("retry").is_empty());
}

#[tokio::test]
async fn an_engine_that_dies_leaves_its_last_standard_error_in_the_cores_log_only() {
    let c = TurnCtx::new("stderr").await;
    let key = "sk-proj-abcdefghijklmnop123456";
    let stream = c
        .post(&format!(
            "complain-and-die:the add-on failed to load\nOPENAI_API_KEY={key}"
        ))
        .await;
    let (_, error) = stream
        .iter()
        .find(|(e, _)| e == "error")
        .expect("the turn failed");
    assert!(
        !error.to_string().contains("add-on"),
        "the tail never reaches the client: {error}"
    );
    c.core.logged("the add-on failed to load").await;
    let log = c.core.stderr().join("\n");
    assert!(
        log.contains("failed on the engine") && !log.contains(key),
        "{log}"
    );
}

#[tokio::test]
async fn a_clarify_call_answers_at_once_and_is_the_persons_todo() {
    let c = TurnCtx::new("clarify").await;
    let q =
        json!({"question": "Which day?", "choices": ["Monday", "Friday"], "recommend": "Monday"});
    let stream = c
        .post(&awaiting(&json!([tool_call("q-1", "clarify", q)])))
        .await;
    assert_eq!(stream.last().unwrap().0, "done");
    let answer = c.answer("q-1");
    assert_eq!(
        (&answer["type"], &answer["is_error"]),
        (&json!("tool_result"), &json!(false))
    );
    let res: Value = serde_json::from_str(answer["text"].as_str().unwrap()).unwrap();
    assert!(res["asked"].is_string(), "{res}");
    let todos = c.on_person().await;
    assert_eq!(todos.len(), 1, "{todos:?}");
    assert_eq!(
        (&todos[0]["title"], &todos[0]["todo"]["options"]),
        (&json!("Which day?"), &json!(["Monday", "Friday"]))
    );
}

#[tokio::test]
async fn the_stream_shows_each_tool_call_that_runs_from_its_start_to_its_end() {
    let c = TurnCtx::new("tool_frames").await;
    let push = "git push --force origin main";
    let calls = json!({"type": "message", "id": "t1", "message": {"role": "assistant", "timestamp": 1, "content": [
        {"type": "toolCall", "id": "h-1", "name": "search", "arguments": {"query": "notes"}},
        {"type": "toolCall", "id": "x-1", "name": "bash", "arguments": {"command": push}},
    ]}});
    let frames = json!([
        line_frame(calls),
        tool_call("h-1", "search", json!({"query": "notes"})),
        command("x-1", push),
        {"type": "line", "line": result_line("r1", "h-1", "search", false)},
        {"type": "line", "line": result_line("r2", "x-1", "bash", true)},
        {"type": "line", "line": assistant_line("t2", Some(2), "Asked.")},
    ]);
    let stream = c.post(&awaiting(&frames)).await;
    let tools: Vec<(&str, &str, &str, &str)> = stream
        .iter()
        .filter(|(e, _)| e.starts_with("tool."))
        .map(|(e, d)| {
            (
                e.as_str(),
                d["call_id"].as_str().unwrap(),
                d["step"].as_str().unwrap(),
                d["preview"].as_str().unwrap(),
            )
        })
        .collect();
    assert_eq!(
        tools,
        [
            ("tool.started", "h-1", "memory", "notes"),
            ("tool.completed", "h-1", "memory", "notes"),
        ],
        "{stream:?}"
    );
    let last_tool = stream
        .iter()
        .rposition(|(e, _)| e.starts_with("tool."))
        .unwrap();
    let completed = stream
        .iter()
        .position(|(e, d)| e == "assistant.completed" && d["content"] == "Asked.")
        .expect("the answer completed");
    assert!(last_tool < completed, "{stream:?}");
}

#[tokio::test]
async fn the_history_keeps_the_tool_calls_before_a_reply_as_the_stream_named_them() {
    let c = TurnCtx::new("tool_history").await;
    let calls = json!({"type": "message", "id": "t1", "message": {"role": "assistant", "timestamp": 1, "content": [
        {"type": "toolCall", "id": "h-1", "name": "search", "arguments": {"query": "notes"}},
        {"type": "toolCall", "id": "f-1", "name": "read", "arguments": {"path": "plan.md"}},
    ]}});
    let stream = c
        .post(&sending(&[
            line_frame(calls),
            tool_call("h-1", "search", json!({"query": "notes"})),
            json!({"type": "line", "line": result_line("r1", "h-1", "search", false)}),
            json!({"type": "line", "line": result_line("r2", "f-1", "read", true)}),
            json!({"type": "line", "line": assistant_line("t2", Some(2), "Read.")}),
        ]))
        .await;
    let live: Vec<(&str, &str, &str)> = stream
        .iter()
        .filter(|(e, _)| e == "tool.started")
        .map(|(_, d)| {
            (
                d["call_id"].as_str().unwrap(),
                d["step"].as_str().unwrap(),
                d["preview"].as_str().unwrap(),
            )
        })
        .collect();
    assert_eq!(
        live,
        [
            ("h-1", "memory", "notes"),
            ("f-1", "reading_a_file", "plan.md")
        ],
        "{stream:?}"
    );
    c.settled(1).await;
    let hist = c.history().await;
    let reply = hist["messages"]
        .as_array()
        .unwrap()
        .iter()
        .find(|m| m["content"] == "Read.")
        .unwrap_or_else(|| panic!("{hist}"));
    let kept: Vec<(&str, &str, &str, &str, &str)> = reply["tools"]
        .as_array()
        .unwrap_or_else(|| panic!("{reply}"))
        .iter()
        .map(|t| {
            (
                t["call_id"].as_str().unwrap(),
                t["tool_name"].as_str().unwrap(),
                t["step"].as_str().unwrap(),
                t["preview"].as_str().unwrap(),
                t["state"].as_str().unwrap(),
            )
        })
        .collect();
    assert_eq!(
        kept,
        [
            ("h-1", "search", "memory", "notes", "done"),
            ("f-1", "read", "reading_a_file", "plan.md", "failed")
        ],
        "{reply}"
    );
    assert!(
        reply["tools"]
            .as_array()
            .unwrap()
            .iter()
            .all(|t| t["ms"].is_u64()),
        "{reply}"
    );
    let user = hist["messages"]
        .as_array()
        .unwrap()
        .iter()
        .find(|m| m["role"] == "user")
        .unwrap();
    assert!(user.get("tools").is_none(), "{user}");
}

#[tokio::test]
async fn a_read_whose_result_line_comes_in_a_rewrite_is_a_source() {
    let c = TurnCtx::new("read_rewrite").await;
    let call = json!({"type": "message", "id": "t1", "message": {"role": "assistant", "timestamp": 1, "content": [{"type": "toolCall", "id": "f-1", "name": "read", "arguments": {"path": "plan.md"}}]}}).to_string();
    let result = result_line("r1", "f-1", "read", false);
    let frames = [
        json!({"type": "line", "line": call}),
        json!({"type": "read", "tool": "read", "call": "f-1", "kind": "file", "source": "/srv/work/plan.md", "text": "The plan.\n"}),
        json!({"type": "rewrite", "from": 0, "lines": [call, result], "size": call.len() + result.len() + 2}),
    ];
    c.post(&sending(&frames)).await;
    // The turn ends on a call, not a reply, so its message gets the one extra turn (lina#599).
    let ended = c.settled(2).await;
    assert!(ended.iter().all(|(_, s)| s == "complete"), "{ended:?}");
    let kept: Vec<(String, String, String)> = c.owner
        .query("SELECT s.origin, s.body, m.tool_call_id FROM memory.sources s JOIN talk.messages m USING (message_id) WHERE s.agent_id = 'alpha' AND s.kind = 'file'", &[])
        .await.unwrap().iter().map(|r| (r.get(0), r.get(1), r.get(2))).collect();
    assert_eq!(
        kept,
        [(
            "/srv/work/plan.md".into(),
            "The plan.\n".into(),
            "f-1".into()
        )]
    );
}

#[tokio::test]
async fn a_call_the_engine_never_answered_ends_failed_with_the_turn() {
    let c = TurnCtx::new("open_call").await;
    let call = json!({"type": "message", "id": "t1", "message": {"role": "assistant", "timestamp": 1, "content": [{"type": "toolCall", "id": "x-1", "name": "search", "arguments": {"query": "make"}}]}}).to_string();
    let stream = c
        .post(&format!(
            "send-and-die:{}",
            Value::Array(vec![json!({"type": "line", "line": call})])
        ))
        .await;
    let tools: Vec<(&str, &str)> = stream
        .iter()
        .filter(|(e, _)| e.starts_with("tool."))
        .map(|(e, d)| (e.as_str(), d["call_id"].as_str().unwrap()))
        .collect();
    assert_eq!(
        tools,
        [("tool.started", "x-1"), ("tool.failed", "x-1")],
        "{stream:?}"
    );
    let ended = stream.iter().position(|(e, _)| e == "tool.failed").unwrap();
    let error = stream
        .iter()
        .position(|(e, _)| e == "error")
        .expect("the turn failed");
    assert!(ended < error, "{stream:?}");
}

#[tokio::test]
async fn the_opening_say_carries_the_turns_notes_and_the_prompt_stays_the_stored_one() {
    let c = TurnCtx::new("notes").await;
    skill_md(&c.core.home, "tidy", "tidy", "Tidies the notes.");
    c.post(&replying("n1")).await;
    c.post(&replying("n2")).await;

    let says = c.of("say");
    assert_eq!(says.len(), 2, "{says:?}");
    let first = says[0]["notes"]
        .as_str()
        .expect("the opening say has notes");
    assert!(
        first.starts_with("Today is ") && first.contains("\nModel: test-model. Reasoning effort: "),
        "{first}"
    );
    assert!(
        first.contains("\n\n[LINA skills]\n") && first.contains("- tidy: Tidies the notes."),
        "{first}"
    );
    let second = says[1]["notes"].as_str().expect("each turn has notes");
    assert!(!second.contains("tidy"), "a skill is told once: {second}");
    let t = c.settled(2).await;
    let noted: i64 = c
        .scalar(
            "SELECT count(*) FROM talk.messages WHERE turn_id = $1 AND native ? 'skills'",
            &[&t[0].0],
        )
        .await;
    assert_eq!(noted, 1, "the note is a row of its turn");
    let stored: String = c
        .scalar(
            "SELECT system_prompt FROM talk.conversations WHERE agent_id = 'alpha'",
            &[],
        )
        .await;
    let opens = c.of("open");
    assert_eq!(opens.len(), 2);
    for open in opens {
        assert_eq!(open["system_prompt"], stored.as_str());
    }
}

#[tokio::test]
async fn the_skills_note_names_skill_view_and_tells_each_skill_once() {
    let database = support::database("engine_turn_skills_note");
    alpha(&database);
    let magpie = Magpie::answering(|_| Reply::Stream(vec!["Hi.".into()], None));
    let stand_in = StandIn::new("engine-turn", "skills-note");
    skill_md(&stand_in.home, "tidy", "tidy", "Tidies the notes.");
    // Each turn answers, so no message is left owed a turn of its own (lina#599) that a stopping core would race.
    let mut core = stand_in.core(&database, &magpie, &[]);
    post(&core, &replying("s1")).await;
    core.terminate();
    skill_md(&stand_in.home, "sort", "sort", "Sorts the notes.");

    let mut core = stand_in.core(&database, &magpie, &[]);
    post(&core, &replying("s2")).await;
    post(&core, &replying("s3")).await;
    core.terminate();

    let says = stand_in.of("say");
    assert_eq!(
        says.len(),
        3,
        "a say for each message and no other: {says:?}"
    );
    let first = says[0]["notes"]
        .as_str()
        .expect("the opening say has notes");
    assert!(
        first.contains("with skill_view(name)") && first.contains("- tidy: Tidies the notes."),
        "{first}"
    );
    let second = says[1]["notes"]
        .as_str()
        .expect("the say after a new skill has notes");
    assert!(
        !second.contains("tidy") && second.contains("- sort: Sorts the notes."),
        "{second}"
    );
    let again = says[2]["notes"].as_str().unwrap_or_default();
    assert!(
        !again.contains("tidy") && !again.contains("sort"),
        "the note told them again: {again}"
    );
}

#[tokio::test]
async fn a_message_during_a_turn_steers_it_and_one_after_this_opens_the_next() {
    let c = TurnCtx::new("steer").await;
    let holding = c.post("hold");
    tokio::pin!(holding);
    wait_talking(
        &mut holding,
        || !c.of("say").is_empty(),
        "the turn never reached the engine",
    )
    .await;

    let after = tokio::spawn(post_body(
        c.core.agents.clone(),
        json!({"parts": [{"type": "text", "text": sending(&[json!({"type": "line", "line": assistant_line("a1", Some(2), "Afterwards.")})])}], "after_this": true}),
    ));
    wait_until("the message after this was not queued", async || {
        (c.turns().await.len() >= 2).then_some(())
    })
    .await;
    let steered = c
        .post(&sending(&[
            json!({"type": "line", "line": assistant_line("s1", Some(1), "Steered.")}),
        ]))
        .await;
    let held = holding.await;
    let after = after.await.unwrap();

    assert_eq!(events(&steered), ["talk.started", "done"], "{steered:?}");
    assert_eq!(steered[0].1["delivery"], "steered");
    let completed: Vec<&Value> = held
        .iter()
        .filter(|(e, _)| e == "assistant.completed")
        .map(|(_, d)| &d["content"])
        .collect();
    assert_eq!(
        completed,
        ["Steered."],
        "the settled the steer crossed did not end the turn: {held:?}"
    );
    assert_eq!(
        events(&held)[events(&held).len() - 2..],
        ["run.completed", "done"]
    );
    assert_eq!(after[0].1["delivery"], "queued");
    assert!(
        after
            .iter()
            .any(|(e, d)| e == "assistant.completed" && d["content"] == "Afterwards."),
        "{after:?}"
    );
    let t = c.settled(2).await;
    assert!(t.iter().all(|(_, s)| s == "complete"), "{t:?}");
    let users: Vec<String> = c
        .col("SELECT content FROM talk.messages WHERE turn_id = $1 AND role = 'user' AND (native IS NULL OR native->'input' IS NOT NULL) ORDER BY message_id", &[&t[0].0])
        .await;
    assert_eq!(
        users.len(),
        2,
        "the steer is a row of the running turn: {users:?}"
    );
    let says = c.of("say");
    assert_eq!(says.len(), 3, "{says:?}");
    assert_eq!(
        (&says[1]["when"], &says[1]["text"]),
        (&json!("now"), &json!(users[1]))
    );
    assert!(says[1].get("notes").is_none() && says[2]["notes"].is_string());
}

#[tokio::test]
async fn each_usage_frame_is_a_model_call_row_and_the_last_is_the_turns() {
    let c = TurnCtx::new("usage").await;
    let failed = json!({"type": "usage", "model": "test-model", "input": 100, "output": 20, "cache_read": 30,
        "cache_write": 5, "cost": 0.01, "started_at": 1_767_225_600_000_u64, "duration_ms": 1500, "first_token_ms": 300, "failed": true});
    let answered = json!({"type": "usage", "model": "test-model", "input": 10, "output": 2, "cache_read": 0,
        "cache_write": 0, "started_at": 1_767_225_602_000_u64, "duration_ms": 800, "failed": false});
    let stream = c
        .post(&sending(&[
            failed,
            json!({"type": "line", "line": assistant_line("u1", Some(1_767_225_602_000), "Done.")}),
            answered,
        ]))
        .await;
    let t = c.settled(1).await;
    let calls: Vec<(String, i64, bool, i32, Option<i32>, Value)> = c.owner
        .query("SELECT purpose, (extract(epoch FROM started_at) * 1000)::bigint, failed, duration_ms, first_token_ms, usage FROM public.model_calls WHERE turn_id = $1 AND agent_id = 'alpha' ORDER BY started_at", &[&t[0].0])
        .await.unwrap().iter().map(|r| (r.get(0), r.get(1), r.get(2), r.get(3), r.get(4), r.get(5))).collect();
    let last = json!({"prompt_tokens": 10, "completion_tokens": 2, "total_tokens": 12, "prompt_tokens_details": {"cached_tokens": 0}});
    assert_eq!(
        calls,
        [
            (
                "turn".into(),
                1_767_225_600_000,
                true,
                1500,
                Some(300),
                json!({"prompt_tokens": 135, "completion_tokens": 20, "total_tokens": 155, "prompt_tokens_details": {"cached_tokens": 30}, "cost": 0.01})
            ),
            (
                "turn".into(),
                1_767_225_602_000,
                false,
                800,
                None,
                last.clone()
            ),
        ]
    );
    let usage: Value = c
        .scalar(
            "SELECT usage FROM talk.turns WHERE turn_id = $1",
            &[&t[0].0],
        )
        .await;
    assert_eq!(usage, last);
    assert_eq!(
        stream.iter().find(|(e, _)| e == "run.completed").unwrap().1["usage"],
        last
    );
}

#[tokio::test]
async fn an_answer_streams_in_bubbles_named_as_their_rows() {
    let c = TurnCtx::new("bubbles").await;
    let at = 1_767_225_600_000_u64;
    let piece = |text: &str| json!({"type": "piece", "answer": at.to_string(), "text": text});
    let stream = c
        .post(&sending(&[
            piece("One.\n\nT"),
            piece("wo."),
            json!({"type": "line", "line": assistant_line("b1", Some(at), "One.\n\nTwo.")}),
        ]))
        .await;
    let conv: Uuid = c
        .scalar(
            "SELECT conversation_id FROM talk.conversations WHERE agent_id = 'alpha'",
            &[],
        )
        .await;
    let ids: Vec<String> = (0..2)
        .map(|b| format!("agent:alpha:{}:{at}:{b}", conv.simple()))
        .collect();
    let started: Vec<&str> = stream
        .iter()
        .filter(|(e, _)| e == "message.started")
        .map(|(_, d)| d["message"]["id"].as_str().unwrap())
        .collect();
    assert_eq!(started, ids, "{stream:?}");
    let first_delta = stream
        .iter()
        .position(|(e, _)| e == "assistant.delta")
        .unwrap();
    let first_completed = stream
        .iter()
        .position(|(e, _)| e == "assistant.completed")
        .unwrap();
    assert!(
        first_delta < first_completed,
        "the text streams before the turn ends: {stream:?}"
    );
    let streamed: Vec<(String, String)> = stream
        .iter()
        .filter(|(e, _)| e == "assistant.completed")
        .map(|(_, d)| {
            (
                d["message_id"].as_str().unwrap().into(),
                d["content"].as_str().unwrap().into(),
            )
        })
        .collect();
    let hist = c.history().await;
    let shown: Vec<(String, String)> = hist["messages"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|m| m["role"] == "assistant")
        .map(|m| {
            (
                m["id"].as_str().unwrap().into(),
                m["content"].as_str().unwrap().into(),
            )
        })
        .collect();
    let expected = vec![
        (ids[0].clone(), "One.".into()),
        (ids[1].clone(), "Two.".into()),
    ];
    assert_eq!(streamed, expected);
    assert_eq!(shown, expected, "{hist}");
}

async fn scripted(name: &str, turns_val: Value) -> (String, usize) {
    let c = TurnCtx::new(name).await;
    c.post(&format!("script:{turns_val}")).await;
    let retries = c.of("retry").len();
    let (turn, state) = c.settled(1).await.remove(0);
    assert_eq!(state, "failed");
    let error = c
        .scalar("SELECT error FROM talk.turns WHERE turn_id = $1", &[&turn])
        .await;
    (error, retries)
}

#[tokio::test]
async fn a_failure_that_is_no_model_calls_is_not_retried_and_keeps_its_text() {
    let failed = json!({"type": "settled", "says": 1, "outcome": "failed", "error": {"message": "no key for the model", "model_call": false}});
    let (error, retries) = scripted("no_call", json!([[failed]])).await;
    assert_eq!((retries, error.as_str()), (0, "no key for the model"));
}

#[tokio::test]
async fn a_call_that_keeps_failing_is_attempted_three_times() {
    let (_, retries) = scripted(
        "spent",
        json!([[busy_frame()], [busy_frame()], [busy_frame()]]),
    )
    .await;
    assert_eq!(retries, 2);
}

#[tokio::test]
async fn a_failed_call_that_already_wrote_text_is_not_asked_again() {
    let frames = json!([
        {"type": "piece", "answer": "1", "text": "The build"},
        {"type": "usage", "model": "test-model", "input": 1, "output": 1, "cache_read": 0, "cache_write": 0, "started_at": 1, "duration_ms": 2, "failed": true},
        busy_frame(),
    ]);
    let (_, retries) = scripted("heard", json!([frames])).await;
    assert_eq!(retries, 0);
}

#[tokio::test]
async fn a_call_made_by_the_turns_last_words_stays_with_them() {
    let c = TurnCtx::new("tool_last_words").await;
    let said_and_called = json!({"type": "message", "id": "t1", "message": {"role": "assistant", "timestamp": 2, "content": [
        {"type": "text", "text": "Looking."},
        {"type": "toolCall", "id": "f-1", "name": "read", "arguments": {"path": "plan.md"}},
    ]}});
    c.post(&sending(&[
        json!({"type": "line", "line": assistant_line("t0", Some(1), "First.")}),
        line_frame(said_and_called),
        json!({"type": "line", "line": result_line("r1", "f-1", "read", false)}),
    ]))
    .await;
    // The turn ends on a call, not a reply, so its message gets the one extra turn (lina#599).
    c.settled(2).await;
    let hist = c.history().await;
    let steps = |text: &str| {
        hist["messages"]
            .as_array()
            .unwrap()
            .iter()
            .find(|m| m["content"] == text)
            .unwrap_or_else(|| panic!("{hist}"))
            .get("tools")
            .map(|t| {
                t.as_array()
                    .unwrap()
                    .iter()
                    .map(|t| t["call_id"].as_str().unwrap().to_owned())
                    .collect::<Vec<_>>()
            })
    };
    assert_eq!(steps("Looking."), Some(vec!["f-1".to_owned()]), "{hist}");
    assert_eq!(steps("First."), None, "{hist}");
}

#[tokio::test]
async fn a_search_and_a_page_read_keep_what_they_found_with_the_step() {
    let c = TurnCtx::new("tool_found").await;
    let calls = json!({"type": "message", "id": "t1", "message": {"role": "assistant", "timestamp": 1, "content": [
        {"type": "toolCall", "id": "s-1", "name": "web_search", "arguments": {"query": "quiet keyboards"}},
        {"type": "toolCall", "id": "p-1", "name": "read", "arguments": {"path": "https://example.com/k"}},
        {"type": "toolCall", "id": "p-2", "name": "read", "arguments": {"path": "https://example.org/a"}},
        {"type": "toolCall", "id": "s-2", "name": "web_search", "arguments": {"query": "nothing"}},
        {"type": "toolCall", "id": "f-1", "name": "read", "arguments": {"path": "plan.md"}},
    ]}});
    let result = |id: &str, call: &str, tool: &str, details: Value, error: bool| {
        json!({"type": "line", "line": json!({"type": "message", "id": id, "message": {"role": "toolResult", "toolCallId": call,
            "toolName": tool, "content": [{"type": "text", "text": "the full result"}], "details": details, "isError": error}}).to_string()})
    };
    let sources: Vec<Value> = (1..=4)
        .map(|i| json!({"title": format!("Keyboard {i}"), "url": format!("https://shop{i}.example/k"), "snippet": "what the page says"}))
        .collect();
    let mut sources = sources;
    // A parameter after the secret one: the typed words are masked on the way in, and a masked value runs up to the next delimiter.
    sources[0]["url"] = json!("https://owner:secret@shop1.example/k?access_token=secret&n=1");
    let stream = c
        .post(&sending(&[
            line_frame(calls),
            result("r1", "s-1", "web_search", json!({"response": {"sources": sources}}), false),
            result("r2", "p-1", "read", json!({"kind": "url", "url": "https://example.com/k", "finalUrl": "https://www.example.com/keyboards"}), false),
            result("r2b", "p-2", "read", json!({"kind": "url", "url": "https://example.org/a", "finalUrl": "https://example.org/a/"}), false),
            result("r3", "s-2", "web_search", json!({"response": {"sources": [{"title": "Never shown", "url": "https://x.example/"}]}}), true),
            result("r4", "f-1", "read", json!({"kind": "file"}), false),
            json!({"type": "line", "line": assistant_line("t2", Some(2), "Found three.")}),
        ]))
        .await;
    let pages = |found: &Value| -> Vec<(Option<String>, String)> {
        assert_eq!(found["trust"], "untrusted", "{found}");
        found["pages"]
            .as_array()
            .unwrap()
            .iter()
            .map(|p| {
                (
                    p["title"].as_str().map(str::to_owned),
                    p["url"].as_str().unwrap().to_owned(),
                )
            })
            .collect()
    };
    let searched = vec![
        (
            Some("Keyboard 1".to_owned()),
            "https://***:***@shop1.example/k?access_token=***&n=1".to_owned(),
        ),
        (
            Some("Keyboard 2".to_owned()),
            "https://shop2.example/k".to_owned(),
        ),
        (
            Some("Keyboard 3".to_owned()),
            "https://shop3.example/k".to_owned(),
        ),
    ];
    // A page read has no title: it keeps where a redirect took it, and nothing when it landed where it asked.
    let read = vec![(None, "https://www.example.com/keyboards".to_owned())];
    let ended = |call: &str| {
        stream
            .iter()
            .find(|(e, d)| e.starts_with("tool.") && e != "tool.started" && d["call_id"] == call)
            .map(|(_, d)| d.clone())
            .unwrap_or_else(|| panic!("{stream:?}"))
    };
    let started: Vec<(&str, &str)> = stream
        .iter()
        .filter(|(e, _)| e == "tool.started")
        .map(|(_, d)| (d["call_id"].as_str().unwrap(), d["step"].as_str().unwrap()))
        .collect();
    assert_eq!(
        started,
        [
            ("s-1", "searching_the_web"),
            ("p-1", "reading_a_page"),
            ("p-2", "reading_a_page"),
            ("s-2", "searching_the_web"),
            ("f-1", "reading_a_file")
        ],
        "{stream:?}"
    );
    assert_eq!(pages(&ended("s-1")["found"]), searched);
    assert_eq!(pages(&ended("p-1")["found"]), read);
    assert!(
        ["p-2", "s-2", "f-1"]
            .iter()
            .all(|call| ended(call).get("found").is_none()),
        "{stream:?}"
    );

    c.settled(1).await;
    let hist = c.history().await;
    let reply = hist["messages"]
        .as_array()
        .unwrap()
        .iter()
        .find(|m| m["content"] == "Found three.")
        .unwrap_or_else(|| panic!("{hist}"));
    let tools = reply["tools"]
        .as_array()
        .unwrap_or_else(|| panic!("{reply}"));
    let kept = |call: &str| {
        tools
            .iter()
            .find(|t| t["call_id"] == call)
            .unwrap_or_else(|| panic!("{reply}"))
    };
    assert_eq!(pages(&kept("s-1")["found"]), searched);
    assert_eq!(pages(&kept("p-1")["found"]), read);
    assert!(
        ["p-2", "s-2", "f-1"]
            .iter()
            .all(|call| kept(call).get("found").is_none()),
        "{reply}"
    );
    // The full result stays in the tool's row, where the model's context is read from.
    let rows: Vec<String> = c
        .owner
        .query(
            "SELECT content FROM talk.messages WHERE role = 'tool' ORDER BY message_id",
            &[],
        )
        .await
        .unwrap()
        .iter()
        .map(|r| r.get(0))
        .collect();
    assert_eq!(rows, ["the full result"; 5]);
}
