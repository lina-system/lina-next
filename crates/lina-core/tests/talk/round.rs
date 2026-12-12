use super::*;

const OFFERED: &[&str] = &[
    "read",
    "bash",
    "edit",
    "glob",
    "grep",
    "task",
    "wait",
    "todo",
    "web_search",
    "write",
    "clarify",
    "goal_open",
    "open",
    "remember",
    "search",
    "todo_open",
    "tool_search",
];

#[tokio::test]
async fn round_offered_tools_ordering_markers_and_repeated_ids() {
    // 1. Offered tools, tool events, missing tool vs real read, DB rows, and history.
    {
        let r = rs! {
            Reply::Said(vec![], vec![raw_call("call_write", "delete_file", r#"{"path": "Cargo.toml"}"#), raw_call("call_read", "read", r#"{"path": "Cargo.toml"}"#)]),
            says("The file says its text."),
        };
        let (db, _wd, m, core, f) = ask_wd(
            "talk_tool_round",
            &[("Cargo.toml", "the text of the file\n")],
            r,
            "Read the file.",
        )
        .await;
        ev_is(
            &f,
            "talk.started run.started tool.started tool.started tool.failed tool.completed message.started assistant.delta assistant.completed run.completed done",
        );
        let tools: Vec<_> = f
            .iter()
            .filter(|f| f.event.starts_with("tool."))
            .map(|f| {
                (
                    &f.data["call_id"],
                    &f.data["tool_name"],
                    &f.data["preview"],
                    &f.data["step"],
                )
            })
            .collect();
        let w = (
            &json!("call_write"),
            &json!("delete_file"),
            &json!(""),
            &json!("other"),
        );
        let r = (
            &json!("call_read"),
            &json!("read"),
            &json!("Cargo.toml"),
            &json!("reading_a_file"),
        );
        // The engine asks for the read, so it starts once allowed. delete_file does not exist, so nothing asks and it shows
        // when its result comes.
        assert!(tools == [r, w, w, r]);
        let reply = &f0(&f, "message.started")["message"]["id"];
        assert!(f0(&f, "run.completed")["message_id"] == *reply);
        let sent = m.requests();
        assert!(
            sent.len() == 2
                && sent[0].body["tools"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .all(|t| t["type"] == "function")
                && tool_names(&sent[0].body) == OFFERED
        );
        let catalog = tool_desc(&sent[0].body, "tool_search");
        assert!(catalog.contains("goal_tell, report, routine_set, secrets, skill_view, skills_list, todo_close, todo_prepare, view, work_list"));
        assert_eq!(sent[0].body["tools"], sent[1].body["tools"]);
        let calls: Vec<_> = sent[1].body["messages"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|m| m["tool_calls"].as_array())
            .flatten()
            .map(|c| (&c["id"], &c["function"]["name"]))
            .collect();
        assert!(
            calls
                == [
                    (&json!("call_write"), &json!("delete_file")),
                    (&json!("call_read"), &json!("read"))
                ]
        );
        let res = results(&sent[1].body);
        assert!(
            res_ids(&sent[1].body) == ["call_write", "call_read"]
                && res[0].1 == "Tool delete_file not found"
                && res[1].1.contains("the text of the file")
                && !res[1].1.contains("[package]")
        );
        let rows: Vec<(String, Option<i32>, Option<String>)> = db_rows(&db, "SELECT role, jsonb_array_length(tool_calls), tool_call_id FROM talk.messages ORDER BY message_id").await.iter().map(|r| (r.get(0), r.get(1), r.get(2))).collect();
        assert!(
            rows == [
                ("user".into(), None, None),
                ("assistant".into(), Some(2), None),
                ("tool".into(), None, Some("call_write".into())),
                ("tool".into(), None, Some("call_read".into())),
                ("assistant".into(), None, None)
            ]
        );
        let s = said(&hist(&core).await);
        assert!(
            s.len() == 2
                && s[0].0 == f[0].data["message_id"]
                && s[1]
                    == (
                        reply.clone(),
                        json!("assistant"),
                        json!("The file says its text.")
                    )
        );
    }
    // 2. Bare marker beside a call is not streamed/stored to person.
    {
        let r = rs! { Reply::Said(vec!["[read".into(), "]\n".into()], vec![raw_call("call_read", "read", r#"{"path": "notes.txt"}"#)]), says("The answer.") };
        let (_db, _m, core, f) = ask("talk_bare_marker", r, "Read the notes.").await;
        ev_is(
            &f,
            "talk.started run.started tool.started tool.failed message.started assistant.delta assistant.completed run.completed done",
        );
        assert!(
            data(&f, "assistant.delta")
                .iter()
                .map(|d| &d["delta"])
                .collect::<Vec<_>>()
                == ["The answer."]
        );
        let contents: Vec<_> = said(&hist(&core).await).into_iter().map(|s| s.2).collect();
        assert!(contents.len() == 2 && contents[1] == "The answer.");
    }
    // 3. Parallel tool results keep call order even when first finishes last.
    {
        let r = rs! { rcalls! { "call_a" => read {"path": "a.txt"}; "call_b" => read {"path": "b.txt"}; }, says("Both read.") };
        let (db, _wd, m, _core, _) = ask_wd(
            "talk_call_order",
            &[("a.txt", &"file a\n".repeat(20_000)), ("b.txt", "file b\n")],
            r,
            "Read both.",
        )
        .await;
        let res = results(&m.requests()[1].body);
        assert!(
            res_ids(&m.requests()[1].body) == ["call_a", "call_b"]
                && res[0].1.contains("file a")
                && res[1].1.contains("file b")
        );
        assert!(
            db_col::<String>(
                &db,
                "SELECT tool_call_id FROM talk.messages WHERE role = 'tool' ORDER BY message_id"
            )
            .await
                == ["call_a", "call_b"]
        );
    }
    // 4. Repeated call id renamed and re-executed.
    {
        let ask_r = || {
            Reply::Said(
                vec![],
                vec![raw_call("call_read", "read", r#"{"path": "notes.txt"}"#)],
            )
        };
        let (_db, _wd, m, _core, f) = ask_wd(
            "talk_repeated_call_id",
            &[("notes.txt", "the text of the notes\n")],
            rs! { ask_r(), ask_r(), says("Read twice.") },
            "Read the notes.",
        )
        .await;
        let tools: Vec<_> = f
            .iter()
            .filter(|f| f.event.starts_with("tool."))
            .map(|f| (f.event.as_str(), &f.data["call_id"]))
            .collect();
        assert!(
            tools
                == [
                    ("tool.started", &json!("call_read")),
                    ("tool.completed", &json!("call_read")),
                    ("tool.started", &json!("call_read_dup1")),
                    ("tool.completed", &json!("call_read_dup1"))
                ]
        );
        done(&f);
        let sent = m.requests();
        assert!(data(&f, "run.completed").len() == 1 && sent.len() == 3);
        let answered = results(&sent[2].body);
        assert!(
            res_ids(&sent[2].body) == ["call_read", "call_read_dup1"]
                && answered
                    .iter()
                    .all(|(_, t)| t.contains("the text of the notes"))
        );
    }
}

#[tokio::test]
async fn tool_lookups_count_once_and_stop_at_the_same_limit_as_other_tools() {
    for (name, args, expected) in [
        ("found", json!({"query":"work_list"}), "work_list"),
        ("absent", json!({"query":"not_offered"}), "matches"),
        ("invalid", json!({}), "query"),
    ] {
        let db = alpha_db(&format!("talk_tool_lookup_{name}"));
        let mut replies: Vec<_> = (1..=6)
            .map(|i| call1(&format!("find_{i}"), "tool_search", args.clone()))
            .collect();
        replies.push(says("Done."));
        let (m, core) = run(&db, replies);
        let frames = say(&core, "Find the tool.").await;
        assert_eq!(f0(&frames, "error")["cause"], "repeated");
        let sent = m.requests();
        has! { &result(&m, "find_1"); expected };
        if name != "invalid" {
            assert_eq!(sent.len(), 5);
            lacks! { &result(&m, "find_2"); "fourth will not run" };
            has! { &result(&m, "find_3"); expected, "fourth will not run" };
            has! { &result(&m, "find_4"); "This call did not run" };
        }
        assert!(
            sent.iter()
                .all(|request| request.body["tools"] == sent[0].body["tools"])
        );
    }
}
