//! `lina-core serve` against a test database and a mock magpie, for the tests that talk to it over its paths.

use std::cell::RefCell;
use std::fs;
use std::io::{BufRead, BufReader};
use std::os::unix::fs::PermissionsExt as _;
use std::path::{Path, PathBuf};
use std::process::{self, Child, Command, Stdio};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::mpsc::{self, Receiver};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use crate::magpie::Magpie;
use crate::support::Database;

pub const TOKEN: &str = "synthetic-app-token";
pub const KEY: &str = "synthetic-magpie-key";
/// The serve arguments of a test that asserts what the goal driver does. Every other test core runs without it, so it
/// does not queue, wake or judge between a test's steps.
#[allow(dead_code, reason = "only the binaries that test the driver read it")]
pub const GOAL_DRIVER_ON: &[&str] = &["--goal-driver", "on"];

/// A tailnet address whois names the owner's `phone`, which [`owner_args`] lists. A test sends it as
/// `X-Forwarded-For`: its direct peer is loopback, so the gate checks that entry.
#[allow(dead_code, reason = "only the tests of the app's writes pass the gate")]
pub const OWNER_ADDRESS: &str = "100.64.0.1";
/// A tailnet address whois names the owner's login on a device `stranger`, which [`owner_args`] does not list.
#[allow(dead_code, reason = "only the tests of the app's writes pass the gate")]
pub const OTHER_ADDRESS: &str = "100.64.0.2";

/// A whois of the two addresses above; any other address is not on the tailnet.
const TAILSCALE: &str = r#"#!/bin/sh
[ "$1 $2" = "whois --json" ] || exit 1
case "$3" in
    100.64.0.1) device=phone ;;
    100.64.0.2) device=stranger ;;
    *) exit 1 ;;
esac
printf '{"Node":{"ComputedName":"%s","Name":"%s.example.ts.net."},"UserProfile":{"LoginName":"owner@example.com"}}\n' "$device" "$device"
"#;

/// The `serve` arguments that put the writes behind the gate with the owner `owner@example.com` on the device `phone`,
/// asking a fake tailscale this writes into `folder`.
#[allow(dead_code, reason = "only the tests of the app's writes pass the gate")]
pub fn owner_args(folder: &Path) -> Vec<String> {
    let script = folder.join("tailscale");
    fs::write(&script, TAILSCALE).unwrap();
    fs::set_permissions(&script, fs::Permissions::from_mode(0o755)).unwrap();
    [
        "--owner-login",
        "owner@example.com",
        "--owner-devices",
        "phone",
        "--tailscale",
        script.to_str().unwrap(),
    ]
    .map(str::to_owned)
    .to_vec()
}

/// `lina-core serve` on a port it chose itself, killed when dropped.
pub struct Core {
    child: Child,
    #[allow(dead_code, reason = "only the tests that call the app read it")]
    pub agents: String,
    /// Its LINA_HOME; empty for a core started elsewhere and handed to [`Core::listening`].
    #[allow(dead_code, reason = "only the tests that write into the home read it")]
    pub home: PathBuf,
    stderr: Arc<Mutex<Vec<String>>>,
    /// Gets a message once its stderr is read to the end.
    read_out: Option<Mutex<Receiver<()>>>,
}

/// `lina-core serve` against this database and magpie, with the goal driver off and nothing set on where its output
/// goes. A later `--goal-driver on` wins. With the `engine` feature, on the real engine.
///
/// It passes no switch that keeps the core from writing into its home: the test that a fresh home gets no
/// `mcp.json` (tests/goals_suite/home.rs) relies on that.
pub fn command(database: &Database, magpie: &Magpie) -> Command {
    let mut command = Command::new(env!("CARGO_BIN_EXE_lina-core"));
    command
        .args(["serve", "--listen", "127.0.0.1:0", "--goal-driver", "off"])
        .env("LINA_HOME", home())
        .env("LINA_STORE_DSN", database.app_dsn())
        .env("LINA_STORE_OWNER_DSN", database.owner_dsn())
        .env("LINA_APP_TOKEN", TOKEN)
        .env("MAGPIE_API_KEY", KEY)
        .env("MAGPIE_BASE_URL", magpie.base_url());
    // A core does not start without an engine. A target built with the `engine` feature runs every turn of its cores
    // on the real engine. A target built without it builds no real one, so its cores get the stand-in, which is
    // enough for a test that runs no turn. A later `--engine` among a test's own arguments wins.
    #[cfg(feature = "engine")]
    command.arg("--engine").arg(engine());
    #[cfg(not(feature = "engine"))]
    command.arg("--engine").arg(stand_in());
    command
}

/// The `lina-engine` built from `engine/`, which `LINA_ENGINE` names. With the `engine` feature every test core is
/// served on it ([`command`]).
#[cfg(feature = "engine")]
pub fn engine() -> PathBuf {
    std::env::var_os("LINA_ENGINE")
        .expect("LINA_ENGINE names the lina-engine binary built from engine/")
        .into()
}

/// The stand-in engine (tests/fixtures/engine_stand_in.rs) as `--engine` names it: a script that starts it with the
/// arguments it reads, whatever the core passes. Without the `engine` feature every test core is served on it
/// ([`command`]).
#[cfg(not(feature = "engine"))]
fn stand_in() -> PathBuf {
    let dir = home();
    let script = dir.join("engine");
    fs::write(
        &script,
        format!(
            "#!/bin/sh\nexec '{}' '{d}/env' '{d}/pids' hello '{d}/record'\n",
            env!("CARGO_BIN_EXE_engine-stand-in"),
            d = dir.display(),
        ),
    )
    .unwrap();
    fs::set_permissions(&script, fs::Permissions::from_mode(0o755)).unwrap();
    script
}

/// A home [`home`] made. Removing it removes nothing the engine extracted through `engine/natives`:
/// that entry is a link, and the add-on stays in the one shared directory.
struct Home {
    path: PathBuf,
}

impl Drop for Home {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.path);
    }
}

thread_local! {
    // A test reads files in the home after it has killed the core, so the directory outlives the
    // core and goes when this thread ends.
    static HOMES: RefCell<Vec<Home>> = const { RefCell::new(Vec::new()) };
}

fn claim_home(path: &Path) -> Option<Home> {
    HOMES.with(|homes| {
        let mut homes = homes.borrow_mut();
        let index = homes.iter().position(|home| home.path == path)?;
        Some(homes.swap_remove(index))
    })
}

fn home() -> PathBuf {
    static NEXT: AtomicUsize = AtomicUsize::new(0);
    let next = NEXT.fetch_add(1, Ordering::Relaxed);
    let home =
        Path::new(env!("CARGO_TARGET_TMPDIR")).join(format!("core-home-{}-{next}", process::id()));
    let _ = fs::remove_dir_all(&home);
    fs::create_dir_all(&home).unwrap();
    share_natives(&home);
    HOMES.with(|homes| homes.borrow_mut().push(Home { path: home.clone() }));
    home
}

fn share_natives(home: &Path) {
    #[cfg(feature = "engine")]
    {
        let shared = Path::new(env!("CARGO_TARGET_TMPDIR")).join("engine-natives");
        fs::create_dir_all(&shared).unwrap();
        let natives = home.join("engine/natives");
        if fs::symlink_metadata(&natives).is_ok() {
            return;
        }
        fs::create_dir_all(natives.parent().unwrap()).unwrap();
        std::os::unix::fs::symlink(&shared, &natives).unwrap();
    }
    #[cfg(not(feature = "engine"))]
    let _ = home;
}

fn env_path(command: &Command, key: &str) -> PathBuf {
    command
        .get_envs()
        .find_map(|(name, value)| (name == key).then_some(value).flatten())
        .map(PathBuf::from)
        .unwrap()
}

impl Core {
    #[allow(
        dead_code,
        reason = "the binaries that test the goal driver start with arguments"
    )]
    pub fn start(database: &Database, magpie: &Magpie) -> Self {
        Self::start_with(database, magpie, &[])
    }

    #[allow(
        dead_code,
        reason = "the binaries that test the goal driver start with arguments"
    )]
    pub fn start_with(database: &Database, magpie: &Magpie, vars: &[(&str, &str)]) -> Self {
        Self::launch(database, magpie, vars, &[])
    }

    #[allow(
        dead_code,
        reason = "not every test binary passes extra serve arguments"
    )]
    pub fn start_with_args(database: &Database, magpie: &Magpie, args: &[&str]) -> Self {
        Self::launch(database, magpie, &[], args)
    }

    #[allow(dead_code, reason = "not every test binary sets both")]
    pub fn launch(
        database: &Database,
        magpie: &Magpie,
        vars: &[(&str, &str)],
        args: &[&str],
    ) -> Self {
        let mut command = command(database, magpie);
        let created = env_path(&command, "LINA_HOME");
        command
            .args(args)
            .envs(vars.iter().copied())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        // The last value set wins, so a test's own LINA_HOME among `vars` is the one read here.
        let home = env_path(&command, "LINA_HOME");
        if home != created {
            drop(claim_home(&created));
        }
        share_natives(&home);
        let mut child = command.spawn().unwrap();
        // Read to its end, so a core that logs much never stops on a full pipe; a failing test still shows the lines.
        let stderr = Arc::new(Mutex::new(Vec::new()));
        let lines = Arc::clone(&stderr);
        let pipe = child.stderr.take().unwrap();
        let (end, read_out) = mpsc::channel();
        thread::spawn(move || {
            for line in BufReader::new(pipe).lines().map_while(Result::ok) {
                eprintln!("{line}");
                lines.lock().unwrap().push(line);
            }
            let _ = end.send(());
        });
        // The line comes after the bind, so the port accepts from here on.
        let mut line = String::new();
        BufReader::new(child.stdout.take().unwrap())
            .read_line(&mut line)
            .unwrap();
        let mut core = Self::listening(child, &line);
        core.home = home;
        core.stderr = stderr;
        core.read_out = Some(Mutex::new(read_out));
        core
    }

    pub fn listening(child: Child, line: &str) -> Self {
        let address = line
            .trim()
            .strip_prefix("lina-core: listening on ")
            .unwrap_or_else(|| panic!("lina-core serve did not start: {line:?}"))
            .to_owned();
        Self {
            child,
            agents: format!("http://{address}/api/lina/agents"),
            home: PathBuf::new(),
            stderr: Arc::default(),
            read_out: None,
        }
    }

    #[allow(dead_code, reason = "not every test binary shuts the core down")]
    pub fn terminate(&mut self) {
        let pid = self.child.id().to_string();
        assert!(
            Command::new("kill")
                .args(["-TERM", &pid])
                .status()
                .unwrap()
                .success()
        );
        let deadline = Instant::now() + Duration::from_secs(30);
        while self.child.try_wait().unwrap().is_none() {
            assert!(
                Instant::now() < deadline,
                "the core did not exit on SIGTERM"
            );
            thread::sleep(Duration::from_millis(20));
        }
    }

    /// Stops the core and waits until its stderr is read to the end, so a check that a line is missing, or is there
    /// once, sees every line the core wrote, however late the line is read.
    #[allow(
        dead_code,
        reason = "only the tests that check what the core never wrote read it"
    )]
    pub fn stop_reading(&mut self) -> Vec<String> {
        self.terminate();
        if let Some(read_out) = self.read_out.take() {
            read_out
                .into_inner()
                .unwrap()
                .recv_timeout(Duration::from_secs(30))
                .expect("the core's stderr ends after it exits");
        }
        self.stderr()
    }

    /// The core's process id, whose children are the processes it started.
    #[allow(
        dead_code,
        reason = "only the tests that look for the core's children read it"
    )]
    pub fn pid(&self) -> u32 {
        self.child.id()
    }

    #[allow(dead_code, reason = "not every test binary reads the log")]
    pub fn stderr(&self) -> Vec<String> {
        self.stderr.lock().unwrap().clone()
    }

    /// Returns once a line of stderr contains `line`. The core writes some lines after the row a test
    /// already saw, so one read of the log races them.
    #[allow(dead_code, reason = "only the tests that wait for a log line call it")]
    pub async fn logged(&self, line: &str) {
        let deadline = Instant::now() + Duration::from_secs(30);
        while !self.stderr().iter().any(|entry| entry.contains(line)) {
            assert!(
                Instant::now() < deadline,
                "stderr never held {line:?}: {:?}",
                self.stderr()
            );
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    }
}

impl Drop for Core {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}
