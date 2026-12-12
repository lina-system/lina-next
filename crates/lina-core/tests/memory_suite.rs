use lina_mock_magpie as magpie;
#[allow(dead_code)]
mod conversations;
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
    ($c:expr, $s:expr $(, $p:expr)*) => { $c.query_one($s, &[$(&$p),*]).await.unwrap().get(0) };
}
macro_rules! ex {
    ($c:expr, $s:expr $(, $p:expr)*) => { $c.execute($s, &[$(&$p),*]).await.unwrap() };
}
macro_rules! batch {
    ($c:expr, $s:expr) => {
        $c.batch_execute($s).await.unwrap()
    };
}
macro_rules! cnt {
    ($c:expr, $t:expr $(, $p:expr)*) => {{ let n: i64 = q1!($c, &format!("SELECT count(*) FROM {}", $t) $(, $p)*); n }};
}
macro_rules! eq {
    ($a:expr, $b:expr $(, $($arg:tt)+)?) => { assert_eq!($a, $b $(, $($arg)+)?) };
}
macro_rules! ok {
    ($($t:tt)*) => { assert!($($t)*) };
}
macro_rules! rows {
    ($c:expr, $s:expr $(, $p:expr)* => |$r:ident| $m:expr) => { $c.query($s, &[$(&$p),*]).await.unwrap().iter().map(|$r| $m).collect::<Vec<_>>() };
    ($c:expr, $s:expr $(, $p:expr)*) => { rows! { $c, $s $(, $p)* => |r| r.get(0) } };
}
macro_rules! trows {
    ($tx:expr, $s:expr $(, $p:expr)* => |$r:ident| $m:expr) => { $tx.query($s, &[$(&$p),*]).await?.iter().map(|$r| $m).collect::<Vec<_>>() };
    ($tx:expr, $s:expr $(, $p:expr)*) => { trows! { $tx, $s $(, $p)* => |r| r.get(0) } };
}
macro_rules! srows {
    ($s:expr, $a:expr, $sql:expr $(, $p:expr)* => |$r:ident| $m:expr) => { sc! { $s, $a, |tx| Ok(trows! { tx, $sql $(, $p)* => |$r| $m }) } };
    ($s:expr, $a:expr, $sql:expr $(, $p:expr)*) => { srows! { $s, $a, $sql $(, $p)* => |r| r.get(0) } };
}

#[path = "memory_suite/agent_effort.rs"]
mod agent_effort;
#[path = "memory_suite/channels.rs"]
mod channels;
#[path = "memory_suite/data_report.rs"]
mod data_report;
#[path = "memory_suite/linking.rs"]
mod linking;
#[path = "memory_suite/migrate.rs"]
mod migrate;
#[path = "memory_suite/pages.rs"]
mod pages;
#[path = "memory_suite/search.rs"]
mod search;
#[path = "memory_suite/search_goals.rs"]
mod search_goals;
#[path = "memory_suite/secrets_check.rs"]
mod secrets_check;
#[path = "memory_suite/session_backfill.rs"]
mod session_backfill;
#[path = "memory_suite/session_lines.rs"]
mod session_lines;
#[path = "memory_suite/source_dates.rs"]
mod source_dates;
#[path = "memory_suite/storage_backup.rs"]
mod storage_backup;
#[path = "memory_suite/storage_check.rs"]
mod storage_check;
#[path = "memory_suite/store.rs"]
mod store;
#[path = "memory_suite/summaries.rs"]
mod summaries;

#[allow(dead_code)]
mod helpers {
    use std::fs;
    use std::path::{Path, PathBuf};
    use std::process::{self, Command, Output, Stdio};

    use lina_core::store::{AgentId, Store, StoreError, Transaction};
    use serde_json::Value;
    use tokio_postgres::{Client, NoTls};
    use uuid::Uuid;

    use crate::support::Database;

    pub const EXPORT: &str = concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/tests/fixtures/channels/two-channels.jsonl"
    );

    pub fn db_init(name: &str, ids: &[&str]) -> Database {
        let db = crate::support::database(name);
        set_agents(&db, ids);
        db
    }
    pub fn set_agents(db: &Database, ids: &[&str]) {
        for id in ids {
            db.lina_core(&["agent", "set", id, "--model", "test-model"]);
        }
    }
    pub async fn connect_pg(dsn: &str) -> Client {
        let (c, conn) = tokio_postgres::connect(dsn, NoTls).await.unwrap();
        tokio::spawn(conn);
        c
    }
    pub async fn owner(db: &Database) -> Client {
        connect_pg(&db.owner_dsn()).await
    }
    pub async fn store(db: &Database, pool: usize) -> Store {
        Store::connect(&db.app_dsn(), pool).await.unwrap()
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
    pub fn strs(xs: &[&str]) -> Vec<String> {
        xs.iter().map(|s| (*s).to_owned()).collect()
    }
    pub fn read_json(p: &Path) -> Value {
        serde_json::from_str(&fs::read_to_string(p).unwrap()).unwrap()
    }
    pub async fn open_conv(c: &Client, agent: &str, kind: &str) -> Uuid {
        let id = Uuid::new_v4();
        ex!(
            c,
            "INSERT INTO talk.conversations (conversation_id, agent_id, kind, system_prompt) VALUES ($1, $2, $3, '')",
            id,
            agent,
            kind
        );
        id
    }
    pub fn git_cfg(dir: &Path, extra: &[(&str, &str)], args: &[&str]) -> String {
        let base = [
            ("GIT_AUTHOR_NAME", "Owner"),
            ("GIT_AUTHOR_EMAIL", "owner@example.invalid"),
            ("GIT_COMMITTER_NAME", "Owner"),
            ("GIT_COMMITTER_EMAIL", "owner@example.invalid"),
            ("GIT_CONFIG_GLOBAL", "/dev/null"),
            ("GIT_CONFIG_NOSYSTEM", "1"),
        ];
        let out = Command::new("git")
            .current_dir(dir)
            .args(args)
            .stdin(Stdio::null())
            .envs(base)
            .envs(extra.iter().copied())
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "git {args:?} failed: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        String::from_utf8(out.stdout).unwrap().trim().to_owned()
    }
    pub fn lina_cli(envs: &[(&str, &str)], args: &[&str]) -> Output {
        Command::new(env!("CARGO_BIN_EXE_lina-core"))
            .args(args)
            .envs(envs.iter().copied())
            .output()
            .unwrap()
    }
    pub fn owner_cli(db: &Database, args: &[&str]) -> Output {
        lina_cli(&[("LINA_STORE_OWNER_DSN", &db.owner_dsn())], args)
    }
    pub fn cli_ok(out: &Output) -> String {
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
        String::from_utf8(out.stdout.clone()).unwrap()
    }
    pub fn cli_err(out: &Output) -> String {
        assert!(!out.status.success(), "{out:?}");
        String::from_utf8(out.stderr.clone()).unwrap()
    }
}
#[allow(unused_imports)]
pub use helpers::*;
