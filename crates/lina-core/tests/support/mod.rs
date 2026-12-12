//! A throwaway store for each test binary, bootstrapped as a real install bootstraps it, and one database for each
//! test made from it. The store is a temporary cluster of the machine's own Postgres when that Postgres has the
//! vector extension, as on the project's runners, which have no Docker; otherwise a container of the store's own image.

use std::env;
use std::ffi::OsStr;
use std::net::TcpListener;
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{self, Child, Command, Output, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Once, OnceLock};
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

#[allow(dead_code, reason = "the test binaries use the parts they need")]
pub mod s3;

use rustix::io::Errno;
use rustix::process::{Pid, setpgid, test_kill_process};

const OWNER_PASSWORD: &str = "owner";
const APP_PASSWORD: &str = "app";
/// A binary runs a test per CPU at once, each with a core that may hold its lock and a pool of 8 connections, and its
/// background tasks grow that pool; Postgres's default of 100 runs out on a machine of many CPUs.
const MAX_CONNECTIONS: &str = "max_connections=400";

enum Postgres {
    /// A cluster of the machine's Postgres whose tools are in this bin directory.
    Local {
        bin: PathBuf,
    },
    Container {
        name: String,
    },
}

struct Store {
    postgres: Postgres,
    port: String,
    // The pipe closes when this process ends, and that is what wakes the child.
    _watchdog: Child,
}

static STORE: OnceLock<Store> = OnceLock::new();

fn output(command: &mut Command) -> Output {
    command
        .output()
        .unwrap_or_else(|error| panic!("could not run {command:?}: {error}"))
}

/// macOS refuses to start Postgres when the locale is empty ("postmaster became multithreaded during
/// startup"). `en_US.UTF-8` is on the macOS runners. A Linux host may only have `C.UTF-8`, and `initdb`
/// rejects a locale that is not installed.
fn postgres_locale() -> &'static str {
    static LOCALE: OnceLock<String> = OnceLock::new();
    LOCALE
        .get_or_init(|| {
            let listed = Command::new("locale")
                .arg("-a")
                .output()
                .ok()
                .filter(|output| output.status.success())
                .map(|output| String::from_utf8_lossy(&output.stdout).into_owned())
                .unwrap_or_default();
            let names: Vec<&str> = listed
                .lines()
                .map(str::trim)
                .filter(|line| !line.is_empty())
                .collect();
            for wanted in ["en_US.UTF-8", "en_US.utf8", "C.UTF-8", "C.utf8", "C"] {
                if let Some(found) = names.iter().find(|name| name.eq_ignore_ascii_case(wanted)) {
                    return (*found).to_string();
                }
            }
            // `locale` missing: keep the locale the macOS runners have.
            "en_US.UTF-8".to_string()
        })
        .as_str()
}

fn localized(command: &mut Command) -> &mut Command {
    let locale = postgres_locale();
    command.env("LANG", locale).env("LC_ALL", locale)
}

fn run(command: &mut Command) -> String {
    let output = output(command);
    assert!(
        output.status.success(),
        "{command:?} failed:\n{}{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8(output.stdout).unwrap()
}

fn docker(args: &[&str]) -> Command {
    let mut command = Command::new("docker");
    command.args(args);
    command
}

fn owner_dsn(port: &str, database: &str) -> String {
    format!("host=127.0.0.1 port={port} user=lina password={OWNER_PASSWORD} dbname={database}")
}

/// The db service's image line, so the tests always run the image the store runs. On CI, `LINA_TEST_IMAGE` names the
/// same image already on the runner (scripts/ci/test_image.py checks its digest), so a test never pulls it.
fn image() -> String {
    if let Ok(local) = std::env::var("LINA_TEST_IMAGE") {
        return local;
    }
    include_str!(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../../services/store/compose.yaml"
    ))
    .lines()
    .find_map(|line| {
        line.trim()
            .strip_prefix("image: ")
            .filter(|image| image.starts_with("pgvector/pgvector:"))
    })
    .unwrap()
    .to_owned()
}

fn initdb() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .ancestors()
        .nth(2)
        .unwrap()
        .join("services/store/initdb")
}

fn watchdog<S: AsRef<OsStr>>(script: &str, args: &[S]) -> Child {
    // An absolute path, so a PATH without sh still lets the missing docker be the reported failure.
    let mut watchdog = Command::new("/bin/sh");
    watchdog
        .args(["-c", script, "sh"])
        .args(args)
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .env("LANG", postgres_locale())
        .env("LC_ALL", postgres_locale());
    // A terminal interrupt or a job kill signals this process's whole group. The child that removes the
    // store has to be outside that group, or it dies before the removal and the store stays up.
    unsafe {
        // SAFETY: setpgid is a plain syscall on integers, safe between fork and exec.
        watchdog.pre_exec(|| Ok(setpgid(None, None)?));
    }
    watchdog
        .spawn()
        .unwrap_or_else(|error| panic!("could not run {watchdog:?}: {error}"))
}

/// The pid recorded in a container name this helper minted (`lina-core-test-<pid>-<nanos>`).
fn test_container_pid(name: &str) -> Option<u32> {
    let rest = name.strip_prefix("lina-core-test-")?;
    let (pid, started) = rest.split_once('-')?;
    if started.is_empty() || !started.bytes().all(|byte| byte.is_ascii_digit()) {
        return None;
    }
    pid.parse().ok()
}

/// `ESRCH` is the only answer that means the owner is gone. A permission error means the pid exists
/// and may belong to a live run, so that container stays.
fn owner_is_dead(pid: u32) -> bool {
    let Ok(raw) = i32::try_from(pid) else {
        return false;
    };
    let Some(pid) = Pid::from_raw(raw) else {
        return false;
    };
    matches!(test_kill_process(pid), Err(Errno::SRCH))
}

/// Removes containers a dead run left. A name that carries this process's own id is one too: this runs
/// before the run starts its container, so that name can only be a pid reused from a dead run.
fn reap_dead_containers() {
    let listed = run(&mut docker(&[
        "ps",
        "--all",
        "--filter",
        "name=^lina-core-test-",
        "--format",
        "{{.Names}}",
    ]));
    for name in listed.lines() {
        let Some(pid) = test_container_pid(name) else {
            continue;
        };
        if pid == process::id() || owner_is_dead(pid) {
            output(&mut docker(&["rm", "--force", name]));
        }
    }
}

/// Uses `pg_config --bindir` so a Postgres bin directory off PATH still works when `pgvector` is installed.
fn local_postgres() -> Option<PathBuf> {
    let output = Command::new("pg_config")
        .args(["--bindir", "--sharedir"])
        .output()
        .ok()?;
    let stdout = String::from_utf8(output.stdout).ok()?;
    let (bin, share) = stdout.trim_end().split_once('\n')?;
    Path::new(share)
        .join("extension/vector.control")
        .is_file()
        .then(|| PathBuf::from(bin))
}

impl Store {
    /// A client tool such as createdb, run against this store as the superuser lina.
    fn client(&self, tool: &str) -> Command {
        match &self.postgres {
            Postgres::Local { bin } => {
                let mut command = Command::new(bin.join(tool));
                command.args(["--host", "127.0.0.1", "--port", &self.port]);
                command.args(["--username", "lina"]);
                command
            }
            Postgres::Container { name } => docker(&["exec", name, tool, "--username", "lina"]),
        }
    }

    /// Runs a shell line where this store's client tools are, connecting as the superuser lina; it must succeed.
    fn sh(&self, line: &str) {
        let mut command = match &self.postgres {
            Postgres::Local { bin } => {
                let path = format!("{}:{}", bin.display(), env::var("PATH").unwrap_or_default());
                let mut command = Command::new("/bin/sh");
                command
                    .args(["-c", line])
                    .envs([("PATH", path.as_str()), ("PGPORT", self.port.as_str())])
                    .envs([("PGHOST", "127.0.0.1"), ("PGUSER", "lina")]);
                command
            }
            Postgres::Container { name } => {
                docker(&["exec", "--env", "PGUSER=lina", name, "sh", "-c", line])
            }
        };
        run(&mut command);
    }
}

/// The folder that holds the test clusters: `LINA_TEST_PG_ROOT` when it is set, otherwise cargo's temporary folder
/// in the target directory. A self-hosted runner sets it to a memory-backed folder, so the clusters write nothing to
/// its disk, as on GitHub's runners, where the store runs in a container on tmpfs.
fn cluster_root() -> PathBuf {
    env::var_os("LINA_TEST_PG_ROOT")
        .filter(|root| !root.is_empty())
        .map_or_else(|| PathBuf::from(env!("CARGO_TARGET_TMPDIR")), PathBuf::from)
}

fn start_local(bin: PathBuf, name: &str) -> Store {
    let dir = cluster_root().join(name);
    let data = dir.join("data");
    let watchdog = watchdog(
        r#"cat >/dev/null; "$1/pg_ctl" -D "$2/data" -m immediate stop; rm -rf "$2""#,
        &[bin.as_os_str(), dir.as_os_str()],
    );

    run(localized(
        Command::new(bin.join("initdb"))
            .args([
                "-U",
                "lina",
                "--auth=trust",
                "-E",
                "UTF8",
                "--no-sync",
                "-D",
            ])
            .arg(&data),
    ));
    let port = TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
        .port()
        .to_string();
    // No unix socket, so the length of the checkout's path never matters. The cluster is thrown away, so its WAL
    // serves no replica, holds no full-page images and is never zero-filled: on a runner whose disk holds the
    // cluster, that WAL was much of what a test run wrote.
    let options = format!(
        "-c listen_addresses=127.0.0.1 -c port={port} -c unix_socket_directories='' -c fsync=off -c {MAX_CONNECTIONS} -c wal_level=minimal -c max_wal_senders=0 -c full_page_writes=off"
    );
    run(localized(
        Command::new(bin.join("pg_ctl"))
            .args(["-w", "-o", &options, "-D"])
            .arg(&data)
            .arg("-l")
            .arg(dir.join("log"))
            .arg("start"),
    ));

    // The script calls psql by name.
    let path = format!("{}:{}", bin.display(), env::var("PATH").unwrap_or_default());
    let store = Store {
        postgres: Postgres::Local { bin },
        port,
        _watchdog: watchdog,
    };
    run(store.client("createdb").arg("lina"));
    run(Command::new("sh")
        .arg(initdb().join("10-lina-store.sh"))
        .envs([
            ("POSTGRES_USER", "lina"),
            ("POSTGRES_DB", "lina"),
            ("LINA_APP_PASSWORD", APP_PASSWORD),
            ("PGHOST", "127.0.0.1"),
            ("PGPORT", &store.port),
            ("PATH", &path),
        ]));
    store
}

fn start_container(name: String) -> Store {
    // Once for the process: a later store's reaping would take this process's earlier container for a dead run's.
    static REAPED: Once = Once::new();
    REAPED.call_once(reap_dead_containers);
    let watchdog = watchdog(r#"cat >/dev/null; docker rm --force "$1""#, &[&name]);
    let image = image();

    run(docker(&["run", "--detach", "--rm", "--name", &name])
        .args(["--publish", "127.0.0.1::5432"])
        .args(["--tmpfs", "/var/lib/postgresql/data"])
        .args(["-e", "POSTGRES_USER=lina", "-e", "POSTGRES_DB=lina"])
        .args(["-e", &format!("POSTGRES_PASSWORD={OWNER_PASSWORD}")])
        .args(["-e", &format!("LINA_APP_PASSWORD={APP_PASSWORD}")])
        .arg("--volume")
        .arg(format!(
            "{}:/docker-entrypoint-initdb.d:ro",
            initdb().display()
        ))
        .args([
            image.as_str(),
            "postgres",
            "-c",
            "fsync=off",
            "-c",
            MAX_CONNECTIONS,
        ]));
    let published = run(&mut docker(&["port", &name, "5432/tcp"]));
    let port = published.trim().rsplit_once(':').unwrap().1.to_owned();

    // The bootstrap server listens on its unix socket only, so TCP answers once initdb.d has run.
    let deadline = Instant::now() + Duration::from_secs(60);
    let ready = [
        "exec",
        &name,
        "pg_isready",
        "--host",
        "127.0.0.1",
        "--username",
        "lina",
        "--dbname",
        "lina",
    ];
    while !output(&mut docker(&ready)).status.success() {
        if Instant::now() > deadline {
            let logs = output(&mut docker(&["logs", &name]));
            panic!(
                "the store in {name} was not ready after 60 s:\n{}{}",
                String::from_utf8_lossy(&logs.stdout),
                String::from_utf8_lossy(&logs.stderr)
            );
        }
        thread::sleep(Duration::from_millis(200));
    }

    Store {
        postgres: Postgres::Container { name },
        port,
        _watchdog: watchdog,
    }
}

/// A name no other store can have: the pid separates processes, and the number after it rises on every call. The
/// clock supplies that number, so a pid reused from a dead run does not meet its leftover folder; the clock alone
/// ticks in whole microseconds on macOS, so two threads that read it together would get one number.
#[allow(dead_code)]
pub fn store_name() -> String {
    static LAST: AtomicU64 = AtomicU64::new(0);
    let now = SystemTime::now().duration_since(UNIX_EPOCH).unwrap();
    let now = u64::try_from(now.as_nanos()).unwrap();
    let mut number = 0;
    LAST.try_update(Ordering::Relaxed, Ordering::Relaxed, |last| {
        number = now.max(last + 1);
        Some(number)
    })
    .unwrap();
    format!("lina-core-test-{}-{number}", process::id())
}

/// A store as an install's first start leaves it, before any migration.
fn start() -> Store {
    let name = store_name();
    match local_postgres() {
        Some(bin) => start_local(bin, &name),
        None => start_container(name),
    }
}

fn migrate(store: &Store, database: &str) {
    run(Command::new(env!("CARGO_BIN_EXE_lina-core"))
        .arg("migrate")
        .env("LINA_STORE_OWNER_DSN", owner_dsn(&store.port, database)));
}

fn store() -> &'static Store {
    STORE.get_or_init(|| {
        let store = start();
        migrate(&store, "lina");
        store
    })
}

#[allow(dead_code)]
pub fn client_headers(client: &'static str) -> reqwest::header::HeaderMap {
    let mut headers = reqwest::header::HeaderMap::new();
    headers.insert(
        "x-lina-client",
        reqwest::header::HeaderValue::from_static(client),
    );
    headers
}

/// A store of its own that no migration has run on: what an install's first `lina-core migrate` meets. It is
/// removed when the test process ends.
#[allow(dead_code)]
pub struct Unmigrated(Store);

#[allow(dead_code)]
pub fn unmigrated() -> Unmigrated {
    Unmigrated(start())
}

#[allow(dead_code)]
impl Unmigrated {
    pub fn owner_dsn(&self, database: &str) -> String {
        owner_dsn(&self.0.port, database)
    }

    /// The connection string the app's role uses on one of this store's databases.
    pub fn app_dsn(&self, database: &str) -> String {
        format!(
            "host=127.0.0.1 port={} user=lina_app password={APP_PASSWORD} dbname={database}",
            self.0.port
        )
    }

    /// Runs `lina-core migrate` on one of this store's databases; it must succeed.
    pub fn migrate(&self, database: &str) {
        migrate(&self.0, database);
    }

    /// Runs a shell line where this store's client tools are, connecting as the superuser lina; it must succeed.
    pub fn sh(&self, line: &str) {
        self.0.sh(line);
    }
}

/// A fresh database holding the migrated store, with nothing written to it.
pub struct Database {
    store: &'static Store,
    name: String,
}

pub fn database(name: &str) -> Database {
    let store = store();
    // file_copy copies the template's files; the default strategy writes the whole template to the WAL as well.
    run(store
        .client("createdb")
        .args(["--template", "lina", "--strategy", "file_copy", name]));
    Database {
        store,
        name: name.to_owned(),
    }
}

impl Drop for Database {
    // Gone before the kernel writes most of its copied files out, so a test's database seldom reaches the disk.
    fn drop(&mut self) {
        output(self.store.client("dropdb").args(["--force", &self.name]));
    }
}

impl Database {
    pub fn app_dsn(&self) -> String {
        format!(
            "host=127.0.0.1 port={} user=lina_app password={APP_PASSWORD} dbname={}",
            self.store.port, self.name
        )
    }

    pub fn owner_dsn(&self) -> String {
        owner_dsn(&self.store.port, &self.name)
    }

    /// Runs a shell line where the client tools of this database's store are, connecting as the superuser lina; it
    /// must succeed.
    #[allow(dead_code)]
    pub fn sh(&self, line: &str) {
        self.store.sh(line);
    }

    /// Runs the lina-core binary with the owner's and the app's connection strings of this database; it must succeed.
    /// Returns what it printed.
    pub fn lina_core(&self, args: &[&str]) -> String {
        run(Command::new(env!("CARGO_BIN_EXE_lina-core"))
            .args(args)
            .env("LINA_STORE_OWNER_DSN", self.owner_dsn())
            .env("LINA_STORE_DSN", self.app_dsn()))
    }
}
