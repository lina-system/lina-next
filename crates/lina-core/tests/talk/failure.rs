use std::time::{SystemTime, UNIX_EPOCH};

use super::*;

#[tokio::test]
async fn failure_causes_and_error_isolation() {
    const NO_REPLY: &str = "talk.started run.started error done";
    const MID_REPLY: &str = "talk.started run.started message.started assistant.delta error done";
    // 1. Refused, unreachable, ended_early, and store trigger failures.
    let refused_r = Reply::Status(
        400,
        json!({"error": {"message": "model gpt-x is not allowed (HTTP 400)"}}).to_string(),
    );
    let trig = "CREATE FUNCTION memory.refuse() RETURNS trigger LANGUAGE plpgsql AS $$ BEGIN RAISE EXCEPTION 'no replies today'; END $$; CREATE TRIGGER refuse BEFORE INSERT ON talk.messages FOR EACH ROW WHEN (NEW.role = 'assistant') EXECUTE FUNCTION memory.refuse();";
    let cases = [
        (
            "talk_failure_refused",
            None,
            vec![refused_r],
            NO_REPLY,
            "refused",
            vec!["gpt-x", "HTTP 400"],
            "HTTP 400: the provider refused the request",
            true,
        ),
        (
            "talk_failure_unreachable",
            None,
            vec![Reply::Busy(0), Reply::Busy(0), Reply::Busy(0)],
            NO_REPLY,
            "unreachable",
            vec!["magpie is busy", "HTTP 503"],
            "HTTP 503: the model call failed",
            false,
        ),
        (
            "talk_failure_ended_early",
            None,
            vec![Reply::Broken(vec!["Half an ans".into()])],
            MID_REPLY,
            "ended_early",
            vec!["stream closed"],
            "stream closed before a finish_reason",
            false,
        ),
        (
            "talk_failure_store",
            Some(trig),
            vec![says("An answer.")],
            MID_REPLY,
            "store",
            vec!["no replies today"],
            "the store failed",
            false,
        ),
    ];
    for (db_name, setup_sql, replies, exp_events, cause, secrets, substr, check_cli) in cases {
        let db = alpha_db(db_name);
        if let Some(sql) = setup_sql {
            db_batch(&db, sql).await;
        }
        let (m, core) = run(&db, replies);
        let f = say(&core, "Hi.").await;
        ev_is(&f, exp_events);
        let turn = failed(&db, &core, &f, &json!({"cause": cause}), &secrets).await;
        assert!(
            turn.text.contains(substr) && turn.history.get("resets_at").is_none(),
            "{}",
            turn.text
        );
        if check_cli {
            assert!(
                db.lina_core(&["turn", "failure", &turn.id]) == format!("refused: {}\n", turn.text)
            );
        }
        if cause == "unreachable" {
            assert!(m.requests().len() == 3);
        }
    }
    // 2. Limit failure carries resets_at without waiting.
    {
        let now = || {
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_secs()
        };
        let before = now();
        let (db, m, core, f) = ask("talk_failure_limit", rs! { Reply::Limited(3600) }, "Hi.").await;
        ev_is(&f, NO_REPLY);
        let resets = f0(&f, "error")["resets_at"].as_u64().unwrap();
        assert!((before + 3600..=now() + 3600).contains(&resets));
        let turn = failed(
            &db,
            &core,
            &f,
            &json!({"cause": "limit", "resets_at": resets}),
            &["gpt-x", "HTTP 429"],
        )
        .await;
        assert!(
            turn.text
                .contains("HTTP 429: the provider limited the request")
                && turn.history["resets_at"] == json!(resets)
                && m.requests().len() == 1
        );
    }
}

/// A provider can repeat what the request held in the message of an answer that fails the turn. The core keeps the
/// status and the cause of such an answer, and the repeated text nowhere: not on the turn, not in its log.
#[tokio::test]
async fn a_failing_answer_that_repeats_the_request_keeps_its_status_and_not_its_text() {
    const SAID: &str = "MADE-UP-REPEATED-VALUE";
    // A limit and a provider's own failure are tried three times before the turn fails.
    let cases = [
        (400u16, "refused", 1),
        (401, "refused", 1),
        (403, "refused", 1),
        (404, "refused", 1),
        (413, "refused", 1),
        (422, "refused", 1),
        (429, "limit", 3),
        (500, "unreachable", 3),
    ];
    for (status, cause, tries) in cases {
        let db = alpha_db(&format!("talk_failure_repeats_{status}"));
        let body = json!({"error": {"message": format!("Refused the value {SAID}")}}).to_string();
        let replies = (0..tries)
            .map(|_| Reply::Status(status, body.clone()))
            .collect();
        let (m, core) = run(&db, replies);
        let f = say(&core, &format!("Check {SAID}.")).await;
        assert!(
            m.requests().len() == tries,
            "{status}: {} request(s)",
            m.requests().len()
        );
        let row = db_row(&db, "SELECT state, error, cause FROM talk.turns").await;
        let (state, kept, was): (&str, String, &str) = (row.get(0), row.get(1), row.get(2));
        assert!(state == "failed" && was == cause, "{status}: {state} {was}");
        assert!(
            kept.contains(&format!("HTTP {status}")) && !kept.contains(SAID),
            "{kept}"
        );
        core.logged(&format!("failed on the engine ({cause})"))
            .await;
        let logged: Vec<String> = core
            .stderr()
            .into_iter()
            .filter(|line| line.contains("failed on the engine"))
            .collect();
        assert!(
            logged.len() == 1
                && logged[0].contains(&format!("HTTP {status}"))
                && core.stderr().iter().all(|line| !line.contains(SAID)),
            "{status}: {} log line(s) of the failure",
            logged.len()
        );
        for frame in f.iter().filter(|f| f.event == "error") {
            assert!(frame.data["cause"] == cause);
            lacks(&frame.data.to_string(), &[SAID]);
        }
        // The history shows the person's own message whole, and the repeated value nowhere else.
        let h = hist(&core).await;
        for message in h["messages"].as_array().unwrap() {
            let mut rest = message.clone();
            let own = rest.as_object_mut().unwrap();
            if message["role"] == "user" {
                has(&message["content"].to_string(), &[SAID]);
                own.remove("content");
                own.remove("text");
            }
            lacks(&rest.to_string(), &[SAID]);
        }
    }
}

#[tokio::test]
async fn ended_results_cut_shutdown_and_model_calls() {
    let carried = |msgs: &[Value]| -> Vec<String> {
        results(&json!({"messages": msgs}))
            .into_iter()
            .map(|(_, c)| c)
            .collect()
    };
    let cut = |whole: &str| -> String {
        let chars = whole.chars().count();
        assert!(chars > 3_000);
        format!(
            "{}\n[{} more characters of this result were left out once its turn ended; run the tool again to read them]",
            whole.chars().take(3_000).collect::<String>(),
            chars - 3_000
        )
    };
    // 1. Ended turn's long result goes out cut identically on later turns; pre-cut session line preserved.
    {
        let (db, wd, m, core, _) = ask_wd(
            "talk_ended_result", &[("long.txt", &"가나다라마바사\n".repeat(1_000)), ("other.txt", &"아자차카타파하\n".repeat(1_000))],
            rs! { rcall!("call_read", read {"path": "long.txt"}), says("Read it."), rcall!("call_other", read {"path": "other.txt"}), says("Read the other."), says("Third.") },
            "Read long.txt.",
        ).await;
        let _ = wd;
        say(&core, "Now other.txt.").await;
        say(&core, "And then?").await;
        let sent = requests(&m);
        assert!(sent.len() == 5);
        let first = &carried(&sent[1])[0];
        assert!(carried(&sent[2]) == [cut(first)]);
        let running = carried(&sent[3]);
        assert!(running.len() == 2 && running[0] == cut(first));
        let second = &running[1];
        assert!(
            second.starts_with("[other.txt#")
                && second.chars().count() > 3_000
                && !second.contains("left out once its turn ended")
        );
        assert!(
            carried(&sent[4]) == [cut(first), cut(second)]
                && sent[4][..sent[2].len()] == sent[2][..]
        );
        let (_, msgs) = stored(&db).await;
        let tools: Vec<_> = msgs
            .iter()
            .filter(|(r, ..)| r == "tool")
            .map(|(_, c, ..)| c.as_str())
            .collect();
        assert!(tools == [first.as_str(), second.as_str()]);
    }
    {
        let (db, _wd, m, core, _) = ask_wd(
            "talk_ended_result_lines", &[("long.txt", &"가나다라마바사\n".repeat(1_000))],
            rs! { rcall!("call_read", read {"path": "long.txt"}), says("Read it."), says("Second.") }, "Read long.txt.",
        ).await;
        let kept = cut(&carried(&requests(&m)[1])[0]);
        let row = db_row(
            &db,
            "SELECT seq, line FROM talk.session_lines WHERE line LIKE '%\"role\":\"toolResult\"%'",
        )
        .await;
        let (seq, mut line): (i64, Value) = (row.get(0), serde_json::from_str(row.get(1)).unwrap());
        line["message"]["content"] = json!([{"type": "text", "text": kept}]);
        db_exec(
            &db,
            "UPDATE talk.session_lines SET line = $2 WHERE seq = $1",
            &[&seq, &line.to_string()],
        )
        .await;
        say(&core, "And now?").await;
        let sent = requests(&m);
        assert!(sent.len() == 3 && carried(&sent[2]) == vec![kept]);
    }
    // 2. Shutdown terminates foreground and background child processes.
    {
        let db = alpha_db("engine_shutdown");
        let h = home("engine_shutdown");
        let cmd = r#"echo $$ > "$TMPDIR/shell"; sleep 300 > /dev/null 2>&1 & echo $! > "$TMPDIR/child"; sleep 300 > /dev/null 2>&1 & echo $! > "$TMPDIR/waited"; wait $!"#;
        let m = Magpie::start(rs! { bash("call_run", cmd) });
        let mut core = core_at(&db, &m, &h);
        let _s = send(&core, "alpha", "Start it.").await;
        let pid_of = async |n: &str| {
            let f = written(&h, n).await;
            until(n, || async {
                fs::read_to_string(&f)
                    .unwrap()
                    .strip_suffix('\n')
                    .map(str::to_owned)
            })
            .await
        };
        let (shell, child, waited) = (
            pid_of("shell").await,
            pid_of("child").await,
            pid_of("waited").await,
        );
        core.terminate();
        gone(&shell).await;
        gone(&waited).await;
        gone(&child).await;
    }
    // 3. model_calls rows per round and on failed stream retry.
    {
        let ask_u = |id: &str, u: Value| {
            Reply::Asked(vec![call(id, "search", json!({"query": "없는말"}))], u)
        };
        let r = rs! { ask_u("call_one", usage(90, 10)), ask_u("call_two", usage(200, 20)), Reply::Stream(vec!["찾아봤어요.".into()], Some(usage(300, 30))) };
        let (db, _m, _core, _) = ask("talk_calls_rounds", r, "찾아봐 주세요.").await;
        let turn = db_row(&db, "SELECT turn_id, usage FROM talk.turns").await;
        let (tid, stored_u): (uuid::Uuid, Value) = (turn.get(0), turn.get(1));
        let rows = db_rows(&db, "SELECT purpose, agent_id, turn_id, run_id, usage, failed, model FROM public.model_calls WHERE texts IS NULL ORDER BY call_id").await;
        assert!(rows.len() == 3);
        for r in &rows {
            assert!(
                r.get::<_, String>(0) == "turn"
                    && r.get::<_, Option<String>>(1).as_deref() == Some("alpha")
                    && r.get::<_, Option<uuid::Uuid>>(2) == Some(tid)
                    && r.get::<_, Option<uuid::Uuid>>(3).is_none()
                    && !r.get::<_, bool>(5)
                    && r.get::<_, String>(6) == "test-model"
            );
        }
        let usages: Vec<Value> = rows.iter().map(|r| r.get(4)).collect();
        assert!(usages == [counted(90, 10), counted(200, 20), counted(300, 30)]);
        assert!(
            usages
                .iter()
                .map(|u| u["total_tokens"].as_i64().unwrap())
                .sum::<i64>()
                == 650
                && usages[2] == stored_u
        );
    }
    {
        let (db, _m, _core, _) = ask(
            "talk_calls_failed",
            rs! { Reply::Cut, Reply::Stream(vec!["다시 왔어요.".into()], Some(usage(6, 3))) },
            "안녕하세요.",
        )
        .await;
        assert!(turns(&db).await == ["complete"]);
        let rows = db_rows(&db, "SELECT failed, first_token_ms, usage, duration_ms >= coalesce(first_token_ms, 0) FROM public.model_calls WHERE texts IS NULL ORDER BY call_id").await;
        let shown: Vec<(bool, Option<i32>, Option<Value>, bool)> = rows
            .iter()
            .map(|r| (r.get(0), r.get(1), r.get(2), r.get(3)))
            .collect();
        assert!(
            shown
                == [
                    (true, None, None, true),
                    (false, shown[1].1, Some(counted(6, 3)), true)
                ]
                && shown[1].1.is_some()
        );
    }
}
