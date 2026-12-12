use lina_core::goals::{self, Answer, GoalId, NewRun, NewTask, RunId, StartedBy, TaskKind, TodoId};
use uuid::Uuid;

use super::*;

const WHAT: &str = "Review the draft";
const LINE: &str = "The draft is read.";
const NOT_ASSIGNED: &str = "no open to-do assigned to you has that id";
const PREPARE_SENTENCE: &str = "Write the prepared record of an open to-do assigned to you: one sentence for the person on what you have done so far, the file that holds the result, and what still needs the person. It replaces the earlier record and sends nothing. An act that spends money, reaches people or services outside the person's machines, or cannot be undone is never done for it: name it in `needs`.";
const ASSIGNED_PARAMETER: &str =
    "The id of the agent that prepares this to-do before the person acts";

fn agents(name: &str, ids: &[&str]) -> Database {
    let db = database(name);
    for id in ids {
        db.lina_core(&["agent", "set", id, "--model", "test-model"]);
    }
    db
}

async fn assign(db: &Database, todo: Uuid, agent: &str) {
    let by = AgentId::new(agent);
    store(db)
        .await
        .shared(async |tx| goals::todo_assign(tx, TodoId(todo), &by).await)
        .await
        .unwrap();
}

async fn handed_in(
    db: &Database,
    keeper: &str,
    files: &[(&str, Option<(&str, &str)>)],
) -> (GoalId, RunId) {
    let (st, id) = (store(db).await, AgentId::new(keeper));
    let q = "INSERT INTO talk.conversations (conversation_id, agent_id, kind, system_prompt) VALUES (gen_random_uuid(), $1, 'goal', 'You drive one goal.') RETURNING conversation_id";
    let conv: Uuid = st
        .scoped(&id, async |tx| {
            Ok(tx.query_one(q, &[&keeper]).await?.get(0))
        })
        .await
        .unwrap();
    let goal = st
        .shared(async |tx| {
            goals::goal_open(tx, &id, conv, "Write the notes", "do it", None, None).await
        })
        .await
        .unwrap();
    let task = NewTask {
        title: "Write the files".into(),
        purpose: "Write the files".into(),
        done_when: "The files are written".into(),
        kind: TaskKind::Other { doer: None },
        brief: "write them".into(),
        skills: vec![],
        tool: None,
        after: vec![],
        needs: Default::default(),
        secrets: vec![],
    };
    let task = st
        .shared(async |tx| goals::plan_change(tx, goal, std::slice::from_ref(&task), &[]).await)
        .await
        .unwrap()[0];
    let new = NewRun {
        brief: "go",
        started_by: StartedBy::Plan,
        tool: None,
    };
    let run = st
        .shared(async |tx| goals::run_queue(tx, task, new).await)
        .await
        .unwrap()
        .expect("the task queues a run");
    for (name, desk) in files {
        let (repo, commit) = (*desk).unzip();
        let sql = "INSERT INTO goals.artifacts (run_id, name, sha256, bytes, repo, commit) VALUES ($1, $2, '\\x00', 1, $3, $4)";
        db_exec(db, sql, &[&run.0, name, &repo, &commit]).await;
    }
    let sql = "UPDATE goals.runs SET state = 'accepted', verified_by = $2 WHERE run_id = $1";
    db_exec(db, sql, &[&run.0, &keeper]).await;
    (goal, run)
}

fn prepared(item: &Value) -> &Value {
    &item["todo"]["prepared"]
}

#[tokio::test]
async fn todo_open_assigns_an_agent_and_asking_again_keeps_or_replaces_it() {
    const WHY: &str = "The booking waits on it.";
    let ask = |id: &str, extra: Value| {
        let mut args = json!({"what": "Choose the caterer", "why": WHY});
        args.as_object_mut()
            .unwrap()
            .extend(extra.as_object().unwrap().clone());
        call1(id, "todo_open", args)
    };
    let r = vec![
        ask("c_beta", json!({"assigned_agent": "beta"})),
        says("Asked."),
        ask("c_again", json!({})),
        says("Asked."),
        ask("c_gamma", json!({"assigned_agent": "gamma"})),
        says("Asked."),
        call1(
            "c_unknown",
            "todo_open",
            json!({"what": "Pay the deposit", "why": WHY, "assigned_agent": "nobody"}),
        ),
        says("Refused."),
    ];
    let db = agents("talk_todo_assign", &["alpha", "beta", "gamma"]);
    let (m, core) = run(&db, r);
    let rows = async || -> Vec<(String, Option<String>)> {
        q2(
            &db,
            "SELECT keeper, assigned_agent FROM goals.todos ORDER BY created_at",
            &[],
        )
        .await
    };
    say(&core, "Find a caterer.").await;
    let sent = m.requests();
    let parameter = &tool(&sent[0].body, "todo_open")["parameters"]["properties"]["assigned_agent"];
    assert_eq!(
        parameter,
        &json!({"type": "string", "description": ASSIGNED_PARAMETER})
    );
    let opened = parsed(&m, "c_beta");
    assert!(opened.get("error").is_none(), "{opened}");
    assert_eq!(
        rows().await,
        [("alpha".to_owned(), Some("beta".to_owned()))]
    );

    say(&core, "Ask again.").await;
    assert!(parsed(&m, "c_again").get("error").is_none());
    assert_eq!(
        rows().await,
        [("alpha".to_owned(), Some("beta".to_owned()))]
    );

    say(&core, "Ask again, and give it to gamma.").await;
    assert_eq!(parsed(&m, "c_gamma")["todo"], opened["todo"]);
    assert_eq!(
        rows().await,
        [("alpha".to_owned(), Some("gamma".to_owned()))]
    );

    say(&core, "Another to-do, for an agent that is not there.").await;
    has! { vs(&parsed(&m, "c_unknown"), "error"); "serves no agent 'nobody'", "alpha, beta, gamma" };
    assert_eq!(
        rows().await,
        [("alpha".to_owned(), Some("gamma".to_owned()))]
    );
}

#[tokio::test]
async fn todo_prepare_stores_the_record_for_the_assigned_agent_only_and_sends_nothing() {
    let db = agents("talk_todo_prepare", &["alpha", "beta", "gamma"]);
    let t = open_todo_why(&db, "alpha", WHAT, "The order waits on it.", None, &[]).await;
    let to_gamma = open_todo_why(
        &db,
        "alpha",
        "Book the hall",
        "The date waits on it.",
        None,
        &[],
    )
    .await;
    let nobody = open_todo_why(
        &db,
        "alpha",
        "Pick the music",
        "The party waits on it.",
        None,
        &[],
    )
    .await;
    assign(&db, t, "beta").await;
    assign(&db, to_gamma, "gamma").await;
    let (goal, mine) = handed_in(
        &db,
        "beta",
        &[
            ("notes.md", None),
            ("final.md", Some(("inbox", "c0ffee"))),
            ("RESULT.md", None),
        ],
    )
    .await;
    let (_, alphas) = handed_in(&db, "alpha", &[("notes.md", None)]).await;
    let (t_id, prep) = (t.to_string(), |id: &str, args: Value| {
        call1(id, "todo_prepare", args)
    });
    let refused = rcalls! {
        "r_two" => todo_prepare {"todo": t_id, "line": "The draft is read. The date is set."};
        "r_lines" => todo_prepare {"todo": t_id, "line": "The draft is read.\nThe date is set."};
        "r_blank" => todo_prepare {"todo": t_id, "line": "   "};
        "r_other" => todo_prepare {"todo": to_gamma.to_string(), "line": LINE};
        "r_nobody" => todo_prepare {"todo": nobody.to_string(), "line": LINE};
        "r_unknown" => todo_prepare {"todo": Uuid::new_v4().to_string(), "line": LINE};
        "r_foreign" => todo_prepare {"todo": t_id, "line": LINE, "file": format!("{}/notes.md", alphas.0)};
        "r_result" => todo_prepare {"todo": t_id, "line": LINE, "file": format!("{}/RESULT.md", mine.0)};
        "r_form" => todo_prepare {"todo": t_id, "line": LINE, "file": "notes.md"};
        "r_absent" => todo_prepare {"todo": t_id, "line": LINE, "file": format!("{}/absent.md", mine.0)};
    };
    let r = vec![
        call1("c_lookup", "tool_search", json!({"query": "todo_prepare"})),
        prep(
            "c_first",
            json!({"todo": t_id, "line": format!("  {LINE}  "), "needs": "  Your sign-off.  "}),
        ),
        says("Prepared."),
        prep(
            "c_file",
            json!({"todo": t_id, "line": "The draft is read twice.", "file": format!("{}/notes.md", mine.0), "needs": "   "}),
        ),
        says("Prepared."),
        prep(
            "c_desk",
            json!({"todo": t_id, "line": "The draft is read and filed.", "file": format!("{}/final.md", mine.0)}),
        ),
        says("Prepared."),
        refused,
        says("Refused."),
    ];
    let (m, core) = run(&db, r);
    let held_back =
        "SELECT concat_ws('|', shown_at, state, line, auto_at) FROM goals.todos WHERE todo_id = $1";
    let (stand, messages) = (
        q1::<String>(&db, held_back, &[&t]).await,
        db_cnt(&db, "talk.messages WHERE agent_id = 'alpha'").await,
    );
    let (pushes, notices) = (
        db_cnt(&db, "public.pushes").await,
        db_cnt(&db, "talk.notices").await,
    );

    post(&core, "beta", "Prepare the review.").await;
    let lookup = str_in(&m.requests(), "c_lookup");
    let schema: Value =
        serde_json::from_str(&lookup).unwrap_or_else(|_| panic!("tool_search returned {lookup}"));
    assert_eq!(schema["description"], PREPARE_SENTENCE);
    assert_eq!(parsed(&m, "c_first"), json!({"prepared": t_id}));
    let read = item_json(&core, &t_id).await;
    let at = &prepared(&read)["at"];
    assert!(at.is_i64(), "{read}");
    assert_eq!(
        prepared(&read),
        &json!({"line": LINE, "results": null, "needs": "Your sign-off.", "by": "beta", "at": at})
    );
    assert_eq!(read["agent"], "alpha");
    assert_eq!(read["todo"]["assignedAgent"], "beta");

    post(&core, "beta", "Prepare it again with the notes.").await;
    let read = item_json(&core, &t_id).await;
    assert_eq!(
        (
            &prepared(&read)["line"],
            &prepared(&read)["needs"],
            &prepared(&read)["results"]
        ),
        (
            &json!("The draft is read twice."),
            &Value::Null,
            &json!({"kind": "artifact", "run": mine.0.to_string(), "name": "notes.md"})
        )
    );

    post(&core, "beta", "Prepare it once more, with the filed copy.").await;
    let read = item_json(&core, &t_id).await;
    assert_eq!(
        (&prepared(&read)["line"], &prepared(&read)["results"]),
        (
            &json!("The draft is read and filed."),
            &json!({"kind": "desk", "repo": "inbox", "path": format!("{}/final.md", goal.0)})
        )
    );

    post(&core, "beta", "Now try what is not allowed.").await;
    let sent = m.requests();
    for id in ["r_two", "r_lines"] {
        has! { vs(&res_in(&sent, id), "error"); "one line and one sentence" };
    }
    has! { vs(&res_in(&sent, "r_blank"), "error"); "needs a line" };
    for id in ["r_other", "r_nobody", "r_unknown"] {
        assert_eq!(res_in(&sent, id)["error"], NOT_ASSIGNED, "{id}");
    }
    for id in ["r_foreign", "r_form", "r_absent"] {
        has! { vs(&res_in(&sent, id), "error"); "proven run of a goal you keep" };
    }
    has! { vs(&res_in(&sent, "r_result"), "error"); "the run's own result" };
    assert_eq!(item_json(&core, &t_id).await, read);
    assert_eq!(
        db_cnt(&db, "goals.todos WHERE prepared IS NOT NULL").await,
        1
    );

    assert_eq!(q1::<String>(&db, held_back, &[&t]).await, stand);
    assert_eq!(
        db_cnt(&db, "talk.messages WHERE agent_id = 'alpha'").await,
        messages,
        "the keeper's conversation gained a message"
    );
    assert_eq!(
        (
            db_cnt(&db, "public.pushes").await,
            db_cnt(&db, "talk.notices").await
        ),
        (pushes, notices)
    );
}

#[tokio::test]
async fn work_list_marks_a_to_do_assigned_to_the_agent_and_shows_the_keeper_what_is_prepared() {
    let db = agents("talk_todo_prepare_list", &["alpha", "beta", "gamma"]);
    let t = open_todo_why(&db, "alpha", WHAT, "The order waits on it.", None, &[]).await;
    let kept = open_todo_why(
        &db,
        "beta",
        "Book the hall",
        "The date waits on it.",
        None,
        &[],
    )
    .await;
    assign(&db, t, "beta").await;
    assign(&db, kept, "gamma").await;
    let (st, beta) = (store(&db).await, AgentId::new("beta"));
    let record = goals::Prepared {
        line: LINE,
        file: None,
        needs: None,
    };
    assert!(
        st.shared(async |tx| goals::todo_prepare(tx, TodoId(t), &beta, record).await)
            .await
            .unwrap()
    );
    let r = vec![
        call1("l_beta", "work_list", json!({})),
        says("Listed."),
        call1("l_alpha", "work_list", json!({})),
        says("Listed."),
        call1("l_closed", "work_list", json!({})),
        says("Listed."),
    ];
    let (m, core) = run(&db, r);
    let (mine, opened) = (
        format!("{t} {WHAT}. Where: your conversation. Opened by agent."),
        format!("{kept} Book the hall. Where: your conversation. Opened by agent."),
    );
    post(&core, "beta", "What is open?").await;
    post(&core, "alpha", "What is open?").await;
    let sent = m.requests();
    let todos = |id: &str| -> Vec<String> {
        res_in(&sent, id)["todos"]
            .as_array()
            .unwrap()
            .iter()
            .map(|l| l.as_str().unwrap().to_owned())
            .collect()
    };
    assert_eq!(
        todos("l_beta"),
        [
            format!("{mine} Kept by alpha, assigned to you."),
            format!("{opened} Assigned to gamma.")
        ]
    );
    assert_eq!(
        todos("l_alpha"),
        [format!("{mine} Assigned to beta. Prepared: {LINE}")]
    );

    let ended = st
        .shared(async |tx| goals::todo_answer(tx, TodoId(t), Answer::Text("sent")).await)
        .await
        .unwrap();
    assert!(matches!(ended, goals::Answered::Ended(_)));
    post(&core, "beta", "And now?").await;
    assert_eq!(
        todos_after(&m, "l_closed"),
        [format!("{opened} Assigned to gamma.")]
    );
}

fn todos_after(m: &Magpie, id: &str) -> Vec<String> {
    parsed(m, id)["todos"]
        .as_array()
        .unwrap()
        .iter()
        .map(|l| l.as_str().unwrap().to_owned())
        .collect()
}

#[tokio::test]
async fn a_to_do_merged_by_same_as_takes_the_new_assigned_agent_and_leaves_the_earlier_ones_list() {
    let db = agents("talk_todo_reassign", &["alpha", "beta", "gamma"]);
    let options = vec!["Oak".to_owned(), "Pine".to_owned()];
    let t = open_todo_why(
        &db,
        "alpha",
        "Which wood?",
        "The cut waits on it.",
        None,
        &options,
    )
    .await;
    assign(&db, t, "beta").await;
    let again = json!({"what": "Which wood for the table?", "why": "The cut waits on it.", "options": options, "recommend": "Oak", "same_as": t.to_string(), "assigned_agent": "gamma"});
    let r = vec![
        call1("c_same", "todo_open", again),
        says("Asked."),
        call1("l_beta", "work_list", json!({})),
        says("Listed."),
        call1("l_gamma", "work_list", json!({})),
        says("Listed."),
    ];
    let (m, core) = run(&db, r);
    say(&core, "Ask about the wood again, and give it to gamma.").await;
    assert_eq!(parsed(&m, "c_same")["todo"], json!(t.to_string()));
    let rows: Vec<(String, Option<String>)> =
        q2(&db, "SELECT keeper, assigned_agent FROM goals.todos", &[]).await;
    assert_eq!(rows, [("alpha".to_owned(), Some("gamma".to_owned()))]);

    post(&core, "beta", "What is open?").await;
    post(&core, "gamma", "What is open?").await;
    assert!(todos_after(&m, "l_beta").is_empty());
    let listed = todos_after(&m, "l_gamma");
    assert_eq!(listed.len(), 1, "{listed:?}");
    assert!(
        listed[0].starts_with(&t.to_string())
            && listed[0].ends_with("Kept by alpha, assigned to you."),
        "{listed:?}"
    );
}
