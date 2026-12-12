use std::fs::{self, File};
use std::path::PathBuf;
use std::thread;
use std::time::{Duration, Instant};

use lina_core::goals::{self, Claimed, End};
use lina_core::nodes::{self, Ask, MachineId};
use lina_core::store::{AgentId, Store};
use reqwest::Method;
use serde_json::{Value, json};

use crate::magpie::Magpie;
use crate::server::{self, Core, OTHER_ADDRESS, OWNER_ADDRESS, owner_args};
use crate::support::Database;
use crate::{api_get, api_req, db_init, new_task, open_goal, plan, queue, store, tmp_dir};

const WAIT: Duration = Duration::from_secs(10);
const ADDRESS: &str = "https://sign.in/?code=1";

struct Served {
    _db: Database,
    core: Core,
    _m: Magpie,
    dir: PathBuf,
    s: Store,
    m: MachineId,
}
impl Served {
    async fn start(name: &str) -> Self {
        let db = db_init(name, &["alpha"]);
        let s = store(&db, 1).await;
        let m = sh! { &s, |tx| {
            let m = nodes::machine_invite(tx, "box", &AgentId::new("alpha"), "code-1", Duration::from_secs(60)).await?.unwrap();
            tx.execute("UPDATE public.nodes SET tools = '{\"codex\": {}, \"claude\": {}}' WHERE node_id = $1", &[&m.0]).await?;
            Ok(m)
        } };
        let (dir, magpie) = (
            tmp_dir(&format!("devices-{name}")),
            Magpie::start(Vec::new()),
        );
        let stdout = dir.join("stdout");
        let child = server::command(&db, &magpie)
            .args(owner_args(&dir))
            .stdout(File::create(&stdout).unwrap())
            .stderr(File::create(dir.join("stderr")).unwrap())
            .spawn()
            .unwrap();
        let deadline = Instant::now() + WAIT;
        let line = loop {
            if let Some((l, _)) = fs::read_to_string(&stdout).unwrap().split_once('\n') {
                break l.to_owned();
            }
            ok! { Instant::now() < deadline, "lina-core serve wrote no line" };
            thread::sleep(Duration::from_millis(20));
        };
        Self {
            _db: db,
            core: Core::listening(child, &line),
            _m: magpie,
            dir,
            s,
            m,
        }
    }
    async fn post(&self, p: &str, from: Option<&str>, b: &Value) -> (u16, String) {
        let r = api_req(Method::POST, &self.core, p, Some(server::TOKEN), from)
            .json(b)
            .send()
            .await
            .unwrap();
        (r.status().as_u16(), r.text().await.unwrap())
    }
    async fn err(
        &self,
        p: &str,
        from: Option<&str>,
        b: &Value,
        st_want: u16,
        code: &str,
    ) -> String {
        let (st, ans) = self.post(p, from, b).await;
        eq! { (st, err_code(&ans)), (st_want, json!(code)), "{ans}" };
        ans
    }
    async fn tools(&self) -> (Value, String) {
        let r = api_get(&self.core, "/nodes").await;
        eq! { r.status(), 200 };
        let body = r.text().await.unwrap();
        let read: Value = serde_json::from_str(&body).unwrap();
        let m = read["nodes"]
            .as_array()
            .unwrap()
            .iter()
            .find(|m| m["name"] == "box")
            .unwrap_or_else(|| panic!("no box: {read}"));
        (m["tools"].clone(), body)
    }
    async fn running(&self) -> Claimed {
        let g = open_goal(&self.s, "alpha", "Ship it", None).await;
        let t = plan(&self.s, g, &[new_task("Write it", &[])]).await[0];
        queue(&self.s, t, None).await;
        sh! { &self.s, |tx| goals::run_claim(tx, self.m, &["codex".into()], &[], Duration::from_secs(60)).await }.expect("takes run")
    }
    async fn asks(&self) -> Vec<(String, String, String)> {
        sh! { &self.s, |tx| Ok(tx.query("SELECT action, target, state FROM public.node_asks ORDER BY asked_at, ask_id", &[]).await?.iter().map(|r| (r.get(0), r.get(1), r.get(2))).collect()) }
    }
    async fn events(&self) -> Vec<String> {
        sh! { &self.s, |tx| Ok(tx.query("SELECT id FROM public.events WHERE source = 'goals' AND kind = 'machine' ORDER BY seq", &[]).await?.iter().map(|r| r.get(0)).collect()) }
    }
}

fn err_code(body: &str) -> Value {
    serde_json::from_str::<Value>(body).unwrap()["error"]["code"].clone()
}
fn r_row(name: &str, sign_in: Option<&str>, signing_in: bool) -> Value {
    json!({"name": name, "state": "passing", "failure": null, "signIn": sign_in, "signingIn": signing_in})
}

#[tokio::test]
async fn a_restart_is_refused_while_a_run_is_active_and_asking_again_is_the_same_ask() {
    let s = Served::start("devices_restart").await;
    let (run, events, restart) = (
        s.running().await,
        s.events().await,
        json!({"service": "worker"}),
    );
    s.err(
        "/nodes/box/restart",
        Some(OWNER_ADDRESS),
        &restart,
        409,
        "run_active",
    )
    .await;
    eq! { (s.asks().await, s.events().await), (vec![], events) };
    let end = End {
        cause: "exit",
        exit_code: Some(0),
        result: None,
        head: None,
    };
    sh! { &s.s, |tx| goals::run_end(tx, run.run, run.claim, end).await };
    let started = json!({"ok": true, "device": "box", "action": "restart", "state": "started"});
    for _ in 0..2 {
        let (st, body) = s
            .post("/nodes/box/restart", Some(OWNER_ADDRESS), &restart)
            .await;
        eq! { (st, serde_json::from_str::<Value>(&body).unwrap()), (200, started.clone()), "{body}" };
    }
    eq! { s.asks().await, [("restart".into(), "worker".into(), "started".into())] };
}

#[tokio::test]
async fn a_sign_in_answers_at_once_and_its_end_shows_in_the_tool_with_no_address_anywhere() {
    let s = Served::start("devices_sign_in").await;
    let evs = |n: usize| vec![s.m.0.to_string(); n];
    eq! { s.events().await, evs(1) };
    let (mut answers, codex) = (Vec::new(), json!({"tool": "codex"}));
    let (st, body) = s
        .post("/nodes/box/sign-in", Some(OWNER_ADDRESS), &codex)
        .await;
    eq! { (st, serde_json::from_str::<Value>(&body).unwrap()), (202, json!({"ok": true, "device": "box", "action": "sign-in", "state": "started"})), "{body}" };
    answers.push(body);
    eq! { s.events().await, evs(2) };
    let (read, body) = s.tools().await;
    eq! { read, json!([r_row("claude", None, false), r_row("codex", None, true)]) };
    answers.push(body);
    answers.push(
        s.err(
            "/nodes/box/sign-in",
            Some(OWNER_ADDRESS),
            &codex,
            409,
            "sign_in_running",
        )
        .await,
    );
    eq! { s.events().await, evs(2) };
    let end = async |st: &str| sh! { &s.s, |tx| nodes::machine_ask_end(tx, "box", Ask::SignIn { tool: "codex" }, st).await };
    ok! { !end(ADDRESS).await, "an address is not one word" };
    eq! { s.events().await, evs(2) };
    ok! { end("signed_in").await };
    eq! { s.events().await, evs(3) };
    let (read, body) = s.tools().await;
    eq! { read, json!([r_row("claude", None, false), r_row("codex", Some("signed_in"), false)]) };
    answers.push(body);
    let rows: Vec<String> = sh! { &s.s, |tx| Ok(tx.query("SELECT row_to_json(e)::text FROM public.events e", &[]).await?.iter().map(|r| r.get(0)).collect()) };
    drop(s.core);
    let output = ["stdout", "stderr"].map(|f| fs::read_to_string(s.dir.join(f)).unwrap());
    for text in answers.into_iter().chain(output).chain(rows) {
        ok! { !text.contains("sign.in") && !text.contains("code=1"), "{text}" };
    }
}

#[tokio::test]
async fn a_restart_and_a_sign_in_from_a_device_that_is_not_the_owner_s_are_refused() {
    let s = Served::start("devices_not_owner").await;
    let events = s.events().await;
    for (p, body) in [
        ("/nodes/box/restart", json!({"service": "worker"})),
        ("/nodes/box/sign-in", json!({"tool": "codex"})),
    ] {
        for from in [Some(OTHER_ADDRESS), None] {
            s.err(p, from, &body, 403, "not_owner_device").await;
        }
    }
    eq! { (s.asks().await, s.events().await), (vec![], events) };
}

#[tokio::test]
async fn a_sign_in_that_still_sends_the_field_runner_is_told_to_send_tool_and_starts_nothing() {
    let s = Served::start("devices_old_field").await;
    let events = s.events().await;
    let told = s
        .err(
            "/nodes/box/sign-in",
            Some(OWNER_ADDRESS),
            &json!({"runner": "codex"}),
            400,
            "renamed_field",
        )
        .await;
    let message = serde_json::from_str::<Value>(&told).unwrap()["error"]["message"].to_string();
    ok! { message.contains("runner") && message.contains("tool"), "{message}" };
    s.err(
        "/nodes/box/sign-in",
        Some(OWNER_ADDRESS),
        &json!({}),
        400,
        "invalid_tool",
    )
    .await;
    s.err(
        "/nodes/box/sign-in",
        Some(OWNER_ADDRESS),
        &json!({"tool": "nothing"}),
        400,
        "unknown_tool",
    )
    .await;
    eq! { (s.asks().await, s.events().await), (vec![], events) };
}

#[test]
fn serve_refuses_an_owner_login_without_devices_or_devices_without_a_login() {
    let login = "owner@example.com";
    for owner in [["--owner-login", login], ["--owner-devices", "phone"]] {
        let out = std::process::Command::new(env!("CARGO_BIN_EXE_lina-core"))
            .args([
                "serve",
                "--listen",
                "127.0.0.1:0",
                "--engine",
                "lina-engine",
            ])
            .args(owner)
            .output()
            .unwrap();
        let said = String::from_utf8_lossy(&out.stderr);
        assert!(!out.status.success(), "{owner:?} alone started: {said}");
        assert!(
            said.contains("--owner-login and --owner-devices go together"),
            "{said}"
        );
        assert!(!said.contains(login) && !said.contains("phone"), "{said}");
    }
}

#[test]
fn serve_no_longer_takes_owner_agents() {
    let out = std::process::Command::new(env!("CARGO_BIN_EXE_lina-core"))
        .args([
            "serve",
            "--listen",
            "127.0.0.1:0",
            "--engine",
            "lina-engine",
        ])
        .args(["--owner-agents", "builder"])
        .output()
        .unwrap();
    let said = String::from_utf8_lossy(&out.stderr);
    assert!(!out.status.success(), "{said}");
    assert!(!said.contains("owner-agents"), "{said}");
}
