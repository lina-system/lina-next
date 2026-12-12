//! Local-engine integration tests: turns, goals, wire contract, and talk disconnect.

use lina_mock_magpie as magpie;
#[allow(dead_code)]
mod server;
mod support;

#[path = "engine_local/goal.rs"]
mod goal;
#[path = "engine_local/sweep.rs"]
mod sweep;
#[path = "engine_local/turn.rs"]
mod turn;
#[path = "engine_local/wire.rs"]
mod wire;

use std::fs;
use std::os::unix::fs::PermissionsExt as _;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use lina_core::store::{AgentId, Store};
use magpie::Magpie;
use serde_json::{Value, json};
use server::{Core, TOKEN};
use support::Database;
use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
use tokio::net::{TcpListener, TcpStream};
use tokio_postgres::{Client, NoTls};

#[allow(dead_code)]
const WAIT: Duration = Duration::from_secs(60);

#[allow(dead_code)]
struct StandIn {
    home: PathBuf,
    script: PathBuf,
    record: PathBuf,
}

#[allow(dead_code)]
impl StandIn {
    fn new(prefix: &str, name: &str) -> Self {
        let dir = Path::new(env!("CARGO_TARGET_TMPDIR")).join(format!("{prefix}-{name}"));
        let _ = fs::remove_dir_all(&dir);
        let home = dir.join("home");
        fs::create_dir_all(&home).unwrap();
        let record = dir.join("record");
        let script = dir.join("engine");
        fs::write(
            &script,
            format!(
                "#!/bin/sh\nexec '{}' '{}' '{}' hello '{}'\n",
                env!("CARGO_BIN_EXE_engine-stand-in"),
                dir.join("env").display(),
                dir.join("pids").display(),
                record.display(),
            ),
        )
        .unwrap();
        fs::set_permissions(&script, fs::Permissions::from_mode(0o755)).unwrap();
        Self {
            home,
            script,
            record,
        }
    }

    fn core(&self, db: &Database, magpie: &Magpie, extra: &[&str]) -> Core {
        self.core_at(db, magpie, &self.home, extra)
    }

    fn core_at(&self, db: &Database, magpie: &Magpie, home: &Path, extra: &[&str]) -> Core {
        let mut args = vec!["--engine", self.script.to_str().unwrap()];
        args.extend(extra);
        Core::launch(db, magpie, &[("LINA_HOME", home.to_str().unwrap())], &args)
    }

    fn next(&self, frames: &[Value]) {
        fs::write(
            format!("{}.next", self.record.display()),
            Value::from(frames.to_vec()).to_string(),
        )
        .unwrap();
    }

    fn every(&self, frames: &[Value]) {
        fs::write(
            format!("{}.every", self.record.display()),
            Value::from(frames.to_vec()).to_string(),
        )
        .unwrap();
    }

    fn sent_raw(&self) -> String {
        fs::read_to_string(format!("{}.sent", self.record.display())).unwrap_or_default()
    }

    fn sent(&self) -> Vec<Value> {
        let raw = self.sent_raw();
        // The stand-in may be writing the last line while this reads: only a line with its newline is whole.
        let whole = raw.rfind('\n').map_or("", |end| &raw[..end]);
        whole
            .lines()
            .map(|l| serde_json::from_str(l).unwrap())
            .collect()
    }

    fn of(&self, kind: &str) -> Vec<Value> {
        self.sent()
            .into_iter()
            .filter(|f| f["type"] == kind)
            .collect()
    }

    fn answer(&self, id: &str) -> Value {
        self.sent()
            .into_iter()
            .rfind(|f| f["id"] == id && (f["type"] == "tool_result" || f["type"] == "verdict"))
            .unwrap_or_else(|| panic!("the core sent no answer to {id}"))
    }

    fn tools(&self) -> Vec<String> {
        let open = self.of("open").pop().expect("the core opened a session");
        open["tools"]
            .as_array()
            .unwrap()
            .iter()
            .map(|t| t["name"].as_str().unwrap().to_owned())
            .collect()
    }
}

#[allow(dead_code)]
fn alpha(db: &Database) {
    db.lina_core(&["agent", "set", "alpha", "--model", "test-model"]);
}

#[allow(dead_code)]
async fn owner_client(db: &Database) -> Client {
    let (owner, conn) = tokio_postgres::connect(&db.owner_dsn(), NoTls)
        .await
        .unwrap();
    tokio::spawn(conn);
    owner
}

#[allow(dead_code)]
fn client() -> reqwest::Client {
    reqwest::Client::builder()
        .no_proxy()
        .default_headers(support::client_headers("web"))
        .build()
        .unwrap()
}

#[allow(dead_code)]
fn api(core: &Core) -> &str {
    core.agents.strip_suffix("/agents").unwrap()
}

#[allow(dead_code)]
async fn wait_until<T>(msg: &str, mut probe: impl AsyncFnMut() -> Option<T>) -> T {
    let deadline = Instant::now() + WAIT;
    loop {
        if let Some(v) = probe().await {
            return v;
        }
        assert!(Instant::now() < deadline, "{msg}");
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

#[allow(dead_code)]
fn assistant_line(id: &str, ts: Option<u64>, text: &str) -> String {
    let mut msg = json!({"role": "assistant", "content": [{"type": "text", "text": text}]});
    if let Some(ts) = ts {
        msg["timestamp"] = json!(ts);
    }
    json!({"type": "message", "id": id, "message": msg}).to_string()
}

#[allow(dead_code)]
fn answer_frame(id: &str, ts: Option<u64>, text: &str) -> Value {
    json!({"type": "line", "line": assistant_line(id, ts, text)})
}

#[allow(dead_code)]
fn busy_frame() -> Value {
    json!({"type": "settled", "says": 1, "outcome": "failed",
        "error": {"message": "busy", "status": 503, "retry_after_ms": 10}})
}

#[allow(dead_code)]
fn line_frame(v: Value) -> Value {
    json!({"type": "line", "line": v.to_string()})
}

#[allow(dead_code)]
async fn scalar<T: tokio_postgres::types::FromSqlOwned>(
    client: &Client,
    sql: &str,
    params: &[&(dyn tokio_postgres::types::ToSql + Sync)],
) -> T {
    client.query_one(sql, params).await.unwrap().get(0)
}

#[allow(dead_code)]
async fn col<T: tokio_postgres::types::FromSqlOwned>(
    client: &Client,
    sql: &str,
    params: &[&(dyn tokio_postgres::types::ToSql + Sync)],
) -> Vec<T> {
    client
        .query(sql, params)
        .await
        .unwrap()
        .iter()
        .map(|r| r.get(0))
        .collect()
}

#[allow(dead_code)]
fn skill_md(home: &Path, dir: &str, name: &str, desc: &str) {
    let folder = home.join("skills").join(dir);
    fs::create_dir_all(&folder).unwrap();
    fs::write(
        folder.join("SKILL.md"),
        format!("---\nname: {name}\ndescription: {desc}\n---\n\nDo it.\n"),
    )
    .unwrap();
}

#[tokio::test]
async fn a_client_disconnect_during_admission_completes_the_turn() {
    let database = support::database("talk_disconnect_admit");
    alpha(&database);
    let stand_in = StandIn::new("talk", "disconnect");
    stand_in.every(&[answer_frame("e1", Some(1), "Completed.")]);

    let magpie = Magpie::start(Vec::new());
    let store = Store::connect(&database.app_dsn(), 8).await.unwrap();
    let model = lina_core::model::Magpie::new(&magpie.base_url(), "synthetic-magpie-key").unwrap();
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let core = lina_core::serve::Core {
        app: None,
        cors: None,
        engine: stand_in.script,
        forge: None,
        forge_sync: None,
        goal_driver: false,
        hold: Duration::from_secs(1800),
        large_files: lina_core::large_files::LargeFiles::built_in(
            stand_in.home.join("large-files"),
        ),
        home: stand_in.home,
        lease: Duration::from_secs(90),
        model,
        owner: lina_core::serve::Owner::local(),
        owner_store: lina_core::store::OwnerStore::connect(
            database.owner_dsn().parse().unwrap(),
            2,
        )
        .await
        .unwrap(),
        secrets: None,
        spool: None,
        store: store.clone(),
        ticket_life: Duration::from_secs(30),
        tool_limit: Duration::from_secs(60),
        token: TOKEN.into(),
    };
    tokio::spawn(lina_core::serve::serve(listener, core));

    let owner = owner_client(&database).await;
    owner
        .batch_execute(
            "CREATE FUNCTION memory.hold() RETURNS trigger LANGUAGE plpgsql AS $$
                BEGIN
                    IF NEW.role = 'user' THEN
                        BEGIN PERFORM pg_advisory_xact_lock(1089);
                        EXCEPTION WHEN query_canceled THEN PERFORM pg_advisory_xact_lock(1089); END;
                    END IF;
                    RETURN NULL;
                END $$;
            CREATE CONSTRAINT TRIGGER hold AFTER INSERT ON talk.messages
                DEFERRABLE INITIALLY DEFERRED FOR EACH ROW EXECUTE FUNCTION memory.hold();
            SELECT pg_advisory_lock(1089);",
        )
        .await
        .unwrap();

    let mut stream = TcpStream::connect(addr).await.unwrap();
    let body = r#"{"parts":[{"type":"text","text":"Run even if I leave."}],"after_this":true}"#;
    let req = format!(
        "POST /api/lina/agents/alpha/talk HTTP/1.1\r\nHost: {addr}\r\nx-lina-token: {TOKEN}\r\nx-lina-client: web\r\n\
         Content-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    );
    stream.write_all(req.as_bytes()).await.unwrap();
    stream.flush().await.unwrap();

    wait_until("no insert waited on the lock", async || {
        owner
            .query_one(
                "SELECT EXISTS (SELECT FROM pg_locks JOIN pg_database ON pg_database.oid = pg_locks.database
                    WHERE datname = current_database() AND locktype = 'advisory' AND NOT granted)",
                &[],
            )
            .await
            .unwrap()
            .get::<_, bool>(0)
            .then_some(())
    })
    .await;

    stream.shutdown().await.unwrap();
    let mut answer = Vec::new();
    tokio::time::timeout(Duration::from_secs(30), stream.read_to_end(&mut answer))
        .await
        .expect("the server kept the connection")
        .unwrap();
    assert!(answer.is_empty(), "{}", String::from_utf8_lossy(&answer));

    owner
        .batch_execute("SELECT pg_advisory_unlock(1089); DROP TRIGGER hold ON talk.messages;")
        .await
        .unwrap();

    let turns = wait_until("expected 1 completed turn", async || {
        let states: Vec<String> = store
            .scoped(&AgentId::new("alpha"), async |tx| {
                Ok(tx
                    .query("SELECT state FROM talk.turns ORDER BY seq", &[])
                    .await?
                    .iter()
                    .map(|r| r.get(0))
                    .collect())
            })
            .await
            .unwrap();
        (states.len() == 1 && states[0] == "complete").then_some(states)
    })
    .await;
    assert_eq!(turns, ["complete"]);

    let messages: Vec<(String, String)> = store
        .scoped(&AgentId::new("alpha"), async |tx| {
            Ok(tx
                .query(
                    "SELECT role, content FROM talk.messages ORDER BY message_id",
                    &[],
                )
                .await?
                .iter()
                .map(|r| (r.get(0), r.get(1)))
                .collect())
        })
        .await
        .unwrap();
    assert_eq!(messages.len(), 2, "{messages:?}");
    assert_eq!(messages[0].0, "user");
    assert!(
        messages[0].1.ends_with("\n\nRun even if I leave."),
        "{messages:?}"
    );
    assert_eq!(
        (messages[1].0.as_str(), messages[1].1.as_str()),
        ("assistant", "Completed.")
    );
}
