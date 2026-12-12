use crate::common::*;

const LINE: &str = "The work stands.";
const FINISH: &str = "Finish report: the work stands.";
const TOLD: &str = "It is done.";
const OAK: &str = "Use oak for the desk.";
const RECEIPT: &str = "Keep the receipt.";
const DRAWER: &str = "The drawer stays shallow.";
const HANDLE: &str = "The handle is brass.";
const LACQUER: &str = "Lacquer the top.";
const BECAUSE: &str = "The buyer asked for a hard finish.";
const SHELF: &str = "The shelf holds the books.";
const REFUSAL: &str = "a decided entry by the person needs the message they said it in";
const JUDGEMENT: &str = "a judgement is the person's to answer";

fn tool_results_count(req: &Request) -> usize {
    messages(req)
        .into_iter()
        .filter(|m| m["role"] == "tool")
        .count()
}
struct Opened {
    db: Database,
    store: Store,
    goal: GoalId,
    said: i64,
    assistant: i64,
}
async fn seed(name: &str) -> Opened {
    let (db, store) = store(name).await;
    let conv_sql = "INSERT INTO talk.conversations (conversation_id, agent_id, kind, system_prompt) VALUES (gen_random_uuid(), 'alpha', 'app', 'You drive one goal of alpha.') RETURNING conversation_id";
    let app: Uuid = sq1(&store, "alpha", conv_sql, &[]).await;
    let (goal, conv) = reviewed_goal(&store, "Make the desk").await;
    let sql = "INSERT INTO talk.messages (uid, source, agent_id, conversation_id, role, speaker, scope, content, content_sha256, native, ts) VALUES ($1, 'agent', 'alpha', $2, $3, $4, 'agent', $5, 'x', $6, now()) RETURNING message_id";
    let (said, assistant): (i64, i64) = scoped(&store, "alpha", async |tx| {
        let p = json!({"ref": {"kind": "item", "id": goal.0.to_string()}});
        let (a_app, a_conv) = (app.to_string(), conv.to_string());
        let s = tx
            .query_one(sql, &[&"alpha:said", &a_app, &"user", &"owner", &OAK, &p])
            .await?
            .get(0);
        let s_conv = a_conv.as_str();
        let a_p: P<'_> = &[
            &"alpha:reply",
            &s_conv,
            &"assistant",
            &"agent",
            &RECEIPT,
            &json!({}),
        ];
        let a = tx.query_one(sql, a_p).await?.get(0);
        Ok((s, a))
    })
    .await;
    Opened {
        db,
        store,
        goal,
        said,
        assistant,
    }
}
async fn decisions(s: &Store, goal: GoalId) -> Vec<(String, String, Option<i64>)> {
    let sql = "SELECT sentence, origin, message_id FROM goals.decisions WHERE goal_id = $1 ORDER BY decision_id";
    query(s, sql, &[&goal.0])
        .await
        .into_iter()
        .map(|r| (r.get(0), r.get(1), r.get(2)))
        .collect()
}
fn planned(entries: Value) -> Reply {
    call("plan", json!({"decided": entries}))
}
async fn run_until_told(o: &Opened, mut replies: Vec<(&'static str, Reply)>) -> Magpie {
    replies.extend([
        ("goal", done(LINE)),
        ("goal", text(FINISH)),
        ("app", text(TOLD)),
    ]);
    let m = keyed(replies);
    let _core = driver(&o.db, &m);
    wait_app_complete(&o.store).await;
    m
}

#[tokio::test]
async fn a_person_s_entry_cites_their_message_and_opens_no_to_do() {
    let o = seed("goal_owner_person").await;
    let e1 = json!({"said": OAK, "tier": 3, "by": "person", "message": o.said});
    let e2 = json!({"said": LACQUER, "tier": 3, "why": BECAUSE});
    let m = run_until_told(&o, vec![("goal", planned(json!([e1, e2])))]).await;

    let first = joined(&asked(&m, "goal")[0]);
    assert!(
        first.contains(&format!("- message {}: {OAK}", o.said)),
        "{first}"
    );
    let exp = [
        (OAK.into(), "person".into(), Some(o.said)),
        (LACQUER.into(), "agent".into(), None),
    ];
    assert_eq!(decisions(&o.store, o.goal).await, exp);
    let tsql = "SELECT what FROM goals.todos ORDER BY created_at";
    assert_eq!(col1::<String>(&o.store, tsql, &[]).await, [LACQUER]);
}

#[tokio::test]
async fn a_person_s_sentence_recorded_on_two_wakes_is_held_once() {
    let o = seed("goal_owner_once").await;
    let entry = json!([{"said": OAK, "tier": 3, "by": "person", "message": o.said}]);
    let r = vec![
        ("goal", planned(entry.clone())),
        ("goal", text("Planned.")),
        ("goal", planned(entry)),
        ("goal", text("Planned.")),
    ];
    let m = keyed(r);
    let _core = driver(&o.db, &m);
    wait_asked(&m, "goal", 4).await;
    assert_eq!(
        decisions(&o.store, o.goal).await,
        [(OAK.into(), "person".into(), Some(o.said))]
    );
}

#[tokio::test]
async fn an_agent_s_tier_2_entry_writes_one_notice_and_a_tier_1_none() {
    let o = seed("goal_owner_notice").await;
    let dec = json!([{"said": HANDLE, "tier": 1}, {"said": DRAWER, "tier": 2}]);
    run_until_told(&o, vec![("goal", planned(dec))]).await;
    let nsql = "SELECT kind, sentence, item_id FROM talk.notices ORDER BY at";
    let notices: Vec<(String, Option<String>, Option<Uuid>)> = query(&o.store, nsql, &[])
        .await
        .into_iter()
        .map(|r| (r.get(0), r.get(1), r.get(2)))
        .collect();
    assert_eq!(
        notices,
        [("word".into(), Some(DRAWER.into()), Some(o.goal.0))]
    );
}

#[tokio::test]
async fn a_citation_that_is_not_the_person_s_is_refused_and_nothing_is_written() {
    let o = seed("goal_owner_refused").await;
    let e1 = json!([{"said": HANDLE, "tier": 1}, {"said": OAK, "tier": 3, "by": "person", "message": o.assistant}]);
    let e2 = json!([{"said": OAK, "tier": 3, "by": "person", "message": i64::MAX}]);
    let m = run_until_told(&o, vec![("goal", planned(e1)), ("goal", planned(e2))]).await;
    let reqs = asked(&m, "goal");
    for idx in [1, 2] {
        assert!(
            joined(&reqs[idx]).contains(REFUSAL),
            "{}",
            joined(&reqs[idx])
        );
    }
    assert_eq!(decisions(&o.store, o.goal).await, []);
}

#[tokio::test]
async fn a_judgement_is_not_closed_on_earlier_talk_or_evidence() {
    let o = seed("goal_owner_judgement").await;
    let nt = NewTodo {
        why: "the cut waits on it",
        recommend: "Oak",
        judgement: true,
        ..new_todo(Some(o.goal), "Which wood for the desk?")
    };
    let todo = open_todo(&o.store, "alpha", nt).await;
    let c = |src: &str| close_todo(todo.0, "Oak, as the person said", src);
    let m = run_until_told(&o, vec![("goal", c("earlier")), ("goal", c("evidence"))]).await;

    for req in &asked(&m, "goal")[1..3] {
        assert!(joined(req).contains(JUDGEMENT), "{}", joined(req));
    }
    let tsql = "SELECT state, answer FROM goals.todos WHERE todo_id = $1";
    let (state, answer): (String, Option<String>) = row2(&o.store, tsql, &[&todo.0]).await;
    assert_eq!((state.as_str(), answer), ("open", None));
}

fn named_message(digest: &str) -> i64 {
    digest
        .split_once("from message ")
        .and_then(|(_, rest)| rest.split(':').next()?.parse().ok())
        .unwrap_or(i64::MAX)
}

#[tokio::test]
async fn two_goals_opened_from_one_message_each_cite_it() {
    let (db, s) = store("goal_owner_two").await;
    let goals = [
        ("Make the desk", "Cut the oak.", OAK),
        ("Make the shelf", "Cut the pine.", SHELF),
    ];
    let m = Magpie::answering(move |req| {
        let tools = tool_results_count(req);
        if session(req) == "app" {
            return match goals.get(tools) {
                Some((t, d, _)) => gopen(t, "A piece of furniture", d),
                None => text(TOLD),
            };
        }
        let d = joined(req);
        let (_, _, said) = goals
            .iter()
            .find(|(t, ..)| d.contains(&format!("Goal: {t}")))
            .unwrap_or_else(|| panic!("{d}"));
        if tools > 0 {
            return text("Planned.");
        }
        let dec = json!([{"said": said, "tier": 3, "by": "person", "message": named_message(&d)}]);
        planned(dec)
    });
    let core = driver(&db, &m);
    talk(&core, "Make me a desk and a shelf.").await;
    until("a goal was not planned", async || {
        let asked = asked(&m, "goal");
        goals.iter().all(|(t, ..)| {
            asked
                .iter()
                .any(|r| tool_results_count(r) > 0 && joined(r).contains(&format!("Goal: {t}")))
        })
    })
    .await;

    let msql = "SELECT message_id FROM talk.messages WHERE role = 'user' AND speaker = 'owner'";
    let said: i64 = sq1(&s, "alpha", msql, &[]).await;
    for (title, dir, sentence) in goals {
        let d = asked(&m, "goal")
            .iter()
            .map(joined)
            .find(|x| x.contains(&format!("Goal: {title}")))
            .unwrap();
        let line = format!("Direction, the person's from message {said}: {dir}");
        assert!(d.contains(&line), "{d}");
        let goal: Uuid = q1(
            &s,
            "SELECT goal_id FROM goals.goals WHERE title = $1",
            &[&title],
        )
        .await;
        assert_eq!(
            decisions(&s, GoalId(goal)).await,
            [(sentence.into(), "person".into(), Some(said))]
        );
    }
}
