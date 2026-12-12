use crate::{cli_ok, lina_cli, migrate, tmp_dir};
use tokio_postgres::error::SqlState;

#[tokio::test]
async fn upgrading_preserves_sources_without_inventing_dates() {
    let (store, c) = migrate::store_below("0230").await;
    batch! { c, "INSERT INTO world.agents (agent_id, model) VALUES ('alpha', 'test-model');
        WITH conv AS (INSERT INTO talk.conversations (conversation_id, agent_id, kind, system_prompt)
            VALUES (gen_random_uuid(), 'alpha', 'app', '') RETURNING conversation_id),
        turn AS (INSERT INTO talk.turns (turn_id, agent_id, conversation_id, state, model, reasoning_effort)
            SELECT gen_random_uuid(), 'alpha', conversation_id, 'complete', 'm', 'medium' FROM conv RETURNING turn_id),
        msg AS (INSERT INTO talk.messages (uid, source, agent_id, role, content, content_sha256, turn_id)
            SELECT 'agent:alpha:tool', 'agent', 'alpha', 'tool', 'result', 'x', turn_id FROM turn RETURNING message_id, turn_id)
        INSERT INTO memory.sources (agent_id, turn_id, message_id, kind, origin, sha256, bytes, body, read_at)
            SELECT 'alpha', turn_id, message_id, 'file', 'old.txt', encode(sha256('old'), 'hex'), 3, 'old', '2023-01-01 00:00:00+00' FROM msg" };
    let dir = tmp_dir("source_dates");
    let before = dir.join("before.json");
    let after = dir.join("after.json");
    let dsn = store.owner_dsn("lina");
    let owner = [("LINA_STORE_OWNER_DSN", dsn.as_str())];
    cli_ok(&lina_cli(
        &owner,
        &["data", "report", before.to_str().unwrap()],
    ));
    store.migrate("lina");
    cli_ok(&lina_cli(
        &owner,
        &[
            "data",
            "report",
            after.to_str().unwrap(),
            "--before",
            before.to_str().unwrap(),
        ],
    ));
    let unknown: bool = q1! { c, "SELECT published_on IS NULL AND period_start IS NULL AND period_end IS NULL
    AND read_at = '2023-01-01 00:00:00+00' FROM memory.sources" };
    assert!(unknown);
    for invalid in [
        "period_start = '2020-01-01'",
        "period_end = '2020-01-01'",
        "period_start = '2020-02-01', period_end = '2020-01-01'",
    ] {
        let err = c
            .execute(&format!("UPDATE memory.sources SET {invalid}"), &[])
            .await
            .unwrap_err();
        assert_eq!(err.code(), Some(&SqlState::CHECK_VIOLATION));
    }
}
