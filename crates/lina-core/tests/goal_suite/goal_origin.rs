//! Who made a decision reads the same in every reader a goal's agent has (lina#103, Origin): its record, `search` and
//! `open`. The person's answer and their later correction are the person's, the agent's choice is its own, and a
//! recommendation that went ahead unanswered is the default, so an agent never takes its own assumption or a default for
//! the person's word.

use crate::common::*;
use lina_core::goals::{Content, Decision, EndedBy, Origin};

const FABRIC: &str = "Pick a quillmoth fabric";
const WOOD: &str = "Pick a quillmoth wood";
const PRICES: &str = "Quillmoth prices are in euros";

#[tokio::test]
async fn every_reader_of_a_goal_names_who_made_each_decision() {
    let (db, s) = store("goal_origin_readers").await;
    let (goal, _, _) = open_goal(
        &s,
        "alpha",
        "Furnish the quillmoth room",
        "keep it light",
        &[],
    )
    .await;
    let ask = |what, recommend| NewTodo {
        recommend,
        ..new_todo(Some(goal), what)
    };
    let fabric = open_todo(&s, "alpha", ask(FABRIC, "Linen")).await;
    let wood = open_todo(&s, "alpha", ask(WOOD, "Oak")).await;
    shared(&s, async |tx| {
        goals::todo_close(tx, fabric, Some("Linen"), EndedBy::Person, None).await?;
        let chosen = Decision {
            content: Content::Sentence(PRICES),
            origin: Origin::Agent,
            tier: Some(2),
            todo: None,
            message: None,
            why: None,
            turn: None,
        };
        goals::decision_add(tx, goal, chosen).await?;
        goals::went_ahead(tx, goal, wood, WOOD, "Oak", false).await?;
        goals::todo_close(tx, wood, Some("Walnut"), EndedBy::Person, None).await?;
        Ok(())
    })
    .await;
    let made: Vec<(i64, String)> = rows2(
        &s,
        "SELECT decision_id, origin FROM goals.decisions WHERE goal_id = $1 ORDER BY decision_id",
        &[&goal.0],
    )
    .await;
    let origins: Vec<&str> = made.iter().map(|(_, o)| o.as_str()).collect();
    assert_eq!(origins, ["person", "agent", "default", "person"]);

    let search = (
        "search".to_owned(),
        "search".to_owned(),
        json!({"query": "quillmoth"}),
    );
    let opens = made.iter().map(|(id, _)| {
        let r = json!({"ref": format!("decision:{id}")});
        (format!("open-{id}"), "open".to_owned(), r)
    });
    let m = keyed(vec![
        (
            "goal",
            Reply::Calls([search].into_iter().chain(opens).collect()),
        ),
        ("goal", gset("stopped", "enough")),
        ("goal", text("Stopped.")),
    ]);
    let _core = driver(&db, &m);
    reads(&s, goal, Reading::Stopped, &["enough"]).await;

    let record = digest(&m, 0);
    for line in [
        format!("- {FABRIC} -> Linen (person)\n"),
        format!("- {PRICES} (agent, tier 2)\n"),
        format!("- {WOOD} -> Oak (default)\n"),
        format!("- {WOOD} -> Walnut (person)"),
    ] {
        assert!(record.contains(&line), "{line} is not in {record}");
    }
    let answered = &asked(&m, "goal")[1];
    let hits = tool_result(answered, "search")["hits"].clone();
    for (id, origin) in &made {
        let grade = match origin.as_str() {
            "person" => "owner",
            other => other,
        };
        let r = format!("decision:{id}");
        let hit = hits
            .as_array()
            .unwrap()
            .iter()
            .find(|h| h["ref"] == r.as_str());
        assert_eq!(
            hit.map(|h| &h["grade"]),
            Some(&json!(grade)),
            "{r} in {hits}"
        );
        let opened = tool_result(answered, &format!("open-{id}"));
        assert_eq!(opened["grade"], grade, "{r}: {opened}");
    }
}
