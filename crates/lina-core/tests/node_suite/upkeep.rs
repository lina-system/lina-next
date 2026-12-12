//! Coding-tool upkeep, sandbox failure, unconfined mode, and web-search gating tests (lina#1150).

use std::fs;
use std::path::PathBuf;

use lina_core::goals::RunId;
use lina_core::nodes::{self, MachineId};
use lina_core::store::{AgentId, Store};
use serde_json::{Value, json};

use super::lina_node::{self, Runner};
use super::server::TOKEN;
use super::{Harness, LEASE, TaskOpts, eventually, queue_one, run_state, shared};

const UPKEEP: &str = "#!/bin/sh
here=$(dirname \"$0\")
case \"$1\" in
--version) cat \"$here/version\"; exit 0;;
update) if [ -e \"$here/release\" ] && [ ! -e \"$here/updated\" ]; then echo 2 > \"$here/version\"; touch \"$here/broken\" \"$here/updated\"; fi; exit 0;;
esac
if [ -e \"$here/broken\" ]; then echo 'not signed in' >&2; exit 1; fi
echo \"args: $*\"
exec /bin/sh -e
";

/// A tool a vendor can break behind the node's back: it runs like any tool until a `broken` file appears next to it.
const BREAKS_WHEN_TOLD: &str = "#!/bin/sh
here=$(dirname \"$0\")
[ \"$1\" = --version ] && { cat \"$here/version\"; exit 0; }
if [ -e \"$here/broken\" ]; then echo 'not signed in' >&2; exit 1; fi
exec \"$here/stand-in\" \"$@\"
";

const SHIM_OF_A_GONE_TOOL: &str = "#!/bin/sh\nexec \"$(dirname \"$0\")/gone/claude\" \"$@\"\n";
const MACOS_SHIM_OF_A_GONE_TOOL: &str = "#!/bin/sh\necho \"$0: line 2: exec: $(dirname \"$0\")/gone/cursor-agent: cannot execute: No such file or directory\" >&2\nexit 126\n";
const NO_SANDBOX: &str = "#!/bin/sh
[ \"$1\" = --version ] && { echo 1; exit 0; }
echo \"args: $*\"
case \" $* \" in *' --sandbox enabled '*) echo 'Error: Sandbox mode is enabled but not available on this system.' >&2; exit 1;; esac
brief=$2
exec /bin/sh -ec \"${brief%%Rules of this run:*}\"
";
const WEB_GATED: &str = "#!/bin/sh
[ \"$1\" = --version ] && { echo 1; exit 0; }
case \" $* \" in
  *' --allowedTools WebSearch,WebFetch '*|*' web_search=\"live\" '*) echo 'web: allowed';;
  *) echo 'web: refused';;
esac
exec \"$(dirname \"$0\")/stand-in\" \"$@\"
";

async fn queued_with(store: &Store, tool: &str, brief: &str) -> RunId {
    let opts = TaskOpts {
        title: tool,
        purpose: tool,
        done_when: "it is done",
        brief,
        tool: Some(tool),
        ..Default::default()
    };
    queue_one(store, tool, opts).await.2
}

async fn reaches_checking(store: &Store, run: RunId) {
    eventually("run never ended", async || {
        matches!(
            run_state(store, run).await.as_str(),
            "checking" | "unverified"
        )
        .then_some(())
    })
    .await;
}

async fn tools_map(store: &Store, machine: MachineId) -> Value {
    shared(store, async |tx| {
        let t: String = tx
            .query_one(
                "SELECT tools::text FROM public.nodes WHERE node_id = $1",
                &[&machine.0],
            )
            .await?
            .get(0);
        Ok(serde_json::from_str(&t).unwrap())
    })
    .await
}

async fn tool_todos(store: &Store) -> i64 {
    shared(store, async |tx| {
        Ok(tx
            .query_one(
                "SELECT count(*) FROM goals.todos WHERE starts_with(once_key, 'tool:')",
                &[],
            )
            .await?
            .get(0))
    })
    .await
}

async fn tool_entry(store: &Store, name: &str) -> Option<Value> {
    let machines = shared(store, async |tx| nodes::machines(tx).await).await;
    let tools = serde_json::to_value(&machines[0]).unwrap()["tools"].clone();
    tools
        .as_array()
        .unwrap()
        .iter()
        .find(|r| r["name"] == name)
        .cloned()
}

/// The nodes screen's own read: the node named `name` as `GET /nodes` answers it.
async fn on_the_screen(h: &Harness, name: &str) -> Value {
    let read: Value = reqwest::Client::new()
        .get(format!("{}/api/lina/nodes", lina_node::base(&h.core)))
        .header("x-lina-token", TOKEN)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    read["nodes"]
        .as_array()
        .unwrap()
        .iter()
        .find(|n| n["name"] == name)
        .cloned()
        .unwrap_or_else(|| panic!("no {name} on the screen: {read}"))
}

/// Everything that would put a question or a card in front of the person: to-dos, the items of the board, and
/// messages in the keeper's conversation with them.
async fn asked_of_the_person(h: &Harness) -> (i64, Vec<String>, i64) {
    let todos = shared(&h.store, async |tx| {
        Ok(tx
            .query_one("SELECT count(*) FROM goals.todos", &[])
            .await?
            .get(0))
    })
    .await;
    let items: Value = reqwest::Client::new()
        .get(format!("{}/api/lina/goals/items", lina_node::base(&h.core)))
        .header("x-lina-token", TOKEN)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let kinds = items["items"]
        .as_array()
        .unwrap()
        .iter()
        .map(|i| i["kind"].as_str().unwrap().to_owned())
        .collect();
    let messages = h
        .store
        .scoped(&AgentId::new("alpha"), async |tx| {
            Ok(tx
                .query_one(
                    "SELECT count(*) FROM talk.messages m JOIN talk.conversations c
                        ON m.conversation_id = c.conversation_id::text
                     WHERE c.agent_id = 'alpha' AND c.kind = 'app'",
                    &[],
                )
                .await?
                .get(0))
        })
        .await
        .unwrap();
    (todos, kinds, messages)
}

async fn facts_of(store: &Store, machine: MachineId) -> Value {
    eventually("no facts reported", async || {
        let f: Value = shared(store, async |tx| {
            Ok(tx
                .query_one(
                    "SELECT facts FROM public.nodes WHERE node_id = $1",
                    &[&machine.0],
                )
                .await?
                .get(0))
        })
        .await;
        (f != json!({})).then_some(f)
    })
    .await
}

async fn shown_unconfined(store: &Store, name: &str) -> Vec<String> {
    shared(store, async |tx| {
        Ok(nodes::machines(tx)
            .await?
            .into_iter()
            .find(|m| m.name == name)
            .unwrap()
            .unconfined)
    })
    .await
}

async fn setup_upkeep(
    db_name: &str,
    machine: &str,
    tools: &[(&str, &str)],
    flags: &[&str],
    unconfined: bool,
) -> (Harness, MachineId, PathBuf, Runner) {
    let h = Harness::with_args(db_name, &["--lease", LEASE]).await;
    let (id, token) = h.join(machine).await;
    let bin = h.dir("bin");
    fs::create_dir_all(&bin).unwrap();
    for (name, script) in tools {
        lina_node::install(&bin, name, script);
    }
    let folder = h.dir("machine");
    let runner = if unconfined {
        Runner::start_unconfined(&folder, &h.core, &token, &bin)
    } else {
        Runner::start(&folder, &h.core, &token, 2, &bin, flags)
    };
    (h, id, bin, runner)
}

#[tokio::test]
async fn a_tool_that_fails_its_proof_after_an_update_takes_no_runs_and_opens_no_todo_until_it_passes()
 {
    let (h, machine, bin, _runner) = setup_upkeep(
        "tool_upkeep",
        "upkeep",
        &[("claude", UPKEEP), ("codex", lina_node::STAND_IN)],
        &["--update-every", "2", "--retry-every", "1"],
        false,
    )
    .await;
    fs::write(bin.join("version"), "1\n").unwrap();

    let first = queued_with(&h.store, "claude", "true").await;
    reaches_checking(&h.store, first).await;
    assert_eq!(tool_todos(&h.store).await, 0);

    fs::write(bin.join("release"), "").unwrap();
    let failing = eventually("claude did not fail", async || {
        let r = tool_entry(&h.store, "claude").await?;
        let o = tools_map(&h.store, machine).await;
        (r["state"] == "failing" && o.get("claude").is_none()).then_some(r)
    })
    .await;
    assert_eq!(
        (
            &failing["failure"]["kind"],
            &failing["failure"]["exitCode"],
            &failing["failure"]["tail"]
        ),
        (&json!("no_token"), &json!(1), &json!("not signed in"))
    );
    let since = failing["failure"]["since"].as_i64().unwrap();
    eventually("codex did not return", async || {
        tools_map(&h.store, machine).await.get("codex").map(|_| ())
    })
    .await;

    let held = queued_with(&h.store, "claude", "true").await;
    let other = queued_with(&h.store, "codex", "true").await;
    reaches_checking(&h.store, other).await;
    h.polls(machine, 2).await;
    assert_eq!(h.run_state(held).await, "queued");
    assert_eq!(
        tool_entry(&h.store, "claude").await.unwrap()["failure"]["since"],
        since
    );
    assert_eq!(tool_todos(&h.store).await, 0);

    fs::remove_file(bin.join("broken")).unwrap();
    reaches_checking(&h.store, held).await;
    let passing = eventually("claude did not pass", async || {
        let r = tool_entry(&h.store, "claude").await?;
        (r["state"] == "passing").then_some(r)
    })
    .await;
    assert_eq!(passing["failure"], Value::Null);
    assert_eq!(tool_todos(&h.store).await, 0);
}

/// The vendor's own updater breaks the tool while a run is on it: the run ends on the version it had, the node takes
/// no new run on the broken tool, the nodes screen carries the failure, and the person is asked nothing.
#[tokio::test]
async fn a_tool_that_breaks_while_a_run_is_on_it_lets_the_run_end_and_shows_in_the_nodes_status_alone()
 {
    let (h, machine, bin, _runner) = setup_upkeep(
        "tool_breaks_mid_run",
        "upkeep",
        &[
            ("claude", BREAKS_WHEN_TOLD),
            ("stand-in", lina_node::STAND_IN),
            ("codex", lina_node::STAND_IN),
        ],
        &["--retry-every", "1"],
        false,
    )
    .await;
    fs::write(bin.join("version"), "1\n").unwrap();
    let (started, finish) = (bin.join("started"), bin.join("finish"));
    let brief = format!(
        "touch {}\nuntil [ -e {} ]; do sleep 0.2; done\nprintf 'result: done\\nstands: The work is done.\\nnext: Nothing.\\n' > RESULT.md\n",
        started.display(),
        finish.display()
    );

    // The run is on the tool once the tool reads the brief; a run the node has only taken would start on the broken one.
    let running = queued_with(&h.store, "claude", &brief).await;
    eventually("the run never started", async || {
        started.exists().then_some(())
    })
    .await;
    assert_eq!(run_state(&h.store, running).await, "running");
    assert_eq!(on_the_screen(&h, "upkeep").await["running"], 1);

    fs::write(bin.join("version"), "2\n").unwrap();
    fs::write(bin.join("broken"), "").unwrap();
    let shown = eventually("the screen never showed the failure", async || {
        let node = on_the_screen(&h, "upkeep").await;
        let claude = node["tools"]
            .as_array()?
            .iter()
            .find(|r| r["name"] == "claude" && r["state"] == "failing")?
            .clone();
        Some(claude)
    })
    .await;
    assert_eq!(
        (&shown["failure"]["kind"], &shown["failure"]["tail"]),
        (&json!("no_token"), &json!("not signed in"))
    );
    assert!(tools_map(&h.store, machine).await.get("claude").is_none());

    let held = queued_with(&h.store, "claude", "true").await;
    let other = queued_with(&h.store, "codex", "true").await;
    reaches_checking(&h.store, other).await;
    h.polls(machine, 2).await;
    assert_eq!(h.run_state(held).await, "queued");
    assert_eq!(h.run_state(running).await, "running");

    fs::write(&finish, "").unwrap();
    let (_, exit_code, result, _) = h.reaches(running, "unverified").await;
    assert_eq!(exit_code, Some(0));
    assert_eq!(
        result.as_deref(),
        Some("result: done\nstands: The work is done.\nnext: Nothing.\n")
    );
    h.polls(machine, 2).await;
    assert_eq!(h.run_state(held).await, "queued");
    let claude = on_the_screen(&h, "upkeep").await["tools"]
        .as_array()
        .unwrap()
        .iter()
        .find(|r| r["name"] == "claude")
        .cloned()
        .unwrap();
    assert_eq!(claude["state"], "failing");

    let (todos, kinds, messages) = asked_of_the_person(&h).await;
    assert_eq!((todos, messages), (0, 0));
    assert!(
        kinds.iter().all(|k| k != "todo"),
        "the board holds {kinds:?}"
    );
}

#[tokio::test]
async fn on_a_fresh_store_a_tool_that_is_not_on_the_machine_is_in_neither_list_and_opens_nothing() {
    let (h, machine, _, _runner) = setup_upkeep(
        "tool_upkeep_gone",
        "gone",
        &[
            ("claude", SHIM_OF_A_GONE_TOOL),
            ("cursor-agent", MACOS_SHIM_OF_A_GONE_TOOL),
            ("codex", lina_node::STAND_IN),
        ],
        &[],
        false,
    )
    .await;

    eventually("codex missing", async || {
        tools_map(&h.store, machine).await.get("codex").map(|_| ())
    })
    .await;
    h.polls(machine, 2).await;
    let offered = tools_map(&h.store, machine).await;
    assert!(offered.get("claude").is_none() && offered.get("cursor").is_none());
    let (failing, raised) = h
        .shared(async |tx| {
            let f: String = tx
                .query_one(
                    "SELECT failing::text FROM public.nodes WHERE node_id = $1",
                    &[&machine.0],
                )
                .await?
                .get(0);
            let r: i64 = tx
                .query_one("SELECT count(*) FROM goals.todos", &[])
                .await?
                .get(0);
            Ok((f, r))
        })
        .await;
    assert_eq!(
        (serde_json::from_str::<Value>(&failing).unwrap(), raised),
        (json!({}), 0)
    );
    let tools = h
        .shared(async |tx| {
            Ok(serde_json::to_value(&nodes::machines(tx).await?[0]).unwrap()["tools"].clone())
        })
        .await;
    assert!(
        tools
            .as_array()
            .unwrap()
            .iter()
            .all(|r| r["name"] != "claude" && r["name"] != "cursor"),
        "{tools}"
    );
}

#[tokio::test]
async fn a_tool_whose_sandbox_cannot_start_fails_its_proof_for_that_reason_and_takes_no_run() {
    let (h, machine, _, _runner) = setup_upkeep(
        "tool_confined",
        "confined",
        &[
            ("cursor-agent", NO_SANDBOX),
            ("claude", lina_node::STAND_IN),
        ],
        &[],
        false,
    )
    .await;

    let failing = eventually("cursor did not fail", async || {
        let r = tool_entry(&h.store, "cursor").await?;
        let o = tools_map(&h.store, machine).await;
        (o.get("claude").is_some() && r["state"] == "failing").then_some(r)
    })
    .await;
    assert!(tools_map(&h.store, machine).await.get("cursor").is_none());
    assert_eq!(
        (&failing["failure"]["kind"], &failing["failure"]["exitCode"]),
        (&json!("sandbox"), &json!(1))
    );
    assert_eq!(
        failing["failure"]["tail"],
        "Error: Sandbox mode is enabled but not available on this system."
    );

    let held = queued_with(&h.store, "cursor", "true").await;
    h.polls(machine, 2).await;
    assert_eq!(h.run_state(held).await, "queued");
    assert_eq!(tool_todos(&h.store).await, 0);
    assert!(
        facts_of(&h.store, machine)
            .await
            .get("unconfined")
            .is_none()
    );
    assert!(shown_unconfined(&h.store, "confined").await.is_empty());
}

#[tokio::test]
async fn a_machine_joined_unconfined_runs_such_a_tool_without_its_sandbox_and_says_so() {
    let (h, machine, _, _runner) = setup_upkeep(
        "tool_unconfined",
        "unconfined",
        &[("cursor-agent", NO_SANDBOX)],
        &[],
        true,
    )
    .await;
    let folder = h.dir("machine");
    let run = queued_with(&h.store, "cursor", "true").await;
    reaches_checking(&h.store, run).await;
    let logs: String = fs::read_dir(folder.join("tasks"))
        .unwrap()
        .map(|t| fs::read_to_string(t.unwrap().path().join("log.txt")).unwrap_or_default())
        .collect();
    assert!(
        logs.contains("--force --sandbox disabled") && !logs.contains("--sandbox enabled"),
        "{logs}"
    );
    let unconfined = eventually("unconfined missing", async || {
        facts_of(&h.store, machine).await.get("unconfined").cloned()
    })
    .await;
    assert_eq!(unconfined, json!(["cursor"]));
    assert_eq!(shown_unconfined(&h.store, "unconfined").await, ["cursor"]);
    assert_eq!(
        tool_entry(&h.store, "cursor").await.unwrap()["state"],
        "passing"
    );
}

#[tokio::test]
async fn a_run_without_its_tools_sandbox_changes_only_its_own_folders() {
    let (h, _, _, _runner) = setup_upkeep(
        "tool_held",
        "held",
        &[("cursor-agent", NO_SANDBOX)],
        &[],
        true,
    )
    .await;
    let folder = h.dir("machine");
    let brief = "printf in > inside.txt; printf state > \"$HOME/.cursor/state.txt\"; printf out > \"$HOME/outside.txt\" || echo refused-outside";
    let run = queued_with(&h.store, "cursor", brief).await;
    reaches_checking(&h.store, run).await;
    let task = fs::read_dir(folder.join("tasks"))
        .unwrap()
        .next()
        .unwrap()
        .unwrap()
        .path();
    let log = fs::read_to_string(task.join("log.txt")).unwrap();
    assert!(log.contains("refused-outside"), "{log}");
    let home = lina_node::home(&folder);
    assert!(!home.join("outside.txt").exists());
    assert_eq!(
        fs::read_to_string(task.join("work/inside.txt")).unwrap(),
        "in"
    );
    assert_eq!(
        fs::read_to_string(home.join(".cursor/state.txt")).unwrap(),
        "state"
    );
}

#[tokio::test]
async fn a_run_reads_the_web_with_its_tools_own_search_and_fetch_unasked() {
    let (h, _, _, _runner) = setup_upkeep(
        "tool_web",
        "web",
        &[
            ("claude", WEB_GATED),
            ("codex", WEB_GATED),
            ("stand-in", lina_node::STAND_IN),
        ],
        &[],
        false,
    )
    .await;
    let folder = h.dir("machine");
    for tool in ["claude", "codex"] {
        let run = queued_with(&h.store, tool, "true").await;
        reaches_checking(&h.store, run).await;
    }
    let logs: Vec<String> = fs::read_dir(folder.join("tasks"))
        .unwrap()
        .map(|t| fs::read_to_string(t.unwrap().path().join("log.txt")).unwrap())
        .collect();
    assert_eq!(logs.len(), 2);
    for log in logs {
        assert!(log.contains("web: allowed"), "{log}");
    }
}
