use std::fs;
use std::path::{Path, PathBuf};
use std::time::Duration;

use crate::common::*;
use lina_core::{artifacts, goals::verify};
use reqwest::StatusCode;

const RUN_RESULT: &str =
    "result: done\ntitle: Ship\nstands: It shipped.\nnext: Announce it.\n\nThe notes of the run.";

fn start(db: &Database, name: &str) -> (Core, PathBuf) {
    let home = temp_dir(&format!("verify-{name}"));
    (driver_home(db, &Magpie::start(Vec::new()), &home), home)
}
async fn queued_with(s: &Store, done_when: &str) -> (GoalId, TaskId, RunId) {
    let mut spec = new_task("Ship it", other());
    spec.done_when = done_when.into();
    spec.brief = "ship".into();
    spec.tool = None;
    let (goal, _, tasks) = open_goal(s, "alpha", "ship", "do it", &[spec]).await;
    let nr = NewRun {
        brief: "ship",
        started_by: StartedBy::Plan,
        tool: None,
    };
    let run = shared(s, async |tx| {
        Ok(goals::run_queue(tx, tasks[0], nr).await?.unwrap())
    })
    .await;
    (goal, tasks[0], run)
}
async fn try_claim(s: &Store, machine: MachineId, tool: &str) -> Option<Claimed> {
    let (tools, dur) = ([tool.into()], Duration::from_secs(600));
    shared(s, async |tx| {
        goals::run_claim(tx, machine, &tools, &[], dur).await
    })
    .await
}
async fn claim(s: &Store, machine: MachineId) -> Claimed {
    try_claim(s, machine, "claude").await.unwrap()
}
async fn end(s: &Store, claimed: &Claimed, result: &str) {
    assert!(end_run(s, claimed.run, claimed.claim, Some(result)).await);
}
async fn states(s: &Store, run: RunId) -> (String, String) {
    let sql = "SELECT r.state, t.state FROM goals.runs r JOIN goals.tasks t USING (task_id) WHERE r.run_id = $1";
    row2(s, sql, &[&run.0]).await
}
async fn wait_run_state(s: &Store, run: RunId, target: &str) {
    let msg = format!("the run is not {target}");
    until(&msg, async || states(s, run).await.0 == target).await;
}
async fn counts(core: &Core, goal: Uuid) -> (Option<i64>, Option<i64>) {
    let it = item(core, goal).await;
    let g = &it["goal"];
    (g["tasks_verified"].as_i64(), g["tasks_planned"].as_i64())
}
async fn get_art(core: &Core, run: RunId, name: &str) -> reqwest::Response {
    let u = format!("{}/runs/{}/artifacts/{name}", api(core), run.0);
    http()
        .get(u)
        .header("x-lina-token", TOKEN)
        .send()
        .await
        .unwrap()
}
async fn err_code(resp: reqwest::Response) -> (StatusCode, Value) {
    let st = resp.status();
    let code = resp.json::<Value>().await.unwrap()["error"]["code"].clone();
    (st, code)
}

async fn finish_with_notes(
    s: &Store,
    machine: MachineId,
    home: &Path,
    cause: &str,
    exit_code: Option<i32>,
) -> (GoalId, RunId) {
    let (goal, _, run) = queued_with(s, NOTES_CONDITION).await;
    let cl = claim(s, machine).await;
    assert!(
        artifacts::keep(s, home, run, cl.claim, "notes.md", b"Shipped".to_vec())
            .await
            .unwrap()
    );
    let report = format!("artifacts: notes.md\n{RUN_RESULT}");
    let end = End {
        cause,
        exit_code,
        result: Some(&report),
        head: None,
    };
    assert!(shared(s, async |tx| goals::run_end(tx, run, cl.claim, end).await).await);
    (goal, run)
}

#[tokio::test]
async fn a_run_that_ended_while_the_core_was_down_is_verified_once_whatever_the_restarts() {
    let (db, s) = store("verify_w5").await;
    let (machine, _) = invite_join(&s, "box").await;
    let home = temp_dir("verify-w5");
    let (goal, run) = finish_with_notes(&s, machine, &home, "exit", Some(0)).await;
    assert_eq!(states(&s, run).await, ("checking".into(), "planned".into()));

    let core = driver_home(&db, &Magpie::start(Vec::new()), &home);
    wait_run_state(&s, run, "proven").await;
    assert_eq!(states(&s, run).await, ("proven".into(), "done".into()));
    let one = (Some(1), Some(1));
    assert_eq!(counts(&core, goal.0).await, one);
    assert_eq!(pointing(&s, goal.0).await, 0);

    drop(core);
    let (second_goal, second_run) = finish_with_notes(&s, machine, &home, "exit", Some(0)).await;
    let core = driver_home(&db, &Magpie::start(Vec::new()), &home);
    wait_run_state(&s, second_run, "proven").await;
    assert_eq!(states(&s, run).await, ("proven".into(), "done".into()));
    assert_eq!(counts(&core, goal.0).await, one);
    assert_eq!(counts(&core, second_goal.0).await, one);
    assert_eq!(pointing(&s, second_goal.0).await, 0);
}

#[tokio::test]
async fn the_files_of_a_run_go_up_with_their_hash_and_the_run_result_that_names_one_not_uploaded_is_rejected()
 {
    let (db, s) = store("verify_artifacts").await;
    let (machine, tok) = invite_join(&s, "box").await;
    let (core, home) = start(&db, "artifacts");
    let put = async |run: RunId, name: &str, cl: &str, sha: &str, body: &'static [u8]| {
        let u = format!("{}/node/runs/{}/artifacts/{name}", api(&core), run.0);
        let q = http().put(u).bearer_auth(&tok).header("x-lina-claim", cl);
        q.header("x-lina-sha256", sha)
            .body(body)
            .send()
            .await
            .unwrap()
    };
    let named = "result: done\nstands: It shipped.\nnext: Announce it.\nartifacts: notes.md\n\nSee the file.";

    let (_, task, run) = queued_with(&s, NOTES_CONDITION).await;
    end(&s, &claim(&s, machine).await, named).await;
    wait_run_state(&s, run, "rejected").await;
    let csql = "SELECT cause FROM goals.runs WHERE run_id = $1";
    assert_eq!(
        q1::<String>(&s, csql, &[&run.0]).await,
        "exit: notes.md was not uploaded"
    );

    let fsql = "SELECT run_id FROM goals.runs WHERE task_id = $1 AND state = 'queued'";
    let run = RunId(wait_id(&s, "the rejected run has no follow-up", fsql, task.0).await);
    let claimed = claim(&s, machine).await;
    assert_eq!(claimed.run, run);
    let ctok = claimed.claim.0.to_string();
    let bytes: &'static [u8] = b"the notes of the run";
    let wrong = Uuid::new_v4().to_string();
    let (bad_sha, ok_sha) = (sha256_hex(b"other"), sha256_hex(bytes));
    let bads = [
        (
            "notes.md",
            ctok.as_str(),
            &bad_sha,
            StatusCode::UNPROCESSABLE_ENTITY,
            "hash_mismatch",
        ),
        (
            "a//b",
            ctok.as_str(),
            &ok_sha,
            StatusCode::UNPROCESSABLE_ENTITY,
            "invalid_name",
        ),
        (
            "notes.md",
            wrong.as_str(),
            &ok_sha,
            StatusCode::CONFLICT,
            "stale_claim",
        ),
    ];
    for (name, c, hash, status, code) in bads {
        assert_eq!(
            err_code(put(run, name, c, hash, bytes).await).await,
            (status, json!(code))
        );
        if code == "hash_mismatch" {
            let missing = get_art(&core, run, "notes.md").await;
            assert_eq!(
                err_code(missing).await,
                (StatusCode::NOT_FOUND, json!("unknown_artifact"))
            );
        }
    }

    assert_eq!(
        put(run, "notes.md", &ctok, &ok_sha, bytes).await.status(),
        StatusCode::NO_CONTENT
    );
    let read = get_art(&core, run, "notes.md").await;
    assert_eq!(read.status(), StatusCode::OK);
    assert_eq!(read.headers()["content-type"], "application/octet-stream");
    assert_eq!(read.bytes().await.unwrap(), bytes);

    let other_b: &'static [u8] = b"other bytes";
    let o_put = put(run, "notes.md", &ctok, &sha256_hex(other_b), other_b).await;
    assert_eq!(o_put.status(), StatusCode::NO_CONTENT);
    assert_eq!(
        get_art(&core, run, "notes.md").await.bytes().await.unwrap(),
        other_b
    );
    for kept in [bytes, other_b] {
        let p = lina_core::artifacts::blob(&home, run, &lina_core::artifacts::sha256(kept));
        assert_eq!(fs::read(p).unwrap(), kept);
    }

    end(&s, &claimed, named).await;
    wait_run_state(&s, run, "proven").await;
    let runs = item(&core, task.0).await["task"]["runs"].clone();
    assert_eq!(runs[1]["state"], json!("proven"), "{runs}");
    assert_eq!(runs[1]["artifacts"], json!(["notes.md"]), "{runs}");
}

async fn run_verify_with_end(name: &str, cause: &str, exit_code: Option<i32>) -> (String, String) {
    let (db, s) = store(name).await;
    let (machine, _) = invite_join(&s, "box").await;
    let (_, run) = finish_with_notes(&s, machine, &temp_dir(name), cause, exit_code).await;
    verify::one(&s, run).await.unwrap();
    let st = states(&s, run).await;
    drop(db);
    st
}

#[tokio::test]
async fn a_timed_out_run_with_done_result_is_not_proven() {
    assert_eq!(
        run_verify_with_end("verify_timeout_not_proven", "timeout", None).await,
        ("unverified".into(), "planned".into())
    );
}

#[tokio::test]
async fn a_non_zero_exit_run_with_done_result_is_not_proven() {
    assert_eq!(
        run_verify_with_end("verify_nonzero_not_proven", "exit", Some(1)).await,
        ("unverified".into(), "planned".into())
    );
}

#[tokio::test]
async fn evidence_requires_every_file_in_the_stored_condition() {
    let (_db, s) = store("verify_files").await;
    let home = temp_dir("verify-files");
    let (machine, _) = invite_join(&s, "box").await;
    let both = r#"{"nonempty_files":["notes.md","prices.csv"]}"#;
    let named = "notes.md, prices.csv";
    for (condition, files, prices, expected) in [
        (both, named, "10", "proven"),
        (both, named, "", "unverified"),
        (both, "notes.md", "10", "unverified"),
        (both, "", "10", "unverified"),
        ("Check each price", named, "10", "unverified"),
        (r#"{"nonempty_files":[]}"#, named, "10", "unverified"),
        (
            r#"{"nonempty_files":["notes.md"],"rows":50}"#,
            named,
            "10",
            "unverified",
        ),
    ] {
        let (_, _, run) = queued_with(&s, condition).await;
        let cl = claim(&s, machine).await;
        for (name, body) in [("notes.md", "Notes"), ("prices.csv", prices)] {
            assert!(
                artifacts::keep(&s, &home, run, cl.claim, name, body.into())
                    .await
                    .unwrap()
            );
        }
        end(&s, &cl, &format!("artifacts: {files}\n{RUN_RESULT}")).await;
        verify::one(&s, run).await.unwrap();
        assert_eq!(
            states(&s, run).await.0,
            expected,
            "{condition}, {files}, {prices}"
        );
    }
}

#[tokio::test]
async fn evidence_a_done_report_without_the_vendor_csv_cannot_finish_the_goal() {
    let (db, s) = store("verify_vendor_csv").await;
    let (_, token) = invite_join(&s, "box").await;
    let title = "A CSV of fifty vendors with checked prices";
    let mut spec = new_task(title, other());
    spec.done_when = r#"{"nonempty_files":["vendors.csv"]}"#.into();
    let (goal, _, _) = open_goal(&s, "alpha", title, title, &[spec]).await;
    let m = keyed(vec![
        ("goal", done("The CSV is ready.")),
        ("goal", text("Checking.")),
    ]);
    let core = driver(&db, &m);
    let run = Runner::new(&core, &token)
        .take_exit("result: done\nstands: All fifty prices checked.\nnext: Read the CSV.")
        .await;
    wait_asked(&m, "goal", 2).await;
    assert_eq!(
        states(&s, run.run).await,
        ("unverified".into(), "planned".into())
    );
    assert_eq!(goal_state(&s, goal).await, "open");
    assert!(content(&tool_refusal(&asked(&m, "goal")[1])).contains("unverified"));
}

#[tokio::test]
async fn evidence_the_session_cannot_end_an_empty_or_discarded_plan_but_the_person_can() {
    for dropped in [false, true] {
        let tag = if dropped {
            "verify_dropped"
        } else {
            "verify_empty"
        };
        let (db, s) = store(tag).await;
        let (goal, _, _) = open_goal(&s, "alpha", "Paint the shed", "Paint", &[]).await;
        if dropped {
            shared(&s, async |tx| {
                let tasks =
                    goals::plan_change(tx, goal, &[new_task("Paint", other())], &[]).await?;
                goals::plan_change(tx, goal, &[], &[(tasks[0], "No paint")]).await
            })
            .await;
        }
        let m = keyed(vec![
            ("goal", done("Painted.")),
            ("goal", text("Checking.")),
        ]);
        let core = owner_core(&db, &m, tag, true);
        wait_asked(&m, "goal", 2).await;
        assert_eq!(goal_state(&s, goal).await, "open");
        assert!(
            content(&tool_refusal(&asked(&m, "goal")[1])).contains("no proven or accepted run")
        );
        let url = format!("/goals/items/{}/done", goal.0);
        assert_eq!(post_json(&core, &url, None, true).await.0, 200);
        assert_eq!(goal_state(&s, goal).await, "done");
    }
}
