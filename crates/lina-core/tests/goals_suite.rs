use lina_mock_magpie as magpie;
#[allow(dead_code)]
mod server;
#[allow(dead_code)]
mod support;

macro_rules! sh {
    ($s:expr, |$tx:ident| $e:expr) => {
        $crate::shared($s, async |$tx| $e).await
    };
}
macro_rules! sc {
    ($s:expr, $a:expr, |$tx:ident| $e:expr) => {
        $crate::scoped($s, $a, async |$tx| $e).await
    };
}
macro_rules! q1 {
    ($s:expr, $sql:expr $(, $p:expr)*) => {
        sh!($s, |tx| Ok(tx.query_one($sql, &[$(&$p),*]).await?.get(0)))
    };
}
macro_rules! ex {
    ($s:expr, $sql:expr $(, $p:expr)*) => {
        sh!($s, |tx| { tx.execute($sql, &[$(&$p),*]).await?; Ok(()) })
    };
}
macro_rules! eq {
    ($a:expr, $b:expr $(, $($arg:tt)+)?) => {
        assert_eq!($a, $b $(, $($arg)+)?)
    };
}
macro_rules! ok {
    ($($t:tt)*) => {
        assert!($($t)*)
    };
}
macro_rules! ne {
    ($a:expr, $b:expr $(, $($arg:tt)+)?) => {
        assert_ne!($a, $b $(, $($arg)+)?)
    };
}

#[path = "goals_suite/cors.rs"]
mod cors;
#[path = "goals_suite/decisions.rs"]
mod decisions;
#[path = "goals_suite/desk.rs"]
mod desk;
#[path = "goals_suite/devices.rs"]
mod devices;
#[path = "goals_suite/goals.rs"]
mod goals;
#[path = "goals_suite/home.rs"]
mod home;
#[path = "goals_suite/node_failing.rs"]
mod node_failing;
#[path = "goals_suite/node_invite.rs"]
mod node_invite;
#[path = "goals_suite/pairing.rs"]
mod pairing;
#[path = "goals_suite/push.rs"]
mod push;
#[path = "goals_suite/routine.rs"]
mod routine;
#[path = "goals_suite/run_note.rs"]
mod run_note;
#[path = "goals_suite/settings.rs"]
mod settings;
#[path = "goals_suite/todo.rs"]
mod todo;
#[path = "goals_suite/usage_agents.rs"]
mod usage_agents;
#[path = "goals_suite/views.rs"]
mod views;

#[allow(dead_code)]
mod helpers {
    use std::fs;
    use std::path::{Path, PathBuf};
    use std::process::{self, Command, Output};

    use crate::magpie::Magpie;
    use lina_core::goals::{
        self as cg, EndedBy, GoalId, NewRun, NewTask, NewTodo, OpenedBy, RunId, StartedBy, TaskId,
        TaskKind, TodoId,
    };
    use lina_core::nodes::{Facts, Gpu, Os, Permissions};
    use lina_core::settings::{self, SettingsEdit, SettingsWrite};
    use lina_core::store::{AgentId, Store, StoreError, Transaction};
    use reqwest::{Method, RequestBuilder};
    use serde_json::{Value, json};
    use tokio_postgres::{Client, NoTls};
    use uuid::Uuid;

    use crate::server::{Core, TOKEN, owner_args};
    use crate::support::Database;

    pub fn set_agents(db: &Database, ids: &[&str]) {
        for id in ids {
            db.lina_core(&["agent", "set", id, "--model", "test-model"]);
        }
    }
    pub fn db_init(name: &str, ids: &[&str]) -> Database {
        let db = crate::support::database(name);
        set_agents(&db, ids);
        db
    }
    pub async fn store(db: &Database, pool: usize) -> Store {
        Store::connect(&db.app_dsn(), pool).await.unwrap()
    }
    pub async fn owner(db: &Database) -> Client {
        let (c, conn) = tokio_postgres::connect(&db.owner_dsn(), NoTls)
            .await
            .unwrap();
        tokio::spawn(conn);
        c
    }
    pub async fn shared<R>(
        s: &Store,
        f: impl AsyncFnOnce(&Transaction<'_>) -> Result<R, StoreError>,
    ) -> R {
        s.shared(f).await.unwrap()
    }
    pub async fn scoped<R>(
        s: &Store,
        a: &str,
        f: impl AsyncFnOnce(&Transaction<'_>) -> Result<R, StoreError>,
    ) -> R {
        s.scoped(&AgentId::new(a), f).await.unwrap()
    }
    pub fn tmp_dir(name: &str) -> PathBuf {
        let dir = Path::new(env!("CARGO_TARGET_TMPDIR")).join(format!("{name}-{}", process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }
    pub fn start_gated(db: &Database, m: &Magpie, name: &str) -> (Core, PathBuf) {
        let dir = tmp_dir(name);
        let owned = owner_args(&dir);
        let args: Vec<&str> = owned.iter().map(String::as_str).collect();
        (Core::start_with_args(db, m, &args), dir)
    }
    pub fn new_task(title: &str, after: &[i32]) -> NewTask {
        NewTask {
            title: title.into(),
            purpose: title.into(),
            done_when: format!("{title} is done"),
            kind: TaskKind::Other { doer: None },
            brief: format!("do {title}"),
            skills: vec![],
            tool: None,
            after: after.to_vec(),
            needs: Default::default(),
            secrets: vec![],
        }
    }
    pub fn new_todo<'a>(goal: Option<GoalId>, task: Option<TaskId>, what: &'a str) -> NewTodo<'a> {
        NewTodo {
            goal,
            task,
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
        }
    }
    pub fn facts(os: Os, gpus: Vec<Gpu>, gpu_slots: u32, cpus: u32, memory: u64) -> Facts {
        Facts {
            os,
            arch: "x86_64".into(),
            cpus,
            memory,
            gpus,
            permissions: Permissions::default(),
            unconfined: vec![],
            user_setup: vec![],
            slots: 1,
            gpu_slots,
            steady: true,
            fast_link: true,
            hostname: String::new(),
        }
    }
    pub async fn open_goal(s: &Store, agent: &str, title: &str, area: Option<&str>) -> GoalId {
        let conv: Uuid = sc! { s, agent, |tx| Ok(tx.query_one("INSERT INTO talk.conversations (conversation_id, agent_id, kind, system_prompt) VALUES (gen_random_uuid(), $1, 'goal', 'You are a LINA agent.') RETURNING conversation_id", &[&agent]).await?.get(0)) };
        sh! { s, |tx| cg::goal_open(tx, &AgentId::new(agent), conv, title, "do it", area, None).await }
    }
    pub async fn plan(s: &Store, goal: GoalId, tasks: &[NewTask]) -> Vec<TaskId> {
        sh! { s, |tx| cg::plan_change(tx, goal, tasks, &[]).await }
    }
    pub async fn queue(s: &Store, task: TaskId, tool: Option<&str>) -> Option<RunId> {
        sh! { s, |tx| cg::run_queue(tx, task, NewRun { brief: "go", started_by: StartedBy::Plan, tool }).await }
    }
    pub async fn open_todo(s: &Store, agent: &str, new: NewTodo<'_>) -> Option<TodoId> {
        sh! { s, |tx| cg::todo_open(tx, &AgentId::new(agent), new).await }
    }
    pub async fn close_todo(s: &Store, todo: TodoId, ans: Option<&str>, by: EndedBy) -> bool {
        sh! { s, |tx| cg::todo_close(tx, todo, ans, by, None).await }
    }
    pub async fn revise_settings(s: &Store, patch: &Value) -> String {
        let by = json!({"kind": "cli", "principal": "owner", "device": "local"});
        let w = sh! { s, |tx| { let n = settings::settings_revision(tx, None).await?.unwrap(); settings::settings_write(tx, &n.etag(), SettingsEdit::Patch(patch), &by, false).await } };
        let SettingsWrite::Written {
            revision, changes, ..
        } = w
        else {
            panic!("refused {patch}")
        };
        ne! { changes, Vec::<Value>::new() };
        revision.etag()
    }
    pub fn api_url(core: &Core, path: &str) -> String {
        format!("{}{path}", core.agents.strip_suffix("/agents").unwrap())
    }
    pub fn api_req(
        m: Method,
        core: &Core,
        path: &str,
        tok: Option<&str>,
        from: Option<&str>,
    ) -> RequestBuilder {
        let mut r = reqwest::Client::builder()
            .no_proxy()
            .default_headers(crate::support::client_headers("web"))
            .build()
            .unwrap()
            .request(m, api_url(core, path));
        if let Some(t) = tok {
            r = r.header("x-lina-token", t);
        }
        if let Some(a) = from {
            r = r.header("x-forwarded-for", a);
        }
        r
    }
    pub async fn api_json(
        core: &Core,
        m: Method,
        path: &str,
        from: Option<&str>,
        body: Option<&Value>,
    ) -> (u16, Value) {
        let mut r = api_req(m, core, path, Some(TOKEN), from);
        if let Some(b) = body {
            r = r.json(b);
        }
        let res = r.send().await.unwrap();
        (res.status().as_u16(), res.json().await.unwrap())
    }
    pub async fn api_get(core: &Core, path: &str) -> reqwest::Response {
        api_req(Method::GET, core, path, Some(TOKEN), None)
            .send()
            .await
            .unwrap()
    }
    pub async fn events_after(s: &Store, seq: i64) -> Vec<(String, String, String)> {
        sh! { s, |tx| Ok(tx.query("SELECT source, kind, id FROM public.events WHERE seq > $1 ORDER BY seq", &[&seq]).await?.iter().map(|r| (r.get(0), r.get(1), r.get(2))).collect()) }
    }
    pub fn git_cmd(dir: &Path, args: &[&str]) -> Vec<u8> {
        let out = Command::new("git")
            .current_dir(dir)
            .args(args)
            .output()
            .unwrap();
        ok! { out.status.success(), "git {args:?}: {}", String::from_utf8_lossy(&out.stderr) };
        out.stdout
    }
    pub fn owner_cli(db: &Database, args: &[&str]) -> Output {
        Command::new(env!("CARGO_BIN_EXE_lina-core"))
            .args(args)
            .env("LINA_STORE_OWNER_DSN", db.owner_dsn())
            .output()
            .unwrap()
    }
}
#[allow(unused_imports)]
pub use helpers::*;
