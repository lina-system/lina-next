//! Every embedding request the core sends leaves one row in `public.model_calls` (lina#596): the gateway's requests
//! are counted against the rows, for the startup check, an index batch, a search, a failed request, a batch too long
//! for the model, and a later pass that sends a failed batch again.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

use crate::magpie::Embed;

use super::*;

const MODEL: &str = "qwen3-embedding-8b";
const FACT: &str = "우리 고양이 이름은 나비야";
const QUERY: &str = "반려동물";
const PROBE: &str = "ping";
const USAGE: fn() -> Value = || json!({"prompt_tokens": 9, "total_tokens": 9});

struct Call {
    purpose: String,
    agent: Option<String>,
    turn: Option<uuid::Uuid>,
    texts: i32,
    usage: Option<Value>,
    failed: bool,
    model: String,
    ms: i32,
}

async fn ledger(db: &Database) -> Vec<Call> {
    let q = "SELECT purpose, agent_id, turn_id, texts, usage, failed, model, duration_ms FROM public.model_calls
        WHERE purpose IN ('index', 'search', 'probe') ORDER BY call_id";
    qrows(db, q, &[])
        .await
        .iter()
        .map(|r| Call {
            purpose: r.get(0),
            agent: r.get(1),
            turn: r.get(2),
            texts: r.get(3),
            usage: r.get(4),
            failed: r.get(5),
            model: r.get(6),
            ms: r.get(7),
        })
        .collect()
}

fn inputs(request: &Request) -> Vec<String> {
    request.body["input"]
        .as_array()
        .unwrap()
        .iter()
        .map(|t| t.as_str().unwrap().to_owned())
        .collect()
}

/// What each request was for, read from what it sent: the startup check sends `ping`, a search its query.
fn purpose_of(texts: &[String]) -> &'static str {
    match texts {
        [t] if t == PROBE => "probe",
        [t] if t == QUERY => "search",
        _ => "index",
    }
}

/// Waits until the rows and the gateway's requests agree in number and `done` holds, then checks that each request
/// has its own row: the same purpose and number of texts, request for row.
async fn one_row_each(
    db: &Database,
    m: &Magpie,
    done: impl Fn(&[Call]) -> bool,
) -> (Vec<Call>, Vec<Vec<String>>) {
    let (rows, sent) = until("a row for each embedding request", || async {
        let (rows, sent) = (ledger(db).await, m.embedding_requests());
        (rows.len() == sent.len() && done(&rows)).then_some((rows, sent))
    })
    .await;
    let sent: Vec<Vec<String>> = sent.iter().map(inputs).collect();
    let mut asked: Vec<(&str, i32)> = sent
        .iter()
        .map(|t| (purpose_of(t), t.len() as i32))
        .collect();
    let mut kept: Vec<(&str, i32)> = rows.iter().map(|r| (r.purpose.as_str(), r.texts)).collect();
    asked.sort();
    kept.sort();
    assert_eq!(kept, asked);
    for r in &rows {
        assert_eq!(r.model, MODEL);
    }
    (rows, sent)
}

fn vector(_: &str) -> Option<Vec<f32>> {
    let mut v = vec![0.0; 1024];
    v[0] = 1.0;
    Some(v)
}

async fn turn_of(db: &Database, said: &str) -> uuid::Uuid {
    q1(
        db,
        "SELECT turn_id FROM talk.messages WHERE role = 'user' AND strpos(content, $1) > 0",
        &[&said],
    )
    .await
}

#[tokio::test]
async fn an_index_batch_a_search_and_the_startup_check_each_leave_a_row_with_the_usage_the_gateway_sent()
 {
    let db = alpha_db("talk_embed_calls_each");
    let m = Magpie::start(rs! {
        says("네, 기억해 둘게요."),
        rcall!("call_search", search {"query": QUERY}),
        says("찾았어요."),
    });
    m.embeddings(vector);
    m.embedding_usage(USAGE());
    let core = Core::start(&db, &m);
    say(&core, FACT).await;
    say(&core, "질문").await;
    let (rows, _) = one_row_each(&db, &m, |rows| {
        rows.iter().any(|r| r.purpose == "search")
            && rows.iter().any(|r| r.purpose == "index" && r.texts >= 2)
    })
    .await;
    let asked = turn_of(&db, "질문").await;
    for r in &rows {
        assert!(
            r.usage == Some(USAGE()) && !r.failed,
            "{} {:?} {}",
            r.purpose,
            r.usage,
            r.failed
        );
        let (agent, turn) = match r.purpose.as_str() {
            "probe" => (None, None),
            "index" => (Some("alpha"), None),
            _ => (Some("alpha"), Some(asked)),
        };
        assert_eq!((r.agent.as_deref(), r.turn), (agent, turn));
    }
    assert_eq!(rows.iter().filter(|r| r.purpose == "probe").count(), 1);
}

#[tokio::test]
async fn a_search_the_tool_limit_ends_still_leaves_the_row_of_its_request() {
    let db = alpha_db("talk_embed_calls_tool_limit");
    let m = Magpie::start(rs! {
        rcall!("call_search", search {"query": QUERY}),
        says("찾지 못했어요."),
    });
    // The query's vector comes after the search's tool limit has ended the search.
    m.embeddings(|text| {
        if text == QUERY {
            std::thread::sleep(Duration::from_secs(3));
        }
        vector(text)
    });
    m.embedding_usage(USAGE());
    let core = Core::start_with_args(&db, &m, &["--tool-limit", "1"]);
    say(&core, "찾아줘").await;
    let asked = turn_of(&db, "찾아줘").await;
    let (rows, _) = one_row_each(&db, &m, |rows| rows.iter().any(|r| r.purpose == "search")).await;
    let search: Vec<&Call> = rows.iter().filter(|r| r.purpose == "search").collect();
    let [r] = &search[..] else {
        panic!("{} search rows", search.len())
    };
    assert!(
        r.turn == Some(asked) && !r.failed && r.usage == Some(USAGE()) && r.ms >= 3000,
        "{:?}",
        (r.turn, r.failed, &r.usage, r.ms)
    );
}

#[tokio::test]
async fn a_reply_without_usage_leaves_the_usage_out_and_is_not_a_failure() {
    let db = alpha_db("talk_embed_calls_unmeasured");
    let m = Magpie::start(rs! { says("네, 기억해 둘게요.") });
    m.embeddings(vector);
    let core = Core::start(&db, &m);
    say(&core, FACT).await;
    let (rows, _) = one_row_each(&db, &m, |rows| rows.iter().any(|r| r.purpose == "index")).await;
    for r in &rows {
        assert!(
            r.usage.is_none() && !r.failed,
            "{} {:?} {}",
            r.purpose,
            r.usage,
            r.failed
        );
    }
}

#[tokio::test]
async fn a_failed_request_a_batch_too_long_and_its_retry_each_leave_a_row() {
    let db = alpha_db("talk_embed_calls_failed");
    // Due before the core starts, so its first pass sends them in one batch, newest first: the long page makes the
    // batch too long and each page is sent alone; the page with the fact fails once and is sent again later.
    db_batch(
        &db,
        &format!(
            "INSERT INTO memory.pages (slug, page_id, path, type, title, compiled_truth, content_sha256, compiled_at) VALUES
                ('long', 11, 'concepts/long.md', 'concept', 'long', 'POISON 모델에 너무 긴 글.', 'a', now() - interval '1 minute'),
                ('plain', 12, 'concepts/plain.md', 'concept', 'plain', '평범한 글.', 'b', now() - interval '2 minutes'),
                ('fact', 13, 'concepts/fact.md', 'concept', 'fact', '{FACT}', 'c', now() - interval '3 minutes')"
        ),
    )
    .await;
    let m = Magpie::start(rs! { says("네.") });
    // The gateway answers a request with the first text it fails on, so each refusal is one failed request.
    let refused = Arc::new(AtomicUsize::new(0));
    let (counted, failed_once) = (Arc::clone(&refused), AtomicBool::new(false));
    m.embeddings_each(move |text| {
        let refuse = if text.contains("POISON") {
            Some(Embed::TooLong)
        } else if text.contains(FACT) && !failed_once.swap(true, Ordering::SeqCst) {
            Some(Embed::Fail)
        } else {
            None
        };
        match refuse {
            Some(answer) => {
                counted.fetch_add(1, Ordering::SeqCst);
                answer
            }
            None => Embed::Vector(vector(text).unwrap()),
        }
    });
    m.embedding_usage(USAGE());
    let core = Core::start(&db, &m);
    // The fact's failure leaves the first pass's pages for a later one, which a turn starts.
    until("the fact's request failed", || async {
        m.embedding_requests()
            .iter()
            .any(|r| inputs(r).iter().any(|t| t.contains(FACT)))
            .then_some(())
    })
    .await;
    say(&core, "안녕").await;
    let pages = "SELECT count(*) FROM memory.embeddings WHERE kind = 'page'";
    let passed = "SELECT count(*) FROM memory.refine_passed WHERE refiner = 'embed'";
    until("two pages embedded and the long one passed", || async {
        (q1::<i64>(&db, pages, &[]).await == 2 && q1::<i64>(&db, passed, &[]).await == 1)
            .then_some(())
    })
    .await;
    let (rows, sent) = one_row_each(&db, &m, |_| true).await;
    assert_eq!(
        rows.iter().filter(|r| r.failed).count(),
        refused.load(Ordering::SeqCst),
        "a failed row for each request the gateway refused"
    );
    let long = |t: &Vec<String>| t.iter().any(|t| t.contains("POISON"));
    assert!(
        sent.iter().any(|t| long(t) && t.len() > 1) && sent.iter().any(|t| long(t) && t.len() == 1),
        "the batch too long, then the long page alone: {sent:?}"
    );
    let fact_sent = sent
        .iter()
        .filter(|t| t.iter().any(|t| t.contains(FACT)))
        .count();
    assert!(
        fact_sent >= 2,
        "the failed batch is sent again on a later pass: {fact_sent}"
    );
    for r in &rows {
        assert_eq!(
            (r.purpose.as_str(), r.usage.clone()),
            (r.purpose.as_str(), (!r.failed).then(USAGE))
        );
    }
}

#[tokio::test]
async fn a_startup_check_that_fails_leaves_a_failed_row_and_the_core_still_starts() {
    // The gateway knows no such model: the check fails, embedding stops, and turns go on without it.
    {
        let db = alpha_db("talk_embed_calls_probe_unknown");
        let m = Magpie::start(rs! { says("네.") });
        let core = Core::start(&db, &m);
        say(&core, "안녕").await;
        let (rows, _) = one_row_each(&db, &m, |rows| !rows.is_empty()).await;
        let [r] = &rows[..] else {
            panic!("{} rows", rows.len())
        };
        assert!(
            r.purpose == "probe"
                && r.failed
                && r.usage.is_none()
                && r.agent.is_none()
                && r.turn.is_none()
                && r.texts == 1,
            "{:?}",
            (&r.purpose, r.failed)
        );
    }
    // The check gets no answer within its 5 s.
    {
        let db = alpha_db("talk_embed_calls_probe_slow");
        let m = Magpie::start(Vec::new());
        m.embeddings(|text| {
            if text == PROBE {
                std::thread::sleep(Duration::from_secs(7));
            }
            vector(text)
        });
        let _core = Core::start(&db, &m);
        let rows = until("the check's row", || async {
            let rows = ledger(&db).await;
            (!rows.is_empty()).then_some(rows)
        })
        .await;
        assert!(
            rows[0].purpose == "probe" && rows[0].failed && rows[0].ms >= 5000,
            "{:?}",
            (&rows[0].purpose, rows[0].failed, rows[0].ms)
        );
    }
    // Nothing listens at the gateway's address.
    {
        let db = alpha_db("talk_embed_calls_probe_unreachable");
        let port = std::net::TcpListener::bind(("127.0.0.1", 0))
            .unwrap()
            .local_addr()
            .unwrap()
            .port();
        let base = format!("http://127.0.0.1:{port}/v1");
        let _core = Core::start_with(
            &db,
            &Magpie::start(Vec::new()),
            &[("MAGPIE_BASE_URL", &base)],
        );
        let rows = ledger(&db).await;
        let [r] = &rows[..] else {
            panic!("{} rows", rows.len())
        };
        assert!(
            r.purpose == "probe" && r.failed && r.usage.is_none(),
            "{:?}",
            (&r.purpose, r.failed)
        );
    }
    // A gateway address the core refuses stops it before any request is sent, and no row is written.
    {
        let db = alpha_db("talk_embed_calls_probe_invalid");
        let m = Magpie::start(Vec::new());
        let out = crate::server::command(&db, &m)
            .env("MAGPIE_BASE_URL", "ftp://127.0.0.1:9/v1")
            .output()
            .unwrap();
        assert!(
            !out.status.success()
                && String::from_utf8_lossy(&out.stderr).contains("invalid model endpoint"),
            "{out:?}"
        );
        assert_eq!(
            (ledger(&db).await.len(), m.embedding_requests().len()),
            (0, 0)
        );
    }
}
