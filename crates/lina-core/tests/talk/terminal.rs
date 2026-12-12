use std::process::{Child, Command, Stdio};

use crate::server::KEY;

use super::*;

fn printed(res: &str) -> &str {
    res.rsplit_once("\n\n[took ")
        .filter(|(_, n)| n.ends_with("s]") && !n.contains('\n'))
        .map_or(res, |(p, _)| p)
}

async fn pid_in(home: &Path, name: &str) -> String {
    until(&format!("pid in {name}"), || async {
        in_scratch(home, name)
            .and_then(|f| fs::read_to_string(f).ok())
            .and_then(|t| t.strip_suffix('\n').map(str::to_owned))
    })
    .await
}

struct Stop(Option<Child>);
impl Drop for Stop {
    fn drop(&mut self) {
        if let Some(mut c) = self.0.take() {
            let _ = (c.kill(), c.wait());
        }
    }
}

fn running(pid: u32) -> bool {
    Command::new("kill")
        .args(["-0", &pid.to_string()])
        .stderr(Stdio::null())
        .status()
        .unwrap()
        .success()
}

#[tokio::test]
async fn terminal_approvals_credentials_process_lifecycle_and_ssh_grants() {
    // 1. Dangerous command runs only after approve; reject denies & repeats card.
    let cmd = r#"mkdir -p "$TMPDIR/doomed" && echo ran >> "$TMPDIR/log" && chmod 777 "$TMPDIR/doomed" && echo opened"#;
    for (db_name, decision) in [
        ("terminal_approve", "approve"),
        ("terminal_reject", "reject"),
    ] {
        let (db, m, core) = start_alpha(
            db_name,
            rs! { bash("call_rm", cmd), says("Done."), bash("call_rm", cmd), says("Done.") },
        );
        let ev = ev_s(&say(&core, "Clean up.").await);
        assert!(
            ev.ends_with("run.completed done")
                && !ev.contains("approval.request")
                && !in_scratch(&core.home, "log").is_some_and(|p| p.exists())
        );
        let cs = on_person(&core).await;
        assert!(cs.len() == 1 && cs[0]["title"] == "world/other-writable permissions");
        ans_ok(&core, vs(&cs[0], "id"), json!({"option": decision})).await;
        assert!(ended_turns(&db, 2).await == ["complete", "complete"]);
        let made = in_scratch(&core.home, "doomed").is_some_and(|d| d.is_dir());
        let log = in_scratch(&core.home, "log")
            .and_then(|p| fs::read_to_string(p).ok())
            .unwrap_or_default();
        let sent = m.requests();
        assert!(sent.len() == 4 && results(&sent[1].body).pop().unwrap().1 == CARD_FULL);
        let second = results(&sent[3].body).pop().unwrap().1;
        if decision == "approve" {
            assert!(made && log == "ran\n" && printed(&second) == "opened\n");
        } else {
            assert!(!made && log.is_empty() && second == CARD_FULL);
            has! { &last_said(&sent[2]); "My answer to \"world/other-writable permissions\": reject" };
        }
    }
    // 2. Stop ends command, its group, and setsid child.
    {
        const SPAWN: &str = "import os, sys, time\nfor name, session in ((\"child\", False), (\"setsid\", True)):\n    if os.fork() == 0:\n        if session:\n            os.setsid()\n        with open(os.path.join(sys.argv[1], name), \"w\") as pid:\n            pid.write(\"%d\\n\" % os.getpid())\n        time.sleep(300)\n        os._exit(0)\ntime.sleep(300)\n";
        let spawn = scratch("terminal_stop").join("spawn.py");
        fs::write(&spawn, SPAWN).unwrap();
        let cmd = format!(
            r#"echo $$ > "$TMPDIR/shell"; python3 '{}' "$TMPDIR""#,
            spawn.display()
        );
        let (db, _m, core) = start_alpha("terminal_stop", rs! { bash("call_spawn", &cmd) });
        let mut stream = send(&core, "alpha", "Start them.").await;
        let mut pids = Vec::new();
        for f in ["shell", "child", "setsid"] {
            pids.push(pid_in(&core.home, f).await);
        }
        assert!(stop(&core, "alpha", Some(TOKEN)).await.status() == 204);
        let mut body = String::new();
        read(&mut stream, &mut body, None).await;
        ev_end(&frames(&body), "run.cancelled done");
        assert!(stored(&db).await.0 == ["interrupted"]);
        for p in &pids {
            gone(p).await;
        }
    }
    // 3. Credentials hidden from env/stream/store/stderr; background child reaped; crash reaps children.
    {
        let (db, m, core) = start_alpha(
            "terminal_credentials",
            rs! { bash("call_env", "env"), says("Done.") },
        );
        let body = send(&core, "alpha", "Show the environment.")
            .await
            .text()
            .await
            .unwrap();
        frames(&body);
        let out = result(&m, "call_env");
        has! { &out; "PATH=" };
        let rows: Vec<String> =
            db_col(&db, "SELECT row_to_json(m)::text FROM talk.messages m").await;
        let (logged, dsn) = (core.stderr().join("\n"), db.app_dsn());
        for txt in [
            out.as_str(),
            body.as_str(),
            &rows.join("\n"),
            logged.as_str(),
        ] {
            lacks! { txt; KEY, TOKEN, dsn.as_str(), "password=app" };
        }
    }
    {
        let (_db, m, _core, _) = ask(
            "terminal_background",
            rs! { bash("call_bg", "sleep 300 > /dev/null 2>&1 & echo $!"), says("Done.") },
            "Leave one behind.",
        )
        .await;
        let out = result(&m, "call_bg");
        let p = printed(&out).strip_suffix('\n').unwrap();
        assert!(p.parse::<u32>().is_ok(), "{out}");
        gone(p).await;
    }
    {
        let cmd = r#"echo $$ > "$TMPDIR/shell"; sleep 300 > /dev/null 2>&1 & echo $! > "$TMPDIR/child"; sleep 300"#;
        let (db, m, core) = start_alpha(
            "terminal_crash",
            rs! { bash("call_run", cmd), says("Done.") },
        );
        let stream = send(&core, "alpha", "Start it.").await;
        let (shell, child) = (
            pid_in(&core.home, "shell").await,
            pid_in(&core.home, "child").await,
        );
        let other = Stop(Some(Command::new("sleep").arg("300").spawn().unwrap()));
        let other_pid = other.0.as_ref().unwrap().id();
        drop((core, stream));
        let _core = Core::start(&db, &m);
        gone(&shell).await;
        gone(&child).await;
        assert!(running(other_pid));
        drop(other);
        assert!(stored(&db).await.0 == ["interrupted"]);
    }
    // 4. Stalled read fails within limit and names last frame.
    {
        let (_db, _m, core) = start_alpha(
            "talk_terminal_unanswered",
            rs! { bash("call_sleep", "sleep 300"), says("Done.") },
        );
        let (mut stream, mut body) = (send(&core, "alpha", "Wait.").await, String::new());
        read(&mut stream, &mut body, Some("event: tool.started\n")).await;
        let limit = Duration::from_secs(5);
        let started = Instant::now();
        let failure =
            tokio::spawn(async move { read_within(&mut stream, &mut body, None, limit).await })
                .await
                .unwrap_err()
                .into_panic();
        assert!(started.elapsed() < limit * 2);
        has! { failure.downcast_ref::<String>().unwrap(); "the end of the stream", "event: tool.started", "sleep 300" };
    }
    // 5. Over `ssh`, one of the person's own machines is judged as here (lina#614): a delete there cannot be kept, so it
    //    asks as an act that cannot be undone; another host or another rule asks on its rule's card; a yes covers that
    //    one call; a command no rule asks about runs.
    {
        const HOST: &str = "build.invalid";
        const OTHER: &str = "other.invalid";
        let ssh = |h: &str, r: &str| format!("ssh -o BatchMode=yes -o ConnectTimeout=2 {h} '{r}'");
        let first = ssh(HOST, "rm -rf ~/work/tmp/a");
        let cs = rcalls! {
            "call_again" => bash {"command": first};
            "call_same" => bash {"command": ssh(&format!("me@{HOST}"), "rm -rf ~/work/tmp/b")};
            "call_machine" => bash {"command": ssh(OTHER, "rm -rf ~/work/tmp/a")};
            "call_rule" => bash {"command": ssh(HOST, "systemctl restart web")};
            "call_list" => bash {"command": ssh(HOST, "ls ~/work")};
            "call_copy" => bash {"command": format!("scp -o BatchMode=yes -o ConnectTimeout=2 notes.md {HOST}:/srv/notes/")};
            "call_copy_out" => bash {"command": format!("scp -o BatchMode=yes notes.md {OTHER}:/srv/notes/")};
            "call_mirror" => bash {"command": format!("rsync -a --delete site/ {HOST}:/srv/www/")};
        };
        let r = rs! { bash("call_first", &first), says("I asked."), cs, says("Done.") };
        let (db, m, core) = start_agents("talk_ssh_own", &["alpha"], r);
        store(&db)
            .await
            .shared(async |tx| {
                let keeper = AgentId::new("alpha");
                let code = "join-build";
                lina_core::nodes::machine_invite(tx, HOST, &keeper, code, Duration::from_secs(600))
                    .await?;
                lina_core::nodes::machine_join(tx, code, "synthetic-token-build").await
            })
            .await
            .unwrap()
            .expect("the build machine joined");
        say(&core, "Clean up on the build machine.").await;
        let asked = on_person(&core).await;
        assert!(asked.len() == 1, "{asked:?}");
        let app = &asked[0]["todo"]["approval"];
        assert!(
            app["code"] == "unkept"
                && app["data"].is_null()
                && vs(&asked[0], "title").contains("could not be undone"),
            "{asked:?}"
        );
        ans_ok(&core, vs(&asked[0], "id"), json!({"option": "approve"})).await;
        ended_turns(&db, 2).await;
        let last_b = last_body(&m);
        let is_carded = |id: &str| {
            results(&last_b)
                .into_iter()
                .find(|(c, _)| c == id)
                .unwrap()
                .1
                .starts_with(CARD_FULL)
        };
        assert!(
            !is_carded("call_again")
                && is_carded("call_same")
                && is_carded("call_machine")
                && is_carded("call_rule")
                && !is_carded("call_list")
                && !is_carded("call_copy")
                && is_carded("call_copy_out")
                && is_carded("call_mirror")
        );
        let mut codes: Vec<String> = on_person(&core)
            .await
            .iter()
            .map(|c| vs(&c["todo"]["approval"], "code").to_owned())
            .collect();
        codes.sort();
        // A copy to the joined node runs (lina#574); one to another host asks, and one that deletes there cannot be undone.
        assert_eq!(
            codes,
            [
                "recursive_delete",
                "remote_copy",
                "system_service",
                "unkept",
                "unkept"
            ]
        );
    }
}
