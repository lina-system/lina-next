use std::hash::{DefaultHasher, Hash as _, Hasher as _};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

use crate::magpie::Embed;

use super::*;

const FACT: &str = "우리 고양이 이름은 나비야";
const MODEL: &str = "qwen3-embedding-8b";

fn concept(text: &str) -> Option<Vec<f32>> {
    let axis = if text.contains("고양이") || text.contains("반려동물") {
        0
    } else {
        let mut h = DefaultHasher::new();
        text.hash(&mut h);
        1 + (h.finish() % 500) as usize
    };
    let mut v = vec![0.0; 1536];
    v[axis] = 2.0;
    Some(v)
}

fn search(query: &str) -> Reply {
    rcall!("call_search", search {"query": query})
}

async fn embedded(db: &Database, messages: i64) {
    let q = "SELECT count(*) FROM talk.messages AS m JOIN memory.embeddings AS e ON e.kind = 'msg' AND e.item_id = m.message_id WHERE m.role IN ('user', 'assistant') AND e.agent_id = 'alpha' AND e.model = $1 AND e.dim = 1024";
    until("embedded messages", || async {
        (q1::<i64>(db, q, &[&MODEL]).await == messages).then_some(())
    })
    .await;
}

fn found(m: &Magpie, req: usize) -> Value {
    serde_json::from_str(&results(&m.requests()[req].body).pop().unwrap().1).unwrap()
}

async fn fact_uid(db: &Database) -> String {
    q1(
        db,
        "SELECT uid::text FROM talk.messages WHERE role = 'user' AND strpos(content, $1) > 0",
        &[&FACT],
    )
    .await
}

async fn page_vector(db: &Database, wanted: impl Fn(f32) -> bool) {
    let q = "SELECT (embedding::real[])[1] FROM memory.embeddings WHERE kind = 'page' AND item_id = 7 AND model = $1";
    until("page 7 vector", || async {
        let first: Option<f32> = owner(db)
            .await
            .query_opt(q, &[&MODEL])
            .await
            .unwrap()
            .map(|r| r.get(0));
        first.is_some_and(&wanted).then_some(())
    })
    .await;
}

fn counting(calls: &Arc<AtomicUsize>) -> impl Fn(&str) -> Embed + Send + 'static {
    let c = Arc::clone(calls);
    move |_| {
        c.fetch_add(1, Ordering::SeqCst);
        Embed::Unknown
    }
}

fn lines_about(core: &Core, needle: &str) -> Vec<String> {
    about(&core.stderr(), needle)
}

fn about(lines: &[String], needle: &str) -> Vec<String> {
    lines
        .iter()
        .filter(|l| l.contains(needle))
        .cloned()
        .collect()
}

async fn stays(calls: &AtomicUsize, at: usize) {
    let end = Instant::now() + Duration::from_secs(2);
    while Instant::now() < end {
        assert!(calls.load(Ordering::SeqCst) == at);
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

#[tokio::test]
async fn vectors_semantic_search_fallback_and_page_reembedding() {
    // 1. Semantic search finds fact; failing endpoint falls back to text with vector_leg error.
    for (db_name, query, ok) in [
        ("talk_vectors_meaning", "반려동물", true),
        ("talk_vectors_missing", "나비", false),
    ] {
        let db = alpha_db(db_name);
        let m = Magpie::start(rs! { says("네, 기억해 둘게요."), search(query), says("찾았어요.") });
        if ok {
            m.embeddings(concept);
        } else {
            m.embeddings(|_| None);
        }
        let core = Core::start(&db, &m);
        say(&core, FACT).await;
        if ok {
            embedded(&db, 2).await;
        }
        say(&core, "질문").await;
        let f = found(&m, 2);
        let r = format!("msg:{}", fact_uid(&db).await);
        if ok {
            assert!(f.get("vector_leg").is_none() && f["hits"][0]["ref"] == r);
        } else {
            assert!(
                f["hits"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .any(|h| h["ref"] == r.as_str())
            );
            assert!(
                f["vector_leg"]
                    .as_str()
                    .unwrap_or_default()
                    .starts_with("missing: magpie returned HTTP 500")
            );
        }
    }
    // 2. Edited page gets new vector, including race during embedding.
    let insert_page = "INSERT INTO memory.pages (slug, page_id, path, type, title, compiled_truth, content_sha256) VALUES ('나비', 7, 'concepts/나비.md', 'concept', '나비', '봄에 나는 곤충.', 'x')";
    let update_page =
        "UPDATE memory.pages SET compiled_truth = '우리 고양이 이름.' WHERE page_id = 7";
    {
        let db = alpha_db("talk_vectors_page_edit");
        let m = Magpie::start(rs! { says("네."), says("네.") });
        m.embeddings(concept);
        db_batch(&db, insert_page).await;
        let core = Core::start(&db, &m);
        say(&core, "안녕").await;
        page_vector(&db, |f| f == 0.0).await;
        db_batch(&db, update_page).await;
        say(&core, "고마워").await;
        page_vector(&db, |f| f == 1.0).await;
    }
    {
        let db = alpha_db("talk_vectors_page_race");
        let m = Magpie::start(vec![]);
        let (called, on_call) = std::sync::mpsc::channel();
        let (go, on_go) = std::sync::mpsc::channel::<()>();
        let on_go = std::sync::Mutex::new(on_go);
        let held = AtomicBool::new(false);
        m.embeddings(move |text| {
            if text.contains("곤충") && !held.swap(true, Ordering::SeqCst) {
                called.send(()).unwrap();
                on_go.lock().unwrap().recv().unwrap();
            }
            concept(text)
        });
        db_batch(&db, insert_page).await;
        let _core = Core::start(&db, &m);
        tokio::task::spawn_blocking(move || on_call.recv().unwrap())
            .await
            .unwrap();
        db_batch(&db, update_page).await;
        go.send(()).unwrap();
        page_vector(&db, |f| f == 1.0).await;
    }
}

#[tokio::test]
async fn vectors_errors_too_long_and_model_checks() {
    // 1. Too long row passed while sibling gets embedded.
    {
        let db = alpha_db("talk_vectors_too_long");
        let m = Magpie::start(rs! { says("네, 기억해 둘게요.") });
        m.embeddings_each(|t| {
            if t.contains("POISON") {
                Embed::TooLong
            } else {
                Embed::Vector(concept(t).unwrap())
            }
        });
        let core = Core::start(&db, &m);
        say(&core, "POISON 우리 고양이 이름은 나비야").await;
        let q = "SELECT m.content, e.item_id IS NOT NULL FROM talk.messages AS m LEFT JOIN memory.embeddings AS e ON e.kind = 'msg' AND e.item_id = m.message_id AND e.model = $1 WHERE m.role IN ('user', 'assistant') ORDER BY m.message_id";
        until("other embedded", || async {
            let rows: Vec<(String, bool)> = qrows(&db, q, &[&MODEL])
                .await
                .iter()
                .map(|r| (r.get(0), r.get(1)))
                .collect();
            let (p, o) = (
                rows.iter().find(|(t, _)| t.contains("POISON")),
                rows.iter().find(|(t, _)| !t.contains("POISON")),
            );
            (p.is_some_and(|(_, e)| !e) && o.is_some_and(|(_, e)| *e)).then_some(())
        })
        .await;
        let notes: Vec<(String, String)> = q2(
            &db,
            "SELECT subject, reason FROM memory.refine_passed WHERE refiner = 'embed'",
            &[],
        )
        .await;
        assert!(
            notes.len() == 1
                && notes[0].0.contains(&format!(":{MODEL}:"))
                && notes[0].1 == "too long for the model"
        );
        core.logged("the embed refiner passed over 1").await;
    }
    // 2. Unlisted model that answers embeds; refused/narrow disables once; transient start error retries; unknown stops.
    {
        let db = alpha_db("talk_vectors_unlisted_answers");
        let m = Magpie::start(rs! { says("네, 기억해 둘게요.") });
        m.models(["other-model"]);
        m.embeddings(concept);
        let mut core = Core::start(&db, &m);
        say(&core, FACT).await;
        embedded(&db, 2).await;
        // A line that is not there is checked on all the core wrote: one read late would pass unseen.
        assert!(about(&core.stop_reading(), "LINA_EMBEDDING_MODEL").is_empty());
    }
    {
        let db = alpha_db("talk_vectors_unlisted");
        let calls = Arc::new(AtomicUsize::new(0));
        let m =
            Magpie::start(rs! { says("네, 기억해 둘게요."), search("나비"), says("찾았어요.") });
        m.models(["other-model"]);
        m.embeddings_each(counting(&calls));
        let mut core = Core::start(&db, &m);
        // The core prints the startup check's line before it listens; stderr is read on a thread of its own.
        core.logged("does not know the embedding model").await;
        let refused = lines_about(&core, "does not know the embedding model");
        has! { &refused[0]; "LINA_EMBEDDING_MODEL", "qwen3-embedding-8b", "magpie knows no model" };
        stays(&calls, 1).await;
        say(&core, FACT).await;
        stays(&calls, 1).await;
        say(&core, "이름이 뭐였지?").await;
        let f = found(&m, 2);
        let fact = format!("msg:{}", fact_uid(&db).await);
        assert!(
            f["hits"]
                .as_array()
                .unwrap()
                .iter()
                .any(|h| h["ref"] == fact.as_str())
        );
        stays(&calls, 2).await;
        assert!(about(&core.stop_reading(), "does not know the embedding model").len() == 1);
    }
    {
        let db = alpha_db("talk_vectors_narrow");
        let calls = Arc::new(AtomicUsize::new(0));
        let m = Magpie::start(rs! { says("네, 기억해 둘게요.") });
        let seen = Arc::clone(&calls);
        m.embeddings(move |_| {
            seen.fetch_add(1, Ordering::SeqCst);
            Some(vec![1.0; 8])
        });
        let mut core = Core::start(&db, &m);
        core.logged("narrower than").await;
        assert!(lines_about(&core, "narrower than")[0].contains("LINA_EMBEDDING_MODEL"));
        say(&core, FACT).await;
        stays(&calls, 1).await;
        assert!(about(&core.stop_reading(), "narrower than").len() == 1);
    }
    {
        let db = alpha_db("talk_vectors_start_fails");
        let m = Magpie::start(rs! { says("네, 기억해 둘게요.") });
        let first = Arc::new(AtomicUsize::new(0));
        m.embeddings(move |t| {
            if first.fetch_add(1, Ordering::SeqCst) == 0 {
                None
            } else {
                concept(t)
            }
        });
        let mut core = Core::start(&db, &m);
        core.logged("was not checked at start").await;
        say(&core, FACT).await;
        embedded(&db, 2).await;
        let lines = core.stop_reading();
        assert!(
            about(&lines, "does not know the embedding model").is_empty()
                && about(&lines, "was not checked at start").len() == 1
        );
    }
    {
        let db = alpha_db("talk_vectors_unknown");
        let calls = Arc::new(AtomicUsize::new(0));
        let m = Magpie::start(rs! { says("네, 기억해 둘게요."), says("네.") });
        m.embeddings_each(counting(&calls));
        let mut core = Core::start(&db, &m);
        say(&core, FACT).await;
        until("reported unknown model", || async {
            let r = lines_about(&core, "does not know the embedding model");
            (calls.load(Ordering::SeqCst) >= 1 && r.len() == 1).then(|| {
                has! { &r[0]; "LINA_EMBEDDING_MODEL" };
            })
        })
        .await;
        say(&core, "다시 한번.").await;
        stays(&calls, 1).await;
        assert!(about(&core.stop_reading(), "does not know the embedding model").len() == 1);
    }
}
