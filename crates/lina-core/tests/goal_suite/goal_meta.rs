use crate::common::*;

const EARLIER: &str = "Find chair vendors";
const LATER: &str = "Five chair vendors";
const PURPOSE: &str = "의자를 살 곳을 고른다";
const DIRECTION: &str = "의자를 산다.";
const ASKED: &str = "Why the person wants the goal, in their terms, apart from the direction";
const SENTENCE: &str = "Purpose is why the person wants it, in their terms, kept apart from the direction you write for its session.";
const FINISH: &str = "Finish report: the shed is painted blue";
const LINE: &str = "The shed is blue now.";
const TOLD: &str = "Your shed is done.";

async fn open(name: &str) -> (Database, Store, Core, Magpie, GoalId) {
    let (db, s) = store(name).await;
    let (goal, _, _) = open_goal(&s, "alpha", EARLIER, "Five office chair vendors.", &[]).await;
    let m = Magpie::start(Vec::new());
    let core = owner_core(&db, &m, &format!("goal-title-{name}"), false);
    (db, s, core, m, goal)
}

async fn kept(s: &Store, goal: GoalId) -> (String, Vec<String>, i64) {
    let t_sql = "SELECT title FROM goals.goals WHERE goal_id = $1";
    let h_sql = "SELECT title FROM goals.goal_titles WHERE goal_id = $1 ORDER BY n";
    let e_sql =
        "SELECT count(*) FROM public.events WHERE source = 'goals' AND kind = 'goal' AND id = $1";
    (
        q1(s, t_sql, &[&goal.0]).await,
        col1(s, h_sql, &[&goal.0]).await,
        q1(s, e_sql, &[&goal.0.to_string()]).await,
    )
}

#[tokio::test]
async fn the_person_renames_a_goal_and_the_earlier_title_stays() {
    let (_db, s, core, _m, goal) = open("goal_title_rename").await;
    let before = kept(&s, goal).await;
    let body = json!({"title": format!("  {LATER}  ")});
    let path = format!("/goals/items/{}/title", goal.0);
    let (status, resp) = post_json(&core, &path, Some(&body), true).await;
    assert_eq!(status, 200, "{resp}");
    assert_eq!(
        (&resp["kind"], &resp["id"], &resp["title"]),
        (&json!("goal"), &json!(goal.0.to_string()), &json!(LATER))
    );
    assert_eq!(
        kept(&s, goal).await,
        (LATER.into(), vec![EARLIER.into()], before.2 + 1)
    );
}

#[tokio::test]
async fn a_new_title_with_a_secret_is_stored_and_returned_masked() {
    let (_db, s, core, _m, goal) = open("goal_title_secret").await;
    let key = "sk-aB3dE5gH7jK9mN1pQaB3dE5gH7jK9m";
    let typed = format!("Pay the vendor with {key}");
    let masked = lina_core::permissions::redact::stored(&typed);
    assert!(masked.starts_with("Pay the vendor with ") && !masked.contains(key));
    let path = format!("/goals/items/{}/title", goal.0);
    let (status, resp) = post_json(&core, &path, Some(&json!({"title": typed})), true).await;
    assert_eq!(status, 200, "{resp}");
    assert_eq!(resp["title"], masked.as_str());
    let (title, history, _) = kept(&s, goal).await;
    assert_eq!((title, history), (masked, vec![EARLIER.into()]));
}

#[tokio::test]
async fn a_title_with_no_known_client_is_refused_and_nothing_is_written() {
    let (_db, s, core, _m, goal) = open("goal_title_client").await;
    let before = kept(&s, goal).await;
    let path = format!("{}/goals/items/{}/title", api(&core), goal.0);
    let bare = reqwest::Client::builder().no_proxy().build().unwrap();
    for client in [None, Some("toaster")] {
        let mut q = bare
            .post(&path)
            .header("x-lina-token", TOKEN)
            .header("x-forwarded-for", OWNER_ADDRESS)
            .json(&json!({"title": LATER}));
        if let Some(client) = client {
            q = q.header("x-lina-client", client);
        }
        let r = q.send().await.unwrap();
        assert_eq!(r.status().as_u16(), 400, "{client:?}");
        let body: Value = r.json().await.unwrap();
        assert_eq!(body["error"]["code"], "unknown_client", "{client:?} {body}");
    }
    assert_eq!(kept(&s, goal).await, before);
}

#[tokio::test]
async fn an_empty_title_is_refused_and_nothing_is_written() {
    let (_db, s, core, _m, goal) = open("goal_title_empty").await;
    let before = kept(&s, goal).await;
    let path = format!("/goals/items/{}/title", goal.0);
    for body in [json!({"title": ""}), json!({"title": "   "}), json!({})] {
        post_err(&core, &path, body, 400, "empty_title").await;
    }
    assert_eq!(kept(&s, goal).await, before);
}

#[tokio::test]
async fn an_unknown_goal_is_refused_and_nothing_is_written() {
    let (_db, s, core, _m, goal) = open("goal_title_unknown").await;
    let before = kept(&s, goal).await;
    let nt = NewTodo {
        why: "",
        opened_by: OpenedBy::Person,
        ..new_todo(None, "Buy stamps")
    };
    let todo = open_todo(&s, "alpha", nt).await;
    let title = json!({"title": "A title"});
    let missing = "00000000-0000-4000-8000-000000000000";
    for p in [
        format!("/goals/items/{missing}/title"),
        format!("/goals/items/{}/title", todo.0),
        "/goals/items/not-a-uuid/title".into(),
    ] {
        post_err(&core, &p, title.clone(), 404, "unknown_item").await;
    }
    assert_eq!(kept(&s, goal).await, before);
    let wsql = "SELECT what FROM goals.todos WHERE todo_id = $1";
    assert_eq!(q1::<String>(&s, wsql, &[&todo.0]).await, "Buy stamps");
}

#[tokio::test]
async fn a_new_title_renames_the_goal_and_keeps_the_earlier_one() {
    const REPLY: &str = "Five vendors are the goal.";
    let (db, s) = store("goal_rename").await;
    let open = gopen(
        EARLIER,
        "Vendors to choose from",
        "Five office chair vendors.",
    );
    let replies = vec![
        ("app", open),
        ("app", text("The goal is open.")),
        ("goal", call("goal_set", json!({"title": LATER}))),
        ("goal", text(REPLY)),
    ];
    let m = keyed(replies);
    let core = driver(&db, &m);
    talk(&core, "Find me five office chair vendors.").await;

    let goal: Uuid = q1(
        &s,
        "SELECT goal_id FROM goals.goals WHERE agent = 'alpha'",
        &[],
    )
    .await;
    until("the goal was not renamed", async || {
        item(&core, goal).await["title"] == LATER
            && item_talk(&core, goal)
                .await
                .iter()
                .any(|m| content(m) == REPLY)
    })
    .await;

    assert_eq!(item(&core, goal).await["title"], LATER);
    assert_eq!(
        q1::<String>(
            &s,
            "SELECT title FROM goals.goals WHERE goal_id = $1",
            &[&goal]
        )
        .await,
        LATER
    );
    assert_eq!(
        col1::<String>(
            &s,
            "SELECT title FROM goals.goal_titles WHERE goal_id = $1 ORDER BY n",
            &[&goal]
        )
        .await,
        [EARLIER]
    );
    let talked = item_talk(&core, goal).await;
    assert!(talked.iter().any(|m| content(m) == REPLY), "{talked:?}");
    assert!(
        talked.iter().all(|m| !content(m).contains("[LINA goal]")),
        "{talked:?}"
    );
}

#[tokio::test]
async fn a_goal_keeps_why_the_person_wants_it_apart_from_its_direction() {
    let replies = vec![
        ("app", gopen("Buy chairs", PURPOSE, DIRECTION)),
        ("app", text("The goal is open.")),
        ("goal", text("Nothing to plan yet.")),
    ];
    let (_db, s, m, core) = boot_talk("goal_purpose_kept", replies, "Buy a chair.", "app", 2).await;
    wait_asked(&m, "goal", 1).await;

    let offered = tool(&asked(&m, "app")[0], "goal_open");
    let req = offered["parameters"]["required"].as_array().unwrap();
    assert!(req.iter().any(|n| n == "purpose"));
    assert_eq!(
        offered["parameters"]["properties"]["purpose"]["description"],
        ASKED
    );
    assert!(offered["description"].as_str().unwrap().contains(SENTENCE));

    let id: Uuid = q1(
        &s,
        "SELECT goal_id FROM goals.goals WHERE title = 'Buy chairs'",
        &[],
    )
    .await;
    let it = item(&core, id).await;
    assert_eq!(
        (&it["goal"]["purpose"], &it["goal"]["direction"]),
        (&json!(PURPOSE), &json!(DIRECTION))
    );
}

#[tokio::test]
async fn goal_open_refuses_a_goal_with_no_purpose() {
    let omit = json!({"title": "Buy chairs", "direction": DIRECTION});
    let blank = json!({"title": "Buy chairs", "purpose": "   ", "direction": DIRECTION});
    let replies = vec![
        ("app", call_id("call_omit", "goal_open", omit)),
        ("app", call_id("call_blank", "goal_open", blank)),
        ("app", text("Nothing was opened.")),
    ];
    let (_db, s, m, core) =
        boot_talk("goal_purpose_refused", replies, "Buy a chair.", "app", 3).await;

    let app = asked(&m, "app");
    let omitted = tool_result_text(&app[1], "call_omit");
    let head = "Validation failed for tool \"goal_open\":\n  - purpose: is required\n";
    assert!(omitted.starts_with(head), "{omitted}");
    let blanks = tool_result(&app[2], "call_blank");
    assert_eq!(
        blanks["error"], "goal_open needs a purpose: why the person wants it",
        "{blanks}"
    );
    drop(core);
    assert_eq!(
        q1::<i64>(&s, "SELECT count(*) FROM goals.goals", &[]).await,
        0
    );
}

#[tokio::test]
async fn a_goal_its_session_ends_is_told_once_in_the_keepers_conversation() {
    let (db, s) = store("goal_end_told").await;
    reviewed_goal(&s, "Paint the shed").await;
    let m = keyed(vec![
        (
            "goal",
            call("goal_set", json!({"state": "done", "line": LINE})),
        ),
        ("goal", text(FINISH)),
        ("app", text(TOLD)),
    ]);
    let core = driver(&db, &m);
    wait_app_complete(&s).await;

    let requests = asked(&m, "app");
    assert_eq!(requests.len(), 1);
    let body = requests[0].body["messages"].to_string();
    assert_contains_all(&body, &[FINISH, &format!("Line: {LINE}")]);
    let hist = history(&core, "/agents/alpha/talk").await;
    let shown: Vec<String> = hist.iter().map(content).collect();
    assert_eq!(shown, [TOLD], "{hist:?}");

    drop(core);
    let core = driver(&db, &m);
    passes().await;
    assert_eq!(app_turns(&s).await, ["complete"]);
    drop(core);
}

#[tokio::test]
async fn a_goal_the_person_marks_done_is_not_told() {
    let (db, s) = store("goal_end_person").await;
    let (goal, _, _) = open_goal(&s, "alpha", "Paint the shed", "do it well", &[]).await;
    let m = keyed(vec![("goal", text("Waiting."))]);
    let core = owner_core(&db, &m, "goal-end-owner", true);
    wait_asked(&m, "goal", 1).await;
    let (status, _) = post_json(&core, &format!("/goals/items/{}/done", goal.0), None, true).await;
    assert_eq!(status, 200);
    passes().await;
    assert!(app_turns(&s).await.is_empty() && asked(&m, "app").is_empty());
}
