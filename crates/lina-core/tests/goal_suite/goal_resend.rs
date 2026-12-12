// A goal's turn that ended before it finished, and the words that come after it (lina#827). What a turn saved names
// that turn; a retry the client links to the first message with `retry_of`, or the core's own wake of words told to
// the goal, keeps what an earlier attempt at the same instruction saved, even when the model asks for it again. A
// message with no link is a new instruction, whatever its words.
//
// The scripted session here always asks for the change again: it is the model that ignores what it is told.

use crate::common::*;

const FIRST: &str = "Collect five chair vendors.";
const SAID: &str = "Only vendors that ship to Berlin, please.";
const AGAIN: &str = "Again: Berlin vendors only.";
const THIRD: &str = "Third try: Berlin vendors only.";
const REVISED: &str = "Collect five chair vendors that ship to Berlin.";
const BERLIN_TASK: &str = "Collect Berlin vendors";
const ANSWER: &str = "The next run looks only at Berlin.";
const LINKED: &str = "Earlier attempts at the instruction this turn reads";
const ENDED: &str = "Your turns that ended before they finished";
const NOTHING: &str = "none of its calls changed anything";

fn task(title: &str, brief: &str) -> Value {
    json!({"title": title, "purpose": "Collect the vendors the person asked for", "done_when": "RESULT.md names notes.md", "kind": "other", "brief": brief})
}
fn narrowed() -> Value {
    json!({"drop": [{"task": 1, "why": "The person narrowed it to Berlin."}], "add": [task(BERLIN_TASK, REVISED)]})
}
/// Keyed by the message that opened the turn, which every request of the turn ends its user messages with, so a tool's
/// result never moves a request to other replies: the person's words for a turn they opened (`[LINA app]`), else the
/// core's digest for a wake, where the task the change adds marks a wake after it.
fn key(req: &Request) -> &'static str {
    let opened = messages(req)
        .into_iter()
        .rev()
        .find(|m| m["role"] == "user")
        .map(|m| content(&m))
        .unwrap_or_default();
    let person = opened.contains("[LINA app]");
    match session(req) {
        "goal" if person && (opened.contains(THIRD) || opened.contains(AGAIN)) => "retry",
        "goal" if person && opened.contains(SAID) => "said",
        "goal" if !person && opened.contains(BERLIN_TASK) => "rewake",
        "goal" if !person && opened.contains(SAID) => "said",
        other => other,
    }
}
fn asks(m: &Magpie, of: &str) -> Vec<Request> {
    m.requests().into_iter().filter(|r| key(r) == of).collect()
}

struct Planned {
    _db: Database,
    s: Store,
    goal: GoalId,
    conv: Uuid,
    core: Core,
    r: Runner,
    m: Magpie,
}
/// A goal whose session planned task 1 with FIRST and said so; `later` are the replies after that.
async fn planned(name: &str, later: impl FnOnce(GoalId) -> Vec<(&'static str, Reply)>) -> Planned {
    let (db, s) = store(name).await;
    let (_, tok) = invite_join(&s, "box").await;
    let (goal, conv, _) = open_goal(&s, "alpha", "Find chair vendors", "do it well", &[]).await;
    let mut replies = vec![
        (
            "goal",
            call("plan", json!({"add": [task("Collect vendors", FIRST)]})),
        ),
        ("goal", text("The plan is set.")),
    ];
    replies.extend(later(goal));
    let m = Magpie::keyed(key, replies);
    let core = driver(&db, &m);
    let r = Runner::new(&core, &tok);
    wait_asked(&m, "goal", 2).await;
    wait_settled(&s, conv).await;
    Planned {
        _db: db,
        s,
        goal,
        conv,
        core,
        r,
        m,
    }
}
/// A message to the goal, with the client's id and the id of the message it tries again: the status and the stream.
async fn post(
    p: &Planned,
    path: &str,
    msg: &str,
    id: Uuid,
    retry_of: Option<Uuid>,
) -> (u16, String) {
    let mut body = json!({"parts": [{"type": "text", "text": msg}], "id": id});
    if let Some(earlier) = retry_of {
        body["retry_of"] = json!(earlier);
    }
    let q = http()
        .post(format!("{}{path}", api(&p.core)))
        .header("x-lina-token", TOKEN)
        .json(&body);
    let r = q.send().await.unwrap();
    (r.status().as_u16(), r.text().await.unwrap())
}
async fn send(p: &Planned, msg: &str, id: Uuid, retry_of: Option<Uuid>) -> String {
    let (status, body) = post(
        p,
        &format!("/goals/items/{}/talk", p.goal.0),
        msg,
        id,
        retry_of,
    )
    .await;
    assert_eq!(status, 200, "{body}");
    wait_settled(&p.s, p.conv).await;
    body
}
fn failed(stream: &str) -> bool {
    stream.contains("event: error") && !stream.contains("event: run.completed")
}
async fn states(p: &Planned) -> Vec<(i32, String)> {
    let sql = "SELECT n, state FROM goals.tasks WHERE goal_id = $1 ORDER BY n";
    let rows = shared(&p.s, async |tx| Ok(tx.query(sql, &[&p.goal.0]).await?)).await;
    rows.iter().map(|r| (r.get(0), r.get(1))).collect()
}
fn at(pairs: &[(i32, &str)]) -> Vec<(i32, String)> {
    pairs.iter().map(|&(n, st)| (n, st.to_owned())).collect()
}
async fn message_of(p: &Planned, words: &str) -> i64 {
    let sql = "SELECT message_id FROM talk.messages WHERE role = 'user' AND speaker = 'owner' AND content LIKE '%' || $1 ORDER BY message_id LIMIT 1";
    sq1(&p.s, "alpha", sql, &[&words]).await
}
/// The digest that opened the newest request of `of`.
fn digest_of(m: &Magpie, of: &str) -> String {
    let last = asks(m, of)
        .pop()
        .unwrap_or_else(|| panic!("no request of {of}"));
    messages(&last)
        .iter()
        .map(content)
        .collect::<Vec<_>>()
        .join("\n")
}
fn has_all(digest: &str, parts: &[&str]) {
    for part in parts {
        assert!(digest.contains(part), "{part} is not in:\n{digest}");
    }
}
async fn last_plan_result(p: &Planned) -> Value {
    let sql = "SELECT content FROM talk.messages WHERE role = 'tool' AND tool_name = 'plan' ORDER BY message_id DESC LIMIT 1";
    serde_json::from_str(&sq1::<String>(&p.s, "alpha", sql, &[]).await).unwrap()
}
/// What the history of the goal shows of the person's message `words`.
async fn outcome(p: &Planned, path: &str, words: &str) -> Value {
    let shown = history(&p.core, path).await;
    let line = shown
        .iter()
        .find(|e| e["text"] == words)
        .unwrap_or_else(|| panic!("{words} is not in {shown:?}"));
    line["outcome"].clone()
}
async fn one_run_with(p: &Planned, brief: &str) {
    let given = p.r.take().await;
    assert!(given.brief.contains(brief), "{}", given.brief);
    assert!(p.r.poll().await.is_none(), "one run is queued, not two");
}
fn the_plan_again() -> Vec<(&'static str, Reply)> {
    vec![("retry", call("plan", narrowed())), ("retry", text(ANSWER))]
}

#[tokio::test]
async fn a_linked_retry_after_a_failure_past_the_plan_change_keeps_the_one_change_the_model_asks_for_again()
 {
    let later = |_| {
        let mut r = vec![("said", call("plan", narrowed()))];
        r.extend(the_plan_again());
        r
    };
    let p = planned("resend_linked", later).await;
    let first = Uuid::new_v4();
    assert!(failed(&send(&p, SAID, first, None).await));
    assert_eq!(states(&p).await, at(&[(1, "dropped"), (2, "planned")]));

    let again = send(&p, AGAIN, Uuid::new_v4(), Some(first)).await;
    assert!(again.contains("event: run.completed"), "{again}");
    let said = message_of(&p, SAID).await;
    has_all(
        &digest_of(&p.m, "retry"),
        &[
            LINKED,
            &format!("message {said}"),
            "added task 2 (Collect Berlin vendors)",
            "dropped task 1",
        ],
    );
    assert_eq!(
        states(&p).await,
        at(&[(1, "dropped"), (2, "planned")]),
        "the change the model asked for again is kept once"
    );
    let result = last_plan_result(&p).await;
    assert_eq!(result["tasks"], json!([]), "{result}");
    assert_eq!(result["kept"]["tasks"][0]["n"], 2, "{result}");
    one_run_with(&p, REVISED).await;

    let path = format!("/goals/items/{}/talk", p.goal.0);
    let o = outcome(&p, &path, SAID).await;
    assert_eq!(
        o["attempts"],
        json!([{"state": "failed"}, {"state": "complete"}]),
        "{o}"
    );
    assert_eq!(
        o["saved"]["added"],
        json!([{"n": 2, "title": BERLIN_TASK}]),
        "{o}"
    );
    assert_eq!(o["saved"]["dropped"], json!([1]), "{o}");
    assert_eq!(
        (o["uncertain"].clone(), o["results"].clone()),
        (json!(false), json!([])),
        "saved is not done: {o}"
    );
}

#[tokio::test]
async fn a_linked_retry_keeps_the_task_when_the_model_asks_for_it_again_in_other_words_or_after_it_was_dropped()
 {
    let reworded =
        json!({"add": [task(BERLIN_TASK, "Collect five Berlin vendors, cheapest first.")]});
    let later = |_| {
        vec![
            ("said", call("plan", narrowed())),
            ("retry", call("plan", reworded)),
            ("retry", text(ANSWER)),
        ]
    };
    let p = planned("resend_reworded", later).await;
    let first = Uuid::new_v4();
    assert!(failed(&send(&p, SAID, first, None).await));
    let two = shared(&p.s, async |tx| {
        Ok(tx
            .query_one(
                "SELECT task_id FROM goals.tasks WHERE goal_id = $1 AND n = 2",
                &[&p.goal.0],
            )
            .await?
            .get::<_, Uuid>(0))
    })
    .await;
    shared(&p.s, async |tx| {
        goals::plan_change(tx, p.goal, &[], &[(TaskId(two), "not needed")]).await
    })
    .await;
    send(&p, AGAIN, Uuid::new_v4(), Some(first)).await;
    assert_eq!(
        states(&p).await,
        at(&[(1, "dropped"), (2, "dropped")]),
        "a dropped task is not made again"
    );
    assert_eq!(
        last_plan_result(&p).await["kept"]["tasks"][0],
        json!({"n": 2, "title": BERLIN_TASK, "state": "dropped"})
    );
    assert!(p.r.poll().await.is_none());
}

#[tokio::test]
async fn a_retry_of_a_retry_and_two_retries_sent_together_keep_one_change() {
    let later = |_| {
        let mut r = vec![("said", call("plan", narrowed()))];
        r.extend(the_plan_again());
        r.extend(the_plan_again());
        r.extend(the_plan_again());
        r
    };
    let p = planned("resend_chain", later).await;
    let first = Uuid::new_v4();
    assert!(failed(&send(&p, SAID, first, None).await));
    let second = Uuid::new_v4();
    send(&p, AGAIN, second, Some(first)).await;
    let both = (
        send(&p, THIRD, Uuid::new_v4(), Some(second)),
        send(&p, THIRD, Uuid::new_v4(), Some(first)),
    );
    let (a, b) = tokio::join!(both.0, both.1);
    assert!(
        a.contains("event: run.completed") && b.contains("event: run.completed"),
        "{a}\n{b}"
    );
    assert_eq!(
        asks(&p.m, "retry").len(),
        6,
        "three retries, each a plan call and a reply"
    );
    assert_eq!(states(&p).await, at(&[(1, "dropped"), (2, "planned")]));
    one_run_with(&p, REVISED).await;
}

#[tokio::test]
async fn a_linked_retry_after_a_failure_before_any_change_is_told_nothing_was_saved_and_makes_the_change()
 {
    let p = planned("resend_nothing", |_| the_plan_again()).await;
    let first = Uuid::new_v4();
    assert!(failed(&send(&p, SAID, first, None).await));
    assert_eq!(states(&p).await, at(&[(1, "planned")]));
    let path = format!("/goals/items/{}/talk", p.goal.0);
    let o = outcome(&p, &path, SAID).await;
    assert_eq!(o["saved"]["added"], json!([]), "{o}");

    let again = send(&p, SAID, first, None).await;
    assert!(
        again.contains("\"delivery\":\"duplicate\""),
        "the same id takes nothing new: {again}"
    );
    let o = outcome(&p, &path, SAID).await;
    assert_eq!(
        o["attempts"],
        json!([{"state": "failed"}]),
        "a duplicate is no success: {o}"
    );

    send(&p, AGAIN, Uuid::new_v4(), Some(first)).await;
    let said = message_of(&p, SAID).await;
    has_all(
        &digest_of(&p.m, "retry"),
        &[LINKED, &format!("message {said}"), NOTHING],
    );
    assert_eq!(states(&p).await, at(&[(1, "dropped"), (2, "planned")]));
    one_run_with(&p, REVISED).await;
}

// The limit: with no link the core does not take two messages for one instruction, whatever their words. The next
// turn is told what the failed one saved, and a model that asks for the change again makes it twice.
#[tokio::test]
async fn a_new_message_with_no_link_is_a_new_instruction_and_a_model_that_repeats_the_change_makes_it_twice()
 {
    let later = |_| {
        let mut r = vec![("said", call("plan", narrowed()))];
        r.extend(the_plan_again());
        r
    };
    let p = planned("resend_unlinked", later).await;
    assert!(failed(&send(&p, SAID, Uuid::new_v4(), None).await));
    send(&p, AGAIN, Uuid::new_v4(), None).await;
    let said = message_of(&p, SAID).await;
    let digest = digest_of(&p.m, "retry");
    has_all(
        &digest,
        &[
            ENDED,
            &format!("message {said}"),
            "added task 2 (Collect Berlin vendors)",
        ],
    );
    assert!(!digest.contains(LINKED), "{digest}");
    assert_eq!(
        states(&p).await,
        at(&[(1, "dropped"), (2, "planned"), (3, "planned")])
    );
}

#[tokio::test]
async fn a_repeat_after_a_turn_that_finished_is_a_new_instruction_with_no_note() {
    let later = |_| {
        let mut r = vec![("said", call("plan", narrowed())), ("said", text(ANSWER))];
        r.extend(the_plan_again());
        r
    };
    let p = planned("resend_intended", later).await;
    assert!(!failed(&send(&p, SAID, Uuid::new_v4(), None).await));
    send(&p, AGAIN, Uuid::new_v4(), None).await;
    let digest = digest_of(&p.m, "retry");
    assert!(
        !digest.contains(LINKED) && !digest.contains(ENDED),
        "{digest}"
    );
    assert_eq!(
        states(&p).await,
        at(&[(1, "dropped"), (2, "planned"), (3, "planned")])
    );
}

#[tokio::test]
async fn retry_of_names_only_a_message_of_the_person_in_the_same_conversation() {
    let later = |_| vec![("app", text("Noted."))];
    let p = planned("resend_refused", later).await;
    let chat_message = Uuid::new_v4();
    let (s, _) = post(
        &p,
        "/agents/alpha/talk",
        "Another word in the chat.",
        chat_message,
        None,
    )
    .await;
    assert_eq!(s, 200);
    let path = format!("/goals/items/{}/talk", p.goal.0);
    for earlier in [Uuid::new_v4(), chat_message] {
        let (status, body) = post(&p, &path, AGAIN, Uuid::new_v4(), Some(earlier)).await;
        assert_eq!(status, 409, "{body}");
        assert!(body.contains("retry_of_unknown"), "{body}");
    }
    assert!(asks(&p.m, "retry").is_empty());
}

// Words the chat passed on with goal_tell wake the goal again by themselves after its turn failed
// (crate::goals::session UNTOLD). That wake reads the same message, so it keeps what the failed turn saved.
#[tokio::test]
async fn words_passed_on_wake_the_goal_again_after_a_failed_turn_and_that_wake_keeps_the_one_change()
 {
    let later = |goal| {
        vec![
            ("app", goal_tell(goal)),
            ("app", text("I passed that on.")),
            ("said", call("plan", narrowed())),
            ("rewake", call("plan", narrowed())),
            ("rewake", text(ANSWER)),
        ]
    };
    let p = planned("resend_rewake", later).await;
    talk(&p.core, SAID).await;
    until("the goal did not wake again", async || {
        asks(&p.m, "rewake").len() >= 2
    })
    .await;
    wait_settled(&p.s, p.conv).await;
    let said = message_of(&p, SAID).await;
    has_all(
        &digest_of(&p.m, "rewake"),
        &[
            LINKED,
            &format!("message {said}"),
            "added task 2 (Collect Berlin vendors)",
        ],
    );
    assert_eq!(states(&p).await, at(&[(1, "dropped"), (2, "planned")]));
    one_run_with(&p, REVISED).await;
    let o = outcome(&p, "/agents/alpha/talk", SAID).await;
    assert_eq!(
        o["attempts"],
        json!([{"state": "failed"}, {"state": "complete"}]),
        "{o}"
    );
    assert_eq!(
        o["saved"]["added"],
        json!([{"n": 2, "title": BERLIN_TASK}]),
        "{o}"
    );
}

// A store upgraded to migration 0231 holds plan changes of turns from before it, which name no turn. Such a turn is not
// told as one that changed nothing: its plan call is a call whose changes are not known, so the retry reads that and
// the history says the outcome is uncertain.
#[tokio::test]
async fn a_turn_from_before_plan_changes_named_their_turn_is_not_told_as_a_turn_that_changed_nothing()
 {
    let later = |_| {
        let mut r = vec![("said", call("plan", narrowed()))];
        r.extend(the_plan_again());
        r
    };
    let p = planned("resend_unrecorded", later).await;
    let first = Uuid::new_v4();
    assert!(failed(&send(&p, SAID, first, None).await));
    exec(
        &p.s,
        "UPDATE goals.tasks SET added_turn = NULL, dropped_turn = NULL",
        &[],
    )
    .await;
    let unnamed = "UPDATE talk.turns SET changes_named = false";
    let marked = scoped(&p.s, "alpha", async |tx| {
        Ok(tx.execute(unnamed, &[]).await?)
    })
    .await;
    assert!(
        marked >= 2,
        "the turns so far are from before 0231: {marked}"
    );

    let path = format!("/goals/items/{}/talk", p.goal.0);
    let o = outcome(&p, &path, SAID).await;
    assert_eq!(o["attempts"], json!([{"state": "failed"}]), "{o}");
    assert_eq!(o["saved"]["added"], json!([]), "{o}");
    assert_eq!(
        o["uncertain"],
        json!(true),
        "a change that names no turn is not told as none: {o}"
    );

    send(&p, AGAIN, Uuid::new_v4(), Some(first)).await;
    let digest = digest_of(&p.m, "retry");
    has_all(
        &digest,
        &[
            LINKED,
            "no change of it is recorded",
            "not known whether plan ran or what it changed",
        ],
    );
    assert!(!digest.contains(NOTHING), "{digest}");
}

// A tool may change something outside and then fail, so a call that returned an error is not told as one that changed
// nothing: the retry is told it is not known what the call changed, and the history says the outcome is uncertain.
#[tokio::test]
async fn a_call_that_returned_an_error_is_not_told_as_a_call_that_changed_nothing() {
    let later = |_| {
        // The schema takes it, the tool refuses it (a to-do needs its reason): the call runs and returns an error.
        let mut r = vec![(
            "said",
            call("todo_open", json!({"what": "Which vendor list?"})),
        )];
        r.extend(the_plan_again());
        r
    };
    let p = planned("resend_errored", later).await;
    let first = Uuid::new_v4();
    assert!(failed(&send(&p, SAID, first, None).await));
    let path = format!("/goals/items/{}/talk", p.goal.0);
    let o = outcome(&p, &path, SAID).await;
    assert_eq!(o["attempts"], json!([{"state": "failed"}]), "{o}");
    assert_eq!(
        o["uncertain"],
        json!(true),
        "an error does not say nothing changed: {o}"
    );

    send(&p, AGAIN, Uuid::new_v4(), Some(first)).await;
    let digest = digest_of(&p.m, "retry");
    has_all(
        &digest,
        &[LINKED, "not known whether todo_open ran or what it changed"],
    );
    assert!(!digest.contains(NOTHING), "{digest}");
}
