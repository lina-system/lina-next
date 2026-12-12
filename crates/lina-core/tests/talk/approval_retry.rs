use super::*;

const WHY: &str = "world/other-writable permissions";

fn asking() -> Value {
    json!({"command": r#"chmod 777 no-such-file; echo run >> "$TMPDIR/log""#})
}
fn ran(core: &Core) -> usize {
    in_scratch(&core.home, "log")
        .filter(|p| p.exists())
        .map_or(0, |p| runs(&p))
}

async fn second_card(core: &Core) {
    let cards = on_person(core).await;
    assert!(cards.len() == 1 && cards[0]["title"] == WHY, "{cards:?}");
}

async fn approved(name: &str, then: Vec<Reply>) -> (Database, Magpie, Core) {
    let mut r = rs! { call1("call_run", "bash", asking()), says("I asked."), says("Noted.") };
    r.extend(then);
    let (db, m, core) = start_alpha(name, r);
    say(&core, "Send the report.").await;
    let card = on_person(&core).await;
    assert!(card.len() == 1 && card[0]["title"] == WHY, "{card:?}");
    ans_ok(&core, vs(&card[0], "id"), json!({"option": "approve"})).await;
    settled(&db, &m, 3).await;
    assert_eq!(ran(&core), 0);
    (db, m, core)
}

#[tokio::test]
async fn an_approval_survives_a_restart_and_runs_the_same_command_once() {
    let then = rs! { call1("call_run", "bash", asking()), call1("call_second", "bash", asking()), says("Done.") };
    let (db, m, core) = approved("approval_retry_restart", then).await;
    let aged = "UPDATE permissions.call_grants SET granted_at = now() - interval '23 hours'";
    assert_eq!(db_exec(&db, aged, &[]).await, 1);
    let home = core.home.clone();
    drop(core);
    let core = core_at(&db, &m, &home);
    say_ok(&core, "Go on.").await;
    assert_eq!(ran(&core), 1);
    assert!(result(&m, "call_second").contains(CARD));
    second_card(&core).await;
    let card = "talk.tool_calls WHERE call_id = 'call_run' AND question IS NOT NULL";
    let retry = "talk.tool_calls WHERE tool_name = 'bash' AND question IS NULL AND state = 'done'";
    assert_eq!(db_cnt(&db, card).await, 1);
    assert_eq!(db_cnt(&db, retry).await, 1);
}

#[tokio::test]
async fn an_approval_given_24_hours_ago_asks_again_and_runs_nothing() {
    let then = rs! { call1("call_late", "bash", asking()), says("I asked again.") };
    let (db, m, core) = approved("approval_retry_expired", then).await;
    let aged = "UPDATE permissions.call_grants SET granted_at = now() - interval '24 hours'";
    assert!(db_exec(&db, aged, &[]).await == 1);
    say_ok(&core, "Go on.").await;
    assert!(result(&m, "call_late").contains(CARD) && ran(&core) == 0);
    second_card(&core).await;
}

#[tokio::test]
async fn a_yes_to_a_named_act_still_works_once_after_a_day() {
    let question = json!({
        "question": "May I run this command?", "act": asking(),
        "choices": ["Yes", "No"], "yes": "Yes", "recommend": "No"
    });
    let replies = rs! {
        call1("ask", "clarify", question), says("I asked."), says("Noted."),
        call1("first", "bash", asking()), call1("again", "bash", asking()), says("Done.")
    };
    let (db, m, core) = start_alpha("approval_retry_act", replies);
    say(&core, "Check the command.").await;
    let cards = on_person(&core).await;
    ans_ok(&core, vs(&cards[0], "id"), json!({"option": "Yes"})).await;
    settled(&db, &m, 3).await;
    let aged = "UPDATE permissions.call_grants SET granted_at = now() - interval '25 hours'";
    assert_eq!(db_exec(&db, aged, &[]).await, 1);
    say_ok(&core, "Go on.").await;
    assert!(!result(&m, "first").contains(CARD));
    assert!(result(&m, "again").contains(CARD));
    assert_eq!(ran(&core), 1);
    second_card(&core).await;
}
