//! Every operation of the client contract, each served as the files declare, on the real engine: the rows the core
//! serves with a request that succeeds and one that fails, and the operations named as not served yet.

use std::{
    collections::BTreeSet,
    fs::{self, File},
    path::{Path, PathBuf},
    process, thread,
    time::{Duration, Instant, SystemTime},
};

use lina_core::{
    goals::{self, EndedBy, NewRun, StartedBy},
    nodes, permissions,
    scheduler::{RoutineChange, cron},
    store::{AgentId, Store},
    talk,
};
use reqwest::{Method, RequestBuilder};
use serde_json::{Value, json};
use uuid::Uuid;

use super::desk;
use super::magpie_reads::{models, quotas, usage};
use super::server::{self, Core, KEY, OWNER_ADDRESS, TOKEN};
use super::store::{report, revisions};
use super::{
    Answer, FILES, Magpie, NO_ITEM, WAIT, arr, client, contract, eq, etag_of, get, goal, mapv,
    plan, queue_run, seed, send, seq, setup_store, sh, stream_reply, task, todo, url,
};

const NOT_YET: &[(&str, &str, u32)] = &[];
const PUSH_KEY: &str = "AQEBAQEBAQEBAQEBAQEBAQEBAQEBAQEBAQEBAQEBAQE";

fn operations() -> BTreeSet<(String, String)> {
    let ms = ["get", "put", "post", "delete", "patch", "head", "options"];
    let mut ops = BTreeSet::new();
    seq! { for (file, _) in FILES { for (path, item) in contract(file)["paths"].as_object().unwrap() { for m in item.as_object().unwrap().keys() { if ms.contains(&m.as_str()) { ops.insert((file.into(), format!("{} {path}", m.to_uppercase()))); } } } } ops }
}

fn first_line(path: &Path) -> String {
    let deadline = Instant::now() + WAIT;
    loop {
        if let Some((line, _)) = fs::read_to_string(path).unwrap().split_once('\n') {
            return line.to_owned();
        }
        seq! { assert!(Instant::now() < deadline, "lina-core serve wrote no line"); thread::sleep(Duration::from_millis(20)); }
    }
}

#[derive(Default)]
struct Call {
    path: String,
    body: Option<Value>,
    bytes: Option<&'static [u8]>,
    on_newest: bool,
    /// The Desk file whose version (its ETag) the write names; `Some("")` makes a new file.
    read: Option<String>,
    open: bool,
}
fn to(p: impl Into<String>) -> Call {
    Call {
        path: p.into(),
        ..Default::default()
    }
}
fn with(p: impl Into<String>, b: Value) -> Call {
    Call {
        body: Some(b),
        ..to(p)
    }
}
fn bytes(p: impl Into<String>, b: &'static [u8]) -> Call {
    Call {
        bytes: Some(b),
        ..to(p)
    }
}

impl Call {
    fn on_newest(mut self) -> Self {
        seq! { self.on_newest = true; self }
    }
    fn read_first(mut self, file: impl Into<String>) -> Self {
        seq! { self.read = Some(file.into()); self }
    }
    fn making(self) -> Self {
        self.read_first("")
    }
    fn open(mut self) -> Self {
        seq! { self.open = true; self }
    }
    fn req(&self, core: &Core, method: &str) -> RequestBuilder {
        let m = Method::from_bytes(method.as_bytes()).unwrap();
        let r = client()
            .request(m, url(core, &self.path))
            .header("x-forwarded-for", OWNER_ADDRESS)
            .header("x-lina-client", "web");
        match (&self.body, self.bytes) {
            (Some(b), _) => r.json(b),
            (None, Some(bs)) => r.body(bs),
            (None, None) => r,
        }
    }
}

struct Row {
    file: &'static str,
    operation: &'static str,
    succeeds: Call,
    fails: Option<Call>,
}

macro_rules! ops {
    ($($file:literal $op:literal => $ok:expr $(, $err:expr)?;)*) => { vec![$(Row { file: $file, operation: $op, succeeds: $ok, fails: ops!(@opt $($err)?) }),*] };
    (@opt) => { None };
    (@opt $err:expr) => { Some($err) };
}

fn put_file(path: PathBuf, bytes: &[u8]) {
    seq! { fs::create_dir_all(path.parent().unwrap()).unwrap(); fs::write(path, bytes).unwrap(); }
}

async fn run_row(core: &Core, row: &Row, answers: &mut Vec<Answer>) {
    let method = row.operation.split_once(' ').unwrap().0;
    for (ok, call) in [(true, Some(&row.succeeds)), (false, row.fails.as_ref())] {
        let Some(call) = call else { continue };
        let mut req = call.req(core, method);
        seq! {
            if !call.open { let refused = send(call.req(core, method)).await; assert_eq!(refused.status, 401, "{} {}", row.operation, call.path); answers.push(refused); req = req.header("x-lina-token", TOKEN); }
            if call.on_newest { let r = send(to("/settings").req(core, "GET").header("x-lina-token", TOKEN)).await; req = req.header("if-match", etag_of(&r)); }
            match call.read.as_deref() { Some("") => req = req.header("if-none-match", "*"), Some(file) => { let r = send(to(file).req(core, "GET").header("x-lina-token", TOKEN)).await; req = req.header("if-match", etag_of(&r)); } None => {} }
        }
        let ans = send(req).await;
        seq! {
            ans.conforms(row.file, row.operation);
            let range = if ok { 200..300 } else { 400..500 }; assert!(range.contains(&ans.status), "{} {}: {} {}", row.operation, call.path, ans.status, ans.body);
            if row.operation == "GET /goals/items" && ok { let ks: BTreeSet<_> = mapv(arr(&ans.json()["items"]), |i| i["kind"].as_str().unwrap().to_owned()).into_iter().collect(); assert_eq!(ks, BTreeSet::from(["goal", "task", "todo"].map(String::from))); }
            answers.push(ans);
        }
    }
}

/// An owner message that holds one picture, the way the row of a sent picture keeps it.
async fn picture_message(store: &Store, conversation: Uuid, uid: &str) {
    let native = json!({"parts": [
        {"type": "text", "text": "A dot."},
        {"type": "image_url", "image_url": {"url": "data:image/png;base64,aGVsbG8="}},
    ]});
    let q = "INSERT INTO talk.messages (uid, source, agent_id, session_id, conversation_id, role, scope, content, content_sha256, ts, native)
        VALUES ($1, 'agent', 'alpha', $2, $2, 'user', 'agent', 'A dot.', 'x', now(), $3::text::jsonb)";
    store
        .scoped(&AgentId::new("alpha"), async |tx| {
            tx.execute(q, &[&uid, &conversation.to_string(), &native.to_string()])
                .await?;
            Ok(())
        })
        .await
        .unwrap();
}

#[tokio::test]
async fn every_operation_of_the_contract_is_served_as_declared_or_named_as_not_yet() {
    let (database, store) = setup_store("contract").await;
    database.lina_core(&["person", "set", "--lina-agent", "alpha"]);
    let (packed, _) = goal(&store, "alpha", "Pack the bags").await;
    let (goal, conv) = goal(&store, "alpha", "Plan the trip").await;
    let book = plan(&store, goal, &[task("Book the train", None)]).await[0];
    let open_todo = todo(&store, "alpha", Some(goal), "Which day suits you?").await;
    let reopen = todo(&store, "alpha", None, "Buy stamps").await;
    let (garden, _) = seed::goal(&store, "alpha", "Water the plants").await;
    let picture = "msg_picture_000001";
    picture_message(&store, conv, picture).await;
    let water = plan(&store, garden, &[task("Water them", None)]).await[0];
    seq! {
        todo(&store, "alpha", Some(packed), "Which bag?").await;
        report(&store, "alpha", "rep_000000000001", Some(goal.0), false, &[("Trip", "The plan.", "Take the train.")]).await;
        revisions(&database, &[json!({"worker": {"default_runner": "claude"}})]).await;
    }
    let sha256 = lina_core::artifacts::sha256(b"the notes");
    let (notice, pairing, silent) = sh! { store, |tx|
        let alpha = AgentId::new("alpha");
        assert!(goals::todo_close(tx, reopen, Some(""), EndedBy::Person, None).await?);
        let notice = talk::notice_add(tx, &alpha, talk::Notice::Word("The train leaves at nine."), Some(goal.0)).await?;
        seq! { nodes::machine_invite(tx, "box", &alpha, "code", Duration::from_secs(60)).await?; tx.execute("UPDATE public.nodes SET tools = $1 WHERE name = 'box'", &[&json!({"claude": {}})]).await?; }
        let pairing = permissions::pairing_start(tx, "phone", "ABCDEFGHJK", Duration::from_secs(60)).await?;
        let silent = goals::run_queue(tx, water, NewRun { brief: "water", started_by: StartedBy::Plan, tool: None }).await?.unwrap();
        let shed = nodes::machine_invite(tx, "shed", &alpha, "shed-code", Duration::from_secs(60)).await?.unwrap();
        goals::run_claim(tx, shed, &["codex".to_owned()], &[], Duration::ZERO).await?;
        Ok((notice, pairing, silent))
    };
    let run = queue_run(&store, book, None).await;
    sh! { store, |tx|
        tx.execute("INSERT INTO goals.artifacts (run_id, name, sha256, bytes) VALUES ($1, 'notes.md', $2, 9)", &[&run.0, &sha256.as_slice()]).await?;
        Ok(())
    };
    let earlier = plan(&store, garden, &[task("Water them again", None)]).await[0];
    let (pull, judged) = (Uuid::new_v4(), Uuid::new_v4());
    let tip = "0123456789abcdef0123456789abcdef01234567";
    sh! { store, |tx|
        let (branch, link) = (format!("lina/{}", earlier.0), format!("/forge/pulls/{pull}"));
        tx.execute("INSERT INTO goals.pull_requests (pull_request_id, task_id, repo, branch, base, head) VALUES ($1, $2, 'album', $3, 'main', $4)", &[&pull, &earlier.0, &branch, &tip]).await?;
        tx.execute("INSERT INTO goals.runs (run_id, task_id, attempt, brief, started_by, state, cause, verified_by, head, pull_request) VALUES ($1, $2, 1, 'water', 'plan', 'rejected', 'required check red: merges', 'core', $3, $4)", &[&judged, &earlier.0, &tip, &link]).await?;
        for (name, passed, detail) in [("pushed", true, None), ("changes", true, None), ("merges", false, Some("conflicts with main"))] {
            tx.execute("INSERT INTO goals.pull_request_checks (run_id, name, pull_request_id, head, passed, detail) VALUES ($1, $2, $3, $4, $5, $6)", &[&judged, &name, &pull, &tip, &passed, &detail]).await?;
        }
        Ok(())
    };
    let (c, p) = (Some("0 0 1 1 *"), Some("Write down what changed."));
    let ch = RoutineChange {
        cron: c,
        zone: Some("UTC"),
        prompt: p,
        on: None,
    };
    let (alpha, now) = (AgentId::new("alpha"), SystemTime::now().into());
    let yearly = cron::set(&store, &alpha, "yearly", ch, now)
        .await
        .unwrap()
        .unwrap();
    let out = Path::new(env!("CARGO_TARGET_TMPDIR")).join(format!("contract-{}", process::id()));
    let home = out.join("home");
    let st_v = json!({"name": "backup", "ok": true, "line": "done", "at": 1, "stale_after": 60});
    seq! {
        fs::create_dir_all(&out).unwrap();
        put_file(home.join("agents/alpha/assets/avatar.png"), b"\x89PNG\r\n\x1a\n a picture"); put_file(home.join("person/avatar.png"), b"\x89PNG\r\n\x1a\n a picture");
        put_file(lina_core::artifacts::blob(&home, run, &sha256), b"the notes"); put_file(home.join("status/backup.json"), st_v.to_string().as_bytes());
    }
    let undone = {
        let work = out.join("undo");
        put_file(work.join("notes.txt"), b"the notes");
        let kept = home.join(permissions::keep::FOLDER);
        let place = permissions::keep::Place {
            workdir: &work,
            home: None,
            scratch: None,
            kept: &kept,
        };
        let handle = permissions::keep::command("rm notes.txt", &place)
            .unwrap()
            .unwrap();
        fs::remove_file(work.join("notes.txt")).unwrap();
        let after = permissions::keep::prints(&kept, &handle);
        store
            .scoped(&AgentId::new("alpha"), async |tx| {
                let id = permissions::decision::kept(
                    tx,
                    &AgentId::new("alpha"),
                    conv,
                    "rm notes.txt",
                    &[],
                    &handle,
                )
                .await?;
                permissions::decision::settle(tx, id, &after).await?;
                Ok(id)
            })
            .await
            .unwrap()
    };
    let (forge, large_files) = (desk::forge(&out), desk::empty_store().await);
    // A view the Desk holds before the core starts, made as an agent's call makes one.
    let view = {
        let git = lina_core::forge::Git::new(&forge.url, &out.join("seed-home"));
        let access = lina_core::views::access::DeskAccess {
            store: &store,
            forge: &git,
        };
        let inbox = lina_core::views::Place {
            repo: "inbox",
            goal: None,
        };
        lina_core::views::make(&git, &access, "alpha", &inbox, &desk::queue())
            .await
            .unwrap()
    };
    let lina_core::views::Shown::Records { version: vbase, .. } = &view.sources["items"] else {
        panic!("the seeded view has no items");
    };
    let vid = view.definition["id"].as_str().unwrap();
    let vedit = |request: &str| json!({"id": vid, "source": "items", "base": vbase, "request_id": request, "change": {"add": {"values": {"title": "Contract draft", "state": "waiting"}}}});
    let (stdout, stderr) = (out.join("stdout"), out.join("stderr"));
    let hi = || stream_reply("Hello.");
    let mut rs = vec![hi(), hi(), quotas(), usage()];
    rs.extend([models(), models(), quotas(), hi()]);
    let magpie = Magpie::start(rs);
    let mut cmd = server::command(&database, &magpie);
    seq! {
        cmd.args(server::owner_args(&out)).args(["--forge", &forge.url, "--hold", "0", "--large-files", &large_files]);
        cmd.env("LINA_LARGE_FILES_KEY_ID", "synthetic-key-id").env("LINA_LARGE_FILES_SECRET", "synthetic-secret");
        cmd.env("LINA_HOME", &home).env("LINA_PUSH_VAPID_PRIVATE_KEY", PUSH_KEY);
        cmd.stdout(File::create(&stdout).unwrap()).stderr(File::create(&stderr).unwrap());
    }
    let core = Core::listening(cmd.spawn().unwrap(), &first_line(&stdout));
    let push_key = get(&core, "GET /push/key", "/push/key").await.json();
    let ep = "https://fcm.googleapis.com/fcm/send/synthetic";
    let sub = |u: &str| json!({"endpoint": u, "keys": {"p256dh": push_key["publicKey"], "auth": "AAAAAAAAAAAAAAAAAAAAAA"}});
    let runner = json!({"worker": {"runners": {"codex": {"type": "command", "argv": ["codex"]}}}});
    let sha = "9f86d081884c7d659a2feaa0c55ad015a3bf4f1b2b0b822cd15d6c15b0f00a08";
    let (g, p, t, ro, s) = (goal.0, packed.0, open_todo.0, reopen.0, silent.0);
    let (r, n, y, z) = (run.0, notice.0, yearly.0, NO_ITEM);
    let (dp, f1, f2, bus) = (desk::PLAN, &forge.first, &forge.second, b"Take the bus.\n");
    // An allowance names the file the owner's screen showed, so the row sends what the read answered.
    let shown = get(
        &core,
        "GET /desk/access",
        &format!("/desk/access?repo=inbox&path={dp}"),
    )
    .await
    .json();
    let (col, hi) = (
        json!({"color": "#112233"}),
        json!({"parts": [{"type": "text", "text": "Hi."}]}),
    );
    let (tue, area) = (json!({"text": "Tuesday"}), json!({"area": "album"}));

    let rows = ops! {
        "world" "GET /agents" => to("/agents");
        "world" "PATCH /agents/{agent}" => with("/agents/alpha", col.clone()), with("/agents/nobody", col);
        "platform" "GET /usage/agents" => to("/usage/agents");
        "platform" "GET /nodes" => to("/nodes");
        "platform" "GET /status/checks" => to("/status/checks");
        "world" "GET /agents/{agent}/avatar" => to("/agents/alpha/avatar"), to("/agents/nobody/avatar");
        "world" "GET /person/avatar" => to("/person/avatar");
        "platform" "GET /push/key" => to("/push/key");
        "talk" "POST /agents/{agent}/talk" => with("/agents/alpha/talk", hi.clone()), with("/agents/nobody/talk", hi.clone());
        "talk" "GET /agents/{agent}/talk" => to("/agents/alpha/talk"), to("/agents/nobody/talk");
        "talk" "POST /goals/items/{item_id}/talk" => with(format!("/goals/items/{g}/talk"), hi.clone()), with(format!("/goals/items/{z}/talk"), hi);
        "talk" "GET /goals/items/{item_id}/talk" => to(format!("/goals/items/{g}/talk")), to(format!("/goals/items/{z}/talk"));
        "talk" "POST /agents/{agent}/talk/stop" => to("/agents/alpha/talk/stop");
        "talk" "GET /agents/{agent}/talk/messages/{message}/images/{position}" => to(format!("/agents/alpha/talk/messages/{picture}/images/0")), to(format!("/agents/alpha/talk/messages/{picture}/images/1"));
        "talk" "GET /agents/{agent}/talk/references" => to("/agents/alpha/talk/references?q=notes"), to("/agents/nobody/talk/references");
        "talk" "POST /talk/files" => with("/talk/files", json!({"sha256": sha, "size": 9_000_000})), with("/talk/files", json!({"sha256": sha, "size": 9}));
        "goals" "GET /goals/items" => to(format!("/goals/items?conversation={conv}")), to("/goals/items?conversation=not-a-uuid");
        "goals" "GET /goals/items/{id}" => to(format!("/goals/items/{g}")), to(format!("/goals/items/{z}"));
        "goals" "POST /goals/items" => with("/goals/items", json!({"agent": "alpha", "text": "Buy milk", "due": "2026-12-24"})), with("/goals/items", json!({"agent": "nobody", "text": "Buy milk"}));
        "goals" "POST /goals/items/{id}/answer" => with(format!("/goals/items/{t}/answer"), tue.clone()), with(format!("/goals/items/{z}/answer"), tue);
        "goals" "POST /goals/items/{id}/done" => to(format!("/goals/items/{p}/done")), to(format!("/goals/items/{g}/done"));
        "goals" "POST /goals/items/{id}/title" => with(format!("/goals/items/{p}/title"), json!({"title": "Bags are packed"})), with(format!("/goals/items/{z}/title"), json!({"title": "A title"}));
        "goals" "POST /goals/items/{id}/reopen" => to(format!("/goals/items/{ro}/reopen")), to(format!("/goals/items/{z}/reopen"));
        "goals" "POST /runs/{run}/cancel" => to(format!("/runs/{s}/cancel")), to(format!("/runs/{r}/cancel"));
        "permissions" "POST /decisions/{id}/undo" => to(format!("/decisions/{undone}/undo")), to(format!("/decisions/{undone}/undo"));
        "talk" "GET /notices" => to("/notices"), to(format!("/notices?before={z}"));
        "talk" "POST /notices/{id}/read" => to(format!("/notices/{n}/read")), to(format!("/notices/{z}/read"));
        "talk" "POST /notices/read" => with("/notices/read", json!({"through": n})), with("/notices/read", json!({"through": z}));
        "goals" "GET /reports" => to(format!("/reports?item={g}"));
        "goals" "GET /reports/{id}" => to("/reports/rep_000000000001"), to("/reports/rep_0000000000ff");
        "goals" "GET /runs/{run}/artifacts/{name}" => to(format!("/runs/{r}/artifacts/notes.md")), to(format!("/runs/{r}/artifacts/none.md"));
        "platform" "GET /settings" => to("/settings");
        "platform" "GET /settings/history" => to("/settings/history?limit=5"), to("/settings/history?limit=0");
        "platform" "GET /settings/history/{rev}" => to("/settings/history/r1"), to("/settings/history/r9");
        "platform" "POST /settings/route" => with("/settings/route", json!({"labels": ["docs"], "size": "S"})), with("/settings/route", json!({"labels": "docs"}));
        "platform" "GET /quota" => to("/quota");
        "platform" "GET /usage" => to("/usage?range=30d"), to("/usage?range=year");
        "platform" "GET /models/state" => to("/models/state");
        "platform" "GET /settings/models" => to("/settings/models");
        "platform" "PATCH /settings" => with("/settings", runner.clone()).on_newest(), with("/settings", runner);
        "platform" "POST /settings/rollback" => to("/settings/rollback").on_newest(), to("/settings/rollback");
        "permissions" "GET /pairings" => to("/pairings");
        "permissions" "GET /connections" => to("/connections");
        "permissions" "POST /pairings" => with("/pairings", json!({"name": "laptop"})), with("/pairings", json!({"name": " "}));
        "permissions" "POST /pair" => with("/pair", json!({"code": "abcde-fghjk"})).open(), with("/pair", json!({"code": "abcde-fghjk"})).open();
        "permissions" "POST /pairings/{id}/remove" => to(format!("/pairings/{}/remove", pairing.0));
        "platform" "POST /push/subscriptions" => with("/push/subscriptions", sub(ep)), with("/push/subscriptions", sub("https://push.example.com/synthetic"));
        "platform" "POST /push/subscriptions/remove" => with("/push/subscriptions/remove", json!({"endpoint": ep})), with("/push/subscriptions/remove", json!({}));
        "platform" "POST /nodes/invites" => with("/nodes/invites", json!({"name": "laptop"})), with("/nodes/invites", json!({"name": " "}));
        "platform" "POST /nodes/{name}/restart" => with("/nodes/box/restart", json!({"service": "worker"})), with("/nodes/nowhere/restart", json!({"service": "worker"}));
        "platform" "POST /nodes/{name}/sign-in" => with("/nodes/box/sign-in", json!({"tool": "claude"})), with("/nodes/box/sign-in", json!({"tool": "nothing"}));
        "goals" "GET /desk/tree" => to("/desk/tree");
        "goals" "GET /desk/file" => to(format!("/desk/file?repo=inbox&path={dp}&commit={f1}")), to("/desk/file?repo=inbox&path=none.md");
        "goals" "GET /desk/history" => to(format!("/desk/history?repo=inbox&path={dp}")), to("/desk/history?repo=inbox&path=none.md");
        "goals" "GET /desk/diff" => to(format!("/desk/diff?repo=inbox&path={dp}&from={f1}&to={f2}")), to(format!("/desk/diff?repo=inbox&path={dp}&from=head&to={f2}"));
        "goals" "GET /desk/lookup" => to(format!("/desk/lookup?repo=inbox&path={g}/notes.md")), to("/desk/lookup?repo=nowhere&path=notes.md");
        "goals" "POST /desk/accept" => with("/desk/accept", json!({"repo": "inbox", "path": format!("{g}/notes.md")})), with("/desk/accept", json!({}));
        "goals" "GET /desk/search" => to("/desk/search?q=train"), to("/desk/search?q=");
        "goals" "PUT /desk/file" => bytes(format!("/desk/file?repo=inbox&path={dp}"), bus).read_first(format!("/desk/file?repo=inbox&path={dp}")), bytes(format!("/desk/file?repo=inbox&path={dp}"), bus);
        "goals" "POST /desk/large-file" => with("/desk/large-file?repo=inbox&path=talk.mp4", json!({"sha256": sha, "size": 9_000_000})).making(), with("/desk/large-file?repo=inbox&path=talk.mp4", json!({"sha256": sha, "size": 9})).making();
        "goals" "POST /desk/restore" => with("/desk/restore", json!({"repo": "inbox", "path": dp, "commit": f1})).read_first(format!("/desk/file?repo=inbox&path={dp}")), with("/desk/restore", json!({"repo": "inbox", "path": dp, "commit": f1})).making();
        "goals" "GET /forge/pulls/{id}" => to(format!("/forge/pulls/{pull}")), to(format!("/forge/pulls/{z}"));
        "goals" "GET /forge/repos/{repo}/branches" => to("/forge/repos/inbox/branches"), to("/forge/repos/nowhere/branches");
        "goals" "GET /desk/views" => to("/desk/views");
        "goals" "GET /desk/view" => to(format!("/desk/view?id={vid}")), to("/desk/view?id=view_000000000000");
        "goals" "POST /desk/view/edit" => with("/desk/view/edit", vedit("contract-1")), with("/desk/view/edit", vedit("contract-2"));
        "permissions" "GET /desk/access" => to(format!("/desk/access?repo=inbox&path={dp}")), to("/desk/access?repo=inbox&path=none.md");
        "permissions" "POST /desk/access/allow" => with("/desk/access/allow", json!({"repo": "inbox", "path": dp, "file": shown["file"], "agent": "alpha", "can": "read"})), with("/desk/access/allow", json!({}));
        "permissions" "POST /desk/access/revoke" => with("/desk/access/revoke", json!({"repo": "inbox", "path": dp, "agent": "alpha"})), with("/desk/access/revoke", json!({}));
        "goals" "POST /goals/items/{id}/area" => with(format!("/goals/items/{g}/area"), area.clone()), with(format!("/goals/items/{z}/area"), area);
        "platform" "GET /agents/{agent}/automations" => to("/agents/alpha/automations"), to("/agents/nobody/automations");
        "platform" "POST /agents/{agent}/automations/{id}/pause" => to(format!("/agents/alpha/automations/{y}/pause")), to(format!("/agents/beta/automations/{y}/pause"));
        "platform" "POST /agents/{agent}/automations/{id}/resume" => to(format!("/agents/alpha/automations/{y}/resume")), to(format!("/agents/alpha/automations/{z}/resume"));
        "platform" "POST /agents/{agent}/automations/{id}/run" => to(format!("/agents/alpha/automations/{y}/run")), to(format!("/agents/alpha/automations/{z}/run"));
        "platform" "DELETE /agents/{agent}/automations/{id}" => to(format!("/agents/alpha/automations/{y}")), to(format!("/agents/alpha/automations/{y}"));
    };

    let mut named = mapv(&rows, |r| (r.file.to_owned(), r.operation.to_owned()));
    named.extend(
        NOT_YET
            .iter()
            .map(|(f, o, _)| ((*f).to_owned(), (*o).to_owned())),
    );
    let unique: BTreeSet<_> = named.iter().cloned().collect();
    let mut answers = Vec::new();
    seq! {
        eq! { unique.len() => named.len(); unique => operations(); }
        for row in &rows { run_row(&core, row, &mut answers).await; }
        assert!(magpie.requests().iter().any(|r| r.headers["authorization"] == format!("Bearer {KEY}")));
        drop(core);
    }
    let events: Vec<String> = sh! { store, |tx| Ok(mapv(&tx.query("SELECT row_to_json(e)::text FROM public.events e", &[]).await?, |r| r.get(0))) };
    let logs = [
        fs::read_to_string(&stdout).unwrap(),
        fs::read_to_string(&stderr).unwrap(),
    ];
    seq! {
        assert!(!events.is_empty());
        for text in logs.into_iter().chain(events).chain(answers.iter().map(Answer::text)) { for s in [TOKEN, KEY, PUSH_KEY] { assert!(!text.contains(s), "the token, the model key or the push key is in the core's output, an event or an answer"); } }
    }
}
