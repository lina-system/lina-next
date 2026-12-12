//! A turn whose tool calls repeat without progress ends (lina#259): the core counts the calls of a turn by tool and
//! arguments. The third identical call runs and its result says so, the fourth is refused, and the second refusal
//! ends the turn.

use super::*;

const MARKER: &str = "the-notes-marker";
const NOTE: &str = "fourth will not run";
const REFUSED: &str = "This call did not run";

fn same(tool: &str, args: &Value, count: usize) -> Vec<Reply> {
    (1..=count)
        .map(|i| call1(&format!("call_{i}"), tool, args.clone()))
        .collect()
}

async fn tool_rows(db: &Database) -> Vec<String> {
    db_col(
        db,
        "SELECT content FROM talk.messages WHERE role = 'tool' ORDER BY message_id",
    )
    .await
}

async fn ended_as_repeated(db: &Database, frames: &[Frame], tool: &str) {
    assert!(turns(db).await == ["failed"], "{:?}", turns(db).await);
    let error = f0(frames, "error");
    assert!(error["cause"] == "repeated", "{error}");
    let row = db_row(db, "SELECT cause, error FROM talk.turns").await;
    let (cause, text): (String, String) = (row.get(0), row.get(1));
    assert!(
        cause == "repeated" && text.contains(tool),
        "{cause}: {text}"
    );
}

#[tokio::test]
async fn the_engines_tool_called_the_same_way_five_times_ends_the_turn() {
    let db = alpha_db("talk_repeat_read");
    fs::write(
        workdir(&db, "talk_repeat_read").join("notes.txt"),
        format!("{MARKER}\n"),
    )
    .unwrap();
    let mut replies = same("read", &json!({"path": "notes.txt"}), 6);
    replies.push(says("Done."));
    let (m, core) = run(&db, replies);
    let frames = say(&core, "Read the notes.").await;
    ended_as_repeated(&db, &frames, "read").await;
    let sent = m.requests();
    assert!(sent.len() == 5, "the model is asked {} times", sent.len());
    let third = result(&m, "call_3");
    let (_, fourth) = &results(&sent[4].body)[3];
    has! { &third; MARKER, NOTE };
    has! { fourth; REFUSED };
    lacks! { fourth; MARKER };
    let rows = tool_rows(&db).await;
    has! { &rows[2]; MARKER, NOTE };
    has! { &rows[3]; REFUSED };
    lacks! { &rows[3]; MARKER };
}

#[tokio::test]
async fn a_host_tool_called_the_same_way_five_times_ends_the_turn() {
    let db = alpha_db("talk_repeat_host");
    let mut replies = same("work_list", &json!({}), 6);
    replies.push(says("Done."));
    let (m, core) = run(&db, replies);
    let frames = say(&core, "What is on the list?").await;
    ended_as_repeated(&db, &frames, "work_list").await;
    let sent = m.requests();
    assert!(sent.len() == 5, "the model is asked {} times", sent.len());
    has! { &results(&sent[3].body)[2].1; NOTE };
    has! { &results(&sent[4].body)[3].1; REFUSED };
    let rows = tool_rows(&db).await;
    has! { &rows[2]; NOTE };
    has! { &rows[3]; REFUSED };
}

/// Arguments its schema takes but the tool refuses: every call fails inside the host tool with the same error.
#[tokio::test]
async fn a_host_tool_that_fails_the_same_way_five_times_ends_the_turn() {
    const FAILED: &str = "closed_days must be a whole number of days, at least 1";
    let db = alpha_db("talk_repeat_host_failing");
    let mut replies = same("work_list", &json!({"closed_days": 0}), 6);
    replies.push(says("Done."));
    let (m, core) = run(&db, replies);
    let frames = say(&core, "What did I close?").await;
    ended_as_repeated(&db, &frames, "work_list").await;
    let sent = m.requests();
    assert!(sent.len() == 5, "the model is asked {} times", sent.len());
    let shown = results(&sent[4].body);
    for (_, failed) in &shown[..2] {
        has! { failed; FAILED };
        lacks! { failed; NOTE };
    }
    has! { &shown[2].1; FAILED, NOTE };
    has! { &shown[3].1; REFUSED };
    lacks! { &shown[3].1; FAILED };
    let rows = tool_rows(&db).await;
    has! { &rows[2]; FAILED, NOTE };
    has! { &rows[3]; REFUSED };
}

#[tokio::test]
async fn calls_that_cycle_through_a_few_tools_end_the_turn_at_the_fifth_round() {
    for (name, files) in [
        ("talk_repeat_two", vec!["a.txt", "b.txt"]),
        ("talk_repeat_three", vec!["a.txt", "b.txt", "c.txt"]),
    ] {
        let db = alpha_db(name);
        let wd = workdir(&db, name);
        for file in &files {
            fs::write(wd.join(file), format!("{MARKER} {file}\n")).unwrap();
        }
        let rounds = 6;
        let mut replies: Vec<Reply> = (0..rounds * files.len())
            .map(|i| {
                call1(
                    &format!("call_{i}"),
                    "read",
                    json!({"path": files[i % files.len()]}),
                )
            })
            .collect();
        replies.push(says("Done."));
        let (m, core) = run(&db, replies);
        let frames = say(&core, "Read the files.").await;
        ended_as_repeated(&db, &frames, "read").await;
        let asked = m.requests().len();
        assert!(asked == 4 * files.len() + 1, "{name}: asked {asked} times");
    }
}

fn one_helper() -> Reply {
    let tasks = json!([{"task": "Look.", "solutionSpace": "one look", "name": "Looker"}]);
    call1(
        "call_task",
        "task",
        json!({"context": "Check.", "tasks": tasks}),
    )
}

/// A subagent's call ids are its own: a call that has the id of one of the session's is counted as the call it is.
#[tokio::test]
async fn a_subagents_call_with_a_call_id_of_the_session_is_counted_as_its_own() {
    let db = alpha_db("talk_repeat_sub_id");
    let wd = workdir(&db, "talk_repeat_sub_id");
    fs::write(wd.join("a.txt"), "the session's file\n").unwrap();
    fs::write(wd.join("b.txt"), format!("{MARKER}\n")).unwrap();
    // The session's fourth read of a.txt, `call_4`, is refused; the subagent's one read of b.txt is `call_4` too.
    let m = Magpie::answering(|req| {
        let done = results(&req.body).len();
        if subagent(req) {
            return if done == 0 {
                call1("call_4", "read", json!({"path": "b.txt"}))
            } else {
                says("Looked.")
            };
        }
        match done {
            0..=3 => call1(
                &format!("call_{}", done + 1),
                "read",
                json!({"path": "a.txt"}),
            ),
            4 => one_helper(),
            _ => says("Done."),
        }
    });
    let core = Core::start(&db, &m);
    done(&say(&core, "Read a.txt, then have a helper look.").await);
    let sent = m.requests();
    let after = sent
        .iter()
        .find(|r| subagent(r) && !results(&r.body).is_empty())
        .expect("the subagent is asked after its read");
    let (_, read) = &results(&after.body)[0];
    has! { read; MARKER };
    lacks! { read; REFUSED, NOTE };
}

/// A subagent's call that no gate sees (an unknown tool, arguments the tool's schema refuses) counts as the session's
/// does, so a subagent that repeats one ends the turn long before its own limit of requests.
#[tokio::test]
async fn a_subagent_that_repeats_a_call_no_gate_sees_ends_the_turn() {
    for (name, tool, args) in [
        ("talk_repeat_sub_unknown", "no_such_tool", json!({"x": 1})),
        ("talk_repeat_sub_bad_args", "read", json!({"no_path": 1})),
    ] {
        let db = alpha_db(name);
        let called = args.clone();
        let m = Magpie::answering(move |req| {
            let done = results(&req.body).len();
            if subagent(req) {
                return call1(&format!("sub_{done}"), tool, called.clone());
            }
            if done == 0 {
                one_helper()
            } else {
                says("Done.")
            }
        });
        let core = Core::start(&db, &m);
        let frames = say(&core, "Have a helper look.").await;
        ended_as_repeated(&db, &frames, tool).await;
        let asked = m.requests().iter().filter(|r| subagent(r)).count();
        assert!(asked < 10, "{name}: the subagent is asked {asked} times");
    }
}

/// The core is slow to read the engine while a subagent repeats a call no gate sees: each subagent request leaves a row of
/// `public.model_calls`, written as the core reads the engine, so with that table locked the core reads nothing more. The
/// subagent waits for the count of each call, so it is asked once for each call up to the fifth, which ends the turn,
/// and no more (lina#844).
#[tokio::test]
async fn a_subagent_waits_for_the_core_to_count_the_calls_it_repeats() {
    let db = alpha_db("talk_repeat_sub_slow_core");
    let (first, on_first) = std::sync::mpsc::channel();
    let m = Magpie::answering(move |req| {
        let done = results(&req.body).len();
        if subagent(req) {
            let _ = first.send(());
            return call1(&format!("sub_{done}"), "no_such_tool", json!({"x": 1}));
        }
        if done == 0 {
            one_helper()
        } else {
            says("Done.")
        }
    });
    let core = Core::start(&db, &m);
    let mut slow = owner(&db).await;
    let said = say(&core, "Have a helper look.");
    let slowed = async {
        let asked = tokio::task::spawn_blocking(move || on_first.recv_timeout(WAIT))
            .await
            .unwrap();
        asked.expect("the subagent is asked");
        let lock = slow.transaction().await.unwrap();
        lock.batch_execute("LOCK TABLE public.model_calls IN EXCLUSIVE MODE")
            .await
            .unwrap();
        tokio::time::sleep(Duration::from_secs(3)).await;
        lock.commit().await.unwrap();
    };
    let (frames, ()) = tokio::join!(said, slowed);
    ended_as_repeated(&db, &frames, "no_such_tool").await;
    let asked = m.requests().iter().filter(|r| subagent(r)).count();
    assert_eq!(asked, 5, "the subagent is asked {asked} times");
}

#[tokio::test]
async fn an_unknown_tool_called_the_same_way_again_and_again_ends_the_turn() {
    let db = alpha_db("talk_repeat_unknown");
    let mut replies = same("no_such_tool", &json!({"x": 1}), 8);
    replies.push(says("Done."));
    let (_m, core) = run(&db, replies);
    let frames = say(&core, "Do the thing.").await;
    ended_as_repeated(&db, &frames, "no_such_tool").await;
}
