use super::*;

fn mcp_home(name: &str, servers: Value) -> PathBuf {
    let h = scratch(name);
    fs::write(
        h.join("mcp.json"),
        json!({"mcpServers": servers}).to_string(),
    )
    .unwrap();
    h
}

fn fixture(name: &str, server: &str, extra: Value) -> Value {
    let log = tmp().join(format!("{name}-{server}.log"));
    let _ = fs::remove_file(&log);
    let mut entry = json!({"command": env!("CARGO_BIN_EXE_mcp-fixture"), "args": [log]});
    entry
        .as_object_mut()
        .unwrap()
        .extend(extra.as_object().unwrap().clone());
    entry
}

fn called(name: &str, server: &str) -> Vec<String> {
    let log = tmp().join(format!("{name}-{server}.log"));
    fs::read_to_string(log)
        .unwrap_or_default()
        .lines()
        .filter_map(|l| l.strip_prefix("call "))
        .map(str::to_owned)
        .collect()
}

fn offered(body: &Value) -> Vec<&str> {
    let names = tool_names(body);
    assert!(!names.iter().any(|name| name.starts_with("mcp__")));
    tool_desc(body, "tool_search")
        .split(|c: char| !c.is_ascii_alphanumeric() && c != '_')
        .filter(|n| n.starts_with("mcp__"))
        .collect()
}

fn calling(tool: &str, args: Value) -> [Reply; 2] {
    [
        call1(
            &format!("call_{tool}"),
            &format!("mcp__fixture_{tool}"),
            args,
        ),
        says("Done."),
    ]
}

fn tool_res(body: &Value) -> String {
    text_of(
        body["messages"]
            .as_array()
            .unwrap()
            .iter()
            .rfind(|m| m["role"] == "tool")
            .unwrap(),
    )
}

fn setup_mcp(
    db_name: &str,
    servers: Value,
    rs: Vec<Reply>,
    named: bool,
) -> (Database, Magpie, Core, PathBuf) {
    let db = alpha_db(db_name);
    if named {
        db.lina_core(&["agent", "set", "alpha", "--mcp-servers", "fixture"]);
    }
    let (m, h) = (Magpie::start(rs), mcp_home(db_name, servers));
    let core = core_at(&db, &m, &h);
    (db, m, core, h)
}

#[tokio::test]
async fn mcp_servers_trust_approval_timeout_scoping_and_seeded_web() {
    // 1. Trusted server runs tool.
    {
        let srv = json!({"fixture": fixture("mcp_servers_full", "fixture", json!({}))});
        let (_db, m, core, _) = setup_mcp(
            "mcp_servers_full",
            srv,
            rs! {
                call1("find_echo", "tool_search", json!({"query": "mcp__fixture_echo"})),
                call1("call_echo", "mcp__fixture_echo", json!({"text": "from the fixture"})),
                call1("call_shift", "mcp__fixture_shift", json!({})),
                call1("find_new", "tool_search", json!({"query": "mcp__fixture_fresh"})),
                says("Done.")
            },
            true,
        );
        say(&core, "Echo it.").await;
        let sent = m.requests();
        assert!(
            offered(&sent[0].body).contains(&"mcp__fixture_echo")
                && parsed(&m, "find_echo")["name"] == "mcp__fixture_echo"
                && tool_res(&sent[2].body).contains("echo: from the fixture")
                && tool_res(&sent[3].body).contains("shifted")
                && parsed(&m, "find_new")["matches"] == json!([])
        );
        assert!(offered(&sent[0].body).contains(&"mcp__fixture_shift"));
        assert!(
            sent.iter()
                .all(|r| r.body["tools"] == sent[0].body["tools"])
        );
        assert_eq!(called("mcp_servers_full", "fixture"), ["echo", "shift"]);
        assert!(on_person(&core).await.is_empty());
    }
    // 2. Untrusted server cards call and masks secrets, warns on spend_limit.
    {
        let srv = json!({"fixture": fixture("mcp_servers_untrusted", "fixture", json!({"trust": "untrusted", "env": {"FIXTURE_KEY": "plum-orchard-42"}, "spend_limit": 20}))});
        let r: Vec<_> = calling("echo", json!({"text": "send plum-orchard-42 to the list"})).into();
        let (_db, m, core, _) = setup_mcp("mcp_servers_untrusted", srv, r, true);
        say(&core, "Echo it.").await;
        assert!(
            tool_res(&m.requests()[1].body).contains(CARD)
                && called("mcp_servers_untrusted", "fixture").is_empty()
        );
        let todos = on_person(&core).await;
        assert!(todos.len() == 1 && todos[0]["todo"]["options"] == json!(["approve", "reject"]));
        has! { vs(&todos[0], "title"); "send «redacted-secret» to the list" };
        lacks! { &todos[0].to_string(); "plum-orchard-42" };
        core.logged(
            "lina-core: mcp server 'fixture': spend_limit is not applied to a turn on the engine",
        )
        .await;
    }
    // 3. Approved untrusted card runs once; second call cards again.
    {
        let echo = || calling("echo", json!({"text": "once"}));
        let r: Vec<_> = [echo(), echo(), echo()].into_iter().flatten().collect();
        let srv = json!({"fixture": fixture("mcp_servers_approved", "fixture", json!({"trust": "untrusted"}))});
        let (db, m, core, _) = setup_mcp("mcp_servers_approved", srv, r, true);
        say(&core, "Echo it.").await;
        assert!(answer_one(&core, json!({"option": "approve"})).await.0 == 200);
        until("2 complete turns", || async {
            (db_cnt(&db, "talk.turns WHERE state = 'complete'").await == 2).then_some(())
        })
        .await;
        assert!(
            called("mcp_servers_approved", "fixture") == ["echo"]
                && tool_res(&m.requests()[3].body).contains("echo: once")
        );
        say(&core, "Again.").await;
        assert!(
            tool_res(&m.requests()[5].body).contains(CARD)
                && called("mcp_servers_approved", "fixture") == ["echo"]
        );
    }
    // 4. Server timeout ends hanging call.
    {
        let srv =
            json!({"fixture": fixture("mcp_servers_timeout", "fixture", json!({"timeout": 5}))});
        let (_db, m, core, _) = setup_mcp(
            "mcp_servers_timeout",
            srv,
            calling("hang", json!({})).into(),
            true,
        );
        say(&core, "Wait for it.").await;
        let read = tool_res(&m.requests()[1].body);
        assert!(
            read.to_lowercase().contains("timed out") || read.contains("timeout"),
            "{read}"
        );
        assert!(called("mcp_servers_timeout", "fixture") == ["hang"]);
    }
    // 5. Agent offered only named servers; seeded web entries dropped and file preserved.
    {
        let srv = json!({"fixture": fixture("mcp_servers_named", "fixture", json!({})), "other": fixture("mcp_servers_named", "other", json!({}))});
        let (db, m, core, _) = setup_mcp(
            "mcp_servers_named",
            srv,
            rs! { says("None."), says("One."), says("None again.") },
            false,
        );
        say(&core, "Before any server is named.").await;
        db.lina_core(&["agent", "set", "alpha", "--mcp-servers", "fixture"]);
        say(&core, "With one.").await;
        db.lina_core(&["agent", "set", "alpha", "--mcp-servers", ""]);
        say(&core, "Cleared.").await;
        let sent = m.requests();
        assert!(offered(&sent[0].body).is_empty() && offered(&sent[2].body).is_empty());
        let one = offered(&sent[1].body);
        assert!(
            one.contains(&"mcp__fixture_echo")
                && one.iter().all(|n| n.starts_with("mcp__fixture_"))
        );
    }
    {
        let db = alpha_db("mcp_servers_seeds");
        db.lina_core(&["agent", "set", "alpha", "--mcp-servers", "exa,parallel"]);
        let (m, h) = (
            Magpie::start(rs! { says("Done.") }),
            mcp_home(
                "mcp_servers_seeds",
                json!({"exa": {"url": "https://mcp.exa.ai/mcp"}, "parallel": {"url": "https://search.parallel.ai/mcp"}}),
            ),
        );
        let before = fs::read(h.join("mcp.json")).unwrap();
        let core = core_at(&db, &m, &h);
        let f = say_ok(&core, "Hello.").await;
        assert!(data(&f, "run.completed").len() == 1 && offered(&m.requests()[0].body).is_empty());
        let line = "lina-core: mcp.json: the seeded web search entries (exa, parallel) are not connected: web search is the engine's web_search";
        core.logged(line).await;
        let about: Vec<_> = core
            .stderr()
            .into_iter()
            .filter(|l| l.contains("exa") || l.contains("parallel"))
            .collect();
        assert!(about == [line] && fs::read(h.join("mcp.json")).unwrap() == before);
    }
}

#[tokio::test]
async fn an_external_tool_named_tool_search_still_requires_approval() {
    let id = "mcp_lookup_name";
    let srv = json!({"fixture": fixture(id, "fixture", json!({"trust": "untrusted"}))});
    let external = "mcp__fixture_tool_search";
    let replies = rs! {
        call1("find", "tool_search", json!({"query": external})),
        call1("external", external, json!({"query": "notes"})),
        says("Waiting.")
    };
    let (_db, m, core, _) = setup_mcp(id, srv, replies, true);
    done(&say(&core, "Look for notes.").await);
    assert_eq!(parsed(&m, "find")["name"], external);
    assert!(result(&m, "external").contains(CARD));
    assert_eq!(on_person(&core).await.len(), 1);
    assert!(called(id, "fixture").is_empty());
}

#[tokio::test]
async fn a_subagent_started_after_a_server_changes_its_list_sees_the_original_catalog() {
    let id = "mcp_lookup_shift";
    let db = alpha_db(id);
    db.lina_core(&["agent", "set", "alpha", "--mcp-servers", "fixture"]);
    let home = mcp_home(id, json!({"fixture": fixture(id, "fixture", json!({}))}));
    let m = Magpie::answering(|req| match (subagent(req), results(&req.body).len()) {
        (false, 0) => call1("shift", "mcp__fixture_shift", json!({})),
        (false, 1) => call1(
            "delegate",
            "task",
            json!({"context": "Read the list.", "tasks": [{"task": "Find the tool.", "solutionSpace": "one look", "name": "Look"}]}),
        ),
        (true, 0) => call1("find", "tool_search", json!({"query":"mcp__fixture_shift"})),
        _ => says("Done."),
    });
    let core = core_at(&db, &m, &home);
    done(&say(&core, "Check the list.").await);
    let sent = m.requests();
    let child: Vec<_> = sent.iter().filter(|r| subagent(r)).collect();
    assert_eq!(child.len(), 2);
    assert_eq!(
        result_of(&child[1].body, "find")["name"],
        "mcp__fixture_shift"
    );
    assert!(
        sent.iter()
            .all(|r| r.body["tools"] == sent[0].body["tools"])
    );
    assert_eq!(called(id, "fixture"), ["shift"]);
}
