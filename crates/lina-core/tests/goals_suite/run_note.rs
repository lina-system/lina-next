use std::time::Duration;

use lina_core::goals::{self, Noted, RunId};
use lina_core::nodes;
use lina_core::store::{AgentId, Store};
use uuid::Uuid;

use crate::support::Database;
use crate::{new_task, open_goal, plan, queue, set_agents, store, support};

const LEASE: Duration = Duration::from_secs(60);

async fn running(db_name: &str, tool: &str) -> (Database, Store, RunId) {
    let db = support::database(db_name);
    set_agents(&db, &["alpha"]);
    let s = store(&db, 2).await;
    let goal = open_goal(&s, "alpha", "ship", None).await;
    let task = plan(&s, goal, &[new_task("ship", &[])]).await[0];
    let run = queue(&s, task, None).await.unwrap();
    let claimed = sc! { &s, "alpha", |tx| {
        nodes::machine_invite(tx, "box", &AgentId::new("alpha"), "box", LEASE).await?;
        let m = nodes::machine_join(tx, "box", "synthetic-token-box").await?.unwrap();
        Ok(goals::run_claim(tx, m, &[tool.to_owned()], &[], LEASE).await?.unwrap())
    } };
    eq! { claimed.run, run };
    (db, s, run)
}

async fn notes(s: &Store) -> Vec<(Uuid, String)> {
    sc! { s, "alpha", |tx| Ok(tx.query("SELECT run_id, words FROM goals.run_notes", &[]).await?.iter().map(|r| (r.get(0), r.get(1))).collect()) }
}

#[tokio::test]
async fn a_running_run_of_a_tool_that_takes_no_message_gets_no_note() {
    let (_db, s, run) = running("run_note_none", "codex").await;
    eq! { sc! { &s, "alpha", |tx| goals::run_note(tx, run, "Use the new list.").await }, Noted::NoNotes("codex".into()) };
    eq! { notes(&s).await, [] };
}

#[tokio::test]
async fn a_note_is_stored_once_pointing_at_its_run_and_writes_no_message() {
    let (_db, s, run) = running("run_note_once", "claude").await;
    let before: i64 = q1! { &s, "SELECT count(*) FROM talk.messages" };
    eq! { sc! { &s, "alpha", |tx| goals::run_note(tx, run, "Use the new list.").await }, Noted::Left };
    eq! { (notes(&s).await, q1! { &s, "SELECT count(*) FROM talk.messages" }), (vec![(run.0, "Use the new list.".into())], before) };
}
