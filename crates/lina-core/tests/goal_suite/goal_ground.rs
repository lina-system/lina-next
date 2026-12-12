use std::collections::HashMap;

use crate::common::*;
use crate::opening;
use lina_core::goals::{Content, Decision, Origin};

const FINISH: &str = "Finish report: The work stands.";
const TOLD: &str = "It is done.";
const SHED: &str = "The shed is blue.";
const DOOR: &str = "The door faces south.";
const ROOF: &str = "The roof stays tin.";
const PAINT: &str = "Use the cheap paint.";
const GREEN: &str = "Paint the door green.";
const FENCE: &str = "The fence stays low.";
const GATE: &str = "The gate stays shut.";
const BECAUSE: &str = "The neighbour's dog runs loose.";

async fn seed_goal(name: &str) -> (Database, Store, GoalId, Vec<(i64, &'static str)>) {
    let (db, s) = store(name).await;
    let (goal, _) = reviewed_goal(&s, "Paint the shed").await;
    let mut ids = Vec::new();
    for (st, tier) in [(SHED, 3i16), (PAINT, 2), (DOOR, 3), (ROOF, 3)] {
        let dec = Decision {
            content: Content::Sentence(st),
            origin: Origin::Agent,
            tier: Some(tier),
            todo: None,
            message: None,
            why: None,
            turn: None,
        };
        shared(&s, async |tx| goals::decision_add(tx, goal, dec).await).await;
        if tier == 3 {
            let sql =
                "SELECT decision_id FROM goals.decisions WHERE goal_id = $1 AND sentence = $2";
            let id: i64 = q1(&s, sql, &[&goal.0, &st]).await;
            ids.push((id, st));
        }
    }
    (db, s, goal, ids)
}

async fn answer(core: &Core, todo: Uuid, body: Value) -> (u16, Value) {
    post_json(
        core,
        &format!("/goals/items/{todo}/answer"),
        Some(&body),
        false,
    )
    .await
}
fn joined_msgs(reqs: &[Request]) -> String {
    reqs.iter()
        .flat_map(messages)
        .map(|m| opening::text(&m))
        .collect::<Vec<_>>()
        .join("\n")
}

#[tokio::test]
async fn a_tier_3_decision_becomes_one_to_do_when_the_goal_ends() {
    let (db, s, goal, decisions) = seed_goal("goal_ground").await;
    let m = keyed(vec![
        ("goal", done("The work stands.")),
        ("goal", done("The work stands.")),
        ("goal", text(FINISH)),
        ("app", text(TOLD)),
        ("app", text("The door stays.")),
        ("app", text("The roof stays.")),
    ]);
    let core = driver(&db, &m);
    wait_app_complete(&s).await;

    let reqs = asked(&m, "goal");
    assert_eq!(reqs.len(), 3, "the second goal_set was not requested");
    let calls = messages(&reqs[2])
        .iter()
        .filter_map(|x| x["tool_calls"].as_array())
        .flatten()
        .filter(|c| c["function"]["name"] == "goal_set")
        .count();
    assert_eq!(calls, 2);
    assert_eq!(goal_state(&s, goal).await, "done");

    let sql = "SELECT todo_id, what, why, recommend, once_key, options, judgement, state FROM goals.todos ORDER BY created_at, todo_id";
    let rows = query(&s, sql, &[]).await;
    assert_eq!(rows.len(), 3);
    let by_what: HashMap<String, _> = rows
        .into_iter()
        .map(|r| (r.get::<_, String>(1), r))
        .collect();
    assert!(by_what.keys().all(|w| w != PAINT));
    for (id, sentence) in &decisions {
        let r = &by_what[*sentence];
        let tid: Uuid = r.get(0);
        assert!(r.get::<_, bool>(6));
        assert_eq!(r.get::<_, Vec<String>>(5), ["keep", "change"]);
        assert_eq!(r.get::<_, String>(3), "keep");
        assert_eq!(r.get::<_, String>(2), "");
        assert_eq!(r.get::<_, String>(4), format!("decision:{id}"));
        assert_eq!(r.get::<_, String>(7), "open");
        assert_eq!(pointing(&s, tid).await, 1);
    }

    drop(core);
    let core = driver(&db, &m);
    passes().await;
    assert_eq!(
        q1::<i64>(&s, "SELECT count(*) FROM goals.todos", &[]).await,
        3
    );
    assert_eq!(app_turns(&s).await, ["complete"]);

    let (shed, door, roof): (Uuid, Uuid, Uuid) = (
        by_what[SHED].get(0),
        by_what[DOOR].get(0),
        by_what[ROOF].get(0),
    );
    let (status, body) = answer(&core, shed, json!({"rest": "as_recommended"})).await;
    assert_eq!(status, 400);
    assert_eq!(body["error"]["code"].as_str(), Some("judgement"));
    assert_eq!(todo_state(&s, shed).await, "open");
    assert_eq!(app_turns(&s).await, ["complete"]);

    assert_eq!(answer(&core, shed, json!({"option": "keep"})).await.0, 200);
    assert_eq!(todo_state(&s, shed).await, "done");
    assert_eq!(app_turns(&s).await, ["complete"]);
    assert_eq!(asked(&m, "goal").len(), 3);

    let pdec = async || -> Vec<(String, i16, String, Uuid)> {
        let q = "SELECT origin, tier, sentence, todo_id FROM goals.decisions WHERE goal_id = $1 AND origin = 'person' ORDER BY decision_id";
        query(&s, q, &[&goal.0])
            .await
            .into_iter()
            .map(|r| (r.get(0), r.get(1), r.get(2), r.get(3)))
            .collect()
    };
    assert_eq!(
        pdec().await,
        [("person".into(), 3, format!("{SHED} -> keep"), shed)]
    );

    let door_n = format!("My answer to \"{DOOR}\": change");
    for (idx, todo, body, needle, exp_s) in [
        (
            1usize,
            door,
            json!({"option": "change"}),
            door_n,
            format!("{DOOR} -> change"),
        ),
        (
            2usize,
            roof,
            json!({"text": GREEN}),
            GREEN.into(),
            format!("{ROOF} -> {GREEN}"),
        ),
    ] {
        assert_eq!(answer(&core, todo, body).await.0, 200);
        until("the answer was not carried", async || {
            app_turns(&s).await.len() == idx + 1 && app_turns(&s).await[idx] == "complete"
        })
        .await;
        let carried = joined_msgs(&asked(&m, "app")[idx..idx + 1]);
        assert!(carried.contains(&needle), "{carried}");
        assert_eq!(pdec().await[idx], ("person".into(), 3, exp_s, todo));
    }
    passes().await;
    assert_eq!(asked(&m, "goal").len(), 3);
    assert_eq!(
        q1::<i64>(&s, "SELECT count(*) FROM goals.todos", &[]).await,
        3
    );
}

#[tokio::test]
async fn a_tier_3_decision_rests_on_its_why_and_its_to_do_names_it() {
    let (db, s, goal, earlier) = seed_goal("goal_ground_why").await;
    let bad = json!({"decided": [{"said": FENCE, "tier": 2}, {"said": GATE, "tier": 3}]});
    let good = json!({"decided": [{"said": GATE, "tier": 3, "why": BECAUSE}]});
    let m = keyed(vec![
        ("goal", call("plan", bad)),
        ("goal", call("plan", good)),
        ("goal", done("The work stands.")),
        ("goal", text(FINISH)),
        ("app", text(TOLD)),
    ]);
    let core = driver(&db, &m);
    wait_app_complete(&s).await;

    let refused = joined_msgs(&asked(&m, "goal")[1..2]);
    assert!(
        refused.contains("a decided entry on the approval floor or on what a thing is needs why"),
        "{refused}"
    );
    let dsql = "SELECT sentence FROM goals.decisions WHERE goal_id = $1 AND origin = 'agent' ORDER BY decision_id";
    assert_eq!(
        col1::<String>(&s, dsql, &[&goal.0]).await,
        [SHED, PAINT, DOOR, ROOF, GATE]
    );

    let tsql = "SELECT todo_id, what, why, once_key FROM goals.todos ORDER BY created_at, todo_id";
    let rows = query(&s, tsql, &[]).await;
    let gate = rows.iter().find(|r| r.get::<_, String>(1) == GATE).unwrap();
    let shed = rows.iter().find(|r| r.get::<_, String>(1) == SHED).unwrap();
    assert_eq!(gate.get::<_, String>(2), BECAUSE);
    assert_eq!(shed.get::<_, String>(2), "");

    let ok_gate: String = gate.get(3);
    let gate_id: i64 = ok_gate["decision:".len()..].parse().unwrap();
    let it = item(&core, gate.get(0)).await;
    assert_eq!(it["todo"]["decision"], json!(gate_id), "{it}");
    assert_eq!(it["todo"]["reason"], json!(BECAUSE), "{it}");
    assert!(it["todo"].get("once_key").is_none(), "{it}");
    assert_eq!(
        item(&core, shed.get(0)).await["todo"]["decision"],
        earlier[0].0
    );

    let body = json!({"agent": "alpha", "text": "Buy milk"});
    let (_, added) = post_json(&core, "/goals/items", Some(&body), false).await;
    assert!(added["todo"].get("decision").is_none(), "{added}");
}
