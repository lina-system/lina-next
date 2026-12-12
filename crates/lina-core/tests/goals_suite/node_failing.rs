use std::time::Duration;

use lina_core::nodes::{self, Ask, Asked, FailingTool, Failure, FailureKind, Os};
use lina_core::store::AgentId;
use serde_json::{Value, json};

use crate::{facts, set_agents, store, support};

#[tokio::test]
async fn a_failing_tool_keeps_its_since_leaves_when_no_longer_named_and_opens_no_todo() {
    let db = support::database("machine_failing");
    set_agents(&db, &["alpha"]);
    let s = store(&db, 1).await;
    let m = sh! { &s, |tx| Ok(nodes::machine_invite(tx, "box", &AgentId::new("alpha"), "code", Duration::from_secs(60)).await?.unwrap()) };
    let f = facts(Os::Linux, Vec::new(), 0, 1, 1);
    let poll = async |failing: &[FailingTool]| -> Value {
        sh! { &s, |tx| {
            nodes::machine_seen(tx, m, &[], &f).await?;
            nodes::machine_tools(tx, m, failing).await?;
            Ok(serde_json::to_value(&nodes::machines(tx).await?[0]).unwrap()["tools"].clone())
        } }
    };
    let claude = |kind, exit_code| FailingTool {
        tool: "claude".into(),
        failure: Failure {
            kind,
            exit_code,
            tail: "not signed in".into(),
        },
    };
    let first = poll(&[claude(FailureKind::NoToken, Some(1))]).await;
    eq! { first[0]["state"], "failing" };
    let since = first[0]["failure"]["since"].as_i64().unwrap();
    tokio::time::sleep(Duration::from_millis(1100)).await;
    let second = poll(&[claude(FailureKind::Version, None)]).await;
    eq! { second[0]["failure"], json!({"kind": "version", "exitCode": null, "tail": "not signed in", "since": since}) };
    eq! { sh! { &s, |tx| nodes::machine_ask(tx, "box", Ask::SignIn { tool: "claude" }).await }, Asked::Started };
    let n: i64 = q1! { &s, "SELECT count(*) FROM goals.todos" };
    eq! { (poll(&[]).await, n), (json!([]), 0) };
}

#[test]
fn an_older_runners_report_and_a_word_the_core_does_not_know_read_as_unknown() {
    for sent in [
        json!({"tool": "claude", "why": "it failed", "recommend": "sign in"}),
        json!({"tool": "claude", "kind": "melted"}),
    ] {
        let read: FailingTool = serde_json::from_value(sent).unwrap();
        eq! { (read.failure.clone(), read.failure.kind), (Failure::default(), FailureKind::Unknown) };
    }
}
