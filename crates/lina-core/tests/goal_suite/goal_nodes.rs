use std::time::Duration;

use crate::common::*;
use lina_core::nodes::{FailingTool, Failure, FailureKind};

const NO_MACHINE: &str = "   run 1: queued; no machine can take it";
const QUEUED: &str = "   run 1: queued";
const REFUSED: &str = "no joined machine offers the tool codex as proven; the proven tools: claude. Name one of them, or leave tool out";

fn local_session(req: &Request) -> &'static str {
    if req.body["tools"].as_array().is_none_or(Vec::is_empty) {
        "sentence"
    } else {
        session(req)
    }
}
fn asked_goal(m: &Magpie) -> Vec<Request> {
    m.requests()
        .into_iter()
        .filter(|r| local_session(r) == "goal")
        .collect()
}
fn run_lines(d: &str) -> Vec<&str> {
    d.lines().filter(|l| l.starts_with("   run ")).collect()
}
fn digest_of(m: &Magpie, n: usize) -> String {
    content(&messages(&asked_goal(m)[n])[0])
}
fn add(tool: &str) -> Value {
    json!({"title": "Collect vendors", "purpose": "Find the vendors", "done_when": "RESULT.md names vendors.md", "kind": "other", "brief": "Collect five vendors.", "tool": tool})
}

#[tokio::test]
async fn a_digest_says_each_queued_run_has_no_machine_until_one_can_take_it() {
    let (db, s) = store("goal_no_machine").await;
    let tasks = [
        new_task("Collect vendors", other()),
        new_task("Collect prices", other()),
    ];
    let (goal, conv, _) = open_goal(&s, "alpha", "Find chair vendors", "do it well", &tasks).await;
    let replies = vec![
        ("app", goal_tell(goal)),
        ("app", text("I passed that on.")),
        ("goal", text("Both wait.")),
        ("app", goal_tell(goal)),
        ("app", text("I passed that on too.")),
        ("goal", text("A machine can take them.")),
    ];
    let m = Magpie::keyed(local_session, replies);
    let core = driver(&db, &m);
    let wait = ["queued: Collect vendors", "queued: Collect prices"];
    reads(&s, goal, Reading::Waiting, &wait).await;

    talk(&core, "Also name each vendor's city.").await;
    until("the goal session was not woken", async || {
        asked_goal(&m).len() == 1
    })
    .await;
    let d0 = digest_of(&m, 0);
    assert_eq!(run_lines(&d0), [NO_MACHINE, NO_MACHINE], "{d0}");
    wait_settled(&s, conv).await;

    join_machine(&s, "box", &["claude"], &[]).await;
    talk(&core, "And each vendor's lead time.").await;
    until("the goal session was not woken again", async || {
        asked_goal(&m).len() == 2
    })
    .await;
    let d1 = digest_of(&m, 1);
    assert_eq!(run_lines(&d1), [QUEUED, QUEUED], "{d1}");
}

#[tokio::test]
async fn a_goal_digest_names_a_failing_tool_a_planned_task_needs() {
    let (db, s) = store("goal_failing_tool").await;
    let (goal, _, _) = one_task(&s).await;
    shared(&s, async |tx| {
        let machine =
            nodes::machine_invite(tx, "box", &alpha(), "box-code", Duration::from_secs(600))
                .await?
                .unwrap();
        let f = |tool: &str, kind: FailureKind, tail: &str| FailingTool {
            tool: tool.into(),
            failure: Failure {
                kind,
                exit_code: Some(1),
                tail: tail.into(),
            },
        };
        let list = [
            f("claude", FailureKind::NoToken, ""),
            f("codex", FailureKind::Version, ""),
        ];
        nodes::machine_tools(tx, machine, &list).await
    })
    .await;
    let replies = vec![
        ("app", goal_tell(goal)),
        ("app", text("Passed on.")),
        ("goal", text("The tool fails.")),
    ];
    let m = Magpie::keyed(local_session, replies);
    let core = driver(&db, &m);
    reads(&s, goal, Reading::Waiting, &["queued: Collect vendors"]).await;

    talk(&core, "Hello.").await;
    until("the goal session was not woken", async || {
        asked_goal(&m).len() == 1
    })
    .await;
    let d = digest_of(&m, 0);
    let has = d
        .lines()
        .any(|l| l.starts_with("- claude on box: no_token, exit 1, since ") && l.ends_with('Z'));
    assert!(has, "{d}");
    assert!(!d.contains("codex"), "{d}");
}

#[tokio::test]
async fn a_plan_and_a_re_route_name_only_a_tool_a_joined_machine_offers_as_proven() {
    let (db, s) = store("goal_proven_tool").await;
    let (machine, _) = join_machine(&s, "box", &["claude"], &[]).await;
    let failure = Failure {
        kind: FailureKind::NoToken,
        exit_code: Some(1),
        tail: "not signed in".into(),
    };
    let failing = [FailingTool {
        tool: "codex".into(),
        failure,
    }];
    shared(&s, async |tx| {
        nodes::machine_tools(tx, machine, &failing).await
    })
    .await;
    let (goal, _, _) = open_goal(&s, "alpha", "Find chair vendors", "do it well", &[]).await;
    let drop_add =
        json!({"drop": [{"task": 1, "why": "claude's runs failed"}], "add": [add("codex")]});
    let m = keyed(vec![
        ("goal", call("plan", json!({"add": [add("codex")]}))),
        ("goal", call("plan", json!({"add": [add("claude")]}))),
        ("goal", call("plan", drop_add)),
        ("goal", text("Task 1 stays with claude.")),
    ]);
    let _core = driver(&db, &m);
    wait_asked(&m, "goal", 4).await;

    let exp = [
        json!({"error": REFUSED}),
        json!({"tasks": [{"n": 1, "title": "Collect vendors"}]}),
        json!({"error": REFUSED}),
    ];
    assert_eq!(tool_results(&asked(&m, "goal")[3]), exp);
    let tsql = "SELECT n, tool, state FROM goals.tasks WHERE goal_id = $1 ORDER BY n";
    let tasks: Vec<(i32, Option<String>, String)> = query(&s, tsql, &[&goal.0])
        .await
        .iter()
        .map(|r| (r.get(0), r.get(1), r.get(2)))
        .collect();
    assert_eq!(tasks, [(1, Some("claude".into()), "planned".into())]);
}

#[tokio::test]
async fn a_digest_says_which_proven_tool_reads_the_web_on_which_machine() {
    let (db, s) = store("goal_web").await;
    for (name, tools, web) in [
        ("desk", &["claude"][..], &[][..]),
        ("open", &["cursor"][..], &["cursor"][..]),
        ("shut", &["cursor"][..], &[][..]),
        ("side", &["transcribe"][..], &["transcribe"][..]),
    ] {
        join_machine(&s, name, tools, web).await;
    }
    open_goal(&s, "alpha", "Find chair vendors", "do it well", &[]).await;
    let m = keyed(vec![("goal", text("I see which tools read the web."))]);
    let _core = driver(&db, &m);
    wait_asked(&m, "goal", 1).await;

    let body = digest(&m, 0);
    let tools = body
        .split_once("Proven tools:\n")
        .map(|(_, rest)| {
            rest.lines()
                .take_while(|l| l.starts_with("- "))
                .collect::<Vec<_>>()
        })
        .unwrap_or_default();
    let exp = [
        "- claude on desk, reads the web",
        "- cursor on open, reads the web",
        "- cursor on shut",
        "- transcribe on side",
    ];
    assert_eq!(tools, exp, "{body}");
}
