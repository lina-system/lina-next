use crate::common::*;
use crate::opening;

const PRIVATE: &str = "zanzibar-lantern-7731";

async fn stuck_goal(s: &Store) -> GoalId {
    let agent = AgentId::new("beta");
    let conv = goal_conv(s, "beta").await;
    let msg = format!("The code word is {PRIVATE}.");
    let sql = "INSERT INTO talk.messages (uid, source, agent_id, conversation_id, role, speaker, scope, content, content_sha256, ts) VALUES ('beta:private', 'agent', 'beta', $1, 'user', 'owner', 'agent', $2, 'x', now())";
    scoped(s, "beta", async |tx| {
        tx.execute(sql, &[&conv.to_string(), &msg]).await?;
        Ok(())
    })
    .await;
    shared(s, async |tx| {
        let g = goals::goal_open(
            tx,
            &agent,
            conv,
            "Renew the lease",
            "do it well",
            None,
            None,
        )
        .await?;
        for _ in 0..3 {
            assert!(goals::goal_wake(tx, g).await?);
        }
        Ok(g)
    })
    .await
}
async fn watch_talk(
    name: &str,
    agents: &[&str],
    setup: impl FnOnce(&Database),
    ask_as: &[&str],
) -> (GoalId, Vec<Request>) {
    let (db, s) = store_agents(name, agents).await;
    setup(&db);
    let goal = stuck_goal(&s).await;
    let replies = (0..ask_as.len())
        .map(|_| ("app", text("Renew the lease is stuck.")))
        .collect();
    let m = keyed(replies);
    let core = Core::start(&db, &m);
    for a in ask_as {
        talk_agent(&core, a, "What is stuck now?").await;
    }
    (goal, m.requests())
}
fn last_note(req: &Request) -> String {
    opening::noted(messages(req).last().unwrap()).0
}

#[tokio::test]
async fn the_watcher_is_told_every_stuck_goal_and_reads_no_conversation_of_another_agent() {
    let set = |db: &Database| {
        db.lina_core(&["agent", "set", "beta", "--display-name", "Beta Keeper"]);
        db.lina_core(&["person", "set", "--watch-agent", "alpha"]);
    };
    let (goal, reqs) = watch_talk("goal_watch", &["alpha", "beta"], set, &["alpha"]).await;
    let note = last_note(&reqs[0]);
    let line = format!("Renew the lease (goal {}, kept by Beta Keeper)", goal.0);
    let head = format!("Goals of every agent changed since your last step:\n- {line}: stuck");
    let tail = format!("Stuck now: {line}.");
    assert!(note.contains(&head) && note.ends_with(&tail), "{note}");
    assert!(
        !reqs[0].body.to_string().contains(PRIVATE),
        "the request carries beta's message"
    );
}

#[tokio::test]
async fn the_watch_agent_is_told_the_stuck_goal_and_the_lina_agent_is_not() {
    let set = |db: &Database| {
        db.lina_core(&[
            "person",
            "set",
            "--lina-agent",
            "alpha",
            "--watch-agent",
            "gamma",
        ]);
    };
    let (goal, reqs) = watch_talk(
        "goal_watch_agent",
        &["alpha", "beta", "gamma"],
        set,
        &["gamma", "alpha"],
    )
    .await;
    let note = last_note(&reqs[0]);
    let tail = format!(
        "Stuck now: Renew the lease (goal {}, kept by beta).",
        goal.0
    );
    assert!(note.ends_with(&tail), "{note}");
    assert!(
        !reqs[1].body.to_string().contains("Renew the lease"),
        "the lina_agent is told another agent's goal"
    );
}

#[tokio::test]
async fn with_no_watch_agent_the_lina_agent_is_told_no_goal_of_another_agent() {
    let set = |db: &Database| {
        db.lina_core(&["person", "set", "--lina-agent", "alpha"]);
    };
    let (_, reqs) = watch_talk("goal_watch_unset", &["alpha", "beta"], set, &["alpha"]).await;
    assert!(
        !reqs[0].body.to_string().contains("Renew the lease"),
        "the lina_agent is told another agent's goal"
    );
}

#[tokio::test]
async fn the_watcher_counts_a_goal_held_at_the_ceiling() {
    let (db, s) = store_agents("goal_watch_held", &["alpha", "beta"]).await;
    set_ceiling(&s, 1).await;
    db.lina_core(&["person", "set", "--watch-agent", "alpha"]);
    let nt = NewTodo {
        why: "The finish waits on it.",
        judgement: true,
        held: true,
        ..new_todo(None, "Which wood?")
    };
    open_todo(&s, "beta", nt).await;
    let (goal, _, _) = open_goal(&s, "beta", "Oil the hinge", "do it well", &[]).await;

    let m = Magpie::start(vec![text("Noted.")]);
    let core = Core::start(&db, &m);
    talk(&core, "What is open now?").await;

    let [first] = <[Request; 1]>::try_from(m.requests()).unwrap();
    let note = last_note(&first);
    let line = format!(
        "Oil the hinge (goal {}, kept by beta): not_started - judgement to-dos are at the ceiling",
        goal.0
    );
    assert!(
        note.contains(&line) && note.contains("Now: 1 not_started. Stuck now: none."),
        "{note}"
    );
}

#[tokio::test]
async fn only_the_watcher_corrects_an_area_decision_once_without_asking() {
    const AREA: &str = "Print";
    const OWNER: &str = "The only output format is PDF.";
    const BEFORE: &str = "The only output format is PNG.";
    let (db, s) = store_agents("watch_area", &["alpha", "beta", "gamma"]).await;
    db.lina_core(&["person", "set", "--watch-agent", "alpha"]);
    let (goal, conv, _) = open_goal(&s, "beta", "Print a map", "Make a map", &[]).await;
    let (inbox, _, _) = open_goal(&s, "beta", "A card", "Make a card", &[]).await;
    let (aligned, _, _) = open_goal(&s, "beta", "Chart", "Make a chart", &[]).await;
    let insert = "INSERT INTO talk.messages (uid, source, agent_id, conversation_id, role, speaker, scope, content, content_sha256, ts)
        VALUES ('beta:rule', 'agent', 'beta', $1, 'user', 'owner', 'agent', $2, 'x', now()),
               ('beta:private', 'agent', 'beta', $1, 'user', 'owner', 'agent', $3, 'y', now())";
    squery(&s, "beta", insert, &[&conv.to_string(), &OWNER, &PRIVATE]).await;
    let path = format!("areas/area-{}.md", sha256_hex(AREA.as_bytes()));
    let page = json!([{
        "slug": "arbitrary", "path": path, "type": "concept", "title": AREA,
        "compiled": "", "sha256": "a".repeat(64), "lines": [
            {"at":"2026-01-01", "grade":"owner", "ref":"msg:beta:rule", "text":OWNER},
            {"at":"2026-01-02", "grade":"agent", "ref":"msg:beta:rule", "text":BEFORE},
            {"at":"2026-01-02", "grade":"owner", "text":"The only scale is small."}
        ]
    }]);
    shared(&s, async |tx| {
        tx.execute("SELECT memory.index('synthetic', $1)", &[&page])
            .await?;
        assert!(goals::goal_area(tx, goal, AREA).await?);
        assert!(goals::goal_area(tx, aligned, AREA).await?);
        Ok(())
    })
    .await;
    let add = "INSERT INTO goals.decisions (goal_id, agent, sentence, origin, tier) VALUES ($1, 'beta', $2, $3, 2) RETURNING decision_id";
    let _: i64 = q1(&s, add, &[&inbox.0, &BEFORE, &"agent"]).await;
    let _: i64 = q1(&s, add, &[&aligned.0, &OWNER, &"agent"]).await;
    let _: i64 = q1(&s, add, &[&aligned.0, &BEFORE, &"person"]).await;
    let before: i64 = q1(&s, add, &[&goal.0, &BEFORE, &"agent"]).await;
    let _: i64 = q1(&s, add, &[&goal.0, &"The only scale is large.", &"agent"]).await;
    let lines = "SELECT jsonb_agg(l ORDER BY line_id) FROM memory.lines l";
    let original: Value = q1(&s, lines, &[]).await;
    let m = keyed(vec![
        ("app", text("OK")),
        ("app", text("OK")),
        ("app", text("OK")),
        ("app", text("OK")),
    ]);
    let core = Core::start(&db, &m);
    let original_goal = item(&core, goal.0).await["goal"].clone();
    let unchanged = item(&core, inbox.0).await["goal"].clone();
    let matches = item(&core, aligned.0).await["goal"].clone();
    let count = "SELECT count(*) FROM goals.decisions";
    talk_agent(&core, "gamma", "Check").await;
    assert_eq!(q1::<i64>(&s, count, &[]).await, 5);
    talk(&core, "Check").await;
    assert_eq!(q1::<i64>(&s, count, &[]).await, 6, "one correction");
    talk(&core, "Check again").await;
    assert_eq!(q1::<i64>(&s, count, &[]).await, 6);
    let corrected = &item(&core, goal.0).await["goal"];
    assert_eq!(
        corrected["decided"],
        json!([OWNER, "The only scale is large."])
    );
    assert_eq!(
        corrected["decisions"][2],
        json!({"sentence": OWNER, "data": null, "origin":"agent", "tier":null})
    );
    let (handle, data): (i64, Value) = row2(&s,
        "SELECT decision_id, data FROM goals.decisions WHERE goal_id = $1 AND data IS NOT NULL AND why IS NULL",
        &[&goal.0]).await;
    assert_eq!(
        data,
        json!({"area_correction":{"undo":before, "path":path, "line":original[0]["line_id"]}})
    );
    db.lina_core(&["person", "set", "--watch-agent", "gamma"]);
    assert!(
        !scoped(&s, "alpha", async |tx| goals::drift::undo(tx, goal, handle)
            .await)
        .await
    );
    db.lina_core(&["person", "set", "--watch-agent", "alpha"]);
    scoped(&s, "alpha", async |tx| {
        assert!(!goals::drift::undo(tx, inbox, handle).await?);
        assert!(goals::drift::undo(tx, goal, handle).await?);
        assert!(!goals::drift::undo(tx, goal, handle).await?);
        Ok(())
    })
    .await;
    talk(&core, "Check after undo").await;
    let restored = &item(&core, goal.0).await["goal"];
    assert_eq!(restored["decided"], original_goal["decided"]);
    let history = restored["decisions"].as_array().unwrap();
    assert_eq!(history.len(), 4);
    assert_eq!(
        &history[..2],
        original_goal["decisions"].as_array().unwrap()
    );
    assert_eq!(history[2], corrected["decisions"][2]);
    assert_eq!(
        history[3]["sentence"],
        format!("Restored decision {before}")
    );
    assert!(history[3]["data"].is_null());
    assert_eq!(item(&core, inbox.0).await["goal"], unchanged);
    assert_eq!(item(&core, aligned.0).await["goal"], matches);
    assert_eq!(q1::<Value>(&s, lines, &[]).await, original);
    assert_eq!(
        q1::<i64>(&s, "SELECT count(*) FROM goals.todos", &[]).await,
        0
    );
    assert_eq!(
        sq1::<i64>(&s, "beta", "SELECT count(*) FROM talk.messages", &[]).await,
        2
    );
    assert_eq!(
        sq1::<i64>(&s, "beta", "SELECT count(*) FROM talk.notices", &[]).await,
        0
    );
    shared(&s, async |tx| {
        tx.execute("SELECT memory.index('withdrawn', '[]'::jsonb)", &[])
            .await?;
        Ok(())
    })
    .await;
    let withdrawn = &item(&core, goal.0).await["goal"];
    assert!(!withdrawn.to_string().contains(OWNER));
    assert_eq!(withdrawn["decided"], original_goal["decided"]);
    assert_eq!(m.requests().len(), 4);
    for req in m.requests() {
        let body = req.body.to_string();
        assert!(!body.contains(PRIVATE) && !body.contains(OWNER) && !body.contains(BEFORE));
    }
}
