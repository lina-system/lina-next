use super::*;
use crate::{AgentId, Store};
use lina_core::store::StoreError;
use tokio_postgres::error::SqlState;

async fn evidence(
    store: &Store,
    agent: &str,
    span: i64,
) -> Result<(Vec<Value>, Option<Value>), StoreError> {
    store.scoped(&AgentId::new(agent), async |tx| {
        let dates = tx.query("SELECT jsonb_build_array(origin, published_on, period_start, period_end, read_at IS NOT NULL)
            FROM memory.sources ORDER BY origin", &[]).await?;
        let passage = tx.query_opt("SELECT jsonb_build_array(r.text, published_on, period_start, period_end, read_at IS NOT NULL)
            FROM memory.spans p JOIN memory.sources USING (source_id)
            CROSS JOIN LATERAL memory.read_span(p.span_id) r
            WHERE p.span_id = $1 AND r.state = 'ok'", &[&span]).await?;
        Ok((dates.iter().map(|r| r.get(0)).collect(), passage.map(|r| r.get(0))))
    }).await
}

#[tokio::test]
async fn a_repeated_read_keeps_one_set_of_document_dates_for_its_agent() {
    let c = TurnCtx::new("source_dates").await;
    let filing = "Filing date: 2024-02-29\n| Period | 2021-01-01 | 2021-12-31 |";
    let mut frames = vec![line_frame(json!({"type":"message", "id":"t1", "message":{
        "role":"assistant", "timestamp":1, "content":[
            {"type":"toolCall", "id":"f", "name":"read", "arguments":{"path":"report.md"}}
        ]
    }}))];
    for (source, text) in [
        ("report.md", filing),
        ("report.md", filing),
        ("plain.txt", "No dates in this document."),
        (
            "notes.md",
            "Updated: 2024-02-29\nPeriod: 2021-12-31 to 2021-01-01",
        ),
        (
            "article.html",
            r#"<meta property="article:published_time" content="2022-04-01T00:10:00+09:00">"#,
        ),
        (
            "table.md",
            "Published: 2023-02-29\nPeriod: 2020-01-01 to 2020-06-30",
        ),
    ] {
        frames.push(json!({"type":"read", "tool":"read", "call":"f", "kind":"file", "source":source, "text":text}));
    }
    frames.push(json!({"type":"line", "line":result_line("r1", "f", "read", false)}));
    frames.push(answer_frame("t2", Some(2), "Read."));
    c.post(&sending(&frames)).await;
    c.settled(1).await;

    let store = Store::connect(&c.database.app_dsn(), 1).await.unwrap();
    let span: i64 = store
        .scoped(&AgentId::new("alpha"), async |tx| {
            Ok(tx.query_one("SELECT memory.add_span(source_id, 0, 6) FROM memory.sources WHERE origin = 'report.md'", &[]).await?.get(0))
        })
        .await
        .unwrap();
    let (dates, passage) = evidence(&store, "alpha", span).await.unwrap();
    assert_eq!(
        passage,
        Some(json!([
            "Filing",
            "2024-02-29",
            "2021-01-01",
            "2021-12-31",
            true
        ]))
    );
    assert_eq!(
        dates,
        [
            json!(["article.html", "2022-04-01", null, null, true]),
            json!(["notes.md", null, null, null, true]),
            json!(["plain.txt", null, null, null, true]),
            json!(["report.md", "2024-02-29", "2021-01-01", "2021-12-31", true]),
            json!(["table.md", null, "2020-01-01", "2020-06-30", true]),
        ]
    );
    assert_eq!(
        evidence(&store, "beta", span).await.unwrap(),
        (vec![], None)
    );
    c.owner.batch_execute("CREATE POLICY withdrawn ON memory.sources AS RESTRICTIVE FOR SELECT TO lina_app USING (false)").await.unwrap();
    assert_eq!(
        evidence(&store, "alpha", span).await.unwrap(),
        (vec![], None)
    );
    c.owner
        .batch_execute("REVOKE SELECT ON memory.sources FROM lina_app")
        .await
        .unwrap();
    assert!(
        matches!(evidence(&store, "alpha", span).await, Err(StoreError::Postgres(e)) if e.code() == Some(&SqlState::INSUFFICIENT_PRIVILEGE))
    );
}
