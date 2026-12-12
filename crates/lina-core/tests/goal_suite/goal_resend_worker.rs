// A real worker (`lina-node` with the stand-in tool) runs a review twice around a retried instruction (lina#827): the
// first run writes the whole list; the person asks to leave one vendor out, the goal's turn saves that change and
// fails, the linked retry asks for it again; one new task runs, and its file leaves the vendor out. Each run calls a
// local stand-in for an outside service once. The agent's second goal, its open question and the approvals stay as
// they were.

use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
use tokio::net::TcpListener;

use crate::common::*;
use crate::lina_node;

const LEAVE_OUT: &str = "Leave Beta out of the review, please.";
const AGAIN: &str = "Again: leave Beta out of the review.";
const REVIEW: &str = "Write the review";
const WITHOUT: &str = "Write the review without Beta";

/// The brief the stand-in tool runs: the list less `out`, one call to the outside stand-in, and the run's result.
fn brief(out: &str, port: u16) -> String {
    format!(
        "printf 'Alpha\\nBeta\\nGamma\\n' | grep -vx -e '{out}' > review.md\n\
         curl -fsS -X POST http://127.0.0.1:{port}/sent > /dev/null\n\
         printf 'result: done\\nstands: The review is written.\\nnext: Read the review.\\nartifacts: review.md\\n\\nSee the review.\\n' > RESULT.md\n"
    )
}
/// The run is proven when it uploads review.md and the file is not empty.
const DONE_WHEN: &str = r#"{"nonempty_files":["review.md"]}"#;
fn review(title: &str, brief: String) -> Value {
    json!({"title": title, "purpose": "A review of the vendors", "done_when": DONE_WHEN, "kind": "other", "brief": brief})
}
/// The last message a request reads that is not a tool's result: the person's words for a turn they opened, the
/// core's digest for a wake.
fn key(req: &Request) -> &'static str {
    let last = messages(req)
        .into_iter()
        .rev()
        .find(|m| m["role"] == "user")
        .map(|m| content(&m))
        .unwrap_or_default();
    let person = last.contains("[LINA app]");
    match session(req) {
        "goal" if person && last.contains(AGAIN) => "retry",
        "goal" if person && last.contains(LEAVE_OUT) => "said",
        other => other,
    }
}
/// A local stand-in for an outside service: it answers every request and counts them.
async fn outside() -> (u16, Arc<AtomicUsize>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let calls = Arc::new(AtomicUsize::new(0));
    let counted = Arc::clone(&calls);
    tokio::spawn(async move {
        loop {
            let Ok((mut socket, _)) = listener.accept().await else {
                return;
            };
            let mut buf = [0u8; 2048];
            let _ = socket.read(&mut buf).await;
            counted.fetch_add(1, Ordering::SeqCst);
            let _ = socket
                .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 0\r\nConnection: close\r\n\r\n")
                .await;
        }
    });
    (port, calls)
}
async fn ended_runs(s: &Store, goal: GoalId) -> Vec<(i32, String, Uuid)> {
    let sql = "SELECT t.n, r.state, r.run_id FROM goals.runs r JOIN goals.tasks t USING (task_id) WHERE t.goal_id = $1 ORDER BY t.n, r.attempt";
    let rows = shared(s, async |tx| Ok(tx.query(sql, &[&goal.0]).await?)).await;
    rows.iter()
        .map(|r| (r.get(0), r.get(1), r.get(2)))
        .collect()
}
async fn proven(s: &Store, goal: GoalId, n: usize) -> Vec<(i32, String, Uuid)> {
    let mut now = Vec::new();
    until("the runs were not proven", async || {
        now = ended_runs(s, goal).await;
        now.iter().filter(|(_, st, _)| st == "proven").count() == n
    })
    .await;
    now
}
/// The file a run kept, as the store names it and as the worker wrote it, checked against each other.
async fn kept_file(s: &Store, run: Uuid, node: &std::path::Path) -> String {
    let sql = "SELECT a.name, a.sha256, t.task_id FROM goals.artifacts a JOIN goals.runs r USING (run_id) JOIN goals.tasks t USING (task_id) WHERE a.run_id = $1";
    let rows = shared(s, async |tx| Ok(tx.query(sql, &[&run]).await?)).await;
    let names: Vec<String> = rows.iter().map(|r| r.get(0)).collect();
    assert_eq!(names, ["review.md"], "the run keeps its file");
    let (sha, task): (Vec<u8>, Uuid) = (rows[0].get(1), rows[0].get(2));
    let path = node.join(format!("tasks/{task}/work/review.md"));
    let written = std::fs::read(&path).unwrap_or_else(|e| panic!("{}: {e}", path.display()));
    assert_eq!(
        lina_core::artifacts::sha256(&written).to_vec(),
        sha,
        "the kept file is the one the worker wrote"
    );
    String::from_utf8(written).unwrap()
}

#[tokio::test]
async fn a_real_worker_runs_the_review_with_the_vendor_left_out_once_after_a_failed_turn_and_its_linked_retry()
 {
    let (db, s) = store("resend_worker").await;
    let (_, token) = invite_join(&s, "box").await;
    let (port, calls) = outside().await;
    let (goal, conv, _) = open_goal(&s, "alpha", "Review the vendors", "do it well", &[]).await;
    let (other, other_conv, _) = open_goal(&s, "alpha", "Plan the launch", "do it well", &[]).await;
    let question = open_todo(
        &s,
        "alpha",
        NewTodo {
            judgement: true,
            ..new_todo(Some(other), "Which launch day?")
        },
    )
    .await;
    let approvals = "SELECT count(*) FROM talk.tool_calls WHERE question ->> 'kind' = 'approval'";
    let turns_of = "SELECT count(*) FROM talk.turns WHERE conversation_id = $1";
    let mut replies = vec![
        (
            "goal",
            call("plan", json!({"add": [review(REVIEW, brief("", port))]})),
        ),
        ("goal", text("The review is planned.")),
        (
            "said",
            call(
                "plan",
                json!({"add": [review(WITHOUT, brief("Beta", port))]}),
            ),
        ),
        (
            "retry",
            call(
                "plan",
                json!({"add": [review(WITHOUT, brief("Beta", port))]}),
            ),
        ),
        ("retry", text("The next review leaves Beta out.")),
    ];
    replies.extend((0..8).map(|_| ("goal", text("Noted."))));
    let m = Magpie::keyed(key, replies);
    let core = driver(&db, &m);
    let scratch = lina_node::Scratch::new("resend-worker");
    let bin = lina_node::stand_in(&scratch.0);
    let node = scratch.0.join("node");
    let _worker = lina_node::Runner::start(&node, &core, &token, 1, &bin, &[]);
    let (approvals_before, other_turns) = (
        q1::<i64>(&s, approvals, &[]).await,
        q1::<i64>(&s, turns_of, &[&other_conv]).await,
    );

    let first_runs = proven(&s, goal, 1).await;
    assert_eq!(
        kept_file(&s, first_runs[0].2, &node).await,
        "Alpha\nBeta\nGamma\n"
    );

    let path = format!("/goals/items/{}/talk", goal.0);
    let original = Uuid::new_v4();
    // after_this: the end of the first run may wake the goal at any moment, and a message steered into that wake
    // would not open the turn that fails. A message with retry_of is never steered.
    let send = |msg: &'static str, id: Uuid, retry_of: Option<Uuid>| {
        let mut body =
            json!({"parts": [{"type": "text", "text": msg}], "id": id, "after_this": true});
        if let Some(earlier) = retry_of {
            body["retry_of"] = json!(earlier);
        }
        http()
            .post(format!("{}{path}", api(&core)))
            .header("x-lina-token", TOKEN)
            .json(&body)
            .send()
    };
    let failed = send(LEAVE_OUT, original, None)
        .await
        .unwrap()
        .text()
        .await
        .unwrap();
    assert!(
        failed.contains("event: error") && !failed.contains("event: run.completed"),
        "{failed}"
    );
    wait_settled(&s, conv).await;
    let done = send(AGAIN, Uuid::new_v4(), Some(original))
        .await
        .unwrap()
        .text()
        .await
        .unwrap();
    assert!(done.contains("event: run.completed"), "{done}");

    let runs = proven(&s, goal, 2).await;
    let by_task: Vec<(i32, &str)> = runs.iter().map(|(n, st, _)| (*n, st.as_str())).collect();
    assert_eq!(
        by_task,
        [(1, "proven"), (2, "proven")],
        "one run of each task: the retry made no second task"
    );
    assert_eq!(
        kept_file(&s, runs[1].2, &node).await,
        "Alpha\nGamma\n",
        "the second review leaves Beta out"
    );
    assert_eq!(
        calls.load(Ordering::SeqCst),
        2,
        "each run called the outside stand-in once"
    );
    let titles: Vec<String> = shared(&s, async |tx| {
        let rows = tx
            .query(
                "SELECT title FROM goals.tasks WHERE goal_id = $1 ORDER BY n",
                &[&goal.0],
            )
            .await?;
        Ok(rows.iter().map(|r| r.get(0)).collect())
    })
    .await;
    assert_eq!(titles, [REVIEW, WITHOUT]);

    let shown = history(&core, &path).await;
    let o = &shown.iter().find(|e| e["text"] == LEAVE_OUT).unwrap()["outcome"];
    assert_eq!(
        o["attempts"],
        json!([{"state": "failed"}, {"state": "complete"}]),
        "{o}"
    );
    assert_eq!(
        o["saved"]["added"],
        json!([{"n": 2, "title": WITHOUT}]),
        "{o}"
    );
    assert_eq!(
        o["results"],
        json!([{"n": 2, "title": WITHOUT, "files": ["review.md"]}]),
        "{o}"
    );

    assert_eq!(
        todo_state(&s, question.0).await,
        "open",
        "the other goal's question is still open"
    );
    let answer = "SELECT answer FROM goals.todos WHERE todo_id = $1";
    assert_eq!(q1::<Option<String>>(&s, answer, &[&question.0]).await, None);
    assert_eq!(
        q1::<i64>(&s, turns_of, &[&other_conv]).await,
        other_turns,
        "the other goal's session was not woken"
    );
    assert_eq!(q1::<i64>(&s, approvals, &[]).await, approvals_before);
}
