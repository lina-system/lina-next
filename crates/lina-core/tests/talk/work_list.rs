use chrono::NaiveDate;
use lina_core::goals::{self, Answer, Answered, NewTodo, OpenedBy, TodoId};
use uuid::Uuid;

use super::*;

const SENTENCE: &str = "Call this when you need your open to-dos and the goals that are not done, and this turn's note did not list them.";

fn wl(items: &[(&str, Value)]) -> Reply {
    Reply::Calls(
        items
            .iter()
            .map(|(id, a)| ((*id).into(), "work_list".into(), a.clone()))
            .collect(),
    )
}

fn lines(v: &Value, key: &str) -> Vec<String> {
    v[key]
        .as_array()
        .unwrap_or_else(|| panic!("{v}"))
        .iter()
        .map(|l| l.as_str().unwrap().into())
        .collect()
}

async fn goal(st: &Store, agent: &str, title: &str) -> Uuid {
    let id = AgentId::new(agent);
    let q = "INSERT INTO talk.conversations (conversation_id, agent_id, kind, system_prompt) VALUES (gen_random_uuid(), $1, 'goal', 'You drive one goal.') RETURNING conversation_id";
    let conv: Uuid = st
        .scoped(&id, async |tx| Ok(tx.query_one(q, &[&agent]).await?.get(0)))
        .await
        .unwrap();
    st.shared(async |tx| goals::goal_open(tx, &id, conv, title, "do it", None, None).await)
        .await
        .unwrap()
        .0
}

async fn view_line(st: &Store, id: Uuid) -> String {
    let q = "SELECT title, state, detail, line FROM goals.items WHERE item_id = $1";
    let (t, s, det, l): (String, String, Vec<String>, String) = st
        .shared(async |tx| {
            let r = tx.query_one(q, &[&id]).await?;
            Ok((r.get(0), r.get(1), r.get(2), r.get(3)))
        })
        .await
        .unwrap();
    let d = if det.is_empty() {
        String::new()
    } else {
        format!(" - {}", det.join("; "))
    };
    let tail = if l.is_empty() {
        String::new()
    } else {
        format!(". {l}")
    };
    format!("{t} (goal {id}): {s}{d}{tail}")
}

async fn add_todo(
    st: &Store,
    agent: &AgentId,
    what: &str,
    opts: &[String],
    due: Option<NaiveDate>,
    min: i32,
    held: bool,
) -> Uuid {
    let new = NewTodo {
        goal: None,
        task: None,
        what,
        why: if held {
            "the cut waits"
        } else {
            "it is waiting"
        },
        recommend: "",
        material: "",
        once_key: None,
        options: opts,
        due,
        judgement: held,
        held,
        opened_by: OpenedBy::Agent,
    };
    let id = st
        .shared(async |tx| goals::todo_open(tx, agent, new).await)
        .await
        .unwrap()
        .unwrap()
        .0;
    let q = "UPDATE goals.todos SET created_at = timestamptz '2026-01-01' + make_interval(mins => $2) WHERE todo_id = $1";
    st.shared(async |tx| {
        tx.execute(q, &[&id, &min]).await?;
        Ok(())
    })
    .await
    .unwrap();
    id
}

fn todo_line(
    id: Uuid,
    what: &str,
    choices: Option<&str>,
    due: Option<&str>,
    closed: bool,
) -> String {
    let c = choices.map_or(String::new(), |c| format!(" Choices: {c}."));
    let d = due.map_or(String::new(), |d| format!(" Due: {d}."));
    let cl = if closed { " Closed." } else { "" };
    format!("{id} {what}.{c} Where: your conversation.{d} Opened by agent.{cl}")
}

async fn close_todo(st: &Store, id: Uuid) {
    let ans = st
        .shared(async |tx| goals::todo_answer(tx, TodoId(id), Answer::Text("sent")).await)
        .await
        .unwrap();
    assert!(matches!(ans, Answered::Ended(_)));
}

#[tokio::test]
async fn work_list_spans_truncation_held_and_watcher() {
    // 1. Open and closed/done span.
    {
        let db = alpha_db("talk_work_list");
        let (st, agent) = (store(&db).await, AgentId::new("alpha"));
        let opts = vec!["Tuesday".into(), "Friday".into()];
        let open_td = add_todo(
            &st,
            &agent,
            "Pick the date",
            &opts,
            NaiveDate::from_ymd_opt(2026, 12, 20),
            0,
            false,
        )
        .await;
        let closed_td = add_todo(&st, &agent, "Send the form", &[], None, 1, false).await;
        close_todo(&st, closed_td).await;
        let open_g = goal(&st, "alpha", "Plan the trip").await;
        assert!(
            st.shared(async |tx| goals::line_set(tx, open_g, "The train is booked.").await)
                .await
                .unwrap()
        );
        let done_g = goal(&st, "alpha", "File the taxes").await;
        assert!(
            st.shared(async |tx| goals::goal_done(
                tx,
                lina_core::goals::GoalId(done_g),
                Some("Filed."),
                &[],
                &[]
            )
            .await)
                .await
                .unwrap()
        );
        let (ogl, dgl) = (view_line(&st, open_g).await, view_line(&st, done_g).await);
        let r = rs! { call1("call_lookup", "tool_search", json!({"query": "work_list"})), wl(&[("call_open", json!({})), ("call_span", json!({"closed_days": 1, "done_days": 1}))]), says("Noted.") };
        let (m, core) = run(&db, r);
        say(&core, "What is open?").await;
        let sent = m.requests();
        let lookup = str_in(&sent, "call_lookup");
        let schema: Value = serde_json::from_str(&lookup)
            .unwrap_or_else(|_| panic!("tool_search returned {lookup}"));
        assert_eq!(schema["description"], SENTENCE);
        assert!(
            sent.iter()
                .all(|r| r.body["tools"] == sent[0].body["tools"])
        );
        let (open, span) = (res_in(&sent, "call_open"), res_in(&sent, "call_span"));
        let open_line = todo_line(
            open_td,
            "Pick the date",
            Some("Tuesday / Friday"),
            Some("2026-12-20"),
            false,
        );
        assert!(
            lines(&open, "todos") == [open_line.clone()] && lines(&open, "goals") == [ogl.clone()]
        );
        assert!(open.get("more_todos").is_none() && open.get("more_goals").is_none());
        let closed_line = todo_line(closed_td, "Send the form", None, None, true);
        assert!(
            lines(&span, "todos") == [open_line, closed_line]
                && lines(&span, "goals") == [ogl, dgl]
        );
    }
    // 2. Past 20 caps at 20 + more_todos; long lines cut to budget.
    {
        let db = alpha_db("talk_work_list_long");
        let (st, agent) = (store(&db).await, AgentId::new("alpha"));
        for m in 0..21 {
            add_todo(&st, &agent, &format!("item-{m:02}"), &[], None, m, false).await;
        }
        let (m, core) = run(&db, vec![wl(&[("call_list", json!({}))]), says("Noted.")]);
        say(&core, "List them.").await;
        let listed = res_in(&m.requests(), "call_list");
        let tds = lines(&listed, "todos");
        assert!(tds.len() == 20 && listed["more_todos"] == 1 && listed.get("more_goals").is_none());
        assert!(
            tds[0].contains(" item-00.")
                && tds[19].contains(" item-19.")
                && tds.iter().all(|l| !l.contains(" item-20."))
        );
    }
    {
        let db = alpha_db("talk_work_list_cut");
        let st = store(&db).await;
        let long_g = goal(&st, "alpha", &"Plan the quay ".repeat(12)).await;
        let closed = add_todo(
            &st,
            &AgentId::new("alpha"),
            &"Pick a day ".repeat(20),
            &["Tuesday".into(), "Friday".into()],
            None,
            0,
            false,
        )
        .await;
        close_todo(&st, closed).await;
        let long = "x".repeat(1_000);
        for n in 0..19 {
            let id = goal(&st, "alpha", &format!("g{n:02}")).await;
            assert!(
                st.shared(async |tx| goals::line_set(tx, id, &long).await)
                    .await
                    .unwrap()
            );
        }
        let (m, core) = run(
            &db,
            vec![
                wl(&[("call_cut", json!({"closed_days": 1}))]),
                says("Noted."),
            ],
        );
        say(&core, "List them.").await;
        let content = str_in(&m.requests(), "call_cut");
        assert!(content.chars().count() <= 16_000 && !content.contains("lina-saved-result"));
        let listed: Value = serde_json::from_str(&content).unwrap();
        let gs = lines(&listed, "goals");
        assert!(
            gs.len() == 20
                && gs.iter().all(|l| l.chars().count() <= 180)
                && gs.iter().any(|l| l.starts_with("g00 (goal "))
        );
        has! { gs.iter().find(|l| l.contains(&long_g.to_string())).unwrap(); &format!("(goal {long_g}): running") };
        let tds = lines(&listed, "todos");
        assert!(tds.len() == 1 && tds[0].chars().count() <= 180 && tds[0].ends_with(" Closed."));
    }
    // 3. Watcher may list every agent's goals; others refused.
    {
        let db = database("talk_work_list_watch");
        for (a, n) in [
            ("alpha", "Alpha"),
            ("beta", "Beta Keeper"),
            ("gamma", "Gamma"),
        ] {
            db.lina_core(&[
                "agent",
                "set",
                a,
                "--model",
                "test-model",
                "--display-name",
                n,
            ]);
        }
        db.lina_core(&["person", "set", "--watch-agent", "alpha"]);
        let beta = goal(&store(&db).await, "beta", "Renew the quay").await;
        let r = rs! { wl(&[("call_every", json!({"every": true}))]), says("Noted."), wl(&[("call_refused", json!({"every": true})), ("call_own", json!({}))]), says("Noted.") };
        let (m, core) = run(&db, r);
        say(&core, "Every goal.").await;
        post(&core, "gamma", "Every goal.").await;
        let sent = m.requests();
        let gs = lines(&res_in(&sent, "call_every"), "goals");
        assert!(
            gs.len() == 1
                && gs[0].starts_with("Renew the quay (goal ")
                && gs[0].contains(&format!("{beta}, kept by Beta Keeper):"))
        );
        let refused = res_in(&sent, "call_refused");
        assert_eq!(
            refused["error"],
            "Only the agent that watches all goals can ask for every agent's goals."
        );
        lacks! { &refused.to_string(); "Renew the quay" };
        assert!(
            !lines(&res_in(&sent, "call_own"), "goals")
                .iter()
                .any(|l| l.contains("Renew the quay"))
        );
    }
    // 4. Held todo listed as open to keeping agent.
    {
        let db = alpha_db("talk_work_list_held");
        let held = add_todo(
            &store(&db).await,
            &AgentId::new("alpha"),
            "Pick the wood",
            &[],
            None,
            0,
            true,
        )
        .await;
        let (m, core) = run(
            &db,
            vec![
                wl(&[("now", json!({})), ("span", json!({"closed_days": 1}))]),
                says("Noted."),
            ],
        );
        say(&core, "What is open?").await;
        let reqs = m.requests();
        let open = [todo_line(held, "Pick the wood", None, None, false)];
        assert!(
            lines(&res_in(&reqs, "now"), "todos") == open
                && lines(&res_in(&reqs, "span"), "todos") == open
        );
    }
}

#[tokio::test]
async fn work_search_from_another_agent_finds_the_goal_the_todo_and_the_decision() {
    const TOK: &str = "zephyrquill";
    let omit = |m: &Magpie| {
        let reqs = m.requests();
        assert!(!reqs.is_empty());
        for r in &reqs {
            assert_eq!(r.body["messages"][0]["role"], "system");
            lacks! { sys(r); TOK };
        }
    };
    let r = rs! { rcall!("call_goal", goal_open {"title": TOK, "purpose": "the bed should last", "direction": "hold it"}), rcall!("call_todo", todo_open {"what": TOK, "why": "needed"}), says("Opened.") };
    let (db, m1, c1) = start_agents("talk_work_search", &["alpha", "beta"], r);
    say(&c1, "Open a goal and a to-do.").await;
    assert_eq!(m1.requests().len(), 3);
    omit(&m1);
    let (opened, asked) = (
        result_of(&m1.requests()[1].body, "call_goal"),
        result_of(&m1.requests()[2].body, "call_todo"),
    );
    assert!(opened.get("error").is_none() && asked.get("error").is_none());
    let (g, t) = (
        vs(&opened, "goal").to_owned(),
        vs(&asked, "todo").to_owned(),
    );
    let q = "INSERT INTO goals.decisions (goal_id, agent, sentence, origin) VALUES ($1, 'alpha', $2, 'agent') RETURNING decision_id";
    let dec: i64 = q1(&db, q, &[&Uuid::parse_str(&g).unwrap(), &TOK]).await;
    drop(c1);

    let (g_ref, t_ref, d_ref) = (
        format!("goal:{g}"),
        format!("todo:{t}"),
        format!("decision:{dec}"),
    );
    let cs = rcalls! {
        "call_search" => search {"query": TOK};
        "call_goal" => open {"ref": g_ref};
        "call_todo" => open {"ref": t_ref};
        "call_decision" => open {"ref": d_ref};
        "call_missing" => open {"ref": "goal:00000000-0000-0000-0000-000000000000"};
        "call_bad" => open {"ref": "nope"};
    };
    let (m2, c2) = run(&db, vec![cs, says("Found them.")]);
    post(&c2, "beta", "Look through the work record.").await;
    assert_eq!(m2.requests().len(), 2);
    omit(&m2);
    let body = &m2.requests()[1].body;
    let found = result_of(body, "call_search");
    let hits = found["hits"].as_array().unwrap();
    let refs: Vec<_> = hits.iter().map(|h| vs(h, "ref")).collect();
    assert!(
        refs.contains(&g_ref.as_str())
            && refs.contains(&t_ref.as_str())
            && refs.contains(&d_ref.as_str())
    );
    assert!(
        hits.iter()
            .all(|h| matches!(h["kind"].as_str(), Some("goal" | "todo" | "decision")))
    );
    let (gt, tt, dt) = (
        result_of(body, "call_goal"),
        result_of(body, "call_todo"),
        result_of(body, "call_decision"),
    );
    assert!(
        gt["text"] == format!("{TOK} hold it")
            && gt["kind"] == "goal"
            && gt["grade"] == "agent"
            && gt["next"].is_null()
    );
    assert!(
        tt["text"] == format!("{TOK} needed") && tt["kind"] == "todo" && tt["grade"] == "agent"
    );
    assert!(dt["text"] == TOK && dt["kind"] == "decision" && dt["grade"] == "agent");
    has! { vs(&result_of(body, "call_missing"), "error"); "not readable" };
    has! { vs(&result_of(body, "call_bad"), "error"); "not a reference", "goal:", "todo:", "decision:" };
}
