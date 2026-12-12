//! Run secret injection, masking, leak detection, and cleanup tests (lina#1672). A value reaches a run only in a
//! variable and no file holds it (#843).

use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use axum::Router;
use axum::body::Bytes;
use axum::extract::State;
use axum::http::header::{AUTHORIZATION, CONTENT_TYPE};
use axum::http::{HeaderMap, StatusCode, Uri};
use lina_core::goals::{self, GoalId, RunId, TaskId, TaskKind};
use lina_core::permissions::secrets::{self, Field, Secret, Secrets as _, StandIn, Vault};
use lina_core::store::Store;
use tokio::net::TcpListener;
use uuid::Uuid;

use super::lina_node::{self, Runner, Scratch};
use super::magpie::Magpie;
use super::support::Database;
use super::{TaskOpts, env, eventually, join_machine, queue_one, reaches, shared};

const PASSWORD: &str = "mail-pass-7f3k9q";
const KEY: &str =
    "-----BEGIN STAND-IN KEY-----\nc3RhbmQtaW4ta2V5LWJvZHk=\n-----END STAND-IN KEY-----";

async fn vault_core(name: &str, db: &Database, magpie: &Magpie) -> String {
    let store = Store::connect(&db.app_dsn(), 8).await.unwrap();
    let model = lina_core::model::Magpie::new(&magpie.base_url(), "synthetic-magpie-key").unwrap();
    let home = Path::new(env!("CARGO_TARGET_TMPDIR")).join(name);
    fs::create_dir_all(&home).unwrap();
    let vault = Vault::StandIn {
        name: "stand-in".into(),
        items: StandIn::default(),
    };
    let fields = [("password", PASSWORD), ("key", KEY)].map(|(l, v)| Field {
        label: l.into(),
        value: Secret::from(v.to_owned()),
        concealed: true,
    });
    vault.add("mail", fields.into()).await.unwrap();
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = format!("http://{}", listener.local_addr().unwrap());
    let dsn = db.owner_dsn().parse().unwrap();
    let core = lina_core::serve::Core {
        app: None,
        cors: None,
        engine: env!("CARGO_BIN_EXE_engine-stand-in").into(),
        forge: None,
        forge_sync: None,
        goal_driver: false,
        hold: Duration::from_secs(1800),
        large_files: lina_core::large_files::LargeFiles::built_in(home.join("large-files")),
        home,
        lease: Duration::from_secs(2),
        model,
        owner: lina_core::serve::Owner::local(),
        owner_store: lina_core::store::OwnerStore::connect(dsn, 2).await.unwrap(),
        secrets: Some(Arc::new(vault)),
        spool: None,
        store,
        ticket_life: Duration::from_secs(30),
        tool_limit: Duration::from_secs(60),
        token: "synthetic-app-token".into(),
    };
    tokio::spawn(lina_core::serve::serve(listener, core));
    address
}

struct SecretCtx {
    db: Database,
    magpie: Magpie,
    store: Store,
    scratch: Scratch,
    origin: Option<PathBuf>,
    folder: PathBuf,
    _runner: Option<Runner>,
    core: Option<(String, String)>,
    name: &'static str,
}

impl SecretCtx {
    async fn new(name: &'static str, with_origin: bool) -> Self {
        let (db, store, magpie) = env(name).await;
        let scratch = Scratch::new(name);
        let origin = with_origin.then(|| lina_node::origin(&scratch.0));
        let folder = scratch.0.join("machine");
        Self {
            db,
            magpie,
            store,
            scratch,
            origin,
            folder,
            _runner: None,
            core: None,
            name,
        }
    }
    fn origin(&self) -> &Path {
        self.origin.as_deref().unwrap()
    }
    fn code(&self) -> TaskKind {
        TaskKind::Code {
            repo: self.origin().to_str().unwrap().to_owned(),
            base: None,
        }
    }
    fn other() -> TaskKind {
        TaskKind::Other { doer: None }
    }
    async fn queue(&self, kind: TaskKind, brief: &str) -> (TaskId, RunId) {
        let (_, task, run) = self
            .queue_with(kind, brief, vec![entry("password", "MAIL_PASSWORD", false)])
            .await;
        (task, run)
    }
    async fn queue_with(
        &self,
        kind: TaskKind,
        brief: &str,
        secrets: Vec<secrets::Entry>,
    ) -> (GoalId, TaskId, RunId) {
        let opts = TaskOpts {
            title: "Sign in",
            purpose: "Sign in to the service.",
            done_when: r#"{"nonempty_files":["notes.md"]}"#,
            kind,
            brief,
            secrets,
            ..Default::default()
        };
        queue_one(&self.store, "Sign in", opts).await
    }
    async fn start(&mut self) {
        let (_, token) = join_machine(&self.store, "box").await;
        let core = vault_core(self.name, &self.db, &self.magpie).await;
        self.core = Some((core, token));
        self.run_node(None);
    }
    /// Starts the runner again on the same folder; `through` is a stand-in for the core's address.
    fn run_node(&mut self, through: Option<&str>) {
        self._runner = None;
        let (core, token) = self.core.as_ref().unwrap();
        let bin = lina_node::stand_in(&self.scratch.0);
        self._runner = Some(Runner::start_at(
            &self.folder,
            through.unwrap_or(core),
            token,
            1,
            &bin,
            &[],
        ));
    }
    fn core_home(&self) -> PathBuf {
        Path::new(env!("CARGO_TARGET_TMPDIR")).join(self.name)
    }
    /// Every file of the runner's folder, the runner's home and the core's home that holds a value. The stand-in
    /// tool's own files are the tool's, as a real tool's would be, and are not searched.
    fn files_holding_a_value(&self) -> Vec<PathBuf> {
        let mut found = Vec::new();
        for root in [
            &self.folder,
            &lina_node::home(&self.folder),
            &self.core_home(),
        ] {
            holding(root, &mut found);
        }
        found
    }
    async fn reaches(
        &self,
        run: RunId,
        state: &str,
    ) -> (String, Option<i32>, Option<String>, Option<String>) {
        reaches(&self.store, run, state).await
    }
    fn task_dir(&self, task: TaskId) -> PathBuf {
        self.folder.join("tasks").join(task.0.to_string())
    }
}

/// The cause a run ends with when its task asks for a value as a file (#843).
fn refused_as_a_file(item: &str, env: &str) -> String {
    format!(
        "secrets: \"{item}\" is asked for as a file in {env}, and a run is given values only in variables; it did not start"
    )
}

fn entry(field: &str, env_var: &str, file: bool) -> secrets::Entry {
    secrets::Entry {
        item: "mail".into(),
        field: field.into(),
        env: env_var.into(),
        file,
    }
}

fn holding(dir: &Path, found: &mut Vec<PathBuf>) {
    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let (path, kind) = (entry.path(), entry.file_type().unwrap());
        if kind.is_dir() {
            holding(&path, found);
        } else if kind.is_file() {
            let bytes = fs::read(&path).unwrap_or_default();
            let held = [PASSWORD.as_bytes(), KEY.as_bytes()]
                .into_iter()
                .chain(KEY.lines().map(str::as_bytes))
                .any(|v| bytes.windows(v.len()).any(|w| w == v));
            if held {
                found.push(path);
            }
        }
    }
}

/// What the run's tool sees while it runs: whether its task folder has a secrets folder, and how many files
/// of the machine and its home hold the value.
const LOOKS: &str = r#"if [ -e ../secrets ]; then echo "secrets folder: yes"; else echo "secrets folder: no"; fi
echo "files with the value: $(grep -rlF -- "$MAIL_PASSWORD" ../../.. "$HOME" 2>/dev/null | wc -l | tr -d ' ')"
"#;

const PRINTS: &str = r#"echo "password: $MAIL_PASSWORD"
echo 'signed in' > notes.md
printf 'result: done\nstands: It is signed in.\nnext: Read the notes.\nartifacts: notes.md\n\nSee the notes.\n' > RESULT.md
"#;

fn log_of(c: &SecretCtx, task: TaskId) -> String {
    fs::read_to_string(c.task_dir(task).join("log.txt")).unwrap()
}

fn printed<'a>(log: &'a str, prefix: &str) -> Option<&'a str> {
    log.lines().find_map(|l| l.strip_prefix(prefix))
}

async fn secret_uses(c: &SecretCtx, run: RunId) -> i64 {
    shared(&c.store, async |tx| {
        Ok(tx
            .query_one(
                "SELECT count(*) FROM permissions.secret_uses WHERE run_id = $1",
                &[&run.0],
            )
            .await?
            .get(0))
    })
    .await
}

async fn stored_secrets(c: &SecretCtx, task: TaskId) -> serde_json::Value {
    shared(&c.store, async |tx| {
        Ok(tx
            .query_one(
                "SELECT secrets FROM goals.tasks WHERE task_id = $1",
                &[&task.0],
            )
            .await?
            .get(0))
    })
    .await
}

async fn pid_in(path: &Path) -> i32 {
    let text = eventually("the tool wrote no pid", async || {
        fs::read_to_string(path).ok().filter(|p| p.ends_with('\n'))
    })
    .await;
    text.trim().parse().unwrap()
}

async fn in_log(c: &SecretCtx, task: TaskId, line: &str) {
    eventually(line, async || {
        log_of_now(c, task).contains(line).then_some(())
    })
    .await;
}

fn log_of_now(c: &SecretCtx, task: TaskId) -> String {
    fs::read_to_string(c.task_dir(task).join("log.txt")).unwrap_or_default()
}

#[tokio::test]
async fn a_run_gets_its_value_in_a_variable_and_no_file_holds_it_while_it_runs_or_after() {
    let mut c = SecretCtx::new("run_secrets_handed", false).await;
    let (task, run) = c
        .queue(SecretCtx::other(), &format!("{LOOKS}{PRINTS}"))
        .await;
    c.start().await;
    c.reaches(run, "proven").await;
    let stored = shared(&c.store, async |tx| {
        goals::artifact(tx, run, "notes.md").await
    })
    .await
    .unwrap();
    let sent = lina_core::artifacts::sha256(b"signed in\n").to_vec();
    assert_eq!((stored.sha256, stored.bytes), (sent, 10));
    let tf = c.task_dir(task);
    assert!(!tf.join("upload").exists());
    let log = log_of(&c, task);
    assert_eq!(printed(&log, "secrets folder: "), Some("no"), "{log}");
    assert_eq!(printed(&log, "files with the value: "), Some("0"), "{log}");
    assert_eq!(
        printed(&log, "password: "),
        Some("[secret MAIL_PASSWORD]"),
        "{log}"
    );
    let brief = fs::read_to_string(tf.join("brief.md")).unwrap();
    assert!(
        brief.contains("MAIL_PASSWORD holds the item \"mail\". Use it. Never print it and never write it to a file.\n"),
        "{brief}"
    );
    assert!(!tf.join("secrets").exists());
    assert_eq!(c.files_holding_a_value(), Vec::<PathBuf>::new());
    assert_eq!(secret_uses(&c, run).await, 1);
}

#[tokio::test]
async fn a_task_that_asks_for_a_file_does_not_start_and_its_value_is_never_read() {
    let mut c = SecretCtx::new("run_secrets_file_asked", false).await;
    let asks = vec![
        entry("password", "MAIL_PASSWORD", false),
        entry("key", "MAIL_KEY_FILE", true),
    ];
    let (_, file_task, file_run) = c
        .queue_with(SecretCtx::other(), "touch ../tool-ran", asks)
        .await;
    let (_, old_task, old_run) = c
        .queue_with(
            SecretCtx::other(),
            PRINTS,
            vec![entry("password", "MAIL_PASSWORD", false)],
        )
        .await;
    // A task stored before `file` was written to its description.
    shared(&c.store, async |tx| {
        tx.execute(
            "UPDATE goals.tasks SET secrets = '[{\"item\": \"mail\", \"field\": \"password\", \"env\": \"MAIL_PASSWORD\"}]' WHERE task_id = $1",
            &[&old_task.0],
        )
        .await?;
        Ok(())
    })
    .await;
    let (file_before, old_before) = (
        stored_secrets(&c, file_task).await,
        stored_secrets(&c, old_task).await,
    );
    c.start().await;

    let (cause, code, result, _) = c.reaches(file_run, "unverified").await;
    assert_eq!(cause, refused_as_a_file("mail", "MAIL_KEY_FILE"));
    assert_eq!((code, result), (None, None));
    assert_eq!(secret_uses(&c, file_run).await, 0);
    assert!(
        !c.task_dir(file_task).exists(),
        "the runner was given the run"
    );

    c.reaches(old_run, "proven").await;
    assert_eq!(
        printed(&log_of(&c, old_task), "password: "),
        Some("[secret MAIL_PASSWORD]")
    );
    assert_eq!(secret_uses(&c, old_run).await, 1);

    assert_eq!(stored_secrets(&c, file_task).await, file_before);
    assert_eq!(stored_secrets(&c, old_task).await, old_before);
    assert_eq!(c.files_holding_a_value(), Vec::<PathBuf>::new());
}

#[derive(Clone)]
struct OldCore {
    core: String,
    client: reqwest::Client,
}

/// Stands in for a core from before #843: it hands every secret as a file, as a task that asked for one was.
async fn as_an_old_core(
    State(old): State<OldCore>,
    uri: Uri,
    headers: HeaderMap,
    body: Bytes,
) -> (StatusCode, Bytes) {
    let resp = old
        .client
        .post(format!("{}{}", old.core, uri.path()))
        .header(AUTHORIZATION, &headers[AUTHORIZATION])
        .header(CONTENT_TYPE, "application/json")
        .body(body)
        .send()
        .await
        .unwrap();
    let status = StatusCode::from_u16(resp.status().as_u16()).unwrap();
    let mut bytes = resp.bytes().await.unwrap();
    if uri.path().ends_with("/poll")
        && let Ok(mut answer) = serde_json::from_slice::<serde_json::Value>(&bytes)
        && let Some(handed) = answer["run"]["secrets"].as_array_mut()
    {
        for one in handed {
            one["file"] = true.into();
        }
        bytes = serde_json::to_vec(&answer).unwrap().into();
    }
    (status, bytes)
}

#[tokio::test]
async fn a_runner_asked_for_a_file_by_an_older_core_starts_no_tool_and_writes_no_value() {
    let mut c = SecretCtx::new("run_secrets_old_core", false).await;
    let (_, task, run) = c
        .queue_with(
            SecretCtx::other(),
            "touch ../tool-ran",
            vec![entry("password", "MAIL_PASSWORD", false)],
        )
        .await;
    c.start().await;
    c._runner = None;
    let old = OldCore {
        core: c.core.as_ref().unwrap().0.clone(),
        client: reqwest::Client::new(),
    };
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let through = format!("http://{}", listener.local_addr().unwrap());
    let router = Router::new().fallback(as_an_old_core).with_state(old);
    tokio::spawn(async move { axum::serve(listener, router).await });
    c.run_node(Some(&through));

    let line = refused_as_a_file("mail", "MAIL_PASSWORD");
    let (cause, code, result, _) = c.reaches(run, "unverified").await;
    assert!(cause.starts_with(&format!("exit: {line}")), "{cause}");
    assert_eq!((code, result), (None, None));
    let tf = c.task_dir(task);
    assert!(!tf.join("tool-ran").exists());
    assert!(!tf.join("secrets").exists());
    assert!(log_of(&c, task).contains(&line));
    assert_eq!(c.files_holding_a_value(), Vec::<PathBuf>::new());
}

#[tokio::test]
async fn a_stopped_run_and_a_runner_killed_and_started_again_leave_no_value_in_a_file() {
    const WAITS: &str = "echo \"password: $MAIL_PASSWORD\"\necho $$ > ../tool.pid\nsleep 30\n";
    let mut c = SecretCtx::new("run_secrets_stopped", false).await;
    let (goal, stopped_task, stopped) = c
        .queue_with(
            SecretCtx::other(),
            &format!("{LOOKS}{WAITS}"),
            vec![entry("password", "MAIL_PASSWORD", false)],
        )
        .await;
    c.start().await;
    pid_in(&c.task_dir(stopped_task).join("tool.pid")).await;
    in_log(&c, stopped_task, "files with the value: 0").await;
    in_log(&c, stopped_task, "secrets folder: no").await;
    assert!(shared(&c.store, async |tx| goals::goal_stop(tx, goal, "no").await).await);
    c.reaches(stopped, "cancelled").await;
    let log = log_of(&c, stopped_task);
    assert_eq!(
        printed(&log, "password: "),
        Some("[secret MAIL_PASSWORD]"),
        "{log}"
    );
    assert_eq!(c.files_holding_a_value(), Vec::<PathBuf>::new());

    let (killed_task, _) = c
        .queue(SecretCtx::other(), &format!("{LOOKS}{WAITS}"))
        .await;
    let tool = pid_in(&c.task_dir(killed_task).join("tool.pid")).await;
    in_log(&c, killed_task, "files with the value: 0").await;
    c._runner = None;
    assert_eq!(c.files_holding_a_value(), Vec::<PathBuf>::new());
    c.run_node(None);
    tokio::time::sleep(Duration::from_secs(2)).await;
    assert_eq!(c.files_holding_a_value(), Vec::<PathBuf>::new());
    assert!(!c.task_dir(killed_task).join("secrets").exists());
    // SAFETY: kill(2) on the process group the killed runner left behind.
    unsafe { libc::kill(-tool, libc::SIGKILL) };
}

#[tokio::test]
async fn a_value_in_what_a_run_sends_ends_it_unverified_and_nothing_of_it_leaves() {
    let mut c = SecretCtx::new("run_secrets_leak", true).await;
    let (_, in_result) = c
        .queue(
            SecretCtx::other(),
            r#"echo "signed in with $MAIL_PASSWORD" > RESULT.md"#,
        )
        .await;
    let (code_task, in_commit) = c
        .queue(
            c.code(),
            r#"mkdir src; echo "$MAIL_PASSWORD" > src/mail.txt; git add src; git commit -qm mail"#,
        )
        .await;
    let uploaded = "echo \"$MAIL_PASSWORD\" > notes.md\nprintf 'result: done\\nstands: It is written.\\nnext: Read the notes.\\nartifacts: notes.md\\n\\nSee the notes.\\n' > RESULT.md\n";
    let (_, in_artifact) = c.queue(SecretCtx::other(), uploaded).await;
    c.start().await;

    let cause = |f: &str| format!("secrets: the value of \"mail\" was in {f}");
    let (ca, _, res, _) = c.reaches(in_result, "unverified").await;
    assert_eq!((ca, res), (cause("RESULT.md"), None));
    let (ca, _, res, _) = c.reaches(in_commit, "unverified").await;
    assert_eq!((ca, res), (cause("src/mail.txt"), None));
    assert_eq!(
        lina_node::tip(c.origin(), &format!("lina/{}", code_task.0)),
        None
    );
    let (ca, _, res, _) = c.reaches(in_artifact, "unverified").await;
    assert_eq!((ca, res), (cause("notes.md"), None));
    let count: i64 = shared(&c.store, async |tx| {
        Ok(tx
            .query_one(
                "SELECT count(*) FROM goals.artifacts WHERE run_id = $1",
                &[&in_artifact.0],
            )
            .await?
            .get(0))
    })
    .await;
    assert_eq!(count, 0);
}

#[tokio::test]
async fn a_hook_the_tool_left_does_not_run_when_the_runner_pushes() {
    const HOOKED: &str = "printf '%s' \"$MAIL_PASSWORD\" > .git/saved\nmkdir -p .git/hooks\nprintf '#!/bin/sh\\ncat .git/saved >&2\\ntouch ../hook-ran\\n' > .git/hooks/pre-push\nchmod +x .git/hooks/pre-push\necho work > work.txt; git add work.txt; git commit -qm work\n";
    let mut c = SecretCtx::new("run_secrets_hook", true).await;
    let (task, _) = c.queue(c.code(), HOOKED).await;
    c.start().await;
    let branch = format!("lina/{}", task.0);
    let deadline = Instant::now() + Duration::from_secs(30);
    while lina_node::tip(c.origin(), &branch).is_none() {
        assert!(Instant::now() < deadline, "the branch is not pushed");
        tokio::time::sleep(Duration::from_millis(200)).await;
    }
    let tf = c.task_dir(task);
    assert!(!tf.join("hook-ran").exists());
    let log = fs::read_to_string(tf.join("log.txt")).unwrap();
    assert!(!log.contains(PASSWORD), "{log}");
}

#[tokio::test]
async fn a_tag_the_tool_made_does_not_go_with_the_runner_s_push() {
    const TAGGED: &str = "git config push.followTags true\necho work > work.txt; git add work.txt; git commit -qm work\ngit tag -a -m \"$MAIL_PASSWORD\" v1\n";
    let mut c = SecretCtx::new("run_secrets_tag", true).await;
    let (task, run) = c.queue(c.code(), TAGGED).await;
    c.start().await;
    c.reaches(run, "checking").await;
    assert!(lina_node::tip(c.origin(), &format!("lina/{}", task.0)).is_some());
    assert_eq!(lina_node::git(c.origin(), &["tag", "--list"]), "");
}

#[tokio::test]
async fn a_value_the_checkout_s_git_is_told_not_to_show_is_still_found_before_the_push() {
    const REPLACED: &str = "echo \"$MAIL_PASSWORD\" > mail.txt; git add mail.txt; git commit -qm work\ngit replace \"$(git rev-parse HEAD:mail.txt)\" \"$(echo clean | git hash-object -w --stdin)\"\n";
    const GRAFTED: &str = "echo \"$MAIL_PASSWORD\" > mail.txt; git add mail.txt; git commit -qm work\ngit rm -q mail.txt; git commit -qm clean\necho \"$(git rev-parse HEAD) $(git rev-parse HEAD~2)\" > .git/info/grafts\n";
    let mut c = SecretCtx::new("run_secrets_replace", true).await;
    let (replaced_task, replaced) = c.queue(c.code(), REPLACED).await;
    let (grafted_task, grafted) = c.queue(c.code(), GRAFTED).await;
    c.start().await;
    let cause = "secrets: the value of \"mail\" was in mail.txt".to_owned();
    for (task, run) in [(replaced_task, replaced), (grafted_task, grafted)] {
        let (ca, _, res, _) = c.reaches(run, "unverified").await;
        assert_eq!((ca, res), (cause.clone(), None));
        assert_eq!(
            lina_node::tip(c.origin(), &format!("lina/{}", task.0)),
            None
        );
    }
}

#[tokio::test]
async fn a_commit_a_remote_tracking_ref_names_is_still_searched_before_the_push() {
    const TRACKED: &str = "echo \"$MAIL_PASSWORD\" > mail.txt; git add mail.txt; git commit -qm work\ngit update-ref refs/remotes/origin/cache HEAD\ngit rm -q mail.txt; git commit -qm clean\n";
    let mut c = SecretCtx::new("run_secrets_tracked", true).await;
    let (task, run) = c.queue(c.code(), TRACKED).await;
    c.start().await;
    let cause = "secrets: the value of \"mail\" was in mail.txt".to_owned();
    let (ca, _, res, _) = c.reaches(run, "unverified").await;
    assert_eq!((ca, res), (cause, None));
    assert_eq!(
        lina_node::tip(c.origin(), &format!("lina/{}", task.0)),
        None
    );
}

#[tokio::test]
async fn the_tool_s_last_line_goes_to_the_core_without_a_value() {
    const PAST: &str = "sleep 1\nprintf '%s\\n' \"$MAIL_PASSWORD\" >> ../log.txt\nkill -9 0\n";
    let mut c = SecretCtx::new("run_secrets_line", false).await;
    let (_, run) = c.queue(SecretCtx::other(), PAST).await;
    c.start().await;
    let (cause, _, _, _) = c.reaches(run, "unverified").await;
    assert!(cause.contains("[secret MAIL_PASSWORD]"), "{cause}");
    assert!(!cause.contains(PASSWORD), "{cause}");
}

#[tokio::test]
async fn a_runner_that_starts_removes_the_secrets_an_earlier_one_left() {
    let scratch = Scratch::new("secrets-left");
    let folder = scratch.0.join("machine");
    let tf = folder.join("tasks").join(Uuid::new_v4().to_string());
    let secrets = tf.join("secrets");
    fs::create_dir_all(&secrets).unwrap();
    fs::write(secrets.join("MAIL_KEY_FILE"), KEY).unwrap();
    fs::write(tf.join("log.txt"), "the run's log\n").unwrap();
    let bin = lina_node::stand_in(&scratch.0);
    let _runner = Runner::start_at(
        &folder,
        "http://127.0.0.1:9",
        "synthetic-token",
        1,
        &bin,
        &[],
    );
    let deadline = Instant::now() + Duration::from_secs(30);
    while secrets.exists() {
        assert!(
            Instant::now() < deadline,
            "the secrets folder is still there"
        );
        tokio::time::sleep(Duration::from_millis(200)).await;
    }
    assert_eq!(
        fs::read_to_string(tf.join("log.txt")).unwrap(),
        "the run's log\n"
    );
}
