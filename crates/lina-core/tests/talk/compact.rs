use std::mem;
use std::sync::mpsc;

use super::*;

const WINDOW: i32 = 4_000;
const UNDER: u64 = 500;
const OVER: u64 = 3_500;
const OLDEST: &str = "plum dumpling";
const SUMMARY: &str = "The person asked the agent to remember a snack, and it agreed.";
const BLOCK: &str = "## Earlier in this conversation";
const SUMMARISING: &str = "You summarise one part of a conversation";
const THIRD: &str = "A third request.";

fn answer(text: &str, prompt_tokens: u64) -> Reply {
    Reply::Stream(vec![text.to_owned()], Some(usage(prompt_tokens, 3)))
}

fn oldest_answer() -> String {
    let words: Vec<String> = (1..700_u64)
        .map(|n| format!("w{:06x}", n * 2_654_435_761 % 0xff_ffff))
        .collect();
    format!("I will remember the {OLDEST}. {}", words.join(" "))
}

fn over_round() -> Reply {
    Reply::Asked(
        vec![call("call_search", "search", json!({"query": "zzqxvk"}))],
        usage(OVER, 3),
    )
}
async fn set_window(db: &Database) {
    db_exec(
        db,
        "UPDATE world.agents SET context_window = $1 WHERE agent_id = 'alpha'",
        &[&WINDOW],
    )
    .await;
}

async fn two_turns(db: &Database, m: &Magpie) -> Core {
    alpha(db);
    set_window(db).await;
    let core = Core::start(db, m);
    for msg in [
        format!("Please remember the {OLDEST}."),
        "A second request.".into(),
    ] {
        ev_end(&say(&core, &msg).await, "run.completed done");
    }
    core
}

fn msgs(r: &Request) -> &[Value] {
    arr(&r.body["messages"])
}
fn sent_text(r: &Request) -> String {
    msgs(r)[1..]
        .iter()
        .filter(|m| !m["content"].is_null())
        .map(text_of)
        .collect::<Vec<_>>()
        .join("\n")
}

fn shortened(r: &Request, asked: &str) {
    let text = sent_text(r);
    has! { &text; BLOCK, SUMMARY, "A second request.", "Second answer." };
    lacks! { &text; OLDEST };
    assert!(text.matches(asked).count() == 1, "{text}");
}

async fn one_chain(db: &Database) -> usize {
    let raw: Vec<String> = db_col(db, "SELECT line FROM talk.session_lines ORDER BY seq").await;
    let lines: Vec<Value> = raw
        .iter()
        .map(|s| serde_json::from_str(s).unwrap())
        .collect();
    let (mut last, mut ids) = (Value::Null, Vec::new());
    for entry in lines.iter().filter(|e| e.get("parentId").is_some()) {
        assert!(entry["parentId"] == last, "{entry} !~ {last}");
        last = entry["id"].clone();
        assert!(!ids.contains(&last));
        ids.push(last.clone());
    }
    lines.iter().filter(|e| e["type"] == "compaction").count()
}

fn steer_answering(with_image: bool) -> Magpie {
    const STEER: &str = "Use the blue folder.";
    let mut chats = 0;
    Magpie::answering(move |req| {
        if sys(req).starts_with(SUMMARISING) {
            return says(SUMMARY);
        }
        chats += 1;
        let hit = if with_image {
            req.body["messages"].to_string().contains(STEER)
        } else {
            sent_text(req).ends_with(STEER)
        };
        match chats {
            1 => answer(&oldest_answer(), UNDER),
            2 => answer("Second answer.", UNDER),
            3 => over_round(),
            _ if hit => answer("Steered.", UNDER),
            _ => answer("Working on it.", UNDER),
        }
    })
}

#[tokio::test]
async fn compaction_triggers_and_refusals() {
    // 1. Reply with no usage does not hide last reported prompt from trigger.
    {
        let db = alpha_db("talk_compact_no_usage");
        set_window(&db).await;
        let r = rs! { answer("First answer.", OVER), says(&oldest_answer()), says(SUMMARY), answer("Third answer.", UNDER) };
        let (m, core) = run(&db, r);
        ev_end(&say(&core, "A first request.").await, "run.completed done");
        ev_end(
            &say(&core, &format!("Please remember the {OLDEST}.")).await,
            "run.completed done",
        );
        assert!(m.requests().len() == 2);
        ev_end(&say(&core, THIRD).await, "run.completed done");
        let sent = m.requests();
        let [_, _, refine, after] = &sent[..] else {
            panic!("{} reqs", sent.len())
        };
        assert!(sys(refine).starts_with(SUMMARISING));
        has! { &sent_text(after); BLOCK, SUMMARY };
    }
    // 2. Round crossing trigger compacts mid-turn while preserving prompt and tool state.
    {
        let db = database("talk_compact_round");
        let m = Magpie::start(
            rs! { answer(&oldest_answer(), UNDER), answer("Second answer.", UNDER), over_round(), says(SUMMARY), answer("I looked.", UNDER) },
        );
        let core = two_turns(&db, &m).await;
        let f = say(&core, THIRD).await;
        ev_is(
            &f,
            "talk.started run.started tool.started tool.completed message.started assistant.delta assistant.completed run.completed done",
        );
        let asked = &f[1].data["user_message"]["content"];
        let sent = m.requests();
        let [_, _, before, refine, after] = &sent[..] else {
            panic!("{} reqs", sent.len())
        };
        assert!(sys(refine).starts_with(SUMMARISING) && !sent_text(before).contains(BLOCK));
        shortened(after, THIRD);
        let prompt: String = db_one(&db, "SELECT system_prompt FROM talk.conversations").await;
        assert!(sys(after) == prompt && sys(before) == sys(&sent[1]));
        let [.., said_now, call, result] = msgs(after) else {
            panic!()
        };
        assert!(
            heard(said_now, asked).starts_with("Today is ")
                && call["tool_calls"][0]["id"] == "call_search"
                && result["tool_call_id"] == "call_search"
        );
        let (ts, rows) = stored(&db).await;
        assert!(
            ts == ["complete", "complete", "complete"]
                && rows
                    .iter()
                    .filter(|(r, c, ..)| r == "assistant" && c == "I looked.")
                    .count()
                    == 1
        );
        let reply = f0(&f, "assistant.completed");
        assert!(
            said(&hist(&core).await).last().unwrap()
                == &(
                    reply["message_id"].clone(),
                    json!("assistant"),
                    json!("I looked.")
                )
                && one_chain(&db).await == 1
        );
    }
    // 3. Refused once -> shortened & retried; refused twice -> fails turn without 3rd try.
    for (db_name, has_second) in [
        ("talk_compact_refused", true),
        ("talk_compact_refused_twice", false),
    ] {
        let db = database(db_name);
        let tail = if has_second {
            answer("Third answer.", UNDER)
        } else {
            too_long_reply()
        };
        let m = Magpie::start(
            rs! { answer(&oldest_answer(), UNDER), answer("Second answer.", UNDER), too_long_reply(), says(SUMMARY), tail },
        );
        let core = two_turns(&db, &m).await;
        let f = say(&core, THIRD).await;
        let sent = m.requests();
        if has_second {
            assert!(events(&f) == TURN_EVENTS);
            let [_, _, refused, refine, again] = &sent[..] else {
                panic!("{} reqs", sent.len())
            };
            assert!(sys(refine).starts_with(SUMMARISING) && !sent_text(refused).contains(BLOCK));
            shortened(again, THIRD);
            assert!(
                sys(again)
                    == db_one::<String>(&db, "SELECT system_prompt FROM talk.conversations").await
            );
            heard(
                msgs(again).last().unwrap(),
                &f[1].data["user_message"]["content"],
            );
            assert!(
                stored(&db).await.0 == ["complete", "complete", "complete"]
                    && one_chain(&db).await == 1
            );
        } else {
            ev_is(&f, "talk.started run.started error done");
            assert!(f0(&f, "error")["cause"] == "refused" && sent.len() == 5);
            shortened(&sent[4], THIRD);
            assert!(stored(&db).await.0 == ["complete", "complete", "failed"]);
        }
    }
    // 4. Nothing older to summarise: fails and leaves conversation untouched.
    {
        let db = alpha_db("talk_compact_stuck");
        set_window(&db).await;
        let (m, core) = run(&db, rs! { too_long_reply() });
        let f = say(&core, "A first request.").await;
        ev_is(&f, "talk.started run.started error done");
        assert!(f0(&f, "error")["cause"] == "refused");
        has! { &db_one::<String>(&db, "SELECT error FROM talk.turns").await; "HTTP 400: the provider refused the request as too long" };
        assert!(m.requests().len() == 1 && stored(&db).await.0 == ["failed"]);
        let row = db_row(
            &db,
            "SELECT summary, after_turn, stale FROM talk.conversations",
        )
        .await;
        assert!(
            row.get::<_, Option<String>>(0).is_none()
                && row.get::<_, Option<i64>>(1).is_none()
                && !row.get::<_, bool>(2)
        );
    }
}

#[tokio::test]
async fn compaction_steers_stops_and_image_refusal() {
    // 1. Steer after compaction joins turn.
    {
        let db = database("talk_compact_steer");
        let (release, gate) = mpsc::channel();
        let r = rs! { answer(&oldest_answer(), UNDER), answer("Second answer.", UNDER), over_round(), says(SUMMARY), Reply::Gated(vec!["Working on it.".into()], gate), answer("Steered.", UNDER) };
        let m = Magpie::start(r);
        let core = two_turns(&db, &m).await;
        let (mut first, mut body) = (send(&core, "alpha", THIRD).await, String::new());
        until_requests(&m, 5).await;
        let steered = say(&core, "Use the blue folder.").await;
        release.send(()).unwrap();
        read(&mut first, &mut body, None).await;
        let first = frames(&body);
        ev_is(&steered, "talk.started done");
        assert!(steered[0].data["delivery"] == "steered");
        ev_end(&first, "run.completed done");
        assert!(data(&first, "run.completed").len() == 1);
        let answers: Vec<_> = data(&first, "assistant.completed")
            .iter()
            .map(|m| &m["content"])
            .collect();
        assert!(answers == ["Working on it.", "Steered."]);
        let sent = m.requests();
        assert!(sent.len() == 6);
        shortened(&sent[5], THIRD);
        assert!(text_of(msgs(&sent[5]).last().unwrap()).ends_with("Use the blue folder."));
        assert!(
            stored(&db).await.0 == ["complete", "complete", "complete"]
                && one_chain(&db).await == 1
        );
    }
    // 2. Steers dropped by held engine reach next engine once (plain and with image).
    for (db_name, with_image) in [
        ("talk_compact_steer_dropped", false),
        ("talk_compact_steer_image", true),
    ] {
        const STEER: &str = "Use the blue folder.";
        let db = database(db_name);
        let m = steer_answering(with_image);
        let core = two_turns(&db, &m).await;
        let own = owner(&db).await;
        hold(&own, "NEW.role = 'tool'").await;
        let (mut first, mut body) = (send(&core, "alpha", THIRD).await, String::new());
        held(&own).await;
        tokio::time::sleep(Duration::from_millis(500)).await;
        let req = if with_image {
            typed_with(STEER, &[url()])
        } else {
            typed(STEER)
        };
        let steered = frames(&whole(talk(&core, "alpha", req).await).await);
        own.batch_execute("SELECT pg_advisory_unlock(1089)")
            .await
            .unwrap();
        read(&mut first, &mut body, None).await;
        let first = frames(&body);
        assert!(steered[0].data["delivery"] == "steered");
        ev_end(&first, "run.completed done");
        let reqs = m.requests();
        let last = reqs.last().unwrap();
        if !with_image {
            let answers: Vec<_> = data(&first, "assistant.completed")
                .iter()
                .map(|m| &m["content"])
                .collect();
            assert!(answers.last() == Some(&&json!("Steered.")), "{answers:?}");
            shortened(last, THIRD);
            assert!(
                msgs(last)
                    .iter()
                    .filter(|m| m["role"] == "user" && text_of(m).ends_with(STEER))
                    .count()
                    == 1
                    && stored(&db).await.0 == ["complete", "complete", "complete"]
            );
        } else {
            assert!(
                msgs(last)
                    .iter()
                    .filter(|m| m["role"] == "user" && m.to_string().contains(STEER))
                    .count()
                    == 1
                    && images(msgs(last)) == [url()]
            );
        }
        assert!(one_chain(&db).await == 1);
    }
    // 3. Stop while refused request is shortened (under conversation row lock).
    {
        let db = alpha_db("talk_compact_refused_stop");
        let (release, gate) = mpsc::channel::<()>();
        let m = Magpie::answering(move |_| {
            let _ = gate.recv();
            too_long_reply()
        });
        let core = Core::start(&db, &m);
        let (mut first, mut body) = (
            send(&core, "alpha", "A first request.").await,
            String::new(),
        );
        until_requests(&m, 1).await;
        let own = owner(&db).await;
        own.batch_execute("BEGIN; SELECT 1 FROM talk.conversations FOR NO KEY UPDATE")
            .await
            .unwrap();
        release.send(()).unwrap();
        let lock_q = "SELECT EXISTS (SELECT FROM pg_locks JOIN pg_stat_activity USING (pid) WHERE NOT granted AND datname = current_database())";
        until("lock wait", || async {
            db_one::<bool>(&db, lock_q).await.then_some(())
        })
        .await;
        assert!(
            stop(&core, "alpha", Some(TOKEN))
                .await
                .status()
                .is_success()
        );
        read_within(&mut first, &mut body, None, Duration::from_secs(5)).await;
        own.batch_execute("COMMIT").await.unwrap();
        ev_is(
            &frames(&body),
            "talk.started run.started run.cancelled done",
        );
        assert!(m.requests().len() == 1 && stored(&db).await.0 == ["interrupted"]);
    }
    // 4. Stop after turn was shortened ends as interrupted.
    {
        let db = database("talk_compact_stop");
        let r = rs! { answer(&oldest_answer(), UNDER), answer("Second answer.", UNDER), over_round(), says(SUMMARY), Reply::Hold(vec!["Working".into()]) };
        let m = Magpie::start(r);
        let core = two_turns(&db, &m).await;
        let (mut first, mut body) = (send(&core, "alpha", THIRD).await, String::new());
        read(&mut first, &mut body, Some("event: assistant.delta")).await;
        assert!(
            stop(&core, "alpha", Some(TOKEN))
                .await
                .status()
                .is_success()
        );
        read(&mut first, &mut body, None).await;
        ev_end(&frames(&body), "run.cancelled done");
        assert!(
            m.requests().len() == 5
                && stored(&db).await.0 == ["complete", "complete", "interrupted"]
        );
    }
    // 5. Turn shortened after image refusal goes on without image.
    {
        let db = database("talk_compact_image_refused");
        let (mut chats, mut searched) = (0, false);
        let m = Magpie::answering(move |req| {
            if sys(req).starts_with(SUMMARISING) {
                return says(SUMMARY);
            }
            chats += 1;
            match chats {
                1 => answer(&oldest_answer(), UNDER),
                2 => answer("Second answer.", UNDER),
                _ if !images(msgs(req)).is_empty() => Reply::Status(
                    400,
                    json!({"error": {"message": "image input is not supported"}}).to_string(),
                ),
                _ if !mem::replace(&mut searched, true) => over_round(),
                _ => answer("I looked.", UNDER),
            }
        });
        let core = two_turns(&db, &m).await;
        let resp = talk(&core, "alpha", typed_with(THIRD, &[url()])).await;
        ev_end(&frames(&whole(resp).await), "run.completed done");
        let reqs = m.requests();
        let chats: Vec<_> = reqs
            .iter()
            .filter(|r| !sys(r).starts_with(SUMMARISING))
            .collect();
        let [_, _, refused, round, after] = &chats[..] else {
            panic!("{} chats", chats.len())
        };
        assert!(
            !sent_text(refused).contains(BLOCK)
                && images(msgs(refused)) == [url()]
                && images(msgs(round)).is_empty()
        );
        shortened(after, THIRD);
        assert!(
            images(msgs(after)).is_empty()
                && stored(&db).await.0 == ["complete", "complete", "complete"]
        );
    }
}
