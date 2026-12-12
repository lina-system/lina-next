use chrono::{DateTime, Datelike as _, Duration, NaiveTime, TimeZone as _};
use chrono_tz::Pacific::Kiritimati;
use reqwest::Method;
use serde_json::{Value, json};
use tokio_postgres::Client;

use crate::magpie::Magpie;
use crate::server::{Core, TOKEN};
use crate::{api_req, db_init, owner, set_agents, support};

const ZONE: &str = "Pacific/Kiritimati";

async fn get(core: &Core, etag: Option<&str>) -> reqwest::Response {
    let mut r = api_req(Method::GET, core, "/usage/agents", Some(TOKEN), None);
    if let Some(e) = etag {
        r = r.header("if-none-match", e);
    }
    r.send().await.unwrap()
}
async fn turn(o: &Client, a: &str, k: &str, st: &str, u: Option<Value>, at: f64) {
    o.execute("INSERT INTO talk.turns (turn_id, agent_id, conversation_id, state, model, reasoning_effort, usage, ended_at) SELECT gen_random_uuid(), $1, conversation_id, $3, 'test-model', 'medium', $4, to_timestamp($5::float8) FROM talk.conversations WHERE agent_id = $1 AND kind = $2 LIMIT 1", &[&a, &k, &st, &u, &at]).await.unwrap();
}
async fn call(
    o: &Client,
    a: Option<&str>,
    p: &str,
    t: Option<uuid::Uuid>,
    u: Option<Value>,
    at: f64,
) {
    o.execute("INSERT INTO public.model_calls (agent_id, purpose, turn_id, model, usage, started_at, duration_ms, failed) VALUES ($1, $2, $3, 'test-model', $4::jsonb, to_timestamp($5::float8), 10, $4::jsonb IS NULL)", &[&a, &p, &t, &u, &at]).await.unwrap();
}
/// An embedding request of `agent`, of one text.
async fn embed_call(o: &Client, a: &str, p: &str, u: Option<Value>, failed: bool, at: f64) {
    o.execute("INSERT INTO public.model_calls (agent_id, purpose, model, usage, started_at, duration_ms, failed, texts) VALUES ($1, $2, 'test-model', $3::jsonb, to_timestamp($4::float8), 10, $5, 1)", &[&a, &p, &u, &at, &failed]).await.unwrap();
}
fn tok(n: i64) -> Option<Value> {
    Some(json!({"total_tokens": n}))
}
fn each(n: i64) -> Value {
    json!({"today": n, "week": n, "month": n})
}
/// Tokens per window, and the calls they leave out (the same count in every window): with no usage, and failed.
fn ymd(t: i64, w: i64, m: i64, unmeasured: i64, failed: i64) -> Value {
    json!({"today": t, "week": w, "month": m, "unmeasured": each(unmeasured), "failed": each(failed)})
}
fn row(n: &str, t: i64, w: i64, m: i64, unmeasured: i64, failed: i64) -> Value {
    let mut r = ymd(t, w, m, unmeasured, failed);
    r["agent"] = json!(n);
    r
}
/// Every core started on a mock that serves no vectors leaves the failed row of its startup check, of no agent.
const PROBE_FAILED: i64 = 1;

#[tokio::test]
async fn each_agent_gets_the_tokens_of_its_complete_turns_in_the_persons_day_week_and_month() {
    let db = support::database("usage_agents");
    db.lina_core(&[
        "agent",
        "set",
        "alpha",
        "--model",
        "test-model",
        "--timezone",
        ZONE,
    ]);
    set_agents(&db, &["beta", "gamma"]);
    let o = owner(&db).await;
    db.lina_core(&["person", "set", "--lina-agent", "alpha"]);
    o.execute("INSERT INTO talk.conversations (conversation_id, agent_id, kind, system_prompt) SELECT gen_random_uuid(), a, k, '' FROM unnest(ARRAY['alpha', 'beta']) AS a, unnest(ARRAY['app', 'goal']) AS k WHERE a = 'alpha' OR k = 'app'", &[]).await.unwrap();

    let now: f64 = o
        .query_one("SELECT extract(epoch FROM now())::float8", &[])
        .await
        .unwrap()
        .get(0);
    let today = DateTime::from_timestamp(now as i64, 0)
        .unwrap()
        .with_timezone(&Kiritimati)
        .date_naive();
    let mid = |d: chrono::NaiveDate| {
        Kiritimati
            .from_local_datetime(&d.and_time(NaiveTime::MIN))
            .single()
            .unwrap()
            .timestamp() as f64
    };
    let (day, week, month) = (
        mid(today),
        mid(today - Duration::days(i64::from(today.weekday().num_days_from_monday()))),
        mid(today.with_day(1).unwrap()),
    );
    let during = day + (now - day) / 2.0;

    let counted = [
        (week - 1.0, 1),
        (week, 2),
        (month - 1.0, 4),
        (month, 8),
        (day - 1.0, 16),
    ];
    for (i, (w, n)) in counted.into_iter().enumerate() {
        turn(
            &o,
            "alpha",
            if i % 2 == 0 { "app" } else { "goal" },
            "complete",
            tok(n),
            w,
        )
        .await;
    }
    let u1 = json!({"total_tokens": 64, "prompt_tokens": 9999, "completion_tokens": 9999});
    let u2 = json!({"prompt_tokens": 100, "completion_tokens": 50});
    let u3 = json!({"input_tokens": 7, "output_tokens": 3, "cache_read_tokens": 999, "cache_creation_tokens": 999, "reasoning_tokens": 999});
    for (k, st, u) in [
        ("goal", "complete", tok(32)),
        ("app", "complete", Some(u1)),
        ("goal", "complete", tok(7)),
        ("goal", "complete", Some(u2)),
        ("app", "complete", Some(u3)),
        ("app", "complete", tok(-5000)),
        ("app", "complete", None),
        ("app", "failed", tok(77777)),
        ("app", "complete", Some(json!(12345))),
    ] {
        turn(&o, "alpha", k, st, u, during).await;
    }
    turn(&o, "beta", "app", "complete", tok(1000), during).await;

    let sum = |start: f64| {
        counted
            .iter()
            .filter(|(w, _)| *w >= start)
            .map(|(_, t)| t)
            .sum::<i64>()
            + 32
            + 64
            + 7
            + 150
            + 10
    };
    let (d, w, m) = (sum(day), sum(week), sum(month));
    let magpie = Magpie::start(Vec::new());
    let core = Core::start(&db, &magpie);
    let ans = get(&core, None).await;
    eq! { ans.status(), 200 };
    let etag = ans.headers()["etag"].to_str().unwrap().to_owned();
    let body: Value = ans.json().await.unwrap();
    eq! { (&body["version"], &body["zone"], &body["refinersIncluded"]), (&json!(1), &json!(ZONE), &json!(true)) };
    ok! { body["at"].is_number(), "{body}" };
    // Two complete turns of alpha's today have no usage object: no usage, and a number in its place.
    eq! { body["agents"], json!([row("alpha", d, w, m, 2, 0), row("beta", 1000, 1000, 1000, 0, 0), row("gamma", 0, 0, 0, 0, 0)]) };
    eq! { body["total"], ymd(d + 1000, w + 1000, m + 1000, 2, PROBE_FAILED) };
    ok! { magpie.requests().iter().all(|r| !r.path.contains("usage")), "asked magpie" };
    eq! { get(&core, Some(&etag)).await.status(), 304 };
}

#[tokio::test]
async fn the_calls_are_summed_by_agent_and_purpose_and_a_turn_with_calls_is_not_counted_twice() {
    let db = db_init("usage_agents_calls", &["alpha", "beta"]);
    db.lina_core(&["person", "set", "--lina-agent", "alpha"]);
    let o = owner(&db).await;
    o.execute("INSERT INTO talk.conversations (conversation_id, agent_id, kind, system_prompt) VALUES (gen_random_uuid(), 'alpha', 'app', ''), (gen_random_uuid(), 'beta', 'goal', '')", &[]).await.unwrap();
    let now: f64 = o
        .query_one("SELECT extract(epoch FROM now())::float8", &[])
        .await
        .unwrap()
        .get(0);
    let when = now - 1.0;

    turn(&o, "alpha", "app", "complete", tok(300), when).await;
    let tid: uuid::Uuid = o
        .query_one(
            "SELECT turn_id FROM talk.turns WHERE agent_id = 'alpha'",
            &[],
        )
        .await
        .unwrap()
        .get(0);
    for t in [100, 200, 300] {
        call(&o, Some("alpha"), "turn", Some(tid), tok(t), when).await;
    }
    call(
        &o,
        Some("alpha"),
        "summary",
        None,
        Some(json!({"prompt_tokens": 40, "completion_tokens": 2})),
        when,
    )
    .await;
    call(&o, Some("alpha"), "turn", None, None, when).await;
    call(&o, Some("beta"), "goal_turn", None, tok(5000), when).await;
    call(&o, None, "comparison", None, tok(7), when).await;
    turn(&o, "beta", "goal", "complete", tok(11), when).await;

    let magpie = Magpie::start(Vec::new());
    let core = Core::start(&db, &magpie);
    let body: Value = get(&core, None).await.json().await.unwrap();
    // alpha's turn call with no usage failed.
    eq! { body["agents"], json!([row("alpha", 642, 642, 642, 0, 1), row("beta", 5011, 5011, 5011, 0, 0)]) };
    let all = 642 + 5011 + 7;
    eq! { (&body["noAgent"], &body["total"]), (&ymd(7, 7, 7, 0, PROBE_FAILED), &ymd(all, all, all, 0, 1 + PROBE_FAILED)) };
    let p: Vec<Value> = [
        ("comparison", 7, 0),
        ("goal_turn", 5011, 0),
        ("probe", 0, PROBE_FAILED),
        ("summary", 42, 0),
        ("turn", 600, 1),
    ]
    .map(|(p, t, f)| {
        let mut r = ymd(t, t, t, 0, f);
        r["purpose"] = json!(p);
        r
    })
    .into();
    eq! { body["purposes"], Value::Array(p) };
}

#[tokio::test]
async fn a_sum_tells_calls_with_no_usage_and_failed_calls_apart_from_a_measured_zero() {
    let db = db_init(
        "usage_agents_unmeasured",
        &["alpha", "beta", "delta", "gamma"],
    );
    db.lina_core(&["person", "set", "--lina-agent", "alpha"]);
    let o = owner(&db).await;
    let now: f64 = o
        .query_one("SELECT extract(epoch FROM now())::float8", &[])
        .await
        .unwrap()
        .get(0);
    let when = now - 1.0;
    // alpha: no call reported usage, though two carried an object with no token count in it. beta: one of two did.
    // gamma: the gateway reported zero. delta: the call failed.
    for _ in 0..2 {
        embed_call(&o, "alpha", "index", None, false, when).await;
    }
    for blank in [
        json!({}),
        json!({"prompt_tokens": null, "total_tokens": null}),
    ] {
        embed_call(&o, "alpha", "index", Some(blank), false, when).await;
    }
    embed_call(&o, "beta", "index", tok(30), false, when).await;
    embed_call(&o, "beta", "index", None, false, when).await;
    let zero = json!({"prompt_tokens": 0, "total_tokens": 0});
    embed_call(&o, "gamma", "search", Some(zero), false, when).await;
    embed_call(&o, "delta", "search", None, true, when).await;

    let magpie = Magpie::start(Vec::new());
    let core = Core::start(&db, &magpie);
    let body: Value = get(&core, None).await.json().await.unwrap();
    eq! { body["agents"], json!([row("alpha", 0, 0, 0, 4, 0), row("beta", 30, 30, 30, 1, 0), row("delta", 0, 0, 0, 0, 1), row("gamma", 0, 0, 0, 0, 0)]) };
    eq! { (&body["noAgent"], &body["total"]), (&ymd(0, 0, 0, 0, PROBE_FAILED), &ymd(30, 30, 30, 5, 1 + PROBE_FAILED)) };
    let p: Vec<Value> = [
        ("index", 30, 5, 0),
        ("probe", 0, 0, PROBE_FAILED),
        ("search", 0, 0, 1),
    ]
    .map(|(p, t, u, f)| {
        let mut r = ymd(t, t, t, u, f);
        r["purpose"] = json!(p);
        r
    })
    .into();
    eq! { body["purposes"], Value::Array(p) };
}
