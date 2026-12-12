use std::path::PathBuf;
use std::sync::mpsc::channel;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use crate::common::*;
use crate::opening;
use lina_core::goals::{Answer, Check};
use lina_core::store::OwnerStore;
use reqwest::StatusCode;
use tokio::net::TcpListener;
use tokio::sync::oneshot;
use tokio::task::JoinHandle;
use tokio_postgres::{Client, NoTls};

const NOTES: &str = "result: done\nstands: Five vendors are listed.\nnext: Pick one.\nartifacts: notes.md\n\nSee the file.";
const BLOCKED: &str = "result: blocked\nstands: The vendors' site was down.\nnext: Try again later.\n\nNothing was read.";
const NOT_UPLOADED: &str = "exit: notes.md was not uploaded";
const DELIVERY: &str = "Also give me each vendor's delivery time.";
const BERLIN: &str = "Only vendors that deliver to Berlin.";
const VENDORS_DONE: &str = "Five chair vendors are listed.";
const QUEUED_VENDORS: &str = "queued: Collect vendors";

async fn turns(s: &Store, conv: Uuid) -> Vec<(String, String)> {
    let q = "SELECT turn_id::text, state FROM talk.turns WHERE conversation_id = $1 ORDER BY seq";
    srows2(s, "alpha", q, &[&conv]).await
}
async fn turn_states(s: &Store, conv: Uuid) -> Vec<String> {
    turns(s, conv).await.into_iter().map(|(_, st)| st).collect()
}
async fn persons(s: &Store) -> Vec<(String, Value)> {
    let q = "SELECT conversation_id, coalesce(native, '{}') FROM talk.messages WHERE role = 'user' AND speaker = 'owner' ORDER BY message_id";
    srows2(s, "alpha", q, &[]).await
}
async fn said_id(s: &Store, w: &str) -> i64 {
    let q = "SELECT message_id FROM talk.messages WHERE role = 'user' AND speaker = 'owner' AND strpos(content, $1) > 0";
    sq1(s, "alpha", q, &[&w]).await
}
async fn live(s: &Store, goal: GoalId) -> usize {
    let st = ["queued", "running"];
    let r = goal_runs(s, goal).await;
    r.iter().filter(|x| st.contains(&x.state.as_str())).count()
}
async fn open_office(
    name: &str,
    all_claude: bool,
    replies: Vec<(&'static str, Reply)>,
) -> (
    Database,
    Store,
    GoalId,
    Uuid,
    Vec<TaskId>,
    Magpie,
    Core,
    Runner,
) {
    let (db, s) = store(name).await;
    let (_, tok) = invite_join(&s, "box").await;
    let tasks: Vec<_> = ["Chairs", "Desks", "Lamps", "Shelves"]
        .iter()
        .enumerate()
        .map(|(at, t)| {
            let tl = if all_claude || at == 0 {
                "claude"
            } else {
                "codex"
            };
            NewTask {
                tool: Some(tl.into()),
                ..new_task(t, other())
            }
        })
        .collect();
    let (goal, conv, tasks) =
        open_goal(&s, "alpha", "Equip the office", "do it well", &tasks).await;
    let m = keyed(replies);
    let core = driver(&db, &m);
    let r = Runner::new(&core, &tok);
    let wait = [
        "queued: Chairs",
        "queued: Desks",
        "queued: Lamps",
        "to start: Shelves",
    ];
    reads(&s, goal, Reading::Waiting, &wait).await;
    (db, s, goal, conv, tasks, m, core, r)
}
async fn assert_wake_said(m: &Magpie, s: &Store, wake: usize, lines: &[&str]) {
    let first = wake_msg(m, wake);
    let mut exp = String::from("The person said about this goal:");
    for w in lines {
        exp.push_str(&format!("\n- message {}: {w}", said_id(s, w).await));
    }
    assert!(first.contains(&exp), "{first}");
}
async fn tell_init(
    name: &str,
    extra: impl FnOnce(GoalId) -> Vec<(&'static str, Reply)>,
) -> (Database, Store, GoalId, Uuid, Magpie, Core) {
    let (db, s) = store(name).await;
    let (goal, conv, _) = one_task(&s).await;
    let mut replies = vec![("app", goal_tell(goal)), ("app", text("I passed that on."))];
    replies.extend(extra(goal));
    let m = keyed(replies);
    let core = driver(&db, &m);
    reads(&s, goal, Reading::Waiting, &[QUEUED_VENDORS]).await;
    (db, s, goal, conv, m, core)
}
async fn finish_two_tells(
    core: &Core,
    m: &Magpie,
    s: &Store,
    conv: Uuid,
    wake: usize,
    exp: &[&str],
) {
    talk(core, BERLIN).await;
    wait_asked(m, "goal", wake + 1).await;
    assert_wake_said(m, s, wake, &[DELIVERY, BERLIN]).await;
    wait_settled(s, conv).await;
    let t = turns(s, conv).await;
    let states: Vec<_> = t.iter().map(|(_, st)| st.as_str()).collect();
    assert_eq!(states, exp);
    let last = &t.last().unwrap().0;
    let told: Vec<_> = persons(s)
        .await
        .into_iter()
        .map(|(_, n)| n["told"].clone())
        .collect();
    assert_eq!(told, [json!(last), json!(last)]);
}
async fn stopped_setup(name: &str) -> (Database, Store, GoalId, Uuid) {
    let (db, s) = store(name).await;
    let (goal, conv, _) = one_task(&s).await;
    assert!(
        shared(&s, async |tx| goals::goal_stop(
            tx,
            goal,
            "it used its 40 runs"
        )
        .await)
        .await
    );
    (db, s, goal, conv)
}

#[tokio::test]
async fn a_goal_sessions_prompt_is_a_conversations_then_goal_md() {
    let open = gopen(
        "Find chair vendors",
        "Chairs to choose from",
        "Five office chair vendors.",
    );
    let replies = vec![
        ("app", open),
        ("app", text("The goal is open.")),
        ("goal", text("Nothing to plan yet.")),
    ];
    let msg = "Find me five office chair vendors.";
    let (_db, _s, m, _core) = boot_talk("goal_prompt", replies, msg, "goal", 1).await;
    let base = [
        include_str!("../../../../library/base/how-lina-works.md"),
        include_str!("../../../../library/base/talking-to-the-person.md"),
        include_str!("../../../../library/base/cards-and-questions.md"),
    ]
    .map(str::trim)
    .join("\n\n");
    let reqs = asked(&m, "goal");
    opening::digest(&reqs[0].body["messages"][1]);
    let sys = reqs[0].body["messages"][0]["content"].as_str().unwrap();
    let head: String = sys.chars().take(300).collect();
    let rest = sys
        .strip_prefix(&base)
        .unwrap_or_else(|| panic!("{head:?}"));
    let goal_md = include_str!("../../src/goals/session.md").trim();
    assert_eq!(
        rest,
        format!("\n\nYou are alpha, a LINA agent.\n\n{goal_md}")
    );
}

#[tokio::test]
async fn a_line_in_the_conversation_becomes_a_goal_with_tasks() {
    let add = |t: &str, d: &str| json!({"title": t, "purpose": format!("{t}, as asked"), "done_when": d, "kind": "other", "brief": format!("{t}.")});
    let dw_v = "RESULT.md names vendors.md, which lists five vendors";
    let dw_p = "RESULT.md names prices.md, which gives each vendor's price";
    let plan = json!({"add": [add("Collect vendors", dw_v), add("Collect prices", dw_p)]});
    let (plan_call, gate) = held("plan", plan);
    let open = gopen(
        "Find chair vendors",
        "Chairs with a price",
        "Five office chair vendors, with prices.",
    );
    let replies = vec![
        ("app", open),
        ("app", text("The goal is open; its session plans it.")),
        ("goal", plan_call),
        ("goal", text("Two tasks are planned.")),
    ];
    let (_db, s, m, core) = boot("goal_w1", replies).await;
    let frames = talk(&core, "Find me five office chair vendors with prices.").await;

    let gsql = "SELECT g.goal_id, g.conversation_id, c.kind FROM goals.goals g JOIN talk.conversations c USING (conversation_id) WHERE g.agent = 'alpha'";
    let goals = squery(&s, "alpha", gsql, &[]).await;
    assert_eq!(goals.len(), 1);
    let (goal, conv, kind): (GoalId, Uuid, String) =
        (GoalId(goals[0].get(0)), goals[0].get(1), goals[0].get(2));
    assert_eq!(kind, "goal");
    assert_eq!(cards(&core, goal.0).await, 1);
    let card = json!({"kind": "item", "id": goal.0.to_string()});
    let at = frames
        .iter()
        .position(|(e, d)| e == "message.started" && d["message"]["ref"] == card)
        .unwrap_or_else(|| panic!("the card was not streamed: {frames:?}"));
    assert_eq!(frames[at + 1].0, "assistant.completed");
    assert_eq!(
        frames[at + 1].1["message_id"],
        frames[at].1["message"]["id"]
    );
    assert_eq!(frames[at + 1].1["content"], json!(""));

    wait_asked(&m, "goal", 1).await;
    let woken = reads(&s, goal, Reading::Running, &["plan"]).await;
    let exp = ["Goal: Find chair vendors", "Why you are woken: plan"];
    assert_contains_all(&digest(&m, 0), &exp);

    gate.send(()).unwrap();
    let wait_p = [QUEUED_VENDORS, "queued: Collect prices"];
    let planned = reads(&s, goal, Reading::Waiting, &wait_p).await;
    assert!(planned.since > woken.since);
    wait_settled(&s, conv).await;
    assert_eq!(asked(&m, "goal").len(), 2);

    let tsql = "SELECT task_id, done_when FROM goals.tasks WHERE goal_id = $1 ORDER BY n";
    let tasks: Vec<(Uuid, String)> = rows2(&s, tsql, &[&goal.0]).await;
    let got_dw: Vec<_> = tasks.iter().map(|(_, d)| d.as_str()).collect();
    assert_eq!(got_dw, [dw_v, dw_p]);
    let runs = goal_runs(&s, goal).await;
    let mut expected = vec![("goal".to_owned(), goal.0, 2)];
    expected.extend(tasks.iter().map(|(t, _)| ("task".to_owned(), *t, 1)));
    expected.extend(runs.iter().map(|r| ("run".to_owned(), r.id.0, 1)));
    expected.sort();
    let esql = "SELECT kind, id::uuid, count(*) FROM public.events WHERE source = 'goals' GROUP BY kind, id";
    let mut events: Vec<(String, Uuid, i64)> = query(&s, esql, &[])
        .await
        .into_iter()
        .map(|r| (r.get(0), r.get(1), r.get(2)))
        .collect();
    events.sort();
    assert_eq!(events, expected);

    let items = get_json(&core, &format!("/goals/items?conversation={conv}")).await;
    let items = items["items"].as_array().unwrap();
    assert_eq!(items.iter().filter(|i| i["kind"] == "goal").count(), 1);
    let mut dw: Vec<_> = items
        .iter()
        .filter(|i| i["kind"] == "task")
        .map(|i| i["task"]["done_when"].as_str().unwrap())
        .collect();
    dw.sort_unstable();
    assert_eq!(dw, [dw_p, dw_v]);
    let g = &items.iter().find(|i| i["kind"] == "goal").unwrap()["goal"];
    assert_eq!(
        (&g["tasks_verified"], &g["tasks_planned"]),
        (&json!(0), &json!(2))
    );
    assert_eq!(cards(&core, goal.0).await, 1);

    let talked = item_talk(&core, goal.0).await;
    assert!(
        talked
            .iter()
            .any(|m| content(m) == "Two tasks are planned."),
        "{talked:?}"
    );
    let clean = talked
        .iter()
        .all(|m| m["ref"]["kind"] != "report" && !content(m).contains("[LINA goal]"));
    assert!(clean, "{talked:?}");
}

#[tokio::test]
async fn a_goal_finishes_through_a_failed_run_and_a_restart() {
    let line = "Pick the vendor you want, and I will ask for a quote.";
    let stands = "Five chair vendors are listed in notes.md.";
    let report = json!({"title": "Five chair vendors", "summary": "Five vendors with their prices.", "body": "## Vendors\n\nThe five vendors are in notes.md.", "line": line});
    let (rep_call, gate) = held("report", report);
    let replies = vec![
        ("goal", rep_call),
        ("goal", done(stands)),
        ("goal", text("The goal is done.")),
    ];
    let g = goal_box("goal_w2", replies).await;
    let (s, goal, conv, task) = (g.store, g.goal, g.conv, g.task);
    reads(&s, goal, Reading::Waiting, &[QUEUED_VENDORS]).await;
    let first = g.runner.take().await;
    let claimed = reads(&s, goal, Reading::Waiting, &["run on box: Collect vendors"]).await;

    drop(g.core);
    assert!(end_run(&s, first.run, Claim(first.claim), Some(NOTES)).await);
    let core = driver(&g.db, &g.magpie);
    wait_runs(&s, task, 2).await;
    let both = runs(&s, task).await;
    assert_eq!(both[0].state, "rejected");
    assert_eq!(both[0].verified_by.as_deref(), Some("core"));
    assert_eq!(both[0].cause, NOT_UPLOADED);
    assert_eq!(
        (both[1].state.as_str(), both[1].started_by.as_str()),
        ("queued", "rule")
    );
    let exp_b = format!(
        "{}\n\nThe last run was rejected: {NOT_UPLOADED}\n\nIts result:\n{NOTES}",
        both[0].brief
    );
    assert_eq!(
        both[1].brief, exp_b,
        "a task whose brief was never revised is followed up from that brief"
    );
    let followed = reads(&s, goal, Reading::Waiting, &[QUEUED_VENDORS]).await;
    assert!(followed.since > claimed.since && g.magpie.requests().is_empty());

    let runner = Runner::new(&core, &g.token);
    let second = runner.take().await;
    assert_eq!(second.run, both[1].id);
    runner.upload(&second, "notes.md", b"five vendors").await;
    runner.exit(&second, NOTES).await;
    wait_asked(&g.magpie, "goal", 1).await;
    let pg = &item(&core, goal.0).await["goal"];
    assert_eq!(
        (&pg["tasks_verified"], &pg["tasks_planned"]),
        (&json!(1), &json!(1))
    );
    gate.send(()).unwrap();
    let ended = reads(&s, goal, Reading::Done, &[]).await;
    assert!(ended.since > followed.since);
    assert_eq!(goal_state(&s, goal).await, "done");
    assert_eq!(runs(&s, task).await[1].state, "proven");
    wait_settled(&s, conv).await;
    assert_eq!(asked(&g.magpie, "goal").len(), 3);
    assert!(wake_msg(&g.magpie, 0).contains("Why you are woken: decide what is next"));

    let sql = "SELECT count(*) FROM talk.messages WHERE content LIKE ANY (ARRAY['%Done:%', '%Goal done%', '%## Artifacts%'])";
    assert_eq!(sq1::<i64>(&s, "alpha", sql, &[]).await, 0);
    let app = history(&core, "/agents/alpha/talk").await;
    assert!(
        app.iter().all(|m| m["ref"]["id"] != task.0.to_string()),
        "{app:?}"
    );
    let talked = item_talk(&core, goal.0).await;
    let reports: Vec<_> = talked
        .iter()
        .filter(|m| m["ref"]["kind"] == "report")
        .map(content)
        .collect();
    assert_eq!(reports, [line]);
    let listed = get_json(&core, &format!("/reports?item={}", goal.0)).await;
    let listed = listed["reports"].as_array().unwrap();
    assert_eq!(listed.len(), 1, "{listed:?}");
    assert_eq!(listed[0]["title"], "Five chair vendors");
    let read = item(&core, goal.0).await;
    assert_eq!(
        (&read["state"], &read["line"]),
        (&json!("done"), &json!(stands))
    );
    assert_eq!(asked(&g.magpie, "goal").len(), 3);
}

#[tokio::test]
async fn a_follow_up_keeps_the_brief_the_session_revised() {
    let revised = "Read shares/vendors-2024.csv and upload notes.md.";
    let v = json!({"task": 1, "verdict": "retry", "note": "The first list was the wrong year.", "brief": revised});
    let replies = vec![
        ("goal", call("verify", v)),
        ("goal", text("The task runs on the 2024 list.")),
    ];
    let g = goal_box("goal_follow_brief", replies).await;
    let first = g.runner.take_exit(BLOCKED).await;
    wait_runs(&g.store, g.task, 2).await;
    let retried = runs(&g.store, g.task).await;
    assert_eq!(retried[1].started_by, "agent");
    assert!(retried[1].brief.contains(revised), "{}", retried[1].brief);

    let second = g.runner.take_exit(NOTES).await;
    assert_eq!((first.task, second.run), (g.task, retried[1].id));
    wait_runs(&g.store, g.task, 3).await;
    let followed = runs(&g.store, g.task).await;
    assert_eq!(
        (followed[2].state.as_str(), followed[2].started_by.as_str()),
        ("queued", "rule")
    );
    let exp =
        format!("{revised}\n\nThe last run was rejected: {NOT_UPLOADED}\n\nIts result:\n{NOTES}");
    assert_eq!(followed[2].brief, exp);
    assert_eq!(asked(&g.magpie, "goal").len(), 2);
}

#[tokio::test]
async fn after_the_follow_up_limit_the_session_asks_and_the_answer_lets_it_go_on() {
    let what = "Which vendor list should the run use?";
    let ans = "Use last year's list in the shared folder.";
    // Only the person knows the list: a to-do with no options and no recommendation waits for the person (lina#112).
    let ta = json!({"what": what, "why": "Two runs named a file they never uploaded.", "task": 1});
    let replies = vec![
        ("goal", call("todo_open", ta)),
        ("goal", text("I asked the person.")),
        ("goal", ver(1, "retry", "The person named the list to use.")),
        ("goal", text("The task runs again.")),
        ("goal", done(VENDORS_DONE)),
        ("goal", text("The goal is done.")),
        ("app", text("The chair vendors are listed.")),
    ];
    let g = goal_box("goal_w4", replies).await;
    let queued = reads(&g.store, g.goal, Reading::Waiting, &[QUEUED_VENDORS]).await;

    let first = g.runner.take_exit(NOTES).await;
    assert_eq!(first.task, g.task);
    wait_runs(&g.store, g.task, 2).await;
    let followed = runs(&g.store, g.task).await;
    assert_eq!(
        (followed[0].state.as_str(), followed[0].cause.as_str()),
        ("rejected", NOT_UPLOADED)
    );
    assert_eq!(followed[1].started_by, "rule");
    assert!(g.magpie.requests().is_empty());

    let second = g.runner.take_exit(NOTES).await;
    assert_eq!(second.run, followed[1].id);
    let asking = reads(&g.store, g.goal, Reading::Waiting, &[what]).await;
    assert!(asking.since > queued.since);
    let both = runs(&g.store, g.task).await;
    assert_eq!(both.len(), 2);
    assert_eq!(
        (both[1].state.as_str(), both[1].cause.as_str()),
        ("rejected", NOT_UPLOADED)
    );
    assert!(wake_msg(&g.magpie, 0).contains("Why you are woken: decide what is next"));
    let tsql = "SELECT todo_id FROM goals.todos WHERE goal_id = $1 AND state = 'open'";
    let todo: Uuid = q1(&g.store, tsql, &[&g.goal.0]).await;
    let app = history(&g.core, "/agents/alpha/talk").await;
    let ref_todo = json!({"kind": "item", "id": todo.to_string()});
    assert!(
        app.iter()
            .any(|m| m["ref"] == ref_todo && m["role"] == "assistant"),
        "{app:?}"
    );
    wait_settled(&g.store, g.conv).await;

    answer_item(&g.core, todo, ans).await;
    wait_runs(&g.store, g.task, 3).await;
    let retried = runs(&g.store, g.task).await;
    assert_eq!(
        (retried[2].state.as_str(), retried[2].started_by.as_str()),
        ("queued", "agent")
    );
    assert!(retried[2].brief.contains(ans), "{}", retried[2].brief);
    let again = reads(&g.store, g.goal, Reading::Waiting, &[QUEUED_VENDORS]).await;
    assert!(again.since > asking.since);

    let third = g.runner.take().await;
    assert_eq!(third.run, retried[2].id);
    assert!(third.brief.contains(ans));
    g.runner.upload(&third, "notes.md", b"five vendors").await;
    g.runner.exit(&third, NOTES).await;
    let ended = reads(&g.store, g.goal, Reading::Done, &[]).await;
    assert!(ended.since > again.since);
    assert_eq!(runs(&g.store, g.task).await[2].state, "proven");
    wait_settled(&g.store, g.conv).await;
    assert_eq!(asked(&g.magpie, "goal").len(), 6);
    wait_asked(&g.magpie, "app", 1).await;
    let told = asked(&g.magpie, "app");
    assert_eq!(told.len(), 1);
    let body_str = told[0].body.to_string();
    assert!(
        body_str.contains("Why you are woken: this goal ended."),
        "{body_str}"
    );
}

#[tokio::test]
async fn a_red_required_check_is_followed_up_once_as_any_rejection_of_the_core() {
    let (db, s) = store("goal_w4_check").await;
    let (_, tok) = invite_join(&s, "box").await;
    let kind = TaskKind::Code {
        repo: "example/chairs".into(),
        base: None,
    };
    let spec = new_task("Ship it", kind);
    let (goal, _, tasks) =
        open_goal(&s, "alpha", "Ship the chair list", "do it well", &[spec]).await;
    let m = keyed(Vec::new());
    let core = driver(&db, &m);
    let r = Runner::new(&core, &tok);
    let first = r.take().await;
    let report = json!({"cause": "exit", "exit_code": 0, "result": null, "head": "0123abcd"});
    assert_eq!(r.end(&first, report).await, StatusCode::NO_CONTENT);
    let checking = reads(&s, goal, Reading::Waiting, &["checks: Ship it"]).await;

    let chk = Check::Rejected("required check red: ci");
    assert!(shared(&s, async |tx| goals::run_check(tx, first.run, chk).await).await);
    wait_runs(&s, tasks[0], 2).await;
    let both = runs(&s, tasks[0]).await;
    assert_eq!(both[0].verified_by.as_deref(), Some("core"));
    assert_eq!(
        (both[1].state.as_str(), both[1].started_by.as_str()),
        ("queued", "rule")
    );
    let exp = "The last run was rejected: required check red: ci";
    assert!(both[1].brief.contains(exp), "{}", both[1].brief);
    let followed = reads(&s, goal, Reading::Waiting, &["queued: Ship it"]).await;
    assert!(followed.since > checking.since && m.requests().is_empty());
}

#[tokio::test]
async fn a_follow_up_waits_for_the_answer_to_its_tasks_to_do() {
    let what = "Which vendor list should the run use?";
    let ans = "Use last year's list in the shared folder.";
    let g = goal_box(
        "goal_follow_up_todo",
        vec![("goal", text("The list is last year's."))],
    )
    .await;
    let first = g.runner.take().await;
    let nt = NewTodo {
        task: Some(g.task),
        why: "The run needs a list to read.",
        recommend: "Point it at last year's list",
        ..new_todo(Some(g.goal), what)
    };
    let todo = open_todo(&g.store, "alpha", nt).await;

    g.runner.exit(&first, NOTES).await;
    until("the run was not rejected", async || {
        runs(&g.store, g.task).await[0].state == "rejected"
    })
    .await;
    tokio::time::sleep(Duration::from_secs(1)).await;
    let rejected = runs(&g.store, g.task).await;
    assert_eq!(rejected.len(), 1);
    assert_eq!(rejected[0].cause, NOT_UPLOADED);
    let waiting = stand(&g.store, g.goal).await;
    assert_eq!(waiting.reading, Reading::Waiting);
    assert_eq!(waiting.detail, [what]);

    answer_item(&g.core, todo.0, ans).await;
    wait_runs(&g.store, g.task, 2).await;
    let both = runs(&g.store, g.task).await;
    assert_eq!(
        (both[1].state.as_str(), both[1].started_by.as_str()),
        ("queued", "rule")
    );
    assert!(both[1].brief.contains(ans), "{}", both[1].brief);
    reads(&g.store, g.goal, Reading::Waiting, &[QUEUED_VENDORS]).await;
    let ans_line = format!("-> {ans} (person)");
    assert_contains_all(
        &wake_msg(&g.magpie, 0),
        &[&ans_line, "this goal was answered"],
    );
}

#[tokio::test]
async fn a_usage_limit_leaves_the_goal_waiting_until_the_reset() {
    let (_db, s, goal, _, _, m, _core, r) = open_office("goal_limit", true, Vec::new()).await;
    assert_eq!(goal_runs(&s, goal).await.len(), 3);
    let started = stand(&s, goal).await;

    let limited = r.take().await;
    let reset = SystemTime::now() + Duration::from_secs(3600);
    let until_epoch = reset.duration_since(UNIX_EPOCH).unwrap().as_secs();
    let report = json!({"cause": "exit", "exit_code": 1, "result": null, "head": null, "limit_until": until_epoch});
    assert_eq!(r.end(&limited, report).await, StatusCode::NO_CONTENT);
    tokio::time::sleep(Duration::from_secs(1)).await;
    let runs = goal_runs(&s, goal).await;
    assert_eq!(runs.len(), 3, "{runs:?}");
    let run = runs.iter().find(|x| x.id == limited.run).unwrap();
    assert_eq!((run.state.as_str(), run.attempt), ("queued", 1));
    assert_eq!((run.cause.as_str(), run.claim), ("usage limit", None));
    let off = run
        .not_before
        .duration_since(reset)
        .unwrap_or_else(|e| e.duration());
    assert!(off < Duration::from_secs(5), "{:?}", run.not_before);
    assert!(runs.iter().all(|x| x.started_by == "plan"));
    assert!(r.poll().await.is_none_or(|n| n.run != limited.run));
    let w = stand(&s, goal).await;
    assert!(w.reading == Reading::Waiting && w.since > started.since && m.requests().is_empty());
}

#[tokio::test]
async fn a_retry_waits_for_room_under_the_live_limit() {
    let replies = vec![
        ("goal", ver(1, "retry", "The vendors' site is up again.")),
        ("goal", text("Task 1 waits for room.")),
        (
            "goal",
            ver(1, "reject", "The site was down; I plan it anew."),
        ),
        ("goal", text("Task 1 is rejected.")),
    ];
    let (_db, s, goal, conv, tasks, m, _core, r) =
        open_office("goal_retry_live", false, replies).await;

    let first = r.take().await;
    assert_eq!(first.run, runs(&s, tasks[0]).await[0].id);
    r.exit(&first, BLOCKED).await;
    wait_asked(&m, "goal", 1).await;
    assert!(wake_msg(&m, 0).contains("Why you are woken: verify: Chairs"));
    assert_eq!(live(&s, goal).await, 3);

    wait_asked(&m, "goal", 2).await;
    let refusal = tool_refusal(&asked(&m, "goal")[1]);
    let msg = "the goal has 3 runs on their way, the most at once: retry task 1 when one of them has ended; if its run waits for your verdict, reject it now";
    assert!(content(&refusal).contains(msg), "{refusal}");
    assert_eq!(live(&s, goal).await, 3);

    wait_asked(&m, "goal", 4).await;
    wait_settled(&s, conv).await;
    let wait = ["queued: Desks", "queued: Lamps", "queued: Shelves"];
    reads(&s, goal, Reading::Waiting, &wait).await;
    let first_runs = runs(&s, tasks[0]).await;
    assert_eq!(first_runs.len(), 1);
    assert_eq!(
        (
            first_runs[0].state.as_str(),
            first_runs[0].verified_by.as_deref()
        ),
        ("rejected", Some("alpha"))
    );
    assert_eq!(live(&s, goal).await, 3);
}

#[tokio::test]
async fn a_goal_is_done_only_when_every_run_has_a_verdict() {
    let accept =
        json!({"task": 1, "verdict": "accept", "note": "notes.md lists five vendors after all."});
    let (accept_call, gate) = held("verify", accept);
    let replies = vec![
        ("goal", done("Five vendors are listed.")),
        ("goal", text("The run still waits for my verdict.")),
        ("goal", failed()),
        ("goal", failed()),
        ("goal", failed()),
        ("goal", accept_call),
        ("goal", done("Five vendors are listed.")),
        ("goal", text("The goal is done.")),
    ];
    let g = goal_box("goal_verdicts", replies).await;
    let queued = reads(&g.store, g.goal, Reading::Waiting, &[QUEUED_VENDORS]).await;
    g.runner.take_exit(BLOCKED).await;
    let verifying = reads(
        &g.store,
        g.goal,
        Reading::Running,
        &["verify: Collect vendors"],
    )
    .await;
    assert!(verifying.since > queued.since);

    wait_asked(&g.magpie, "goal", 2).await;
    let refusal = tool_refusal(&asked(&g.magpie, "goal")[1]);
    let msg = "run 1 of task 1 (Collect vendors) is unverified and has no verdict";
    assert!(content(&refusal).contains(msg), "{refusal}");
    assert_eq!(goal_state(&g.store, g.goal).await, "open");

    let q = "SELECT count(*) FROM talk.turns WHERE conversation_id = $1 AND state = 'failed'";
    until("the second wake did not fail", async || {
        sq1::<i64>(&g.store, "alpha", q, &[&g.conv]).await == 1
    })
    .await;
    assert_eq!(runs(&g.store, g.task).await[0].state, "unverified");
    assert_eq!(goal_state(&g.store, g.goal).await, "open");

    wait_asked(&g.magpie, "goal", 6).await;
    assert_eq!(stand(&g.store, g.goal).await.reading, Reading::Stuck);
    tokio::time::sleep(Duration::from_secs(1)).await;
    let tsql = "SELECT coalesce(string_agg(what, '; '), '') FROM goals.todos WHERE goal_id = $1";
    assert_eq!(
        sq1::<String>(&g.store, "alpha", tsql, &[&g.goal.0]).await,
        ""
    );
    gate.send(()).unwrap();
    let ended = reads(&g.store, g.goal, Reading::Done, &[]).await;
    assert!(ended.since > verifying.since);
    let verified = runs(&g.store, g.task).await;
    assert_eq!(
        (
            verified[0].state.as_str(),
            verified[0].verified_by.as_deref()
        ),
        ("accepted", Some("alpha"))
    );
    wait_settled(&g.store, g.conv).await;
    assert_eq!(asked(&g.magpie, "goal").len(), 8);
    assert_eq!(pointing(&g.store, g.task.0).await, 0);
    assert_eq!(pointing(&g.store, g.goal.0).await, 0);
}

#[tokio::test]
async fn the_persons_answer_wakes_a_goal_stopped_at_a_limit() {
    let why = "it used its 40 runs";
    let (db, s, goal, _) = stopped_setup("goal_limit_answer").await;
    let nt = NewTodo {
        why,
        recommend: "Say whether it should go on",
        once_key: Some("limit"),
        ..new_todo(Some(goal), "Find chair vendors stopped")
    };
    let todo = open_todo(&s, "alpha", nt).await;
    let m = keyed(vec![
        ("goal", call("goal_set", json!({"state": "open"}))),
        ("goal", text("It goes on.")),
    ]);
    let core = driver(&db, &m);
    reads(&s, goal, Reading::Stopped, &[why]).await;
    answer_item(&core, todo.0, "Go on.").await;

    reads(&s, goal, Reading::Waiting, &[QUEUED_VENDORS]).await;
    let exp = [
        "-> Go on. (person)",
        "Why you are woken: a to-do of this goal, which is stopped, was answered",
    ];
    assert_contains_all(&wake_msg(&m, 0), &exp);
}

#[tokio::test]
async fn an_answer_recorded_in_the_chat_wakes_a_stopped_goal_once() {
    let why = "it used its 40 runs";
    let (db, s, goal, conv) = stopped_setup("goal_chat_answer").await;
    let mk = |k, w| NewTodo {
        why,
        recommend: "Say which",
        once_key: Some(k),
        ..new_todo(Some(goal), w)
    };
    let a = open_todo(&s, "alpha", mk("budget", "Pick a budget")).await;
    let b = open_todo(&s, "alpha", mk("city", "Pick a city")).await;
    let m = keyed(vec![
        ("app", text("The goal is stopped.")),
        ("app", close_todo(a.0, "500 euros", "this_turn")),
        ("app", text("I noted the budget.")),
        ("goal", close_todo(b.0, "Berlin", "evidence")),
        ("goal", text("The city is set; the goal stays stopped.")),
    ]);
    let core = driver(&db, &m);
    reads(&s, goal, Reading::Stopped, &[why]).await;
    wait_app_complete(&s).await;
    talk(&core, "The budget is 500 euros.").await;

    wait_asked(&m, "goal", 2).await;
    let exp = [
        "- Pick a budget -> 500 euros (the person: The budget is 500 euros.) (person)",
        "Why you are woken: a to-do of this goal, which is stopped, was answered",
    ];
    assert_contains_all(&wake_msg(&m, 0), &exp);
    wait_settled(&s, conv).await;
    assert_eq!(
        q1::<String>(
            &s,
            "SELECT ended_by FROM goals.todos WHERE todo_id = $1",
            &[&b.0]
        )
        .await,
        "agent"
    );
    let csql = "SELECT d.origin || ': ' || m.content FROM goals.decisions d JOIN talk.messages m USING (message_id) WHERE d.todo_id = $1 AND m.speaker = 'owner'";
    let cited: String = sq1(&s, "alpha", csql, &[&a.0]).await;
    assert!(
        cited.starts_with("person: ") && cited.ends_with("The budget is 500 euros."),
        "{cited}"
    );
    let osql = "SELECT concat_ws(' ', origin, message_id) FROM goals.decisions WHERE todo_id = $1";
    assert_eq!(sq1::<String>(&s, "alpha", osql, &[&b.0]).await, "agent");
    tokio::time::sleep(Duration::from_secs(1)).await;
    assert_eq!(asked(&m, "goal").len(), 2);
    assert_eq!(goal_state(&s, goal).await, "stopped");
}

#[tokio::test]
async fn a_choice_the_session_records_through_plan_is_the_agents_and_needs_a_tier() {
    let bad = call(
        "plan",
        json!({"decided": [{"said": "Prices are in dollars"}]}),
    );
    let ok = call(
        "plan",
        json!({"decided": [{"said": "Prices are in euros", "tier": 2}]}),
    );
    let replies = vec![
        ("goal", bad),
        ("goal", ok),
        ("goal", text("Noted.")),
        ("goal", gset("stopped", "enough")),
        ("goal", text("Stopped.")),
    ];
    let (_db, s, m, _core) = boot("goal_decided", replies).await;
    let (goal, _, _) = open_goal(&s, "alpha", "Find chair vendors", "do it well", &[]).await;
    reads(&s, goal, Reading::Stopped, &["enough"]).await;

    let reqs = asked(&m, "goal");
    let refusal = content(messages(&reqs[1]).last().unwrap());
    assert!(refusal.contains("decided/0/tier: is required"), "{refusal}");
    let dsql = "SELECT string_agg(concat_ws(' ', origin, tier, sentence), '; ' ORDER BY decision_id) FROM goals.decisions WHERE goal_id = $1";
    assert_eq!(
        q1::<String>(&s, dsql, &[&goal.0]).await,
        "agent 2 Prices are in euros"
    );
    let first = content(&messages(&reqs[3])[0]);
    assert!(
        first.contains("Decided:\n- Prices are in euros (agent, tier 2)\n"),
        "{first}"
    );
    assert_eq!(first.matches("Prices are in euros").count(), 1, "{first}");
}

async fn check_single_tell(m: &Magpie, s: &Store, conv: Uuid, wake: usize, exp_states: &[&str]) {
    wait_asked(m, "goal", wake).await;
    assert_wake_said(m, s, wake - 1, &[DELIVERY]).await;
    let woke = "Why you are woken: the person said something about this goal";
    assert!(wake_msg(m, wake - 1).contains(woke));
    wait_settled(s, conv).await;
    tokio::time::sleep(Duration::from_secs(1)).await;
    assert_eq!(asked(m, "goal").len(), wake);
    let t = turns(s, conv).await;
    assert_eq!(turn_states(s, conv).await, exp_states);
    assert_eq!(persons(s).await[0].1["told"], t.last().unwrap().0);
}

#[tokio::test]
async fn the_persons_words_reach_an_existing_goal() {
    let (_db, s, goal, conv, m, core) = tell_init("goal_tell", |_| {
        vec![("goal", text("Delivery times go into the next brief."))]
    })
    .await;
    let queued = stand(&s, goal).await;
    talk(&core, DELIVERY).await;

    let said = persons(&s).await;
    assert_eq!(said.len(), 1);
    let r = json!({"kind": "item", "id": goal.0.to_string()});
    assert_eq!(said[0].1["ref"], r);
    assert_eq!(pointing(&s, goal.0).await, 1);

    check_single_tell(&m, &s, conv, 1, &["complete"]).await;
    assert_eq!(m.requests().len(), 3);
    let w = reads(&s, goal, Reading::Waiting, &[QUEUED_VENDORS]).await;
    assert_eq!(w.since, queued.since);
}

#[tokio::test]
async fn a_failed_wake_keeps_the_persons_words_for_the_next() {
    let replies = vec![
        ("goal", failed()),
        ("goal", failed()),
        ("goal", failed()),
        ("goal", text("Delivery times go into the next brief.")),
    ];
    let (_db, s, _g, conv, m, core) = tell_init("goal_tell_failed", |_| replies).await;
    talk(&core, DELIVERY).await;
    check_single_tell(&m, &s, conv, 4, &["failed", "complete"]).await;
}

/// A goal's turn fails as a chat turn does: a refusal that repeats the request keeps its status and its cause, and
/// the repeated text reaches no stored error, not the reason of the question a stuck goal opens, and no later request.
#[tokio::test]
async fn a_refused_goal_turn_keeps_its_status_and_not_the_providers_text() {
    const SAID: &str = "MADE-UP-REPEATED-VALUE";
    let statuses = [401u16, 404, 422];
    let (db, s) = store("goal_wake_refused").await;
    let (goal, conv, _) = open_goal(&s, "alpha", "Find chair vendors", "do it well", &[]).await;
    let mut wakes = statuses.into_iter();
    let m = Magpie::answering(move |req| match (session(req), wakes.next()) {
        ("goal", Some(status)) => {
            let body = json!({"error": {"message": format!("Refused the value {SAID}")}});
            Reply::Status(status, body.to_string())
        }
        _ => text("The search for chair vendors made no progress."),
    });
    let _core = driver(&db, &m);
    // Three wakes that changed nothing leave the goal stuck, and its question gives the last failure as the reason.
    let q = "SELECT what, why FROM goals.todos WHERE goal_id = $1 AND what = 'stuck'";
    until("the stuck goal asked nothing", async || {
        !srows2::<String, String>(&s, "alpha", q, &[&goal.0])
            .await
            .is_empty()
    })
    .await;
    let asked_of_the_person: Vec<(String, String)> = srows2(&s, "alpha", q, &[&goal.0]).await;
    let (_, why) = &asked_of_the_person[0];
    assert!(why.contains("HTTP 422") && !why.contains(SAID), "{why}");
    let q = "SELECT error, cause FROM talk.turns WHERE conversation_id = $1 ORDER BY seq";
    let kept: Vec<(String, String)> = srows2(&s, "alpha", q, &[&conv]).await;
    assert_eq!(kept.len(), 3, "{kept:?}");
    for ((error, cause), status) in kept.iter().zip(statuses) {
        assert!(
            cause == "refused"
                && error.contains(&format!("HTTP {status}"))
                && !error.contains(SAID),
            "{cause} {error}"
        );
    }
    tokio::time::sleep(Duration::from_secs(2)).await;
    assert!(
        m.requests()
            .iter()
            .all(|r| !r.body.to_string().contains(SAID))
    );
}

#[tokio::test]
async fn words_wake_a_failing_goal_three_times_then_wait_for_the_next() {
    let (_db, s, _g, conv, m, core) = tell_init("goal_tell_tries", |g| {
        let mut r: Vec<_> = (0..9).map(|_| ("goal", failed())).collect();
        r.extend([
            ("app", goal_tell(g)),
            ("app", text("I passed that on too.")),
            ("goal", text("Both go into the next brief.")),
        ]);
        r
    })
    .await;
    talk(&core, DELIVERY).await;

    for reqs in [3, 6, 9] {
        wait_asked(&m, "goal", reqs).await;
    }
    wait_settled(&s, conv).await;
    tokio::time::sleep(Duration::from_secs(8)).await;
    assert_eq!(asked(&m, "goal").len(), 9);
    assert_eq!(turn_states(&s, conv).await, ["failed", "failed", "failed"]);
    let exp = ["failed", "failed", "failed", "complete"];
    finish_two_tells(&core, &m, &s, conv, 9, &exp).await;
}

#[tokio::test]
async fn a_stopped_goal_turn_leaves_the_persons_words_to_the_next() {
    let (_db, s, _g, conv, m, core) = tell_init("goal_tell_stop", |g| {
        vec![
            ("goal", Reply::Hold(vec!["Reading the ".into()])),
            ("app", goal_tell(g)),
            ("app", text("I passed that on too.")),
            ("goal", text("Both go into the next brief.")),
        ]
    })
    .await;
    talk(&core, DELIVERY).await;
    wait_asked(&m, "goal", 1).await;
    let url = format!("{}/alpha/talk/stop", core.agents);
    let q = http().post(url).header("x-lina-token", TOKEN);
    assert_eq!(q.send().await.unwrap().status(), StatusCode::NO_CONTENT);
    wait_settled(&s, conv).await;

    tokio::time::sleep(Duration::from_secs(1)).await;
    assert_eq!(asked(&m, "goal").len(), 1);
    let [(stopped, state)] = <[_; 1]>::try_from(turns(&s, conv).await).unwrap();
    assert_eq!(state, "interrupted");
    assert_eq!(persons(&s).await[0].1["told"], stopped);
    finish_two_tells(&core, &m, &s, conv, 1, &["interrupted", "complete"]).await;
}

#[tokio::test]
async fn a_conversation_step_carries_one_note_on_its_goals() {
    let replies = vec![
        ("app", text("It waits for a machine to take its first run.")),
        ("app", text("You are welcome.")),
    ];
    let (_db, s, m, core) = boot("goal_note_app", replies).await;
    let (goal, _, _) = one_task(&s).await;
    let queued = reads(&s, goal, Reading::Waiting, &[QUEUED_VENDORS]).await;
    talk(&core, "How is the chair goal going?").await;
    talk(&core, "Thanks.").await;

    let [first, second] = <[Request; 2]>::try_from(asked(&m, "app")).unwrap();
    let (first, second) = (messages(&first), messages(&second));
    assert_eq!(first.len(), 1, "{first:?}");
    let (note, said) = opening::noted(&first[0]);
    assert!(said.starts_with("[LINA app]"), "{said}");
    let exp = format!(
        "Your goals changed since your last step:\n- Find chair vendors (goal {}): waiting - {QUEUED_VENDORS}",
        goal.0
    );
    assert!(note.ends_with(&exp), "{note}");
    assert_eq!((second.len(), &second[..1]), (3, &first[..]));
    let next = content(&second[2]);
    assert!(next.starts_with("Today is "), "{next}");
    assert!(
        next.split_once("\n\n")
            .unwrap()
            .1
            .starts_with("[LINA app] "),
        "{next}"
    );
    let n_cnt: usize = second
        .iter()
        .map(|x| content(x).matches("[LINA note]").count())
        .sum();
    assert_eq!(n_cnt, 1);
    let talked = history(&core, "/agents/alpha/talk").await;
    assert_eq!(talked.len(), 4, "{talked:?}");
    assert!(
        talked.iter().all(|x| !content(x).contains("[LINA note]")),
        "{talked:?}"
    );
    let after = reads(&s, goal, Reading::Waiting, &[QUEUED_VENDORS]).await;
    assert_eq!(after.since, queued.since);
}

#[tokio::test]
async fn a_running_goal_turn_reads_the_persons_words_at_its_next_step() {
    let (db, s) = store("goal_note_goal").await;
    let (goal, conv, _) = open_goal(&s, "alpha", "Find chair vendors", "do it well", &[]).await;
    let plan = json!({"add": [{"title": "Collect vendors", "purpose": "Collect the vendors the person asked for", "done_when": "RESULT.md names notes.md", "kind": "other", "brief": "Collect vendors."}]});
    let (plan_call, gate) = held("plan", plan);
    let replies = vec![
        ("goal", plan_call),
        ("goal", text("The plan is set.")),
        ("app", goal_tell(goal)),
        ("app", text("I told the goal.")),
    ];
    let m = keyed(replies);
    let core = driver(&db, &m);
    wait_asked(&m, "goal", 1).await;
    let woken = reads(&s, goal, Reading::Running, &["plan"]).await;

    talk(&core, BERLIN).await;
    let said = persons(&s).await;
    assert_eq!(
        said[0].1["ref"],
        json!({"kind": "item", "id": goal.0.to_string()})
    );
    assert!(said[0].1.get("told").is_none());
    gate.send(()).unwrap();

    wait_asked(&m, "goal", 2).await;
    let step = messages(&asked(&m, "goal")[1]);
    let result = step.iter().position(|x| x["role"] == "tool").unwrap();
    assert_eq!(step.len(), result + 2, "{step:?}");
    let note = content(&step[result + 1]);
    let exp = format!(
        "The person said about this goal:\n- message {}: {BERLIN}",
        said_id(&s, BERLIN).await
    );
    assert!(
        note.starts_with("[LINA note]") && note.ends_with(&exp),
        "{note}"
    );
    let [(carried, _)] = <[_; 1]>::try_from(turns(&s, conv).await).unwrap();
    assert_eq!(persons(&s).await[0].1["told"], carried);
    let after = reads(&s, goal, Reading::Waiting, &[QUEUED_VENDORS]).await;
    assert!(after.since > woken.since);
    wait_settled(&s, conv).await;
    tokio::time::sleep(Duration::from_secs(1)).await;
    assert_eq!(asked(&m, "goal").len(), 2);
}

#[tokio::test]
async fn a_goal_opened_at_the_ceiling_is_not_woken_until_a_judgement_is_answered() {
    let open = gopen("Paint the door", "A painted door", "Paint the hall door.");
    let held_g = Reply::Gated(vec!["The plan can wait.".into()], channel().1);
    let replies = vec![
        ("app", open),
        ("app", text("The goal is open.")),
        ("goal", held_g),
    ];
    let (_db, s, m, core) = boot("goal_ceiling", replies).await;
    set_ceiling(&s, 1).await;
    let nt = NewTodo {
        why: "The finish waits on it.",
        judgement: true,
        ..new_todo(None, "Which wood?")
    };
    let judgement = open_todo(&s, "alpha", nt).await;
    let (carrier, _, _) = one_task(&s).await;
    until("the carrier goal was not driven", async || {
        live(&s, carrier).await >= 1
    })
    .await;

    talk(&core, "Paint the hall door.").await;
    let psql = "SELECT goal_id FROM goals.goals WHERE title = 'Paint the door'";
    let paint = GoalId(q1(&s, psql, &[]).await);
    let read = item(&core, paint.0).await;
    assert_eq!(read["state"], "not_started");
    assert_eq!(
        read["detail"],
        json!(["judgement to-dos are at the ceiling"])
    );
    tokio::time::sleep(Duration::from_secs(1)).await;
    assert!(asked(&m, "goal").is_empty());
    let csql = "SELECT conversation_id FROM goals.goals WHERE goal_id = $1";
    let conv: Uuid = q1(&s, csql, &[&paint.0]).await;
    let tsql = "SELECT count(*) FROM talk.turns WHERE conversation_id = $1";
    assert_eq!(sq1::<i64>(&s, "alpha", tsql, &[&conv]).await, 0);

    answer_item(&core, judgement.0, "Oak.").await;
    wait_asked(&m, "goal", 1).await;
    reads(&s, paint, Reading::Running, &["plan"]).await;
    assert_contains_all(
        &wake_msg(&m, 0),
        &["Paint the door", "Why you are woken: plan"],
    );
}

async fn prepare_driver(
    name: &str,
    replies: Vec<(&'static str, Reply)>,
) -> (
    Database,
    Store,
    Magpie,
    Client,
    JoinHandle<()>,
    oneshot::Sender<()>,
) {
    let (db, s) = store(name).await;
    let m = keyed(replies);
    let (owner, conn) = tokio_postgres::connect(&db.owner_dsn(), NoTls)
        .await
        .unwrap();
    tokio::spawn(conn);
    let rsql = "UPDATE public.routines SET next_due = now() + interval '1 hour' WHERE state = 'on'";
    owner.execute(rsql, &[]).await.unwrap();
    let cs = Store::connect(&db.app_dsn(), 8).await.unwrap();
    let model = lina_core::model::Magpie::new(&m.base_url(), "synthetic-magpie-key").unwrap();
    let home = temp_dir(name);
    let engine = std::env::var_os("LINA_ENGINE")
        .map(PathBuf::from)
        .unwrap_or_else(|| stand_in_engine(&home));
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let owner_cfg = lina_core::serve::Owner::local();
    let owner_store = OwnerStore::connect(db.owner_dsn().parse().unwrap(), 2)
        .await
        .unwrap();
    let core = lina_core::serve::Core {
        app: None,
        cors: None,
        engine,
        forge: None,
        forge_sync: None,
        goal_driver: true,
        hold: Duration::from_secs(1800),
        large_files: lina_core::large_files::LargeFiles::built_in(home.join("large-files")),
        home,
        lease: Duration::from_secs(90),
        model,
        owner: owner_cfg,
        owner_store,
        secrets: None,
        spool: None,
        store: cs,
        ticket_life: Duration::from_secs(30),
        tool_limit: Duration::from_secs(60),
        token: TOKEN.into(),
    };
    let (start, ready) = oneshot::channel();
    let handle = tokio::spawn(async move {
        ready.await.unwrap();
        lina_core::serve::serve(listener, core).await.unwrap();
    });
    (db, s, m, owner, handle, start)
}

async fn release_lock_update(owner: &Client, start: oneshot::Sender<()>, sql: &str, goal: GoalId) {
    let lk = "SELECT pg_advisory_lock(hashtextextended('public.events', 0))";
    let un = "SELECT pg_advisory_unlock(hashtextextended('public.events', 0))";
    owner.execute(lk, &[]).await.unwrap();
    start.send(()).unwrap();
    let q = "SELECT EXISTS (SELECT FROM pg_locks WHERE locktype = 'advisory' AND NOT granted AND pg_backend_pid() = ANY(pg_blocking_pids(pid)))";
    let blocked = async || owner.query_one(q, &[]).await.unwrap().get::<_, bool>(0);
    until("driver did not block on events::LOCK", blocked).await;
    owner.execute(sql, &[&goal.0]).await.unwrap();
    owner.execute(un, &[]).await.unwrap();
}

async fn open_sentinel_and_lock(
    s: &Store,
    owner: &Client,
    start: oneshot::Sender<()>,
    sql: &str,
    goal: GoalId,
) {
    let task = [new_task("Collect vendors", other())];
    let (sentinel, _, _) = open_goal(s, "alpha", "Sentinel goal", "do it well", &task).await;
    release_lock_update(owner, start, sql, goal).await;
    let msg = "sentinel goal did not queue its run";
    until(msg, async || !goal_runs(s, sentinel).await.is_empty()).await;
}

const REOPEN_SQL: &str = "UPDATE goals.goals SET state = 'open', state_why = '', wakes = 0, wake_tries = 0, state_at = now(), changed_at = now() WHERE goal_id = $1";

#[tokio::test]
async fn a_goal_that_becomes_done_before_drive_locks_it_is_not_woken() {
    let (_db, s, _m, owner, server, start) = prepare_driver("goal_stale_done", Vec::new()).await;
    let (goal_a, conv_a, _) = open_goal(&s, "alpha", "Target goal", "do it well", &[]).await;
    shared(&s, async |tx| {
        let nt = NewTodo {
            why: "need owner ok",
            ..new_todo(Some(goal_a), "Confirm finish")
        };
        let todo = goals::todo_open(tx, &alpha(), nt).await?.unwrap();
        goals::todo_answer(tx, todo, Answer::Text("Yes.")).await
    })
    .await;
    let sql = "UPDATE goals.goals SET state = 'done', state_why = 'person', state_at = now(), changed_at = now() WHERE goal_id = $1";
    open_sentinel_and_lock(&s, &owner, start, sql, goal_a).await;
    assert!(turns(&s, conv_a).await.is_empty() && goal_state(&s, goal_a).await == "done");
    server.abort();
}

#[tokio::test]
async fn a_resumed_goal_uses_fresh_wakes_inside_drive_lock() {
    let (_db, s, _m, owner, server, start) = prepare_driver("goal_stale_wakes", Vec::new()).await;
    let (goal_a, _, task_a) = one_task(&s).await;
    let nr = NewRun {
        brief: "waiting",
        started_by: StartedBy::Plan,
        tool: None,
    };
    shared(&s, async |tx| goals::run_queue(tx, task_a, nr).await)
        .await
        .unwrap();
    owner
        .execute(
            "UPDATE goals.goals SET wakes = 60 WHERE goal_id = $1",
            &[&goal_a.0],
        )
        .await
        .unwrap();
    open_sentinel_and_lock(&s, &owner, start, REOPEN_SQL, goal_a).await;
    assert_eq!(goal_state(&s, goal_a).await, "open");
    server.abort();
}

#[tokio::test]
async fn goal_end_skips_goal_no_longer_done_or_stopped() {
    let (_db, s, _m, owner, server, start) =
        prepare_driver("goal_end_stale_state", vec![("app", text("Noted."))]).await;
    let (goal_a, _, _) = open_goal(&s, "alpha", "Resumed goal", "do it well", &[]).await;
    let (sentinel, _, _) = open_goal(&s, "alpha", "Ended sentinel", "do it well", &[]).await;
    let d1 = "UPDATE goals.goals SET state = 'done', state_why = '', state_at = now() WHERE goal_id = $1";
    let d2 = "UPDATE goals.goals SET state = 'done', state_why = '', state_at = now() + interval '1 second' WHERE goal_id = $1";
    owner.execute(d1, &[&goal_a.0]).await.unwrap();
    owner.execute(d2, &[&sentinel.0]).await.unwrap();
    release_lock_update(&owner, start, REOPEN_SQL, goal_a).await;
    let eq = "SELECT EXISTS (SELECT FROM talk.messages WHERE native #>> '{ended,goal}' = $1)";
    let gid = sentinel.0.to_string();
    until("sentinel goal end was not admitted", async || {
        sq1::<bool>(&s, "alpha", eq, &[&gid]).await
    })
    .await;
    let lq = "SELECT native #>> '{ended,goal}' FROM talk.messages WHERE native ? 'ended' ORDER BY message_id";
    let ended: Vec<String> = scol1(&s, "alpha", lq, &[]).await;
    assert_eq!(ended, [gid]);
    server.abort();
}
