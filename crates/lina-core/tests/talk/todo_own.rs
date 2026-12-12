use lina_core::goals::{self, EndedBy, NewTodo, OpenedBy, Source};

use super::*;

#[tokio::test]
async fn todo_open_own_refusals_and_agent_beside() {
    const WHAT: &str = "Call the plumber";
    const DUE: &str = "2026-12-18";
    const REFUSAL: &str =
        "a to-do on the person's list takes no choices, recommendation, judgement or task";
    const NEEDS_WHY: &str = "a to-do needs what and why: it is recorded only with its reason";
    const OWN_SENTENCE: &str = "When the person asked for this on their list, set own true and leave out the reason, the choices, the recommendation and judgement; a due day they said as tomorrow is taken from the day line of the prompt.";

    // 1. Own todo lands on person's list with due date and card.
    {
        let r = rs! { rcall!("call_open", todo_open {"what": WHAT, "own": true, "due": DUE, "recommend": "   "}), says("On your list.") };
        let (_db, m, core, _) = ask(
            "talk_own_for_a_day",
            r,
            "Add calling the plumber for the 18th.",
        )
        .await;
        let sent = m.requests();
        let t = tool(&sent[0].body, "todo_open");
        assert!(
            vs(t, "description").matches(OWN_SENTENCE).count() == 1
                && t["parameters"]["required"] == json!(["what"])
        );
        assert!(
            t["parameters"]["properties"]["own"]
                == json!({"type": "boolean", "description": "True when the person asked for this on their list"})
        );
        let opened = parsed(&m, "call_open");
        assert!(opened.get("error").is_none());
        let id = vs(&opened, "todo");
        let read = item_json(&core, id).await;
        assert!(
            read["on_person"] == true
                && read["due"] == DUE
                && read["goal_id"].is_null()
                && read["task_id"].is_null()
        );
        assert!(
            read["todo"]["opened_by"] == "person"
                && read["todo"]["judgement"] == false
                && read["todo"]["options"] == json!([])
        );
        assert!(
            read["todo"]["reason"] == ""
                && read["todo"].get("recommend").is_none()
                && on_person(&core).await.len() == 1
        );
        let h = hist(&core).await;
        let card = h["messages"]
            .as_array()
            .unwrap()
            .iter()
            .find(|m| m["ref"]["kind"] == "item" && m["ref"]["id"] == id)
            .unwrap();
        assert!(card["role"] == "assistant" && card["content"] == "");
    }
    // 2. Own todo rejects decision fields; non-own without why rejected.
    {
        let own = json!({"what": WHAT, "own": true, "due": DUE});
        let fields = [
            ("call_judgement", "judgement", json!(true)),
            ("call_options", "options", json!(["Morning", "Afternoon"])),
            ("call_recommend", "recommend", json!("Morning")),
            (
                "call_same",
                "same_as",
                json!("3f1c2a4b-5d6e-4789-a012-3456789abcde"),
            ),
            ("call_different", "different", json!(true)),
            (
                "call_goal",
                "goal",
                json!("3f1c2a4b-5d6e-4789-a012-3456789abcde"),
            ),
            ("call_task", "task", json!(1)),
        ];
        let bad: Vec<_> = fields
            .iter()
            .map(|(id, k, v)| {
                let mut m = own.clone();
                m[k] = v.clone();
                (*id, "todo_open", m)
            })
            .collect();
        let (_db, m, core, _) = ask(
            "talk_own_no_decision",
            rs! { calls(&bad), says("Noted.") },
            "Add calling the plumber for the 18th.",
        )
        .await;
        let reqs = m.requests();
        for (id, ..) in bad {
            assert!(res_in(&reqs, id)["error"] == REFUSAL, "{id}");
        }
        assert!(on_person(&core).await.is_empty());
    }
    {
        let cs = rcalls! { "call_omitted" => todo_open {"what": WHAT, "due": DUE}; "call_blank" => todo_open {"what": WHAT, "why": "   "}; };
        let (_db, m, core, _) = ask(
            "talk_own_needs_why",
            rs! { cs, says("Noted.") },
            "Add calling the plumber.",
        )
        .await;
        let reqs = m.requests();
        for id in ["call_omitted", "call_blank"] {
            assert!(res_in(&reqs, id)["error"] == NEEDS_WHY);
        }
        assert!(on_person(&core).await.is_empty());
    }
    // 3. Agent todo stays separate beside person's own todo with same title.
    {
        let db = alpha_db("talk_own_beside");
        let kept = open_todo_why(&db, "alpha", WHAT, "The pipes wait.", None, &[]).await;
        let (m, core) = run(
            &db,
            rs! { rcall!("call_open", todo_open {"what": WHAT, "own": true, "due": DUE}), says("On your list.") },
        );
        say(&core, "Add calling the plumber for the 18th.").await;
        let id = vs(&parsed(&m, "call_open"), "todo").to_owned();
        assert!(id != kept.to_string());
        let items = on_person(&core).await;
        assert!(items.len() == 2);
        let agent = items.iter().find(|i| i["id"] == kept.to_string()).unwrap();
        let person = item_json(&core, &id).await;
        assert!(
            agent["todo"]["opened_by"] == "agent"
                && agent["todo"]["reason"] == "The pipes wait."
                && agent["due"].is_null()
        );
        assert!(
            person["todo"]["opened_by"] == "person"
                && person["todo"]["judgement"] == false
                && person["due"] == DUE
        );
        assert!(
            person["on_person"] == true
                && person["todo"]["options"] == json!([])
                && person["todo"].get("recommend").is_none()
        );
    }
}

#[tokio::test]
async fn todo_close_in_chat_and_engine_todo_list() {
    let marked = async |core: &Core| -> Vec<Value> {
        hist(core).await["messages"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|m| m.get("answers").is_some())
            .cloned()
            .collect()
    };
    // 1. todo_close keeps person's own words; evidence close keeps null answer.
    {
        let db = alpha_db("talk_chat_answer");
        let st = store(&db).await;
        let agent = AgentId::new("alpha");
        let open_p = async |what: &str| {
            st.shared(async |tx| {
                let new = NewTodo {
                    goal: None,
                    task: None,
                    what,
                    why: "",
                    recommend: "",
                    material: "",
                    once_key: None,
                    options: &[],
                    due: None,
                    judgement: false,
                    held: false,
                    opened_by: OpenedBy::Person,
                };
                goals::todo_open(tx, &agent, new).await
            })
            .await
            .unwrap()
            .unwrap()
        };
        let (asked, own) = (
            open_p("Which garden?").await,
            open_p("Ship the notes").await,
        );
        let (words, para) = ("The garden, please.", "He chose the garden.");
        let (_m, core) = run(
            &db,
            rs! { rcall!("call_close", todo_close {"todo": asked.0, "answer": para, "source": "this_turn"}), says("Noted.") },
        );
        say(&core, words).await;
        let closed = item_json(&core, &asked.0.to_string()).await;
        assert!(
            closed["todo"]["answer"] == words
                && closed["todo"]["note"] == para
                && closed["todo"]["answered_by"] == "agent"
                && closed["todo"]["answer_source"] == "this_turn"
        );
        st.shared(async |tx| {
            goals::todo_close(
                tx,
                own,
                None,
                EndedBy::Agent(Source::Evidence),
                Some("Shipped the notes."),
            )
            .await
        })
        .await
        .unwrap();
        let shipped = item_json(&core, &own.0.to_string()).await;
        assert!(
            shipped["todo"]["answer"].is_null() && shipped["todo"]["note"] == "Shipped the notes."
        );
    }
    // 2. Unrelated next message leaves plain todo open; relevant message closes via this_turn.
    {
        let open = rcall!("call_open", todo_open {"what": "Call the plumber tomorrow", "why": "It waits on the person.", "recommend": "Say which"});
        let (_db, _m, core, _) = ask(
            "talk_plain_next",
            rs! { open, says("I'll remind you."), says("Noted.") },
            "Remind me to call the plumber tomorrow.",
        )
        .await;
        let open = on_person(&core).await;
        assert!(open.len() == 1);
        let id = vs(&open[0], "id").to_owned();
        say(&core, "Go with the blue cover for the report.").await;
        let open2 = on_person(&core).await;
        assert!(open2.len() == 1 && open2[0]["id"].as_str() == Some(id.as_str()));
        assert!(
            item_json(&core, &id).await["todo"]["answer"] == Value::Null
                && marked(&core).await.is_empty()
        );
    }
    {
        let (words, para) = ("The garden, please.", "They chose the garden.");
        let mut step = 0;
        let m = Magpie::answering(move |req| {
            step += 1;
            match step {
                1 => {
                    rcall!("call_open", todo_open {"what": "Which garden?", "why": "It waits on the person.", "recommend": "Say which"})
                }
                2 => says("Asked."),
                3 => {
                    rcall!("call_close", todo_close {"todo": result_of(&req.body, "call_open")["todo"], "answer": para, "source": "this_turn"})
                }
                _ => says("Noted."),
            }
        });
        let db = alpha_db("talk_plain_later");
        let core = Core::start(&db, &m);
        say(&core, "Book the party.").await;
        let open = on_person(&core).await;
        assert!(open.len() == 1);
        let id = vs(&open[0], "id").to_owned();
        say(&core, words).await;
        let closed = item_json(&core, &id).await;
        assert!(
            closed["todo"]["answer"] == words
                && closed["todo"]["note"] == para
                && closed["todo"]["answered_by"] == "agent"
                && closed["todo"]["answer_source"] == "this_turn"
        );
        assert!(marked(&core).await.is_empty());
    }
    // 3. Engine `todo` tool: no extra turn when open; persists across turns and restarts.
    let init =
        || rcall!("call_init", todo {"op": "init", "items": ["Find the file.", "Change it."]});
    let view = || rcall!("call_view", todo {"op": "view"});
    let naming = |msgs: &[Value]| {
        msgs.iter()
            .filter(|m| m.to_string().contains("Change it."))
            .count()
    };
    {
        let (db, m, _core, frames) = ask_ok(
            "engine_todo_open",
            rs! { init(), says("Started."), says("Reminded.") },
            "Plan the change.",
        )
        .await;
        let sent = requests(&m);
        assert!(
            sent.len() == 2
                && sent
                    .iter()
                    .flatten()
                    .all(|m| !m.to_string().contains("incomplete todo"))
                && q1::<i64>(
                    &db,
                    "SELECT count(*) FROM public.model_calls WHERE texts IS NULL",
                    &[]
                )
                .await
                    == 2
        );
        assert!(
            frames
                .iter()
                .all(|f| !f.data.to_string().contains("Reminded."))
        );
    }
    {
        let (_db, m, core, _) = ask(
            "engine_todo_next_turn",
            rs! { init(), says("Started."), view(), says("One is left.") },
            "Plan the change.",
        )
        .await;
        say(&core, "What is left?").await;
        let msgs = requests(&m);
        assert!(msgs.len() == 4 && (naming(&msgs[1]), naming(&msgs[2])) == (2, 2));
        has! { &result(&m, "call_view"); "Change it. [pending]" };
    }
    {
        let (db, m1, core) = start_alpha("engine_todo_restart", rs! { init(), says("Started.") });
        say(&core, "Plan the change.").await;
        let before = requests(&m1);
        drop(core);
        let (m2, core) = run(&db, rs! { view(), says("One is left.") });
        say(&core, "What is left?").await;
        let msgs = requests(&m2);
        assert!((msgs.len(), naming(&msgs[0])) == (2, naming(&before[1])));
        has! { &result(&m2, "call_view"); "Change it. [pending]" };
    }
}
