//! The agent's `view` tool (lina#26) on a real forge: an agent makes a view in its own conversation, the person
//! opens the same view and changes its records, the agent reads them and revises the definition, and a message
//! names the view. A goal's conversation takes no reference to one.

use std::process::Command;

use lina_core::forge::{Author, Change, Forge as _, Git};
use lina_core::views::FileRef;

use crate::common::*;

fn queue(title: &str) -> Value {
    json!({
        "title": title,
        "sources": {"items": {"kind": "records", "fields": {"title": {"type": "text"}}}},
        "layout": [
            {"id": "new_item", "kind": "input", "source": "items", "fields": [{"key": "title", "label": "What to review"}]},
            {"id": "queue", "kind": "collection", "source": "items", "fields": [{"key": "title", "label": "Item"}]}],
        "actions": {"items": ["add", "set", "remove"]}
    })
}

/// The arguments of a core that keeps its Desk in a new forge under the test's folder, with an owner device.
fn desk(name: &str) -> Vec<String> {
    let root = std::path::Path::new(env!("CARGO_TARGET_TMPDIR"))
        .join(format!("view-tool-{name}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    std::fs::create_dir_all(root.join("forge")).unwrap();
    let made = Command::new("git")
        .current_dir(root.join("forge"))
        .args(["init", "--quiet", "--bare", "inbox.git"])
        .status()
        .unwrap();
    assert!(made.success());
    let mut args = vec![
        "--forge".to_owned(),
        format!("file://{}/forge/{{repo}}.git", root.display()),
    ];
    args.extend(owner_args(&root));
    args
}

fn view(id: &str, args: Value) -> Reply {
    call_id(id, "view", args)
}

/// What the conversation shows of one call of the tool: the step it names and the words beside it.
async fn step(core: &Core, call: &str) -> (String, String) {
    let messages = history(core, "/agents/alpha/talk").await;
    let used = messages
        .iter()
        .flat_map(|message| message["tools"].as_array().into_iter().flatten())
        .find(|used| used["call_id"] == call)
        .unwrap_or_else(|| panic!("the history holds no step for {call}"));
    let said = |key: &str| used[key].as_str().unwrap().to_owned();
    (said("step"), said("preview"))
}

#[tokio::test]
async fn an_agent_makes_a_view_in_its_conversation_and_it_and_the_person_change_the_same_records() {
    let (db, s) = store("view_tool").await;
    let args = desk("made");
    let args: Vec<&str> = args.iter().map(String::as_str).collect();
    let line = "Add what you want reviewed.";
    let m = Magpie::start(vec![
        call_id("call_lookup", "tool_search", json!({"query": "view"})),
        view("call_guide", json!({"do": "guide"})),
        view(
            "call_make",
            json!({"do": "make", "definition": queue("Review queue"), "line": line}),
        ),
        text("It is in the chat."),
    ]);
    let core = Core::start_with_args(&db, &m, &args);
    talk(&core, "Make me a list of what to review.").await;
    let last = m.requests().pop().unwrap();
    // The tool is not among those every request carries: the agent finds it by its name, and then calls it.
    let carried: Vec<&str> = last.body["tools"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|tool| tool["function"]["name"].as_str())
        .collect();
    assert!(
        carried.contains(&"tool_search") && !carried.contains(&"view"),
        "{carried:?}"
    );
    let found = tool_result(&last, "call_lookup");
    assert_eq!(found["name"], "view", "{found}");
    assert!(
        found["parameters"]["properties"]["do"].is_object(),
        "{found}"
    );
    assert!(
        tool_result(&last, "call_guide")["guide"]
            .as_str()
            .unwrap()
            .contains("## layout")
    );
    let made = tool_result(&last, "call_make");
    let id = made["definition"]["id"].as_str().unwrap().to_owned();
    assert_eq!(
        (&made["definition"]["owner"], &made["can"]["revise"]),
        (&json!("alpha"), &json!(true))
    );

    // The chat holds a card that opens the view, with the agent's line.
    let card = json!({"kind": "view", "id": id, "title": "Review queue"});
    let pointing: Vec<Value> = history(&core, "/agents/alpha/talk")
        .await
        .into_iter()
        .filter(|message| message["ref"] == card)
        .collect();
    assert_eq!(pointing.len(), 1);
    assert_eq!(pointing[0]["content"], line);
    // The step of the call says what was done and names the view by its title.
    assert_eq!(
        step(&core, "call_make").await,
        ("making_a_view".to_owned(), "Review queue".to_owned())
    );

    // The person opens the same view on an owner device and adds a record.
    let shown = get_json(&core, &format!("/desk/view?id={id}")).await;
    assert_eq!(shown["sources"]["items"], made["sources"]["items"]);
    let base = &shown["sources"]["items"]["version"];
    let add = |base: &Value, title: &str| json!({"id": id, "source": "items", "base": base, "request_id": title, "change": {"add": {"values": {"title": title}}}});
    let (status, by_person) = post_json(
        &core,
        "/desk/view/edit",
        Some(&add(base, "Contract draft")),
        true,
    )
    .await;
    assert_eq!(status, 200, "{by_person}");
    drop(core);

    // The agent, from what it read before the person's change, gets the records as they are now and writes nothing;
    // from the current version it adds its own, and it revises the definition without touching a record.
    let mut renamed = made["definition"].clone();
    renamed["title"] = json!("Reviews");
    let edit = |base: &Value| json!({"do": "edit", "id": id, "source": "items", "base": base, "change": {"add": {"values": {"title": "Cover art"}}}});
    let m = Magpie::start(vec![
        view("call_behind", edit(base)),
        view("call_edit", edit(&by_person["version"])),
        view(
            "call_revise",
            json!({"do": "revise", "id": id, "base": made["version"], "definition": renamed}),
        ),
        text("Done."),
    ]);
    let core = Core::start_with_args(&db, &m, &args);
    // The person's message names the view by a part of its own.
    let parts = json!([{"type": "text", "text": "Add the cover art and call it Reviews."}, {"type": "reference", "kind": "view", "target": id}]);
    talk_parts(&core, "alpha", parts).await;
    let requests = m.requests();
    assert!(
        joined(&requests[0]).contains(&format!("@view:{id}")),
        "{}",
        joined(&requests[0])
    );
    let last = requests.last().unwrap();
    let behind = tool_result(last, "call_behind");
    assert!(
        behind["error"].as_str().unwrap().starts_with("conflict"),
        "{behind}"
    );
    assert_eq!(behind["current"]["records"], json!([by_person["record"]]));
    assert_eq!(
        tool_result(last, "call_edit")["record"]["title"],
        "Cover art"
    );
    assert_eq!(
        tool_result(last, "call_revise")["definition"]["title"],
        "Reviews"
    );
    let shown = get_json(&core, &format!("/desk/view?id={id}")).await;
    let titles: Vec<&Value> = shown["sources"]["items"]["records"]
        .as_array()
        .unwrap()
        .iter()
        .map(|r| &r["title"])
        .collect();
    assert_eq!(
        (titles, &shown["definition"]["title"]),
        (
            vec![&json!("Contract draft"), &json!("Cover art")],
            &json!("Reviews")
        )
    );

    // A goal's conversation takes no reference to a view, and a reference names a view by its id alone.
    let (goal, ..) = open_goal(&s, "alpha", "Tidy the notes", "Cut old entries", &[]).await;
    let named = |target: &str| json!({"parts": [{"type": "text", "text": "Look."}, {"type": "reference", "kind": "view", "target": target}]});
    let (status, refused) = post_json(
        &core,
        &format!("/goals/items/{}/talk", goal.0),
        Some(&named(&id)),
        true,
    )
    .await;
    assert_eq!(
        (status, &refused["error"]["code"]),
        (400, &json!("view_in_item_talk"))
    );
    let (status, refused) = post_json(
        &core,
        "/agents/alpha/talk",
        Some(&named("../view.json")),
        true,
    )
    .await;
    assert_eq!(
        (status, &refused["error"]["code"]),
        (400, &json!("invalid_reference"))
    );
}

/// Three files in the inbox that an accepted run of `goal` left, so the goal's agent may read them.
async fn mixes(s: &Store, git: &Git, goal: GoalId, task: TaskId) -> Vec<Value> {
    let queued = NewRun {
        brief: "go",
        started_by: StartedBy::Plan,
        tool: None,
    };
    let run = shared(s, async |tx| goals::run_queue(tx, task, queued).await)
        .await
        .unwrap();
    let names = ["mix-a.wav", "mix-b.wav", "mix-c.wav"];
    let files: Vec<(String, Vec<u8>)> = names
        .iter()
        .map(|name| (format!("{}/{name}", goal.0), name.as_bytes().to_vec()))
        .collect();
    let by = Author {
        name: "LINA".into(),
        email: "lina@localhost".into(),
    };
    let commit = git
        .commit("inbox", Change::Write(&files), &by, "Mixes")
        .await
        .unwrap();
    for name in names {
        let row = "INSERT INTO goals.artifacts (run_id, name, sha256, bytes, repo, commit) VALUES ($1, $2, '\\x00', 1, 'inbox', $3)";
        exec(s, row, &[&run.0, &name, &commit]).await;
    }
    let accepted =
        "UPDATE goals.runs SET state = 'accepted', verified_by = 'alpha' WHERE run_id = $1";
    exec(s, accepted, &[&run.0]).await;
    files
        .iter()
        .enumerate()
        .map(|(n, (path, _))| json!({"id": format!("mix_{n}"), "repo": "inbox", "path": path}))
        .collect()
}

fn compare(files: &[Value]) -> Value {
    json!({
        "title": "Mix comparison",
        "sources": {
            "mixes": {"kind": "files", "files": files},
            "pick": {"kind": "records", "single": true, "fields": {"chosen": {"type": "item", "of": "mixes"}}},
            "notes": {"kind": "records", "fields": {"item": {"type": "item", "of": "mixes"}, "note": {"type": "text"}}}},
        "layout": [
            {"id": "listen", "kind": "preview", "of": "mixes", "labels": "hidden"},
            {"id": "best", "kind": "choice", "of": "mixes", "one": true, "source": "pick", "key": "chosen"},
            {"id": "remarks", "kind": "memo", "of": "mixes", "source": "notes", "fields": [{"key": "note", "label": "Comment"}]}],
        "actions": {"notes": ["add", "set"], "pick": ["set"]}
    })
}

#[tokio::test]
async fn a_view_over_files_that_exist_keeps_its_choice_and_its_access_rules_across_restarts_and_is_reused_empty()
 {
    let (db, s) = store_agents("view_tool_files", &["alpha", "beta"]).await;
    let args = desk("files");
    // A folder made new: one a build cache brought back holds an inbox left half made.
    let git = Git::new(&args[1], &temp_dir("view-tool-files-home"));
    let args: Vec<&str> = args.iter().map(String::as_str).collect();
    let (goal, _, task) = one_task(&s).await;
    let files = mixes(&s, &git, goal, task).await;
    let (next, ..) = open_goal(&s, "alpha", "Master the single", "Pick the mix", &[]).await;
    let start = |replies: Vec<Reply>| {
        let m = Magpie::start(replies);
        (Core::start_with_args(&db, &m, &args), m)
    };
    let results = |m: &Magpie| m.requests().pop().unwrap();

    // A definition with a part the toolkit lacks is refused by its name, and one of the toolkit is made in the
    // goal's folder over the three files.
    let mut scripted = compare(&files);
    scripted["layout"][0]["script"] = json!("fetch('https://example.com')");
    let line = "Listen and pick the best mix.";
    let (core, m) = start(vec![
        view(
            "call_script",
            json!({"do": "make", "definition": scripted, "line": line}),
        ),
        view(
            "call_make",
            json!({"do": "make", "definition": compare(&files), "goal": goal.0, "line": line}),
        ),
        text("Made."),
    ]);
    talk(&core, "Let me compare the three mixes.").await;
    let script = tool_result(&results(&m), "call_script");
    let refused = script["error"].as_str().unwrap();
    assert!(
        refused.starts_with("unsupported") && refused.contains("script"),
        "{script}"
    );
    let made = tool_result(&results(&m), "call_make");
    let id = made["definition"]["id"].as_str().unwrap().to_owned();
    assert_eq!(made["definition"]["goal"], json!(goal.0));
    assert_eq!(
        made["at"]["path"],
        json!(format!("{}/{id}/view.json", goal.0))
    );
    assert_eq!(
        made["sources"]["mixes"]["files"].as_array().unwrap().len(),
        3
    );
    assert_eq!(
        get_json(&core, "/desk/views").await["views"]
            .as_array()
            .unwrap()
            .len(),
        1,
        "the refused definition left a view"
    );
    drop(core);

    // After a restart the agent saves the choice in one write and makes the same tool for another goal: the new
    // view has the behaviour and none of the files, the choice or the notes.
    let pick = json!({"do": "edit", "id": id, "source": "pick", "base": made["sources"]["pick"]["version"], "change": {"set": {"record": "one", "values": {"chosen": "mix_1"}}}});
    let (core, m) = start(vec![
        call_id("call_lookup", "tool_search", json!({"query": "view"})),
        view("call_pick", pick),
        view(
            "call_reuse",
            json!({"do": "reuse", "id": id, "goal": next.0, "line": "The same comparison for the single."}),
        ),
        text("Done."),
    ]);
    talk(
        &core,
        "The second one. And make me the same for the single.",
    )
    .await;
    assert_eq!(
        tool_result(&results(&m), "call_pick")["record"]["chosen"],
        "mix_1"
    );
    let reused = tool_result(&results(&m), "call_reuse");
    assert_ne!(reused["definition"]["id"], made["definition"]["id"]);
    assert_eq!(
        (
            &reused["definition"]["goal"],
            &reused["definition"]["layout"]
        ),
        (&json!(next.0), &made["definition"]["layout"])
    );
    assert_eq!(reused["sources"]["mixes"]["files"], json!([]));
    assert_eq!(reused["sources"]["pick"]["records"], json!([{"id": "one"}]));
    assert_eq!(reused["sources"]["notes"]["records"], json!([]));
    assert_eq!(tool_result(&results(&m), "call_lookup")["name"], "view");
    // The conversation holds a card that opens the new view, with the agent's sentence for it.
    let card = json!({"kind": "view", "id": reused["definition"]["id"], "title": "Mix comparison"});
    let pointing: Vec<Value> = history(&core, "/agents/alpha/talk")
        .await
        .into_iter()
        .filter(|message| message["ref"] == card)
        .collect();
    assert_eq!(pointing.len(), 1);
    assert_eq!(
        pointing[0]["content"],
        "The same comparison for the single."
    );
    // What the person reads of the two calls: what was done, and for the new view the agent's own sentence. Never
    // the id of a view or the place of a file.
    assert_eq!(
        step(&core, "call_pick").await,
        ("changing_a_view".to_owned(), String::new())
    );
    assert_eq!(
        step(&core, "call_reuse").await,
        (
            "making_a_view".to_owned(),
            "The same comparison for the single.".to_owned()
        )
    );
    drop(core);

    // The owner allows beta the notes alone, from an owner device: not the definition, not a mix, not the choice.
    let notes: FileRef =
        serde_json::from_value(made["definition"]["sources"]["notes"]["file"].clone()).unwrap();
    let definition: FileRef = serde_json::from_value(made["at"].clone()).unwrap();
    let who = async |core: &Core, file: &FileRef| {
        get_json(
            core,
            &format!("/desk/access?repo={}&path={}", file.repo, file.path),
        )
        .await
    };
    let allow = |file: &FileRef, shown: &Value, can: &str| json!({"repo": file.repo, "path": file.path, "file": shown["file"], "agent": "beta", "can": can});
    let note = |base: &Value, text: &str| json!({"do": "edit", "id": id, "source": "notes", "base": base, "change": {"add": {"values": {"item": "mix_1", "note": text}}}});
    let mut renamed = made["definition"].clone();
    renamed["title"] = json!("Mixes, by beta");
    let revise = json!({"do": "revise", "id": id, "base": made["version"], "definition": renamed});
    let (core, m) = start(vec![
        view("call_open", json!({"do": "open", "id": id})),
        view(
            "call_note",
            note(&made["sources"]["notes"]["version"], "Warmer low end."),
        ),
        view("call_revise", revise.clone()),
        view(
            "call_remove",
            json!({"do": "remove", "id": id, "base": made["version"]}),
        ),
        view(
            "call_copy",
            json!({"do": "reuse", "id": id, "line": "Mine now."}),
        ),
        text("Noted."),
    ]);
    let before = who(&core, &notes).await;
    let held: Vec<(&Value, &Value, &Value)> = before["agents"]
        .as_array()
        .unwrap()
        .iter()
        .map(|a| (&a["agent"], &a["can"], &a["by"]))
        .collect();
    assert_eq!(held, [(&json!("alpha"), &json!("edit"), &json!("core"))]);
    let (status, refused) = post_json(
        &core,
        "/desk/access/allow",
        Some(&allow(&notes, &before, "edit")),
        false,
    )
    .await;
    assert_eq!(
        (status, &refused["error"]["code"]),
        (403, &json!("not_owner_device"))
    );
    assert_eq!(who(&core, &notes).await, before);
    let (status, allowed) = post_json(
        &core,
        "/desk/access/allow",
        Some(&allow(&notes, &before, "edit")),
        true,
    )
    .await;
    assert_eq!(
        (status, allowed),
        (200, json!({"agent": "beta", "can": "edit"}))
    );
    talk_agent(&core, "beta", "Leave a note on the second mix.").await;
    let seen = tool_result(&results(&m), "call_open");
    assert_eq!(
        seen["sources"]
            .as_object()
            .unwrap()
            .keys()
            .collect::<Vec<_>>(),
        ["notes"]
    );
    assert_eq!(
        (&seen["part"]["layout"], &seen["can"]),
        (
            &json!([]),
            &json!({"revise": false, "sources": {"notes": ["read", "add", "set"]}})
        )
    );
    // Of the notes it gets what it needs to work on them: the fields and what each takes. Not the source a field
    // points into, which it was not allowed, and not where the notes are kept in the Desk.
    assert_eq!(
        seen["part"]["sources"]["notes"],
        json!({"kind": "records", "fields": {"item": {"type": "item"}, "note": {"type": "text"}}})
    );
    let (told, folder) = (seen.to_string(), goal.0.to_string());
    let hidden = [
        "mix-a.wav",
        "view.json",
        "pick",
        "mixes",
        "definition",
        "alpha",
    ];
    for hidden in hidden
        .into_iter()
        .chain([folder.as_str(), "notes.json", "\"path\"", "\"repo\""])
    {
        assert!(!told.contains(hidden), "beta was told of {hidden}: {told}");
    }
    let noted = tool_result(&results(&m), "call_note");
    assert_eq!(noted["record"]["note"], "Warmer low end.");
    // An allowance to edit a source is no way to the definition: beta revises, removes and copies nothing.
    for call in ["call_revise", "call_remove", "call_copy"] {
        assert_eq!(
            tool_result(&results(&m), call),
            json!({"error": "no view has this id"}),
            "{call}"
        );
    }
    drop(core);

    // The owner takes the notes back: beta's next edit, from what it read before, writes nothing and learns
    // nothing, and the note stays.
    let (core, m) = start(vec![
        view("call_late", note(&noted["version"], "Too bright.")),
        view("call_after", json!({"do": "open", "id": id})),
        text("I may not."),
    ]);
    let taken = json!({"repo": notes.repo, "path": notes.path, "agent": "beta"});
    for revoked in [true, false] {
        let (status, answer) = post_json(&core, "/desk/access/revoke", Some(&taken), true).await;
        assert_eq!((status, answer), (200, json!({"revoked": revoked})));
    }
    talk_agent(&core, "beta", "Add another note.").await;
    for call in ["call_late", "call_after"] {
        assert_eq!(
            tool_result(&results(&m), call),
            json!({"error": "no view has this id"}),
            "{call}"
        );
    }
    let shown = get_json(&core, &format!("/desk/view?id={id}")).await;
    assert_eq!(
        shown["sources"]["notes"]["records"],
        json!([noted["record"]])
    );
    assert_eq!(
        shown["sources"]["pick"]["records"],
        json!([{"id": "one", "chosen": "mix_1"}])
    );
    drop(core);

    // Even allowed to edit the file of the definition itself, beta does not revise the view, and cannot write
    // that file as a source of a view of its own. The definition stays as its agent left it.
    let mut own = queue("Mine");
    own["sources"]["items"]["file"] = json!({"repo": definition.repo, "path": definition.path});
    let (core, m) = start(vec![
        view("call_revise_again", revise),
        view(
            "call_own",
            json!({"do": "make", "definition": own, "line": "A list of mine."}),
        ),
        text("I may not."),
    ]);
    let before = who(&core, &definition).await;
    let (status, _) = post_json(
        &core,
        "/desk/access/allow",
        Some(&allow(&definition, &before, "edit")),
        true,
    )
    .await;
    assert_eq!(status, 200);
    talk_agent(&core, "beta", "Rename the view.").await;
    assert_eq!(
        tool_result(&results(&m), "call_revise_again"),
        json!({"error": "only the agent a view belongs to revises or removes it"})
    );
    assert!(
        tool_result(&results(&m), "call_own")["error"]
            .as_str()
            .unwrap()
            .starts_with("invalid")
    );
    let shown = get_json(&core, &format!("/desk/view?id={id}")).await;
    assert_eq!(
        (&shown["version"], &shown["definition"]["title"]),
        (&made["version"], &json!("Mix comparison"))
    );
}
