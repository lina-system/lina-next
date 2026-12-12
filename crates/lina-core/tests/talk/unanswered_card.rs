use super::*;

const WHY: &str = "world/other-writable permissions";
const VAULT: &str = "test-vault";
const PASSWORD: &str = "a-password-of-some-length";
const TOKEN_IN_CMD: &str = "ghp_abcdefghijklmnopqrstuvwxyz0123456789";

fn asking() -> Value {
    json!({"command": r#"chmod 777 no-such-file; echo run >> "$TMPDIR/log""#})
}
fn ran(core: &Core) -> usize {
    in_scratch(&core.home, "log")
        .filter(|p| p.exists())
        .map_or(0, |p| runs(&p))
}

fn clarifies() -> Vec<Reply> {
    rs! { call1("call_clarify", "clarify", json!({"question": "Which day?", "choices": ["Monday", "Friday"], "recommend": "Friday"})), says("I asked."), says("Friday it is.") }
}

async fn card_msg(core: &Core) -> Value {
    let h = hist(core).await;
    let cards: Vec<_> = arr(&h["messages"])
        .iter()
        .filter(|m| m["ref"]["kind"] == "item")
        .collect();
    assert!(
        cards.len() == 1 && cards[0]["role"] == "assistant" && cards[0]["content"] == "",
        "{h}"
    );
    cards[0].clone()
}

async fn left_unanswered(core: &Core) -> (Vec<Frame>, Value) {
    let f = say(core, "Book the meeting.").await;
    let todos = on_person(core).await;
    assert!(todos.len() == 1);
    (f, todos[0].clone())
}

async fn opened(core: &Core) -> Value {
    until("one open todo", || async {
        let ts = on_person(core).await;
        (ts.len() == 1).then(|| ts[0].clone())
    })
    .await
}

fn answered_words(what: &str, said: &str) -> String {
    format!(
        "My answer to \"{what}\": {said}\n\nThe to-do is done. Say nothing about the to-do itself; act on the answer."
    )
}

fn assert_done_item(item: &Value, by: &str, ans: Value) {
    assert!(
        item["state"] == "done"
            && item["todo"]["answered_by"] == by
            && item["todo"]["answer"] == ans
    );
}

#[tokio::test]
async fn unanswered_cards_and_clarify_flows() {
    // 1. Unanswered question stays as todo; /clarify route 404; judgement flag kept.
    {
        let (_db, m, core) = start_alpha("unanswered_card_ends", clarifies());
        let (f, todo) = left_unanswered(&core).await;
        ev_end(&f, "run.completed done");
        assert!(
            data(&f, "clarify.request").is_empty()
                && todo["kind"] == "todo"
                && todo["state"] == "waiting"
                && todo["title"] == "Which day?"
        );
        assert!(
            todo["agent"] == "alpha"
                && todo["todo"]["options"] == json!(["Monday", "Friday"])
                && todo["todo"]["recommend"] == "Friday"
        );
        assert!(
            card_msg(&core).await["ref"]["id"] == todo["id"]
                && post_json(&core, "/clarify/call_clarify", &json!({"answer": "Friday"}))
                    .await
                    .0
                    == 404
        );
        let sent = m.requests();
        assert!(sent.len() == 2);
        let (c, r) = results(&sent[1].body).pop().unwrap();
        assert!(
            c == "call_clarify" && serde_json::from_str::<Value>(&r).unwrap()["asked"].is_string()
        );
    }
    {
        let a = json!({"question": "Pay the deposit?", "recommend": "Pay it", "judgement": true});
        let (_db, _m, core) = start_alpha(
            "unanswered_card_judgement",
            rs! { call1("call_clarify", "clarify", a), says("I asked.") },
        );
        assert!(left_unanswered(&core).await.1["todo"]["judgement"] == true);
    }
    // 2. Answering as_recommended answers the todo and opens a turn; typing something else lets it go ahead.
    {
        let (_db, m, core) = start_alpha("unanswered_card_answer", clarifies());
        let (_, todo) = left_unanswered(&core).await;
        let id = vs(&todo, "id");
        let ans = ans_ok(&core, id, json!({"rest": "as_recommended"})).await;
        assert!(ans["items"][0]["id"] == todo["id"]);
        let sent = until_requests(&m, 3).await;
        assert!(last_said(&sent[2]).ends_with(&answered_words("Which day?", "Friday")));
        assert_done_item(&item_json(&core, id).await, "person", json!("Friday"));
    }
    {
        let (_db, m, core) = start_alpha("unanswered_card_typed", clarifies());
        let (_, todo) = left_unanswered(&core).await;
        // Words that are not one of its options do not answer the card (lina#112): it goes ahead on its
        // recommendation, and the turn of those words is told so.
        let typed = say(&core, "Friday, please.").await;
        ev_end(&typed, "run.completed done");
        let sent = m.requests();
        let told = sent[2].body.to_string();
        assert!(
            sent.len() == 3 && told.contains("Friday, please."),
            "{told}"
        );
        assert!(last_said(&sent[2]).contains("went ahead on your recommendation: Friday"));
        assert_done_item(
            &item_json(&core, vs(&todo, "id")).await,
            "core",
            json!("Friday"),
        );
    }
    // 3. Clarify options, recommend, limits, stop withdrawal, and multi-sentence refusal.
    for (db, args_str, rec) in [(
        "talk_clarify_recommend",
        r#"{"question": "Which day?", "choices": ["Monday", "Friday"], "recommend": "Friday"}"#,
        Some("Friday"),
    )] {
        let r = rs! { Reply::Said(vec![], vec![raw_call("call_clarify", "clarify", args_str)]), says("I asked."), says("Friday it is.") };
        let (_db, m, core) = start_alpha(db, r);
        let (_, todo) = left_unanswered(&core).await;
        assert!(
            todo["title"] == "Which day?"
                && todo["todo"]["options"] == json!(["Monday", "Friday"])
                && todo["todo"].get("recommend").and_then(Value::as_str) == rec
        );
        carded(&m, "call_clarify");
        ans_ok(&core, vs(&todo, "id"), json!({"option": "Friday"})).await;
        let sent = until_requests(&m, 3).await;
        assert!(last_said(&sent[2]).ends_with(&answered_words("Which day?", "Friday")));
    }
    for (db, args_str, expected) in [
        (
            "talk_clarify_limits",
            r#"{"question": "Which one?", "choices": ["a", "b", "c", "d", "e"]}"#,
            "Validation failed for tool \"clarify\"",
        ),
        (
            "talk_clarify_recommend_refused",
            r#"{"question": "Which day?", "choices": ["Monday", "Friday"], "recommend": "Sunday"}"#,
            "recommend must be one of the choices.",
        ),
        (
            "talk_clarify_no_recommend",
            r#"{"question": "Which day?", "choices": ["Monday", "Friday"]}"#,
            "recommend is needed: the answer the work goes on with when nobody answers.",
        ),
    ] {
        let r = rs! { Reply::Said(vec![], vec![raw_call("call_clarify", "clarify", args_str)]), says("I will pick.") };
        let (_db, m, core) = start_alpha(db, r);
        let f = say(&core, "Choose.").await;
        assert!(!events(&f).contains(&"clarify.request"));
        ev_end(&f, "run.completed done");
        has! { &result(&m, "call_clarify"); expected };
        assert!(on_person(&core).await.is_empty());
    }
    {
        let r = rs! { Reply::Said(vec![], vec![raw_call("call_clarify", "clarify", r#"{"question": "Which day?", "recommend": "Friday"}"#)]), Reply::Hold(vec!["I asked.".into()]), says("Noted.") };
        let (_db, m, core) = start_alpha("talk_clarify_stop", r);
        let (mut stream, mut body) = (
            send(&core, "alpha", "Book the meeting.").await,
            String::new(),
        );
        read(&mut stream, &mut body, Some("assistant.delta")).await;
        let card = on_person(&core).await.remove(0);
        assert!(stop(&core, "alpha", Some(TOKEN)).await.status() == 204);
        read(&mut stream, &mut body, None).await;
        say(&core, "Never mind.").await;
        let sent = m.requests();
        assert!(sent.len() == 3);
        let msgs = arr(&sent[2].body["messages"]);
        let at = msgs
            .iter()
            .position(|m| m["tool_calls"][0]["id"] == "call_clarify")
            .unwrap();
        assert!(
            msgs[at]["role"] == "assistant"
                && msgs[at + 1]["role"] == "tool"
                && msgs[at + 1]["tool_call_id"] == "call_clarify"
        );
        carded(&m, "call_clarify");
        let cid = vs(&card, "id");
        assert_done_item(&item_json(&core, cid).await, "core", Value::Null);
        assert!(answer_card(&core, cid, json!({"text": "Friday"})).await.0 == 409);
    }
    {
        let q1 = r#"{"question": "Keep the old backups after the move? If there is no answer, I will delete them in a week.", "choices": ["Delete after a week", "Keep them all"], "recommend": "Delete after a week"}"#;
        let q2 = r#"{"question": "Keep the old backups after the move?", "choices": ["Delete after a week", "Keep them all"], "recommend": "Delete after a week"}"#;
        let r = rs! { Reply::Said(vec![], vec![raw_call("call_clarify", "clarify", q1)]), Reply::Said(vec![], vec![raw_call("call_clarify_again", "clarify", q2)]), says("I asked."), says("Keeping them.") };
        let (_db, m, core) = start_alpha("talk_clarify_sole_sentence", r);
        ev_end(&say(&core, "Move the backups.").await, "run.completed done");
        let todos = on_person(&core).await;
        assert!(
            todos.len() == 1
                && todos[0]["title"] == "Keep the old backups after the move?"
                && todos[0]["todo"]["recommend"] == "Delete after a week"
        );
        let sent = m.requests();
        assert!(sent.len() == 3);
        has! { vs(&result_of(&sent[1].body, "call_clarify"), "error"); "one sentence" };
        assert!(result_of(&sent[2].body, "call_clarify_again")["asked"].is_string());
        ans_ok(
            &core,
            vs(&todos[0], "id"),
            json!({"option": "Keep them all"}),
        )
        .await;
        let sent = until_requests(&m, 4).await;
        assert!(
            last_said(&sent[3])
                .contains("My answer to \"Keep the old backups after the move?\": Keep them all")
        );
    }
}

#[tokio::test]
async fn approvals_yes_persistence_summary_and_agent_todos() {
    // 1. Approved command runs once unasked; yes kept across intermediate clarify turn; write summary matches create vs overwrite.
    {
        let cmd = asking();
        let r = rs! { call1("call_run", "bash", cmd.clone()), says("I asked."), call1("call_again", "bash", cmd), says("Sent.") };
        let (_db, m, core) = start_alpha("unanswered_card_approval", r);
        say(&core, "Send the report.").await;
        let todos = on_person(&core).await;
        assert!(
            todos.len() == 1
                && todos[0]["title"] == WHY
                && todos[0]["todo"]["options"] == json!(["approve", "reject"])
        );
        assert!(
            todos[0]["todo"]["judgement"] == true && todos[0]["todo"].get("recommend").is_none()
        );
        assert!(card_msg(&core).await["ref"]["id"] == todos[0]["id"] && ran(&core) == 0);
        ans_ok(&core, vs(&todos[0], "id"), json!({"option": "approve"})).await;
        let sent = until_requests(&m, 4).await;
        let (c, res) = results(&sent[3].body).pop().unwrap();
        assert!(
            ran(&core) == 1
                && c == "call_again"
                && !res.contains(CARD)
                && on_person(&core).await.is_empty()
        );
    }
    {
        let cmd = asking();
        let r = rs! { call1("call_run", "bash", cmd.clone()), says("I asked."), call1("call_clarify", "clarify", json!({"question": "Which day?", "recommend": "Monday"})), says("I asked."), call1("call_third", "bash", cmd), says("Sent.") };
        let (_db, m, core) = start_alpha("unanswered_card_kept", r);
        say(&core, "Send the report.").await;
        let app = opened(&core).await;
        ans_ok(&core, vs(&app, "id"), json!({"option": "approve"})).await;
        until_requests(&m, 4).await;
        let q = opened(&core).await;
        assert!(
            q["title"] == "Which day?" && q["todo"]["recommend"] == "Monday" && ran(&core) == 0
        );
        ans_ok(&core, vs(&q, "id"), json!({"text": "Friday"})).await;
        let sent = until_requests(&m, 6).await;
        let (c, res) = results(&sent[5].body).pop().unwrap();
        assert!(ran(&core) == 1 && c == "call_third" && !res.contains(CARD));
    }
    {
        let db = alpha_db("unanswered_card_summary");
        let folder = workdir(&db, "unanswered_card_summary");
        let file = folder.join("AGENTS.md");
        let _ = fs::remove_file(&file);
        let wr = |id: &str| {
            call1(
                id,
                "write",
                json!({"path": "AGENTS.md", "content": "new\n"}),
            )
        };
        let m = Magpie::start(
            rs! { wr("call_write"), says("I asked."), wr("call_again"), says("I asked again.") },
        );
        // A write to an instruction file runs on a kept copy (lina#613); a core that can keep nothing asks.
        let core = Core::start_with(&db, &m, &[("LINA_KEEP_MOST_FILES", "0")]);
        say(&core, "Write the rules.").await;
        let todo = opened(&core).await;
        let named = folder.canonicalize().unwrap().join("AGENTS.md");
        assert!(todo["title"] == format!("write: create {}", named.display()));
        fs::write(&file, "mine\n").unwrap();
        ans_ok(&core, vs(&todo, "id"), json!({"option": "approve"})).await;
        let sent = until_requests(&m, 4).await;
        has! { &results(&sent[3].body).pop().unwrap().1; CARD };
        assert!(
            opened(&core).await["title"] == format!("write: overwrite {}", named.display())
                && fs::read_to_string(&file).unwrap() == "mine\n"
        );
    }
    // 2. Agent-opened todo answers (option, tick, words).
    {
        let args = json!({"what": "Which venue?", "why": "The booking waits on it.", "recommend": "Hall", "options": ["Hall", "Garden"]});
        let mut step = 0;
        let m = Magpie::answering(move |req| {
            step += 1;
            match step {
                1 => call1("call_todo", "todo_open", args.clone()),
                2 => says("I asked you."),
                3 => {
                    let opened: Value = serde_json::from_str(&results(&req.body)[0].1).unwrap();
                    call1(
                        "call_close",
                        "todo_close",
                        json!({"todo": opened["todo"], "answer": "Hall", "source": "this_turn"}),
                    )
                }
                _ => says("Garden it is."),
            }
        });
        let db = alpha_db("own_todo_answer");
        let core = Core::start(&db, &m);
        say(&core, "Book the party.").await;
        let todos = on_person(&core).await;
        assert!(todos.len() == 1);
        ans_ok(&core, vs(&todos[0], "id"), json!({"option": "Garden"})).await;
        let sent = until_requests(&m, 4).await;
        assert!(last_said(&sent[2]).ends_with(&answered_words("Which venue?", "Garden")));
        let res = result_of(&sent[3].body, "call_close");
        assert!(res["already_ended"] == todos[0]["id"] && res["answer"] == "Garden");
        until("history updated", || async {
            let h = hist(&core).await;
            let msgs = arr(&h["messages"]);
            let last = msgs.last().unwrap();
            (last["role"] == "assistant" && last["content"] == "Garden it is.").then(|| {
                let marked: Vec<_> = msgs.iter().filter(|m| m.get("answers").is_some()).collect();
                assert!(
                    marked.len() == 1
                        && marked[0]["role"] == "user"
                        && marked[0]["answers"] == todos[0]["id"]
                );
            })
        })
        .await;
    }
    for (db, payload, is_tick) in [
        ("own_todo_tick", json!({"text": ""}), true),
        ("own_todo_words", json!({"text": "The garden"}), false),
    ] {
        let r = rs! { rcall!("call_todo", todo_open {"what": "Which venue?", "why": "The booking waits on it."}), says("I asked you."), says("Noted.") };
        let (_db, m, core) = start_alpha(db, r);
        say(&core, "Book the party.").await;
        let todo = opened(&core).await;
        let id = vs(&todo, "id");
        let (asked, before) = (m.requests().len(), hist(&core).await);
        ans_ok(&core, id, payload).await;
        if is_tick {
            assert!(
                hist(&core).await["messages"] == before["messages"] && m.requests().len() == asked
            );
            assert_done_item(&item_json(&core, id).await, "person", json!(""));
        } else {
            let sent = until_requests(&m, asked + 1).await;
            assert!(
                sent.len() == asked + 1
                    && last_said(&sent[asked])
                        .ends_with(&answered_words("Which venue?", "The garden"))
            );
            until("words history", || async {
                let h = hist(&core).await;
                let msgs = arr(&h["messages"]);
                let last = msgs.last().unwrap();
                (last["role"] == "assistant" && last["content"] == "Noted.").then(|| {
                    assert!(m.requests().len() == asked + 1);
                    let marked: Vec<_> =
                        msgs.iter().filter(|m| m.get("answers").is_some()).collect();
                    assert!(marked.len() == 1 && marked[0]["answers"] == todo["id"]);
                })
            })
            .await;
        }
    }
}

#[tokio::test]
async fn approval_cards_for_commands_and_secrets_mask_sensitive_data() {
    // 1. Dangerous command card carries code and masked command.
    {
        let cmd = format!("chmod 777 no-such-file; echo {TOKEN_IN_CMD}");
        let (_db, _m, core) = start_alpha(
            "engine_approval_card_command",
            rs! { bash("call_find", &cmd), says("I asked.") },
        );
        say_ok(&core, "Clean up the folder.").await;
        let items = on_person(&core).await;
        assert!(items.len() == 1);
        let item = item_json(&core, vs(&items[0], "id")).await;
        assert!(
            item["todo"] == items[0]["todo"]
                && item["todo"]["options"] == json!(["approve", "reject"])
        );
        let app = &item["todo"]["approval"];
        assert!(
            app["code"] == "world_writable"
                && app.as_object().unwrap().len() == 3
                && vs(app, "target").starts_with("chmod 777 no-such-file; echo ")
                && app["words"]["text"] == format!("모두에게 쓰기 권한 · {}", vs(app, "target"))
        );
        lacks! { &item.to_string(); TOKEN_IN_CMD };
    }
    // 2. History lists command card after the message that led to it.
    {
        let r =
            rs! { says("Hello."), bash("call_find", "chmod 777 no-such-file"), says("I asked.") };
        let (_db, _m, core) = start_alpha("engine_approval_card_order", r);
        say(&core, "Hi.").await;
        say(&core, "Clean up the folder.").await;
        let listed: Vec<String> = arr(&hist(&core).await["messages"])
            .iter()
            .map(|m| {
                if m["ref"]["kind"] == "item" {
                    "card".into()
                } else {
                    format!(
                        "{}: {}",
                        vs(m, "role"),
                        vs(m, "content").rsplit("\n\n").next().unwrap()
                    )
                }
            })
            .collect();
        let exp = [
            "user: Hi.",
            "assistant: Hello.",
            "user: Clean up the folder.",
            "card",
            "approval: world/other-writable permissions",
            "assistant: I asked.",
        ];
        assert!(listed == exp);
    }
    // 3. Secret delete and share approval cards carry code/target/data, the core's words for them (lina#323), and no password.
    let share_app = json!({"target": "mail", "code": "secret_share", "data": {"title": "mail", "vault": VAULT, "addresses": ["friend@example.com"], "expires_in": 604_800, "once": true},
        "words": {"action": "비밀 정보 공유", "about": "mail", "command": false, "beside": [VAULT, "friend@example.com", "7일 유효", "한 번만 열림"],
            "text": format!("비밀 정보 공유 · mail · {VAULT} · friend@example.com · 7일 유효 · 한 번만 열림")}});
    let del_app = json!({"target": "mail", "code": "secret_delete", "data": {"title": "mail", "vault": VAULT},
        "words": {"action": "비밀 정보 삭제", "about": "mail", "command": false, "beside": [VAULT], "text": format!("비밀 정보 삭제 · mail · {VAULT}")}});
    for (db, call_args, exp_approval) in [
        (
            "engine_approval_card_secret",
            json!({"action": "delete", "title": "mail"}),
            del_app,
        ),
        (
            "engine_approval_card_share",
            json!({"action": "share", "title": "mail", "addresses": ["friend@example.com"], "once": true}),
            share_app,
        ),
    ] {
        let (_db, _m, core) = core_with_vault(
            db,
            json!({"mail": {"password": PASSWORD}}),
            rs! { call1("call_secret", "secrets", call_args), says("I asked.") },
            &["--secrets", VAULT],
        );
        say_ok(&core, "Secret action.").await;
        let items = on_person(&core).await;
        assert!(items.len() == 1);
        let item = item_json(&core, vs(&items[0], "id")).await;
        assert!(
            item["todo"]["approval"] == exp_approval
                && item["todo"]["options"] == json!(["approve", "reject"])
        );
        lacks! { &item.to_string(); PASSWORD };
    }
}

#[tokio::test]
async fn an_approval_card_ends_only_on_its_own_approve_or_reject() {
    let cmd = asking();
    // Each message to the conversation and the card's answer start a turn of their own.
    let r = rs! {
        call1("call_run", "bash", cmd.clone()), says("I asked."),
        says("Noted."),
        says("Noted again."),
        call1("call_again", "bash", cmd), says("Sent."),
    };
    let (db, m, core) = start_alpha("approval_explicit_only", r);
    say(&core, "Send the report.").await;
    let card = opened(&core).await;
    let id = vs(&card, "id").to_owned();
    // A chat message, even one that reads as a yes, and a message sent as a reply to the card leave it open.
    ev_end(&say(&core, "approve").await, "run.completed done");
    settled(&db, &m, 3).await;
    ev_end(
        &reply_to(&core, &id, "yes, go ahead").await,
        "run.completed done",
    );
    settled(&db, &m, 4).await;
    // Words typed on the card are not an approve or a reject.
    let (st, res) = answer_card(&core, &id, json!({"text": "fine by me"})).await;
    assert_eq!(
        (st, res["error"]["code"].clone()),
        (400, json!("not_an_option")),
        "{res}"
    );
    let still = opened(&core).await;
    assert!(
        still["id"] == card["id"]
            && still["state"] != "done"
            && still["todo"]["answer"].is_null()
            && ran(&core) == 0,
        "{still}"
    );
    // The card's own approve ends it and lets the act run.
    ans_ok(&core, &id, json!({"option": "approve"})).await;
    settled(&db, &m, 6).await;
    assert!(ran(&core) == 1 && on_person(&core).await.is_empty());
}

#[tokio::test]
async fn a_card_at_the_gate_is_not_ended_by_the_agent_or_by_an_empty_answer() {
    // The to-do the agent tries to close; the test sets it once the card exists.
    let target = std::sync::Arc::new(std::sync::Mutex::new(String::new()));
    let (aim, cmd) = (target.clone(), asking());
    let mut step = 0;
    let m = Magpie::answering(move |_| {
        step += 1;
        let todo = aim.lock().unwrap().clone();
        match step {
            1 => call1("call_run", "bash", cmd.clone()),
            2 => says("I asked."),
            // On the person's words of this turn, and on evidence: neither ends a card at the gate.
            3 => call1(
                "call_close_yes",
                "todo_close",
                json!({"todo": todo, "answer": "approve", "source": "this_turn"}),
            ),
            5 => call1(
                "call_close_same",
                "todo_close",
                json!({"todo": todo, "answer": "the same person", "source": "evidence"}),
            ),
            _ => says("Noted."),
        }
    });
    let db = alpha_db("gate_not_closed");
    let core = Core::start(&db, &m);
    say(&core, "Send the report.").await;
    let approval = vs(&opened(&core).await, "id").to_owned();
    *target.lock().unwrap() = approval.clone();
    ev_end(&say(&core, "Yes, send it.").await, "run.completed done");
    settled(&db, &m, 4).await;
    let linking: String = db_one(
        &db,
        "INSERT INTO goals.todos (todo_id, keeper, what, why, recommend, material, once_key, options, opened_by)
         VALUES (gen_random_uuid(), 'alpha', 'Which of these accounts are the same person?', '', '', 'Synthetic pair 1.',
                 'linking', '{}', 'agent') RETURNING todo_id::text",
    )
    .await;
    *target.lock().unwrap() = linking.clone();
    ev_end(
        &say(&core, "Those two accounts are one person.").await,
        "run.completed done",
    );
    settled(&db, &m, 6).await;
    let sent = m.requests();
    for (at, call) in [(3, "call_close_yes"), (5, "call_close_same")] {
        let res = result_of(&sent[at].body, call);
        assert!(
            res.get("closed").is_none() && res.get("already_ended").is_none(),
            "{call}: {res}"
        );
    }
    // An empty answer is a tick: the matching asks for the person's own answer.
    let (st, res) = answer_card(&core, &linking, json!({"text": ""})).await;
    assert_eq!(
        (st, res["error"]["code"].clone()),
        (400, json!("not_endable")),
        "{res}"
    );
    let open: i64 = q1(
        &db,
        "SELECT count(*) FROM goals.todos WHERE todo_id::text = ANY($1) AND state = 'open'",
        &[&vec![approval, linking]],
    )
    .await;
    assert_eq!(open, 2, "a card at the gate was ended");
    assert_eq!(ran(&core), 0);
}
