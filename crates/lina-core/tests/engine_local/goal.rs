//! A goal's turn on the engine (lina#106).

use std::fs;

use lina_core::goals;
use lina_core::store::{AgentId, Store};
use serde_json::{Value, json};
use tokio_postgres::Client;
use uuid::Uuid;

use super::magpie::{Magpie, Reply};
use super::server::{Core, GOAL_DRIVER_ON, TOKEN};
use super::support::{self, Database};
use super::{
    StandIn, WAIT, alpha, answer_frame, api, client, col, line_frame, owner_client, scalar,
    skill_md, wait_until,
};

const GOAL_TOOLS: [&str; 13] = [
    "goal_set",
    "notice",
    "open",
    "plan",
    "report",
    "run_note",
    "search",
    "secrets",
    "todo_close",
    "todo_open",
    "todo_prepare",
    "verify",
    "work_list",
];

struct Fixture {
    database: Database,
    magpie: Magpie,
    owner: Client,
    conversation: Uuid,
    stand_in: StandIn,
}

async fn fixture(name: &str) -> Fixture {
    let stand_in = StandIn::new("engine-goal", name);
    skill_md(&stand_in.home, "tidy", "tidy-notes", "Tidies the notes.");
    let database = support::database(&format!("engine_goal_{name}"));
    alpha(&database);
    let owner = owner_client(&database).await;
    let conversation: Uuid = owner
        .query_one(
            "INSERT INTO talk.conversations (conversation_id, agent_id, kind, system_prompt)
             VALUES (gen_random_uuid(), 'alpha', 'goal', 'You drive one goal of alpha.') RETURNING conversation_id",
            &[],
        )
        .await
        .unwrap()
        .get(0);
    let store = Store::connect(&database.app_dsn(), 2).await.unwrap();
    store
        .shared(async |tx| {
            goals::goal_open(
                tx,
                &AgentId::new("alpha"),
                conversation,
                "Find chair vendors",
                "Five vendors.",
                None,
                None,
            )
            .await
        })
        .await
        .unwrap();
    Fixture {
        database,
        magpie: Magpie::answering(|_| Reply::Stream(vec!["Noted.".into()], None)),
        owner,
        conversation,
        stand_in,
    }
}

impl Fixture {
    fn core(&self, args: &[&str]) -> Core {
        self.stand_in.core(&self.database, &self.magpie, args)
    }

    async fn ended(&self, count: usize) -> Vec<(Uuid, String)> {
        wait_until("the turns never ended", async || {
            let turns: Vec<(Uuid, String)> = self
                .owner
                .query(
                    "SELECT turn_id, state FROM talk.turns WHERE conversation_id = $1 ORDER BY seq",
                    &[&self.conversation],
                )
                .await
                .unwrap()
                .iter()
                .map(|r| (r.get(0), r.get(1)))
                .collect();
            (turns.len() >= count
                && turns[..count]
                    .iter()
                    .all(|(_, s)| s != "queued" && s != "running"))
            .then_some(turns)
        })
        .await
    }

    async fn rows(&self, turn: Uuid, role: &str) -> Vec<String> {
        col(&self.owner, "SELECT content FROM talk.messages WHERE turn_id = $1 AND role = $2 ORDER BY message_id", &[&turn, &role]).await
    }

    async fn count(&self, sql: &str) -> i64 {
        scalar(&self.owner, sql, &[&self.conversation]).await
    }
}

fn answered(id: &str, ts: u64, text: &str) -> Value {
    answer_frame(id, Some(ts), text)
}

fn arguments(tool: &str) -> Value {
    match tool {
        "goal_set" => json!({"title": "Find office chair vendors"}),
        "notice" => json!({"line": "The goal is planned."}),
        "open" => json!({"ref": "no-such-ref"}),
        "plan" => {
            json!({"add": [{"title": "Collect vendors", "purpose": "Vendors to choose from", "done_when": "RESULT.md names vendors.md", "kind": "other", "brief": "Collect vendors."}]})
        }
        "report" => {
            json!({"title": "Vendors", "summary": "None yet", "body": "No vendor yet.", "line": "No vendor yet"})
        }
        "run_note" => json!({"task": 1, "words": "Look at the notes first."}),
        "search" => json!({"query": "vendors"}),
        "secrets" => json!({"action": "list"}),
        "todo_close" => json!({"todo": "no-such-todo", "answer": "done", "source": "the notes"}),
        "todo_open" => json!({"what": "Name a budget", "why": "The vendors differ by price."}),
        "todo_prepare" => json!({"todo": "no-such-todo", "line": "The vendors are listed."}),
        "verify" => json!({"task": 1, "verdict": "accept", "note": "Read the result."}),
        "work_list" => json!({}),
        other => panic!("no arguments for the goal tool {other}"),
    }
}

#[tokio::test]
async fn a_woken_goal_runs_on_a_new_engine_session_each_time_and_keeps_rows_without_lines() {
    let f = fixture("wake").await;
    f.stand_in.next(&[
        answered("a1", 1_767_225_600_000, "One.\n\nTwo."),
        json!({"type": "usage", "model": "test-model", "input": 10, "output": 2, "cache_read": 0,
            "cache_write": 0, "started_at": 1_767_225_600_000_u64, "duration_ms": 800, "failed": false}),
    ]);
    f.owner
        .execute(
            "UPDATE talk.conversations SET stale = true WHERE conversation_id = $1",
            &[&f.conversation],
        )
        .await
        .unwrap();
    let _core = f.core(GOAL_DRIVER_ON);
    let turns = f.ended(2).await;

    assert_eq!(
        (turns[0].1.as_str(), turns[1].1.as_str()),
        ("complete", "complete")
    );
    let says = f.stand_in.of("say");
    let digest = f.rows(turns[0].0, "user").await.remove(0);
    assert!(digest.starts_with("[LINA goal]"), "{digest}");
    assert!(digest.contains("Goal: Find chair vendors"), "{digest}");
    assert!(digest.contains("Why you are woken:"), "{digest}");
    assert_eq!(says[0]["text"], digest.as_str());
    for say in &says[..2] {
        let notes = say["notes"].as_str().unwrap();
        assert!(notes.contains("- tidy: Tidies the notes."), "{notes}");
        assert!(!notes.contains("Goal: Find chair vendors"), "{notes}");
    }
    let mut offered = f.stand_in.tools();
    offered.sort();
    assert_eq!(offered, GOAL_TOOLS);
    assert_eq!(f.rows(turns[0].0, "assistant").await, ["One.\n\nTwo."]);
    assert_eq!(
        f.count("SELECT count(*) FROM talk.session_lines WHERE conversation_id = $1")
            .await,
        0
    );
    assert_eq!(fs::read_to_string(&f.stand_in.record).unwrap(), "[]");
    let purposes: Vec<String> = col(
        &f.owner,
        "SELECT purpose FROM public.model_calls WHERE turn_id = $1",
        &[&turns[0].0],
    )
    .await;
    assert_eq!(purposes, ["goal_turn"]);
}

#[tokio::test]
async fn a_goal_turn_hears_the_library_names_a_task_may_carry_and_plan_takes_no_other() {
    let f = fixture("library").await;
    let plan = |name: &str| {
        let mut p = arguments("plan");
        p["add"][0]["skills"] = json!([name]);
        json!({"type": "tool_call", "id": format!("p-{name}"), "call": format!("p-{name}"), "tool": "plan", "arguments": p})
    };
    f.stand_in.next(&[plan("tidy-notes"), plan("tidy")]);
    let _core = f.core(GOAL_DRIVER_ON);
    f.ended(1).await;

    let notes = f.stand_in.of("say")[0]["notes"]
        .as_str()
        .unwrap()
        .to_owned();
    assert!(notes.contains("\n- tidy: Tidies the notes."), "{notes}");
    assert!(notes.contains("a task in plan may carry"), "{notes}");
    assert_eq!(f.stand_in.answer("p-tidy-notes")["is_error"], true);
    assert_eq!(f.stand_in.answer("p-tidy")["is_error"], false);
}

#[tokio::test]
async fn each_goal_tool_answers_a_goal_turn_does_no_work_itself_and_the_persons_words_join_the_digest()
 {
    let f = fixture("tools").await;
    let mut frames: Vec<Value> = GOAL_TOOLS
        .iter()
        .map(|t| json!({"type": "tool_call", "id": format!("h-{t}"), "call": format!("h-{t}"), "tool": t, "arguments": arguments(t)}))
        .collect();
    let notes = f.stand_in.home.join("skills/tidy/SKILL.md");
    frames.extend([
        json!({"type": "ask", "id": "a-bash", "call": "a-bash", "tool": "bash", "arguments": {"command": "ls"}, "tier": "exec"}),
        json!({"type": "ask", "id": "a-write", "call": "a-write", "tool": "write", "arguments": {}, "tier": "write", "targets": [f.stand_in.home.join("made")]}),
        json!({"type": "ask", "id": "a-read", "call": "a-read", "tool": "read", "arguments": {}, "tier": "read", "targets": [notes]}),
    ]);
    f.stand_in.next(&frames);
    let mut core = f.core(GOAL_DRIVER_ON);
    f.ended(1).await;
    core.terminate();

    for tool in GOAL_TOOLS {
        let answer = f.stand_in.answer(&format!("h-{tool}"));
        let text = answer["text"].as_str().unwrap();
        assert!(!text.contains("does not exist"), "{tool}: {text}");
        let result: Value = serde_json::from_str(text).unwrap();
        assert_eq!(answer["is_error"], result.get("error").is_some(), "{tool}");
    }
    for id in ["h-plan", "h-notice", "h-todo_open", "h-goal_set"] {
        assert_eq!(
            f.stand_in.answer(id)["is_error"],
            false,
            "{}",
            f.stand_in.answer(id)
        );
    }
    for id in ["a-bash", "a-write"] {
        let v = f.stand_in.answer(id);
        assert_eq!(v["verdict"], "block", "{v}");
        assert!(
            v["reason"]
                .as_str()
                .unwrap()
                .contains("never does the work itself"),
            "{v}"
        );
    }
    assert_eq!(f.stand_in.answer("a-read")["verdict"], "allow");

    let todo: Uuid = scalar(
        &f.owner,
        "SELECT item_id FROM goals.items WHERE conversation_id = $1 LIMIT 1",
        &[&f.conversation],
    )
    .await;
    let before = f.ended(1).await.len();
    f.owner.execute("UPDATE talk.turns SET state = 'interrupted' WHERE conversation_id = $1 AND state IN ('queued', 'running')", &[&f.conversation]).await.unwrap();
    let said = f.stand_in.of("say").len();
    let core = f.core(&[]);
    f.stand_in
        .next(&[answered("a2", 1_767_225_700_000, "Noted.")]);
    let resp = client()
        .post(format!("{}/goals/items/{todo}/talk", api(&core)))
        .header("x-lina-token", TOKEN)
        .json(&json!({"parts": [{"type": "text", "text": "Under two hundred."}]}))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 200);
    let stream = tokio::time::timeout(WAIT, resp.text())
        .await
        .unwrap()
        .unwrap();
    assert!(stream.contains("event: run.completed"), "{stream}");

    let turns = f.ended(before + 1).await;
    let rows = f.rows(turns.last().unwrap().0, "user").await;
    assert_eq!(rows.len(), 3, "{rows:?}");
    assert!(rows[2].starts_with("[LINA skills]"), "{rows:?}");
    assert!(rows[0].starts_with("[LINA goal]"), "{rows:?}");
    assert!(rows[1].ends_with("Under two hundred."), "{rows:?}");
    assert_eq!(
        f.stand_in.of("say")[said]["text"],
        rows[..2].join("\n\n").as_str()
    );
}

#[tokio::test]
async fn a_running_goal_turn_is_said_the_persons_words_before_its_next_step() {
    let f = fixture("hears").await;
    let words = "Only vendors that deliver to Berlin.";
    let gate = f.stand_in.home.join("gate");
    f.stand_in.next(&[
        json!({"type": "wait", "file": gate}),
        json!({"type": "tool_call", "id": "h-list", "call": "h-list", "tool": "work_list", "arguments": arguments("work_list")}),
    ]);
    let mut core = f.core(GOAL_DRIVER_ON);
    wait_until("the goal was not woken", async || {
        (!f.stand_in.of("say").is_empty()).then_some(())
    })
    .await;
    let goal: Uuid = scalar(
        &f.owner,
        "SELECT item_id FROM goals.items WHERE conversation_id = $1 AND kind = 'goal'",
        &[&f.conversation],
    )
    .await;
    let said: i64 = f.owner.query_one(
        "WITH app AS (INSERT INTO talk.conversations (conversation_id, agent_id, kind, system_prompt) VALUES (gen_random_uuid(), 'alpha', 'app', 'You are alpha.') RETURNING conversation_id)
         INSERT INTO talk.messages (uid, source, agent_id, conversation_id, role, speaker, scope, content, content_sha256, ts, native)
         SELECT 'alpha:said', 'agent', 'alpha', conversation_id, 'user', 'owner', 'agent', $1, 'x', now(), $2 FROM app RETURNING message_id",
        &[&format!("[LINA app] 2026-01-01 10:00 UTC\n\n{words}"), &json!({"ref": {"kind": "item", "id": goal.to_string()}})],
    ).await.unwrap().get(0);
    fs::write(&gate, "").unwrap();

    let turns = f.ended(1).await;
    core.terminate();

    let says = f.stand_in.of("say");
    let steers: Vec<&Value> = says
        .iter()
        .filter(|s| s["text"].as_str().unwrap().starts_with("[LINA note]"))
        .collect();
    assert_eq!(steers.len(), 1, "{says:?}");
    let note = steers[0]["text"].as_str().unwrap();
    assert_eq!(steers[0]["when"], "now");
    assert!(
        note.ends_with(&format!(
            "The person said about this goal:\n- message {said}: {words}"
        )),
        "{note}"
    );
    assert!(steers[0].get("notes").is_none(), "{}", steers[0]);
    let sent = f.stand_in.sent_raw();
    let at = |n: &str| sent.find(n).unwrap_or_else(|| panic!("no {n}: {sent}"));
    assert!(
        at("The person said about this goal") < at(r#""type":"tool_result""#),
        "{sent}"
    );
    assert_eq!(turns[0].1, "complete");
    let rows = f.rows(turns[0].0, "user").await;
    assert_eq!(rows.last().map(String::as_str), Some(note), "{rows:?}");
    let told: Option<String> = scalar(
        &f.owner,
        "SELECT native ->> 'told' FROM talk.messages WHERE message_id = $1",
        &[&said],
    )
    .await;
    assert_eq!(told, Some(turns[0].0.to_string()));
}

#[tokio::test]
async fn two_wakes_whose_lines_repeat_an_id_each_keep_their_rows() {
    let f = fixture("repeat").await;
    let result = json!({"type": "message", "id": "5eed5eed", "message": {"role": "toolResult", "toolCallId": "c1", "toolName": "search", "content": [{"type": "text", "text": "found"}], "isError": false}});
    f.stand_in.every(&[
        json!({"type": "line", "line": result.to_string()}),
        answered("a1", 1_767_225_600_000, "Looked."),
    ]);
    let _core = f.core(GOAL_DRIVER_ON);
    let turns = f.ended(2).await;
    for (turn, _) in &turns[..2] {
        assert_eq!(f.rows(*turn, "tool").await, ["found"]);
        assert_eq!(f.rows(*turn, "assistant").await, ["Looked."]);
    }
}

#[tokio::test]
async fn a_goal_turn_that_repeats_a_call_gets_a_warning_then_refusals_and_ends() {
    let f = fixture("tally").await;
    let frames: Vec<Value> = (1..=5)
        .map(|i| json!({"type": "tool_call", "id": format!("r{i}"), "call": format!("r{i}"), "tool": "work_list", "arguments": {}}))
        .collect();
    f.stand_in.next(&frames);
    let mut core = f.core(GOAL_DRIVER_ON);
    let turns = f.ended(1).await;
    core.terminate();

    assert_eq!(turns[0].1, "failed");
    let cause: String = f
        .owner
        .query_one(
            "SELECT cause FROM talk.turns WHERE turn_id = $1",
            &[&turns[0].0],
        )
        .await
        .unwrap()
        .get(0);
    assert_eq!(cause, "repeated");
    for id in ["r1", "r2"] {
        assert!(f.stand_in.answer(id).get("note").is_none(), "{id}");
    }
    let third = f.stand_in.answer("r3");
    assert!(
        third["note"].as_str().unwrap().contains("will not run"),
        "{third}"
    );
    for id in ["r4", "r5"] {
        let refused = f.stand_in.answer(id);
        assert_eq!(refused["is_error"], true, "{refused}");
        assert!(
            refused["text"].as_str().unwrap().contains("did not run"),
            "{refused}"
        );
    }
    let sent = f.stand_in.sent();
    let at = |kind: &str, id: Option<&str>| {
        sent.iter()
            .position(|s| s["type"] == kind && id.is_none_or(|id| s["id"] == id))
            .unwrap_or_else(|| panic!("the core sent no {kind}"))
    };
    assert!(
        at("tool_result", Some("r5")) < at("stop", None),
        "the refusal goes before the stop"
    );
}

/// What the core sent when repeats ended a goal's turn, once the stand-in has read the stop (it settles only then).
async fn sent_when_repeats_end(f: &Fixture, frames: &[Value]) -> Vec<Value> {
    let mut frames = frames.to_vec();
    frames.push(json!({"type": "wait", "for": "stop"}));
    f.stand_in.next(&frames);
    let mut core = f.core(GOAL_DRIVER_ON);
    let turns = f.ended(1).await;
    core.terminate();
    assert_eq!(turns[0].1, "failed");
    f.stand_in.sent()
}

fn position(sent: &[Value], kind: &str, id: Option<&str>) -> usize {
    sent.iter()
        .position(|s| s["type"] == kind && id.is_none_or(|id| s["id"] == id))
        .unwrap_or_else(|| panic!("the core sent no {kind}: {sent:?}"))
}

#[tokio::test]
async fn a_turn_the_repeats_end_holds_the_engine_before_the_refused_call_is_answered() {
    let f = fixture("hold_call").await;
    let frames: Vec<Value> = (1..=5)
        .map(|i| json!({"type": "tool_call", "id": format!("r{i}"), "call": format!("r{i}"), "tool": "work_list", "arguments": {}}))
        .collect();
    let sent = sent_when_repeats_end(&f, &frames).await;
    let (hold, refusal, stop) = (
        position(&sent, "hold", None),
        position(&sent, "tool_result", Some("r5")),
        position(&sent, "stop", None),
    );
    assert!(hold < refusal && refusal < stop, "{sent:?}");
    assert_eq!(f.stand_in.of("hold").len(), 1);
}

#[tokio::test]
async fn a_turn_the_repeats_end_holds_the_engine_before_the_refused_ask_is_answered() {
    let f = fixture("hold_ask").await;
    let frames: Vec<Value> = (1..=5)
        .map(|i| json!({"type": "ask", "id": format!("r{i}"), "call": format!("r{i}"), "tool": "write", "arguments": {"file_path": "a.txt"}, "tier": "write"}))
        .collect();
    let sent = sent_when_repeats_end(&f, &frames).await;
    let (hold, refusal, stop) = (
        position(&sent, "hold", None),
        position(&sent, "verdict", Some("r5")),
        position(&sent, "stop", None),
    );
    assert!(hold < refusal && refusal < stop, "{sent:?}");
    assert_eq!(f.stand_in.of("hold").len(), 1);
}

#[tokio::test]
async fn a_turn_the_repeats_end_at_calls_no_gate_saw_holds_the_engine_before_the_stop() {
    let f = fixture("hold_lines").await;
    let ids: Vec<String> = (1..=5).map(|i| format!("u{i}")).collect();
    let calls: Vec<Value> = ids
        .iter()
        .map(|id| json!({"type": "toolCall", "id": id, "name": "no_such_tool", "arguments": {"x": 1}}))
        .collect();
    let mut frames = vec![line_frame(
        json!({"type": "message", "id": "t1", "message": {"role": "assistant", "timestamp": 1, "content": calls}}),
    )];
    for id in &ids {
        frames.push(
            json!({"type": "unasked", "call": id, "tool": "no_such_tool", "arguments": {"x": 1}}),
        );
        frames.push(line_frame(json!({"type": "message", "id": format!("l-{id}"), "message": {"role": "toolResult", "toolCallId": id, "toolName": "no_such_tool", "content": [{"type": "text", "text": "unknown tool"}], "isError": true}})));
    }
    let sent = sent_when_repeats_end(&f, &frames).await;
    assert!(
        position(&sent, "hold", None) < position(&sent, "stop", None),
        "{sent:?}"
    );
    assert_eq!(f.stand_in.of("hold").len(), 1);
}
