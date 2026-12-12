//! Node protocol, leases, resume, timeouts, stops, notes, git isolation, and artifacts (lina#1152).

use std::fs;
use std::io::Write;
use std::os::unix::fs::PermissionsExt;
use std::path::Path;
use std::time::{Duration, Instant};

use lina_core::goals::{self, Check, NewRun, Noted, RunId, StartedBy, TaskId, TaskKind};
use lina_core::nodes;
use lina_core::store::Store;
use reqwest::StatusCode;
use rustix::process::{Pid, Signal, kill_process_group, test_kill_process};
use serde_json::{Value, json};
use uuid::Uuid;

use super::lina_node::{self, Runner, git};
use super::server::Core;
use super::{Harness, LEASE, TaskOpts, eventually, run_info, run_lease, shared};

const TABLES: [&str; 10] = [
    "public.nodes",
    "goals.goals",
    "goals.tasks",
    "goals.runs",
    "goals.artifacts",
    "goals.todos",
    "goals.retros",
    "public.routines",
    "public.fires",
    "public.events",
];
const UNREAD: &str = ": RESULT.md is missing or does not parse";
const CLAUDE_SAID: &str = "args: -p --permission-mode acceptEdits --allowedTools WebSearch,WebFetch --safe-mode --settings {\"ultracode\":false} --input-format stream-json --output-format stream-json --verbose";

async fn queued_task(
    h: &Harness,
    kind: TaskKind,
    brief: &str,
) -> (lina_core::goals::GoalId, TaskId, RunId) {
    h.queue_one(
        "ship",
        TaskOpts {
            kind,
            brief,
            ..Default::default()
        },
    )
    .await
}

async fn queued_files(h: &Harness, brief: &str, files: &[&str]) -> (TaskId, RunId) {
    let done_when = json!({"nonempty_files": files}).to_string();
    let opts = TaskOpts {
        brief,
        done_when: &done_when,
        ..Default::default()
    };
    let (_, task, run) = h.queue_one("ship", opts).await;
    (task, run)
}

fn other() -> TaskKind {
    TaskKind::Other { doer: None }
}

async fn snapshot(store: &Store) -> Vec<String> {
    shared(store, async |tx| {
        let mut prints = Vec::new();
        for t in TABLES {
            let sql = format!(
                "SELECT md5(coalesce(string_agg(t::text, '|' ORDER BY t::text), '')) FROM {t} t"
            );
            prints.push(tx.query_one(&sql, &[]).await?.get(0));
        }
        Ok(prints)
    })
    .await
}

async fn second_attempt(store: &Store, task: TaskId) -> Option<Uuid> {
    shared(store, async |tx| {
        Ok(tx
            .query_opt(
                "SELECT run_id FROM goals.runs WHERE task_id = $1 AND attempt = 2",
                &[&task.0],
            )
            .await?
            .map(|r| r.get(0)))
    })
    .await
}

async fn pid_from(path: &Path) -> Pid {
    let s = eventually("pid missing", async || {
        fs::read_to_string(path).ok().filter(|p| p.ends_with('\n'))
    })
    .await;
    Pid::from_raw(s.trim().parse().unwrap()).unwrap()
}

async fn stored_facts(h: &Harness, id: lina_core::nodes::MachineId) -> Value {
    h.shared(async |tx| {
        Ok(tx
            .query_one(
                "SELECT facts FROM public.nodes WHERE node_id = $1",
                &[&id.0],
            )
            .await?
            .get(0))
    })
    .await
}

fn text(v: &Value) -> &str {
    v.as_str().unwrap()
}

#[tokio::test]
async fn a_poll_stores_the_facts_and_appends_a_machine_event_only_when_they_change() {
    let h = Harness::with_args("runner_facts", &["--lease", LEASE]).await;
    let (id, token) = h.join("box").await;
    let runner = h.scripted(&token);
    let mut changed = super::facts();
    changed["steady"] = json!(false);
    changed["gpus"] = json!([{"index": 0, "memory": 24000}]);

    for (sent, appended) in [(super::facts(), 1), (super::facts(), 0), (changed, 1)] {
        let cursor = h.store.last_event().await.unwrap();
        runner.poll_with(0, &[], &sent).await;
        assert_eq!(stored_facts(&h, id).await, sent);
        let events: Vec<_> = h
            .store
            .events_after(cursor)
            .await
            .unwrap()
            .into_iter()
            .map(|e| (e.source, e.kind, e.id))
            .collect();
        assert_eq!(
            events,
            vec![("goals".into(), "machine".into(), id.0.to_string()); appended]
        );
    }
}

#[tokio::test]
async fn a_poll_without_permissions_or_gpus_is_accepted_and_stores_none() {
    let h = Harness::with_args("runner_facts_none", &["--lease", LEASE]).await;
    let (id, token) = h.join("box").await;
    let runner = h.scripted(&token);
    let mut sent = super::facts();
    for absent in ["permissions", "gpus", "gpu_slots"] {
        sent.as_object_mut().unwrap().remove(absent);
    }
    runner.poll_with(0, &[], &sent).await;
    let stored = stored_facts(&h, id).await;
    assert_eq!(
        (
            &stored["permissions"],
            &stored["gpus"],
            &stored["gpu_slots"]
        ),
        (&json!([]), &json!([]), &json!(1))
    );
}

#[tokio::test]
async fn one_of_two_racing_machines_holds_the_run_and_a_lost_holder_changes_nothing() {
    let h = Harness::with_args("runner_claim", &["--lease", LEASE, "--hold", "0"]).await;
    let (_, task, _) = queued_task(&h, other(), "ship it").await;
    let (first_machine, first_token) = h.join("first").await;
    let (second_machine, second_token) = h.join("second").await;
    h.shared(async |tx| {
        tx.execute(
            "UPDATE public.routines SET next_due = now() + interval '1 day' WHERE job IS NOT NULL",
            &[],
        )
        .await?;
        Ok(())
    })
    .await;
    let (first, second) = (h.scripted(&first_token), h.scripted(&second_token));

    first.poll(0, &[]).await;
    second.poll(0, &[]).await;
    let cursor = h.store.last_event().await.unwrap();
    let (a, b) = tokio::join!(first.poll(1, &[]), second.poll(1, &[]));
    assert_eq!(a["lease"].as_f64(), Some(2.0));
    assert_ne!(a["run"].is_null(), b["run"].is_null(), "{a} {b}");
    let (holder, holder_machine, won, loser, lost) = if a["run"].is_null() {
        (&second, second_machine, &b, &first, &a)
    } else {
        (&first, first_machine, &a, &second, &b)
    };
    assert_eq!((&lost["run"], &lost["stop"]), (&Value::Null, &json!([])));
    let given = &won["run"];
    assert_eq!(
        (text(&given["task"]), &given["tool"]),
        (task.0.to_string().as_str(), &json!("claude"))
    );
    assert!(
        text(&given["brief"]).starts_with("ship it\n\nRules of this run:\n"),
        "{}",
        given["brief"]
    );
    assert_eq!(
        (&given["repo"], &given["base"]),
        (&Value::Null, &Value::Null)
    );
    let (first_run, first_claim) = (text(&given["run"]), text(&given["claim"]));
    let first_id: Uuid = first_run.parse().unwrap();
    let (state, _, on, lease_until, _) = run_lease(&h.store, RunId(first_id)).await;
    assert_eq!((state.as_str(), on), ("running", Some(holder_machine.0)));
    let events: Vec<_> = h
        .store
        .events_after(cursor)
        .await
        .unwrap()
        .into_iter()
        .map(|e| (e.source, e.kind, e.id))
        .collect();
    assert_eq!(events, [("goals".into(), "run".into(), first_run.into())]);

    let before = snapshot(&h.store).await;
    assert_eq!(
        loser
            .end(first_run, &Uuid::new_v4().to_string(), "not mine")
            .await,
        StatusCode::CONFLICT
    );
    assert_eq!(snapshot(&h.store).await, before);

    let beat = holder.poll(0, &[(first_run, first_claim)]).await;
    assert_eq!((&beat["run"], &beat["stop"]), (&Value::Null, &json!([])));
    assert!(run_lease(&h.store, RunId(first_id)).await.3 > lease_until);

    let dl = Instant::now() + Duration::from_secs(30);
    let taken = loop {
        let t = loser.poll(1, &[]).await;
        if !t["run"].is_null() {
            break t;
        }
        assert!(Instant::now() < dl, "the run is not taken");
        tokio::time::sleep(Duration::from_millis(500)).await;
    };
    let (state, cause, _, _, _) = run_info(&h.store, RunId(first_id)).await;
    assert_eq!((state.as_str(), cause.as_str()), ("rejected", "lost"));
    let next = second_attempt(&h.store, task).await.unwrap();
    let (next_run, next_claim) = (text(&taken["run"]["run"]), text(&taken["run"]["claim"]));
    assert_eq!(
        (next_run, text(&taken["run"]["task"])),
        (next.to_string().as_str(), task.0.to_string().as_str())
    );

    let before = snapshot(&h.store).await;
    assert_eq!(
        holder.end(first_run, first_claim, "late").await,
        StatusCode::CONFLICT
    );
    assert_eq!(snapshot(&h.store).await, before);
    assert_eq!(
        holder.poll(0, &[(first_run, first_claim)]).await["stop"],
        json!([first_run])
    );
    assert_eq!(
        loser.end(next_run, next_claim, "shipped").await,
        StatusCode::NO_CONTENT
    );
    let (cause, _, res, _) = h.reaches(RunId(next), "unverified").await;
    assert_eq!(
        (cause.as_str(), res.as_deref()),
        (format!("exit{UNREAD}").as_str(), Some("shipped"))
    );
}

#[tokio::test]
async fn a_lost_machine_s_next_attempt_starts_from_the_branch_it_pushed() {
    const RESUMED: &str = "if [ -f first.txt ]; then\n  echo second > second.txt; git add second.txt; git commit -qm second\nelse\n  echo $$ > ../tool.pid; echo first > first.txt; git add first.txt; git commit -qm first; sleep 20\nfi\n";
    let h = Harness::with_args("runner_lost", &["--lease", LEASE, "--hold", "0"]).await;
    let origin = lina_node::origin(&h.scratch.0);
    let kind = TaskKind::Code {
        repo: origin.to_str().unwrap().into(),
        base: None,
    };
    let (_, task, first) = queued_task(&h, kind, RESUMED).await;
    let (_, first_token) = h.join("first").await;
    let (_, second_token) = h.join("second").await;
    let holder = h.runner("first", &first_token, 1, &["--push-every", "1"]);
    let branch = format!("lina/{}", task.0);
    let pushed = eventually("branch not pushed", async || {
        lina_node::tip(&origin, &branch)
    })
    .await;
    let tool = pid_from(&h.task_dir("first", task).join("tool.pid")).await;
    drop(holder);
    kill_process_group(tool, Signal::KILL).unwrap();

    let _taker = h.runner("second", &second_token, 1, &["--push-every", "1"]);
    let dl = Instant::now() + Duration::from_secs(30);
    let next = loop {
        if let Some(n) = second_attempt(&h.store, task).await {
            break RunId(n);
        }
        assert!(Instant::now() < dl, "the run is not taken");
        tokio::time::sleep(Duration::from_millis(500)).await;
    };
    let (st, c, _, _, _) = run_info(&h.store, first).await;
    assert_eq!((st.as_str(), c.as_str()), ("rejected", "lost"));
    let (cause, exit_code, _, head) = h.reaches(next, "checking").await;
    assert_eq!((cause.as_str(), exit_code), ("exit", Some(0)));
    let head = head.unwrap();
    assert_eq!(lina_node::tip(&origin, &branch).as_ref(), Some(&head));
    assert_eq!(git(&origin, &["rev-parse", &format!("{head}^")]), pushed);
}

#[tokio::test]
async fn a_code_task_starts_from_its_base_and_its_next_run_continues_in_its_folder() {
    let h = Harness::with_args("runner_code", &["--lease", LEASE]).await;
    let origin = lina_node::origin(&h.scratch.0);
    let repo = origin.to_str().unwrap().to_owned();
    let based =
        "printf 'the run result' > RESULT.md; echo two > two.txt; git add -A; git commit -qm two";
    let (_, based_task, based_run) = queued_task(
        &h,
        TaskKind::Code {
            repo: repo.clone(),
            base: Some("feature".into()),
        },
        based,
    )
    .await;
    let failing = "echo left > left.txt; printf 'fai\\000led' > RESULT.md; exit 3";
    let (_, failing_task, failing_run) =
        queued_task(&h, TaskKind::Code { repo, base: None }, failing).await;
    let (_, token) = h.join("only").await;
    let _runner = h.runner("machine", &token, 2, &[]);

    let (cause, exit_code, run_result, head) = h.reaches(based_run, "checking").await;
    assert_eq!(
        (cause.as_str(), exit_code, run_result.as_deref()),
        ("exit", Some(0), Some("the run result"))
    );
    let head = head.unwrap();
    assert_eq!(
        lina_node::tip(&origin, &format!("lina/{}", based_task.0)).as_ref(),
        Some(&head)
    );
    assert_eq!(
        Some(git(&origin, &["rev-parse", &format!("{head}^")])),
        lina_node::tip(&origin, "feature")
    );
    assert_eq!(
        git(&origin, &["ls-tree", "-r", "--name-only", &head])
            .lines()
            .collect::<Vec<_>>(),
        ["README.md", "feature.txt", "two.txt"]
    );
    let tf = h.task_dir("machine", based_task);
    let mut entries: Vec<String> = fs::read_dir(&tf)
        .unwrap()
        .map(|e| e.unwrap().file_name().into_string().unwrap())
        .collect();
    entries.sort();
    assert_eq!(entries, ["brief.md", "log.txt", "work"]);
    let given = fs::read_to_string(tf.join("brief.md")).unwrap();
    assert!(
        given.starts_with(&format!("{based}\n\nRules of this run:\n")),
        "{given}"
    );

    let (cause, exit_code, run_result, head) = h.reaches(failing_run, "checking").await;
    assert_eq!(
        (cause.as_str(), exit_code, run_result.as_deref(), head),
        ("exit", Some(3), Some("failed"), None)
    );

    let continued = "test -f left.txt; test ! -f RESULT.md; printf continued > RESULT.md";
    let next = h
        .shared(async |tx| {
            assert!(goals::run_check(tx, failing_run, Check::Rejected("it exited with 3")).await?);
            let nr = NewRun {
                brief: continued,
                started_by: StartedBy::Agent,
                tool: None,
            };
            Ok(goals::run_queue(tx, failing_task, nr).await?.unwrap())
        })
        .await;
    let (cause, exit_code, run_result, _) = h.reaches(next, "checking").await;
    assert_eq!(
        (cause.as_str(), exit_code, run_result.as_deref()),
        ("exit", Some(0), Some("continued"))
    );
    let log = fs::read_to_string(h.task_dir("machine", failing_task).join("log.txt")).unwrap();
    let starts: Vec<&str> = log.lines().filter(|l| l.starts_with("args: ")).collect();
    let second = "args: -p --permission-mode acceptEdits --allowedTools WebSearch,WebFetch --safe-mode --settings {\"ultracode\":false} --continue --input-format stream-json --output-format stream-json --verbose";
    assert_eq!(starts, [CLAUDE_SAID, second]);
}

#[tokio::test]
async fn a_run_past_its_wall_time_times_out_and_a_stopped_run_ends_its_tool() {
    let h = Harness::with_args("runner_stop", &["--lease", LEASE]).await;
    let (_, timed_token) = h.join("timed").await;
    let (_, stopped_token) = h.join("stopped").await;

    let (_, timed_task, timed) = queued_task(&h, other(), "sleep 20").await;
    let timed_runner = h.runner("timed", &timed_token, 1, &["--wall", "1"]);
    assert_eq!(
        h.reaches(timed, "unverified").await,
        (format!("timeout: {CLAUDE_SAID}{UNREAD}"), None, None, None)
    );
    let work = h.task_dir("timed", timed_task).join("work");
    assert!(work.is_dir() && !work.join(".git").exists());
    drop(timed_runner);

    let (goal, stopped_task, stopped) =
        queued_task(&h, other(), "echo $$ > ../tool.pid; sleep 20").await;
    let _runner = h.runner("stopped", &stopped_token, 1, &[]);
    let tool = pid_from(&h.task_dir("stopped", stopped_task).join("tool.pid")).await;
    assert!(
        h.shared(async |tx| goals::goal_stop(tx, goal, "no").await)
            .await
    );
    let stopping = Instant::now();
    eventually("tool still alive", async || {
        test_kill_process(tool).is_err().then_some(())
    })
    .await;
    assert!(stopping.elapsed() < Duration::from_secs(10));
    tokio::time::sleep(Duration::from_secs(1)).await;
    assert_eq!(run_info(&h.store, stopped).await.0, "cancelled");
}

#[tokio::test]
async fn a_push_that_stalls_does_not_hold_back_the_stop() {
    const STALLED: &str =
        "echo $$ > ../tool.pid\necho a > a.txt; git add a.txt; git commit -qm a; sleep 20\n";
    let h = Harness::with_args("runner_stalled_push", &["--lease", LEASE]).await;
    let origin = lina_node::origin(&h.scratch.0);
    let kind = TaskKind::Code {
        repo: origin.to_str().unwrap().into(),
        base: None,
    };
    let (goal, task, run_id) = queued_task(&h, kind, STALLED).await;
    let (_, token) = h.join("stalled").await;
    let _runner = h.runner("machine", &token, 1, &["--push-every", "1"]);
    let folder = h.task_dir("machine", task);
    let receive = origin.join("hooks/pre-receive");
    fs::write(
        &receive,
        format!(
            "#!/bin/sh\necho $$ > '{}'\nsleep 20\n",
            folder.join("hook.pid").display()
        ),
    )
    .unwrap();
    fs::set_permissions(&receive, fs::Permissions::from_mode(0o755)).unwrap();
    let tool = pid_from(&folder.join("tool.pid")).await;
    let hook = pid_from(&folder.join("hook.pid")).await;

    assert!(
        h.shared(async |tx| goals::goal_stop(tx, goal, "no").await)
            .await
    );
    let stopping = Instant::now();
    eventually("tool alive", async || {
        test_kill_process(tool).is_err().then_some(())
    })
    .await;
    eventually("hook alive", async || {
        test_kill_process(hook).is_err().then_some(())
    })
    .await;
    assert!(stopping.elapsed() < Duration::from_secs(10));
    assert_eq!(run_info(&h.store, run_id).await.0, "cancelled");
}

#[tokio::test]
async fn a_slow_end_report_holds_back_no_poll_and_an_ended_tool_leaves_nothing_running() {
    let h = Harness::with_args("runner_slow_report", &["--lease", "4"]).await;
    let (_, task, run_id) = queued_task(&h, other(), "sleep 20 &\necho $! > ../tool.pid\n").await;
    let (_, token) = h.join("slow").await;
    let gate = h.gate().await;
    let _runner = Runner::start_at(&h.dir("machine"), &gate.base, &token, 1, &h.bin, &[]);
    let left = pid_from(&h.task_dir("machine", task).join("tool.pid")).await;
    gate.waiting().await;
    let ended = Instant::now();
    eventually("left alive", async || {
        test_kill_process(left).is_err().then_some(())
    })
    .await;
    assert!(ended.elapsed() < Duration::from_secs(5));

    tokio::time::sleep(Duration::from_secs(16)).await;
    assert_eq!(run_info(&h.store, run_id).await.0, "running");
    assert_eq!(second_attempt(&h.store, task).await, None);

    gate.open();
    let (cause, exit_code, _, _) = h.reaches(run_id, "unverified").await;
    assert_eq!(
        (cause, exit_code),
        (format!("exit 0: done{UNREAD}"), Some(0))
    );
}

#[tokio::test]
async fn a_note_to_a_running_run_reaches_its_tool_without_stopping_it() {
    const BUSY: &str = "echo $$ > ../tool.pid\nsleep 8\necho notes > notes.md\nprintf 'result: done\\nstands: It is written.\\nnext: Read the notes.\\nartifacts: notes.md\\n\\nSee the file.\\n' > RESULT.md\n";
    let h = Harness::with_args("runner_note", &["--lease", LEASE]).await;
    let (task, run_id) = queued_files(&h, BUSY, &["notes.md"]).await;
    let (_, token) = h.join("noted").await;
    let _runner = h.runner("machine", &token, 1, &[]);
    let folder = h.task_dir("machine", task);
    let tool = pid_from(&folder.join("tool.pid")).await;
    let claim = async || -> Option<Uuid> {
        h.shared(async |tx| {
            Ok(tx
                .query_one(
                    "SELECT claim FROM goals.runs WHERE run_id = $1",
                    &[&run_id.0],
                )
                .await?
                .get(0))
        })
        .await
    };
    let held = claim().await;
    assert!(held.is_some());
    assert_eq!(
        h.shared(async |tx| goals::run_note(tx, run_id, "Use the new list.").await)
            .await,
        Noted::Left
    );

    let notes = eventually("notes missing", async || {
        fs::read_to_string(folder.join("notes.txt"))
            .ok()
            .filter(|n| n.ends_with('\n'))
    })
    .await;
    assert_eq!(notes, "Use the new list.\n");
    assert!(
        test_kill_process(tool).is_ok()
            && !folder.join("work/RESULT.md").exists()
            && claim().await == held
    );

    let (cause, exit_code, _, _) = h.reaches(run_id, "proven").await;
    assert_eq!((cause.as_str(), exit_code), ("exit", Some(0)));
    assert_eq!(
        fs::read_to_string(folder.join("notes.txt")).unwrap(),
        "Use the new list.\n"
    );
    let rows: (i64, i64) = h
        .shared(async |tx| {
            let r = tx
                .query_one(
                    "SELECT count(*), count(handed_at) FROM goals.run_notes WHERE run_id = $1",
                    &[&run_id.0],
                )
                .await?;
            Ok((r.get(0), r.get(1)))
        })
        .await;
    assert_eq!(rows, (1, 1), "the note is stored once and was handed");
}

#[tokio::test]
async fn a_runner_uploads_the_files_its_run_result_names_before_the_end_report() {
    const WITH_FILES: &str = "mkdir out; echo notes > notes.md; echo '1,2' > out/data.csv\nprintf 'result: done\\nstands: It is written.\\nnext: Read the notes.\\nartifacts: notes.md, out/data.csv\\n\\nSee the files.\\n' > RESULT.md\n";
    let h = Harness::with_args("runner_artifacts", &["--lease", LEASE]).await;
    let (task, run_id) = queued_files(&h, WITH_FILES, &["notes.md", "out/data.csv"]).await;
    let (_, token) = h.join("uploader").await;
    let _runner = h.runner("machine", &token, 1, &[]);

    h.reaches(run_id, "proven").await;
    let work = h.task_dir("machine", task).join("work");
    for name in ["notes.md", "out/data.csv"] {
        let bytes = fs::read(work.join(name)).unwrap();
        let stored = h
            .shared(async |tx| goals::artifact(tx, run_id, name).await)
            .await
            .unwrap();
        assert_eq!(
            (stored.sha256, stored.bytes),
            (
                lina_core::artifacts::sha256(&bytes).to_vec(),
                i64::try_from(bytes.len()).unwrap()
            )
        );
    }
}

async fn resumed(
    name: &str,
    brief: &str,
    state: &str,
) -> (
    Harness,
    RunId,
    (String, Option<i32>, Option<String>, Option<String>),
) {
    let h = Harness::with_args(name, &["--lease", LEASE]).await;
    let (_, run_id) = queued_files(&h, brief, &["notes.md"]).await;
    let (_, token) = h.join(name).await;
    let _runner = h.runner("machine", &token, 1, &[]);
    let ended = h.reaches(run_id, state).await;
    let attempt: i32 = h
        .shared(async |tx| {
            Ok(tx
                .query_one(
                    "SELECT attempt FROM goals.runs WHERE run_id = $1",
                    &[&run_id.0],
                )
                .await?
                .get(0))
        })
        .await;
    assert_eq!(attempt, 1, "a usage limit resumes the same run");
    (h, run_id, ended)
}

#[tokio::test]
async fn a_run_resumed_after_a_usage_limit_is_not_proved_by_a_file_from_before_it() {
    const BRIEF: &str = "if test -f notes.md; then\n  rm -f notes.md\n  printf 'result: done\\nstands: The file is gone.\\nnext: Read the notes.\\nartifacts: notes.md\\n\\nGone.\\n' > RESULT.md\n  exit 0\nfi\nprintf 'stale\\n' > notes.md\nprintf 'result: done\\nstands: Stopped at the limit.\\nnext: Read the notes.\\nartifacts: notes.md\\n\\nStale.\\n' > RESULT.md\necho 'usage limit reached. Your limit resets at 2020-01-01T00:00:00Z'\nexit 1\n";
    let (_, _, ended) = resumed("runner_limit_stale", BRIEF, "rejected").await;
    assert_eq!(
        (ended.0.as_str(), ended.1, ended.2.as_deref()),
        (
            "exit: notes.md was not uploaded",
            Some(0),
            Some(
                "result: done\nstands: The file is gone.\nnext: Read the notes.\nartifacts: notes.md\n\nGone.\n"
            )
        )
    );
}

#[tokio::test]
async fn a_run_resumed_after_a_usage_limit_is_verified_on_the_files_it_uploads() {
    const BRIEF: &str = "if test -f notes.md; then\n  printf 'fresh\\n' > notes.md\n  printf 'result: done\\nstands: The file is current.\\nnext: Read the notes.\\nartifacts: notes.md\\n\\nFresh.\\n' > RESULT.md\n  exit 0\nfi\nprintf 'stale\\n' > notes.md\nprintf 'result: done\\nstands: Stopped at the limit.\\nnext: Read the notes.\\nartifacts: notes.md\\n\\nStale.\\n' > RESULT.md\necho 'usage limit reached. Your limit resets at 2020-01-01T00:00:00Z'\nexit 1\n";
    let (h, run_id, ended) = resumed("runner_limit_fresh", BRIEF, "proven").await;
    assert_eq!(
        (ended.0.as_str(), ended.1, ended.2.as_deref()),
        (
            "exit",
            Some(0),
            Some(
                "result: done\nstands: The file is current.\nnext: Read the notes.\nartifacts: notes.md\n\nFresh.\n"
            )
        )
    );
    let stored = h
        .shared(async |tx| goals::artifact(tx, run_id, "notes.md").await)
        .await
        .unwrap();
    let fresh = b"fresh\n";
    assert_eq!(
        (stored.sha256, stored.bytes),
        (
            lina_core::artifacts::sha256(fresh).to_vec(),
            i64::try_from(fresh.len()).unwrap()
        )
    );
}

#[tokio::test]
async fn a_core_that_was_down_past_the_lease_loses_no_run_whose_runner_polls_again() {
    let args = ["--lease", "4", "--hold", "0"];
    let mut h = Harness::with_args("runner_core_down", &args).await;
    let (_, task, run_id) = queued_task(&h, other(), "go").await;
    let (_, token) = h.join("patient").await;
    let (_, other_token) = h.join("eager").await;
    let given = h.scripted(&token).poll(1, &[]).await;
    let (run_text, claim) = (text(&given["run"]["run"]), text(&given["run"]["claim"]));
    assert_eq!(run_text, run_id.0.to_string());

    h.core = {
        drop(h.core);
        tokio::time::sleep(Duration::from_secs(9)).await;
        Core::start_with_args(&h.db, &h.magpie, &args)
    };
    tokio::time::sleep(Duration::from_millis(500)).await;
    assert_eq!(
        h.scripted(&other_token).poll(1, &[]).await["run"],
        Value::Null
    );
    assert_eq!(
        h.scripted(&token).poll(0, &[(run_text, claim)]).await["stop"],
        json!([])
    );
    assert_eq!(run_info(&h.store, run_id).await.0, "running");
    assert_eq!(second_attempt(&h.store, task).await, None);
}

#[tokio::test]
async fn a_machine_that_gets_a_task_back_starts_from_what_another_machine_pushed() {
    const ONE_MORE: &str = "n=$(ls f*.txt 2>/dev/null | wc -l | tr -d ' ')\necho $n > f$n.txt; git add f$n.txt; git commit -qm f$n\n";
    let h = Harness::with_args("runner_back", &["--lease", LEASE]).await;
    let origin = lina_node::origin(&h.scratch.0);
    let kind = TaskKind::Code {
        repo: origin.to_str().unwrap().into(),
        base: None,
    };
    let (_, task, first) = queued_task(&h, kind, ONE_MORE).await;
    let (_, here_token) = h.join("here").await;
    let (_, there_token) = h.join("there").await;
    let again = async |run: RunId| {
        h.shared(async |tx| {
            assert!(goals::run_check(tx, run, Check::Rejected("once more")).await?);
            Ok(goals::run_queue(
                tx,
                task,
                NewRun {
                    brief: ONE_MORE,
                    started_by: StartedBy::Agent,
                    tool: None,
                },
            )
            .await?
            .unwrap())
        })
        .await
    };
    let pushed = async |run: RunId, folder: &str| {
        let (cause, exit_code, _, head) = h.reaches(run, "checking").await;
        let log = h.task_dir(folder, task).join("log.txt");
        assert_eq!(
            (cause.as_str(), exit_code),
            ("exit", Some(0)),
            "log.txt:\n{}",
            fs::read_to_string(log).unwrap_or_default()
        );
        head.unwrap()
    };

    let here = h.runner("here", &here_token, 1, &[]);
    let first_head = pushed(first, "here").await;
    drop(here);
    let second = again(first).await;
    let there = h.runner("there", &there_token, 1, &[]);
    let second_head = pushed(second, "there").await;
    drop(there);
    let third = again(second).await;
    let _here = h.runner("here", &here_token, 1, &[]);
    let third_head = pushed(third, "here").await;

    let parent = |head: &str| git(&origin, &["rev-parse", &format!("{head}^")]);
    assert_eq!(
        (parent(&second_head), parent(&third_head)),
        (first_head, second_head)
    );
    assert_eq!(
        lina_node::tip(&origin, &format!("lina/{}", task.0)),
        Some(third_head)
    );
}

#[tokio::test]
async fn a_user_instruction_does_not_reach_the_run_and_a_tool_with_no_switch_is_named() {
    const CODEX: &str = "#!/bin/sh\n[ \"$1\" = --version ] && { echo 1; exit 0; }\n[ \"$1\" = update ] && exit 0\nbrief=$(cat)\nexec /bin/sh -ec \"${brief%%Rules of this run:*}\"\n";
    let h = Harness::with_args("runner_user_setup", &["--lease", LEASE]).await;
    h.install("codex", CODEX);
    let home = h.dir("home");
    fs::create_dir_all(home.join(".claude")).unwrap();
    fs::write(home.join(".claude/CLAUDE.md"), "brindle\n").unwrap();

    let bare = h.dir("bare");
    fs::create_dir_all(&bare).unwrap();
    let mut child = std::process::Command::new(h.bin.join("claude"))
        .current_dir(&bare)
        .env("HOME", &home)
        .arg("-p")
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn()
        .unwrap();
    child
        .stdin
        .take()
        .unwrap()
        .write_all(b"printf done > RESULT.md\n")
        .unwrap();
    assert!(child.wait().unwrap().success());
    let leaked = fs::read_to_string(bare.join("RESULT.md")).unwrap();
    assert!(leaked.contains("brindle"), "{leaked}");

    let (_, _, run) = queued_task(&h, other(), "printf done > RESULT.md").await;
    h.shared(async |tx| {
        tx.execute(
            "UPDATE goals.runs SET tool = 'claude' WHERE run_id = $1",
            &[&run.0],
        )
        .await?;
        Ok(())
    })
    .await;
    let (_, token) = h.join("only").await;
    let folder = h.dir("machine");
    let runner_home = lina_node::home(&folder);
    fs::create_dir_all(runner_home.join(".claude")).unwrap();
    fs::write(runner_home.join(".claude/CLAUDE.md"), "brindle\n").unwrap();
    let _runner = h.runner("machine", &token, 1, &[]);

    let (cause, exit_code, run_result, _) = h.reaches(run, "unverified").await;
    assert_eq!(
        (cause.as_str(), exit_code, run_result.as_deref()),
        (
            format!("exit 0: done{UNREAD}").as_str(),
            Some(0),
            Some("done")
        )
    );

    let named = eventually("codex is not named in the machine's facts", async || {
        let setup = h
            .shared(async |tx| {
                Ok(nodes::machines(tx)
                    .await?
                    .into_iter()
                    .find(|m| m.name == "only")
                    .unwrap()
                    .user_setup)
            })
            .await;
        setup.iter().any(|t| t == "codex").then_some(setup)
    })
    .await;
    assert_eq!(named, ["codex"]);
}

async fn planted_git_is_not_run(name: &str, unconfined: bool) {
    const PLANTED: &str = "echo planted > planted.txt\ngit add planted.txt\ngit commit -qm planted\nsha=$(git rev-parse HEAD)\nblob=$(git rev-parse HEAD:planted.txt)\nmkdir -p .git/info\nprintf '%s %s\\n' \"$sha\" aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa > .git/info/grafts\ngit update-ref \"refs/replace/$sha\" \"$blob\"\nurl=$(git remote get-url origin)\nmkdir -p .git/hooks\nprintf '%s\\n' '#!/bin/sh' 'touch ../hook-marker' > .git/hooks/pre-push\nchmod +x .git/hooks/pre-push\nprintf '%s\\n' '#!/bin/sh' 'touch ../ssh-marker' \"exec git-receive-pack '$url'\" > ../ssh-stand-in\nchmod +x ../ssh-stand-in\ngit config core.sshCommand \"$PWD/../ssh-stand-in\"\ngit remote set-url origin ssh://127.0.0.1/not-a-repo\nprintf planted > RESULT.md\n";
    let h = Harness::with_args(name, &["--lease", LEASE]).await;
    let origin = lina_node::origin(&h.scratch.0);
    let (_, task, run) = queued_task(
        &h,
        TaskKind::Code {
            repo: origin.to_str().unwrap().into(),
            base: None,
        },
        PLANTED,
    )
    .await;
    let (_, token) = h.join(name).await;
    let _runner = if unconfined {
        Runner::start_unconfined(&h.dir("machine"), &h.core, &token, &h.bin)
    } else {
        h.runner("machine", &token, 1, &[])
    };

    let (cause, exit_code, _, head) = h.reaches(run, "checking").await;
    let tf = h.task_dir("machine", task);
    let (hook, ssh) = (tf.join("hook-marker"), tf.join("ssh-marker"));
    assert!(
        !hook.exists() && !ssh.exists(),
        "hook {} ssh {}\n{}",
        hook.exists(),
        ssh.exists(),
        fs::read_to_string(tf.join("log.txt")).unwrap_or_default()
    );
    assert_eq!((cause.as_str(), exit_code), ("exit", Some(0)));
    let head = head.expect("the push did not land");
    assert_eq!(
        lina_node::tip(&origin, &format!("lina/{}", task.0)).as_ref(),
        Some(&head)
    );
    assert_eq!(
        git(&origin, &["show", &format!("{head}:planted.txt")]),
        "planted"
    );
    let seals: Vec<_> = fs::read_dir(&tf)
        .unwrap()
        .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
        .filter(|n| n.starts_with("seal-"))
        .collect();
    assert!(seals.is_empty(), "{seals:?}");
}

#[tokio::test]
async fn the_runners_git_runs_nothing_a_checkout_names() {
    planted_git_is_not_run("runner_planted", false).await;
}

#[tokio::test]
async fn an_unconfined_machine_runs_nothing_a_checkout_names() {
    planted_git_is_not_run("runner_planted_open", true).await;
}

#[tokio::test]
async fn a_run_that_names_its_result_as_an_artifact_keeps_no_artifact_of_that_name() {
    const NAMING: &str = "echo notes > notes.md\nprintf 'result: done\\nstands: It is written.\\nnext: Read the notes.\\nartifacts: RESULT.md, notes.md\\n\\nSee the file.\\n' > RESULT.md\n";
    let h = Harness::with_args("runner_result_artifact", &["--lease", LEASE]).await;
    let (_, run_id) = queued_files(&h, NAMING, &["notes.md"]).await;
    let (_, token) = h.join("namer").await;
    let _runner = h.runner("machine", &token, 1, &[]);

    h.reaches(run_id, "proven").await;
    for (name, kept) in [("notes.md", true), ("RESULT.md", false)] {
        let stored = h
            .shared(async |tx| goals::artifact(tx, run_id, name).await)
            .await;
        assert_eq!(stored.is_some(), kept, "{name}");
    }
}
