use crate::common::*;
use lina_core::goals::EndedBy;

async fn states_after_next_pass(s: &Store, conv: Uuid) -> Vec<String> {
    let (_, _, later_task) = one_task(s).await;
    wait_runs(s, later_task, 1).await;
    let sql = "SELECT state FROM talk.turns WHERE conversation_id = $1 ORDER BY seq";
    scol1(s, "alpha", sql, &[&conv]).await
}

#[tokio::test]
async fn an_interrupted_answer_wakes_a_stopped_goal_until_it_completes() {
    let (db, s) = store("goal_answer_interrupted").await;
    let (goal, conv, _) = one_task(&s).await;
    shared(&s, async |tx| goals::goal_stop(tx, goal, "paused").await).await;
    let todo = open_todo(&s, "alpha", new_todo(Some(goal), "Which city?")).await;
    let m = keyed(vec![
        ("app", text("Paused.")),
        ("goal", Reply::Hold(vec!["Reading".into()])),
        ("goal", text("Lisbon it is.")),
    ]);
    let core = driver(&db, &m);
    wait_app_complete(&s).await;
    answer_item(&core, todo.0, "Lisbon").await;
    wait_asked(&m, "goal", 1).await;
    let stop = http().post(format!("{}/alpha/talk/stop", core.agents));
    let response = stop.header("x-lina-token", TOKEN).send().await.unwrap();
    assert_eq!(response.status(), reqwest::StatusCode::NO_CONTENT);
    wait_asked(&m, "goal", 2).await;
    wait_settled(&s, conv).await;
    assert!(wake_msg(&m, 1).contains("Which city? -> Lisbon (person)"));
    assert_eq!(
        states_after_next_pass(&s, conv).await,
        ["interrupted", "complete"]
    );
    assert_eq!(stand(&s, goal).await.reading, Reading::Stopped);
}

#[tokio::test]
async fn three_failed_answer_turns_leave_an_open_goal_stuck_and_a_stopped_goal_stopped() {
    for (name, reading) in [
        ("answer_open", Reading::Stuck),
        ("answer_stopped", Reading::Stopped),
    ] {
        let (db, s) = store(name).await;
        let (goal, conv, task) = one_task(&s).await;
        let todo = open_todo(&s, "alpha", new_todo(Some(goal), "Which city?")).await;
        if reading == Reading::Stopped {
            shared(&s, async |tx| goals::goal_stop(tx, goal, "paused").await).await;
        }
        let mut replies = vec![("app", text("Paused."))];
        replies.extend((0..9).map(|_| ("goal", failed())));
        let m = keyed(replies);
        let _core = driver(&db, &m);
        if reading == Reading::Stuck {
            wait_runs(&s, task, 1).await;
        }
        shared(&s, async |tx| {
            assert!(goals::todo_close(tx, todo, Some("Lisbon"), EndedBy::Person, None).await?);
            let leave_verdict_due = "UPDATE goals.runs SET state = 'unverified'
                WHERE task_id = $1 AND state = 'queued'";
            tx.execute(leave_verdict_due, &[&task.0]).await?;
            Ok(())
        })
        .await;
        let failed_turns =
            "SELECT count(*) FROM talk.turns WHERE conversation_id = $1 AND state = 'failed'";
        until("the answer did not get three attempts", async || {
            sq1::<i64>(&s, "alpha", failed_turns, &[&conv]).await >= 3
        })
        .await;
        assert_eq!(
            states_after_next_pass(&s, conv).await,
            ["failed", "failed", "failed"]
        );
        assert_eq!(stand(&s, goal).await.reading, reading);
        let wakes: i32 = q1(
            &s,
            "SELECT wakes FROM goals.goals WHERE goal_id = $1",
            &[&goal.0],
        )
        .await;
        assert_eq!(wakes, 0);
    }
}
