//! The pull request the core opens for a code run's pushed branch, with the core's checks of the pushed head, and
//! the copy of a repository's branches to an outside host (lina#649).

use lina_mock_magpie as magpie;
#[allow(dead_code)]
mod server;
mod support;

use std::collections::HashMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{Duration, Instant};

use lina_core::forge::sync::OutsideSync;
use lina_core::forge::{Git, pulls};
use lina_core::goals::{
    self, Check, Checked, End, GoalId, NewRun, NewTask, Opened, PullRequest, Reviewer, RunId,
    StartedBy, TaskId, TaskKind, Verdict,
};
use lina_core::nodes::{self, MachineId};
use lina_core::store::{AgentId, Store, StoreError, Transaction};
use magpie::Magpie;
use reqwest::StatusCode;
use serde_json::Value;
use server::{Core, TOKEN};
use support::Database;
use tokio::sync::oneshot;
use uuid::Uuid;

const RESULT: &str =
    "result: done\nstands: It is written.\nnext: Read the files.\n\nSee the branch.";
const LINK: &str = "/forge/pulls/";
const REVIEW: &str = "exit: the pushed branch passed its checks and needs review";
const ACCEPTED: &str = "it is changed";

fn folder(name: &str) -> PathBuf {
    let f = PathBuf::from(env!("CARGO_TARGET_TMPDIR")).join(format!("pulls-{name}"));
    let _ = fs::remove_dir_all(&f);
    fs::create_dir_all(&f).unwrap();
    f
}

fn git(dir: &Path, args: &[&str]) -> String {
    let out = Command::new("git")
        .current_dir(dir)
        .args([
            "-c",
            "user.name=Someone",
            "-c",
            "user.email=someone@example.com",
        ])
        .args(["-c", "gc.auto=0", "-c", "maintenance.auto=false"])
        .args(args)
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "git {args:?}: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8_lossy(&out.stdout).trim().to_owned()
}

fn forge_url(dir: &Path) -> String {
    format!("file://{}/{{repo}}.git", dir.display())
}

fn is_commit(id: &str) -> bool {
    matches!(id.len(), 40 | 64) && id.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

/// The id at the end of a run's pull request link, after checking the link is the path the contract declares.
fn pull_request_id(link: &str) -> Uuid {
    let id = link.strip_prefix(LINK).unwrap_or_else(|| panic!("{link}"));
    let parsed = Uuid::parse_str(id).unwrap();
    assert_eq!(parsed.to_string(), id);
    parsed
}

async fn until(msg: &str, mut probe: impl AsyncFnMut() -> bool) {
    let deadline = Instant::now() + Duration::from_secs(30);
    while !probe().await {
        assert!(Instant::now() < deadline, "{msg}");
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
}

struct Ctx {
    store: Store,
    database: Database,
    home: PathBuf,
    forge_dir: PathBuf,
    work: PathBuf,
    forge: Git,
    goal: GoalId,
    machine: MachineId,
    failed: HashMap<RunId, String>,
}

struct Seen {
    state: String,
    cause: String,
    pull_request: Option<String>,
}

impl Ctx {
    async fn shared<R>(&self, w: impl AsyncFnOnce(&Transaction<'_>) -> Result<R, StoreError>) -> R {
        self.store.shared(w).await.unwrap()
    }

    async fn setup(name: &str) -> Self {
        Self::setup_hashed(name, "sha1").await
    }

    /// A forge holding the area repository `album`, its `main` at one commit, and a clone to push branches from. The
    /// repositories name their objects by `hash`.
    async fn setup_hashed(name: &str, hash: &str) -> Self {
        let hashed = format!("--object-format={hash}");
        let database = support::database(&format!("pulls_{name}"));
        database.lina_core(&["agent", "set", "alpha", "--model", "test-model"]);
        let root = folder(name);
        let (home, forge_dir, work) = (root.join("home"), root.join("forge"), root.join("work"));
        fs::create_dir_all(&forge_dir).unwrap();
        git(
            &forge_dir,
            &[
                "init",
                "--quiet",
                "--bare",
                &hashed,
                "--initial-branch=main",
                "album.git",
            ],
        );
        git(
            &forge_dir,
            &[
                "init",
                "--quiet",
                "--bare",
                &hashed,
                "--initial-branch=main",
                "stray.git",
            ],
        );
        git(
            &root,
            &[
                "clone",
                "--quiet",
                &forge_dir.join("album.git").display().to_string(),
                "work",
            ],
        );
        git(&work, &["checkout", "--quiet", "-B", "main"]);
        fs::write(work.join("a.txt"), "one\n").unwrap();
        git(&work, &["add", "--all"]);
        git(&work, &["commit", "--quiet", "--message", "Start"]);
        git(&work, &["push", "--quiet", "origin", "main"]);
        let forge = Git::new(&forge_url(&forge_dir), &forge_dir);
        let store = Store::connect(&database.app_dsn(), 2).await.unwrap();
        let owner = AgentId::new("alpha");
        let q = "INSERT INTO talk.conversations (conversation_id, agent_id, kind, system_prompt) VALUES (gen_random_uuid(), 'alpha', 'goal', 'You are alpha, a LINA agent.') RETURNING conversation_id";
        let conv: Uuid = store
            .scoped(&owner, async |tx| Ok(tx.query_one(q, &[]).await?.get(0)))
            .await
            .unwrap();
        let (goal, machine) = store
            .shared(async |tx| {
                let g = goals::goal_open(tx, &owner, conv, "write", "do it", Some("album"), None)
                    .await?;
                nodes::machine_invite(tx, "box", &owner, "box", Duration::from_secs(600)).await?;
                let m = nodes::machine_join(tx, "box", "synthetic-token-box").await?;
                Ok((g, m.unwrap()))
            })
            .await
            .unwrap();
        Self {
            store,
            database,
            home,
            forge_dir,
            work,
            forge,
            goal,
            machine,
            failed: HashMap::new(),
        }
    }

    fn repo_url(&self, repo: &str) -> String {
        format!("file://{}/{repo}.git", self.forge_dir.display())
    }

    /// Pushes one new commit on top of `start` as the branch `target` of `album`, replacing what the branch held.
    fn push_branch(&self, start: &str, target: &str, file: &str, text: &str) -> String {
        git(&self.work, &["fetch", "--quiet", "origin"]);
        git(&self.work, &["checkout", "--quiet", "-B", "scratch", start]);
        fs::write(self.work.join(file), text).unwrap();
        git(&self.work, &["add", "--all"]);
        git(&self.work, &["commit", "--quiet", "--message", "Work"]);
        let refspec = format!("scratch:refs/heads/{target}");
        git(
            &self.work,
            &["push", "--quiet", "--force", "origin", &refspec],
        );
        git(&self.work, &["rev-parse", "HEAD"])
    }

    fn main_tip(&self) -> String {
        git(&self.work, &["fetch", "--quiet", "origin"]);
        git(&self.work, &["rev-parse", "origin/main"])
    }

    async fn code_task(&self, repo: &str, base: Option<&str>) -> TaskId {
        let task = NewTask {
            title: "Change it".into(),
            purpose: "Change it".into(),
            done_when: "it is changed".into(),
            kind: TaskKind::Code {
                repo: repo.to_owned(),
                base: base.map(str::to_owned),
            },
            brief: "change".into(),
            skills: vec![],
            tool: None,
            after: vec![],
            needs: Default::default(),
            secrets: vec![],
        };
        let goal = self.goal;
        self.shared(async |tx| Ok(goals::plan_change(tx, goal, &[task], &[]).await?[0]))
            .await
    }

    /// Queues one run of the task and ends it on `head`, so it waits for its check.
    async fn run_ended(&self, task: TaskId, head: &str, result: Option<&str>) -> RunId {
        let machine = self.machine;
        self.shared(async |tx| {
            let new = NewRun {
                brief: "change",
                started_by: StartedBy::Plan,
                tool: None,
            };
            let run = goals::run_queue(tx, task, new).await?.unwrap();
            let tools = ["claude".to_owned()];
            let claimed = goals::run_claim(tx, machine, &tools, &[], Duration::from_secs(600))
                .await?
                .unwrap();
            assert_eq!(claimed.run, run);
            let end = End {
                cause: "exit",
                exit_code: Some(0),
                result,
                head: Some(head),
            };
            assert!(goals::run_end(tx, run, claimed.claim, end).await?);
            Ok(run)
        })
        .await
    }

    async fn drive(&mut self) {
        pulls::drive(&self.store, &self.forge, &mut self.failed).await;
    }

    /// The goal's agent accepts the run that waits for its verdict.
    async fn accept(&self, run: RunId) {
        let by = AgentId::new("alpha");
        let accepted = self
            .shared(async |tx| goals::run_verdict(tx, run, &by, Verdict::Accepted, ACCEPTED).await)
            .await;
        assert!(accepted);
    }

    async fn seen(&self, run: RunId) -> Seen {
        let q = "SELECT state, cause, pull_request FROM goals.runs WHERE run_id = $1";
        self.shared(async |tx| {
            let r = tx.query_one(q, &[&run.0]).await?;
            Ok(Seen {
                state: r.get(0),
                cause: r.get(1),
                pull_request: r.get(2),
            })
        })
        .await
    }

    async fn pull_request(&self, link: &str) -> PullRequest {
        let id = pull_request_id(link);
        self.shared(async |tx| goals::pull_request(tx, id).await)
            .await
            .expect("the pull request exists")
    }

    async fn count(&self, table: &str) -> i64 {
        let q = format!("SELECT count(*) FROM goals.{table}");
        self.shared(async |tx| Ok(tx.query_one(&q, &[]).await?.get(0)))
            .await
    }
}

#[tokio::test]
async fn a_code_run_on_a_forge_area_repository_becomes_one_pull_request() {
    let mut c = Ctx::setup("one").await;
    let task = c.code_task(&c.repo_url("album"), None).await;
    let branch = format!("lina/{}", task.0);
    let head = c.push_branch("origin/main", &branch, "b.txt", "two\n");
    let run = c.run_ended(task, &head, Some(RESULT)).await;
    assert_eq!(c.seen(run).await.state, "checking");

    c.drive().await;

    let seen = c.seen(run).await;
    assert_eq!(
        (seen.state.as_str(), seen.cause.as_str()),
        ("unverified", REVIEW)
    );
    let link = seen.pull_request.unwrap();
    let pr = c.pull_request(&link).await;
    assert_eq!(
        (
            pr.repo.as_str(),
            pr.branch.as_str(),
            pr.base.as_str(),
            pr.head.as_str()
        ),
        ("album", branch.as_str(), "main", head.as_str())
    );
    let checks: Vec<_> = pr
        .checks
        .iter()
        .map(|k| (k.run, k.name.as_str(), k.head.as_str(), k.passed))
        .collect();
    let green = |name| (run, name, head.as_str(), true);
    assert_eq!(checks, [green("pushed"), green("changes"), green("merges")]);
    assert!(pr.checks.iter().all(|k| k.detail.is_none()));
    // Passing the checks is no verdict: the review is the goal session's.
    assert!(pr.reviews.is_empty());

    c.accept(run).await;

    let pr = c.pull_request(&link).await;
    assert_eq!(pr.reviews.len(), 1);
    let review = &pr.reviews[0];
    assert!(review.approved && matches!(&review.by, Reviewer::Agent(name) if name == "alpha"));
    assert_eq!(review.note, ACCEPTED);
    assert_eq!((review.run, review.head.as_str()), (run, head.as_str()));
    assert_eq!(c.count("pull_requests").await, 1);
}

#[tokio::test]
async fn a_repository_that_names_its_commits_by_sha_256_is_checked_like_any_other() {
    let mut c = Ctx::setup_hashed("sha256", "sha256").await;
    let task = c.code_task(&c.repo_url("album"), None).await;
    let branch = format!("lina/{}", task.0);
    let head = c.push_branch("origin/main", &branch, "b.txt", "two\n");
    assert_eq!(head.len(), 64);
    let run = c.run_ended(task, &head, Some(RESULT)).await;

    c.drive().await;

    let seen = c.seen(run).await;
    assert_eq!(
        (seen.state.as_str(), seen.cause.as_str()),
        ("unverified", REVIEW)
    );
    let pr = c.pull_request(&seen.pull_request.unwrap()).await;
    assert_eq!(
        (pr.base.as_str(), pr.head.as_str()),
        ("main", head.as_str())
    );
    let checks: Vec<_> = pr
        .checks
        .iter()
        .map(|k| (k.run, k.name.as_str(), k.head.as_str(), k.passed))
        .collect();
    let green = |name| (run, name, head.as_str(), true);
    assert_eq!(checks, [green("pushed"), green("changes"), green("merges")]);
}

#[tokio::test]
async fn a_task_that_names_its_repository_by_folder_is_the_same_place_as_the_forge_address() {
    let mut c = Ctx::setup("folder").await;
    let folder = c.forge_dir.join("album.git").display().to_string();
    let task = c.code_task(&folder, Some("main")).await;
    let head = c.push_branch("origin/main", &format!("lina/{}", task.0), "b.txt", "two\n");
    let run = c.run_ended(task, &head, Some(RESULT)).await;

    c.drive().await;

    let seen = c.seen(run).await;
    assert!(seen.state == "unverified" && seen.pull_request.is_some());
}

#[tokio::test]
async fn a_conflicting_branch_is_rejected_and_its_fixed_retry_keeps_the_old_result() {
    let mut c = Ctx::setup("conflict").await;
    let task = c.code_task(&c.repo_url("album"), None).await;
    let branch = format!("lina/{}", task.0);
    let start = c.main_tip();
    let head_one = c.push_branch(&start, &branch, "a.txt", "branch\n");
    c.push_branch(&start, "main", "a.txt", "main\n");
    let first = c.run_ended(task, &head_one, Some(RESULT)).await;

    c.drive().await;

    let seen = c.seen(first).await;
    assert_eq!(
        (seen.state.as_str(), seen.cause.as_str()),
        ("rejected", "required check red: merges")
    );
    let link = seen.pull_request.unwrap();
    let rejected = c.pull_request(&link).await;
    let steps: Vec<_> = rejected
        .checks
        .iter()
        .map(|k| (k.name.as_str(), k.passed))
        .collect();
    assert_eq!(
        steps,
        [("pushed", true), ("changes", true), ("merges", false)]
    );
    assert_eq!(
        rejected.checks[2].detail.as_deref(),
        Some("conflicts with main")
    );

    let fixed_on = c.main_tip();
    let head_two = c.push_branch(&fixed_on, &branch, "b.txt", "fixed\n");
    let second = c.run_ended(task, &head_two, Some(RESULT)).await;
    c.drive().await;

    let seen = c.seen(second).await;
    assert_eq!(seen.state, "unverified");
    assert_eq!(seen.pull_request.as_deref(), Some(link.as_str()));
    c.accept(second).await;
    let pr = c.pull_request(&link).await;
    assert_eq!(pr.head, head_two);
    let by_run = |run: RunId| -> Vec<_> {
        pr.checks
            .iter()
            .filter(|k| k.run == run)
            .map(|k| (k.name.as_str(), k.head.as_str(), k.passed))
            .collect()
    };
    assert_eq!(
        by_run(first),
        [
            ("pushed", head_one.as_str(), true),
            ("changes", head_one.as_str(), true),
            ("merges", head_one.as_str(), false)
        ]
    );
    assert_eq!(
        by_run(second),
        [
            ("pushed", head_two.as_str(), true),
            ("changes", head_two.as_str(), true),
            ("merges", head_two.as_str(), true)
        ]
    );
    let reviews: Vec<_> = pr
        .reviews
        .iter()
        .map(|r| (r.run, r.head.as_str(), r.approved))
        .collect();
    assert_eq!(
        reviews,
        [
            (first, head_one.as_str(), false),
            (second, head_two.as_str(), true)
        ]
    );
    let notes: Vec<_> = pr.reviews.iter().map(|r| r.note.as_str()).collect();
    assert_eq!(notes, ["required check red: merges", ACCEPTED]);
    let runs: Vec<_> = pr.runs.iter().map(|r| (r.run, r.head.as_str())).collect();
    assert_eq!(
        runs,
        [(first, head_one.as_str()), (second, head_two.as_str())]
    );
    assert_eq!(c.count("pull_requests").await, 1);
}

#[tokio::test]
async fn two_runs_that_end_on_one_commit_keep_their_results_apart() {
    let mut c = Ctx::setup("same").await;
    let task = c.code_task(&c.repo_url("album"), None).await;
    let branch = format!("lina/{}", task.0);
    let start = c.main_tip();
    let head = c.push_branch(&start, &branch, "a.txt", "branch\n");
    c.push_branch(&start, "main", "a.txt", "main\n");
    let first = c.run_ended(task, &head, Some(RESULT)).await;
    c.drive().await;
    assert_eq!(c.seen(first).await.cause, "required check red: merges");

    // The conflict goes away on the base side, and the run ends on the very commit again.
    git(
        &c.work,
        &[
            "push",
            "--quiet",
            "--force",
            "origin",
            &format!("{start}:refs/heads/main"),
        ],
    );
    let second = c.run_ended(task, &head, Some(RESULT)).await;
    c.drive().await;

    let (one, two) = (c.seen(first).await, c.seen(second).await);
    assert_eq!(
        (one.state.as_str(), two.state.as_str()),
        ("rejected", "unverified")
    );
    assert_eq!(one.pull_request, two.pull_request);
    c.accept(second).await;
    let pr = c.pull_request(&two.pull_request.unwrap()).await;
    let results = |run: RunId| -> Vec<_> {
        pr.checks
            .iter()
            .filter(|k| k.run == run)
            .map(|k| (k.name.as_str(), k.passed))
            .collect()
    };
    assert_eq!(
        results(first),
        [("pushed", true), ("changes", true), ("merges", false)]
    );
    assert_eq!(
        results(second),
        [("pushed", true), ("changes", true), ("merges", true)]
    );
    assert!(pr.checks.iter().all(|k| k.head == head));
    let reviews: Vec<_> = pr
        .reviews
        .iter()
        .map(|r| (r.run, r.head.as_str(), r.approved))
        .collect();
    assert_eq!(
        reviews,
        [(first, head.as_str(), false), (second, head.as_str(), true)]
    );
    let runs: Vec<_> = pr.runs.iter().map(|r| (r.run, r.head.as_str())).collect();
    assert_eq!(runs, [(first, head.as_str()), (second, head.as_str())]);
}

#[tokio::test]
async fn a_reported_head_the_branch_does_not_hold_is_rejected_as_not_pushed() {
    let mut c = Ctx::setup("unpushed").await;
    let task = c.code_task(&c.repo_url("album"), None).await;
    let branch = format!("lina/{}", task.0);
    let held = c.push_branch("origin/main", &branch, "b.txt", "two\n");
    let reported = "0123456789abcdef0123456789abcdef01234567";
    let run = c.run_ended(task, reported, Some(RESULT)).await;

    c.drive().await;

    let seen = c.seen(run).await;
    assert_eq!(
        (seen.state.as_str(), seen.cause.as_str()),
        ("rejected", "required check red: pushed")
    );
    let pr = c.pull_request(&seen.pull_request.unwrap()).await;
    assert_eq!(pr.checks.len(), 1);
    let said = format!("the branch is at {held}, the run reported {reported}");
    assert_eq!(pr.checks[0].detail.as_deref(), Some(said.as_str()));
    assert!(pr.checks.iter().all(|k| is_commit(&k.head)));
}

#[tokio::test]
async fn a_run_with_no_result_file_waits_for_a_verdict_and_keeps_the_checks_of_its_head() {
    let mut c = Ctx::setup("unverified").await;
    let task = c.code_task(&c.repo_url("album"), None).await;
    let branch = format!("lina/{}", task.0);
    let head = c.push_branch("origin/main", &branch, "b.txt", "two\n");
    let run = c.run_ended(task, &head, None).await;

    c.drive().await;

    let seen = c.seen(run).await;
    assert_eq!(
        (seen.state.as_str(), seen.cause.as_str()),
        ("unverified", "exit: RESULT.md is missing or does not parse")
    );
    let pr = c.pull_request(&seen.pull_request.unwrap()).await;
    let checks: Vec<_> = pr
        .checks
        .iter()
        .map(|k| (k.run, k.name.as_str(), k.head.as_str(), k.passed))
        .collect();
    let green = |name| (run, name, head.as_str(), true);
    assert_eq!(checks, [green("pushed"), green("changes"), green("merges")]);
    assert!(pr.reviews.is_empty());
    let runs: Vec<_> = pr.runs.iter().map(|r| (r.run, r.head.as_str())).collect();
    assert_eq!(runs, [(run, head.as_str())]);
}

#[tokio::test]
async fn what_the_run_reported_comes_before_a_red_check_and_the_red_check_is_kept() {
    let mut c = Ctx::setup("unreported").await;
    let task = c.code_task(&c.repo_url("album"), None).await;
    c.push_branch("origin/main", &format!("lina/{}", task.0), "b.txt", "two\n");
    let reported = "0123456789abcdef0123456789abcdef01234567";
    let run = c.run_ended(task, reported, None).await;

    c.drive().await;

    let seen = c.seen(run).await;
    assert_eq!(
        (seen.state.as_str(), seen.cause.as_str()),
        ("unverified", "exit: RESULT.md is missing or does not parse")
    );
    let pr = c.pull_request(&seen.pull_request.unwrap()).await;
    let checks: Vec<_> = pr
        .checks
        .iter()
        .map(|k| (k.name.as_str(), k.passed))
        .collect();
    assert_eq!(checks, [("pushed", false)]);
}

#[tokio::test]
async fn a_head_that_is_not_a_full_lowercase_commit_id_is_left_alone() {
    let mut c = Ctx::setup("heads").await;
    for head in ["0123456789ABCDEF0123456789ABCDEF01234567", "0123abcd"] {
        let task = c.code_task(&c.repo_url("album"), None).await;
        let run = c.run_ended(task, head, Some(RESULT)).await;

        c.drive().await;

        let seen = c.seen(run).await;
        assert_eq!(
            (seen.state.as_str(), seen.pull_request),
            ("checking", None),
            "{head}"
        );
    }
    assert_eq!(
        (
            c.count("pull_requests").await,
            c.count("pull_request_checks").await
        ),
        (0, 0)
    );
}

#[tokio::test]
async fn a_verdict_that_arrives_late_changes_nothing() {
    let mut c = Ctx::setup("late").await;
    let task = c.code_task(&c.repo_url("album"), None).await;
    let branch = format!("lina/{}", task.0);
    let head = c.push_branch("origin/main", &branch, "b.txt", "two\n");
    let run = c.run_ended(task, &head, Some(RESULT)).await;
    let green = [Checked {
        name: "pushed".into(),
        passed: true,
        detail: None,
    }];
    let opened = Opened {
        repo: "album",
        branch: &branch,
        base: "main",
    };
    let record = async |c: &Ctx, run: RunId, head: &str| {
        c.shared(async |tx| {
            goals::pull_request_record(tx, run, head, opened, &green, Check::Proven).await
        })
        .await
    };

    // The head the run reported moved on before this verdict landed.
    let other = "fedcba9876543210fedcba9876543210fedcba98";
    assert!(!record(&c, run, other).await);
    let seen = c.seen(run).await;
    assert_eq!((seen.state.as_str(), seen.pull_request), ("checking", None));
    assert_eq!(
        (
            c.count("pull_requests").await,
            c.count("pull_request_checks").await
        ),
        (0, 0)
    );

    c.drive().await;
    let done = c.seen(run).await;
    assert_eq!(done.state, "unverified");
    let (requests, checks) = (
        c.count("pull_requests").await,
        c.count("pull_request_checks").await,
    );

    // The run is no longer checking: a second verdict, even for its own head, lands nowhere.
    assert!(!record(&c, run, &head).await);
    let again = c.seen(run).await;
    assert_eq!(
        (again.state, again.cause, again.pull_request),
        (done.state, done.cause, done.pull_request)
    );
    assert_eq!(
        (
            c.count("pull_requests").await,
            c.count("pull_request_checks").await
        ),
        (requests, checks)
    );
}

#[tokio::test]
async fn a_verdict_waits_for_a_write_in_flight_and_then_finds_the_run_moved() {
    let c = Ctx::setup("ordering").await;
    let task = c.code_task(&c.repo_url("album"), None).await;
    let branch = format!("lina/{}", task.0);
    let head = c.push_branch("origin/main", &branch, "b.txt", "two\n");
    let run = c.run_ended(task, &head, Some(RESULT)).await;
    let (moved_sent, moved) = oneshot::channel();
    let (release, released) = oneshot::channel();

    let writer = c.store.shared(async |tx| {
        assert!(goals::run_check(tx, run, Check::Unverified("held")).await?);
        moved_sent.send(()).unwrap();
        released.await.unwrap();
        Ok(())
    });
    let record = async {
        moved.await.unwrap();
        let green = [Checked {
            name: "pushed".into(),
            passed: true,
            detail: None,
        }];
        let opened = Opened {
            repo: "album",
            branch: &branch,
            base: "main",
        };
        c.shared(async |tx| {
            goals::pull_request_record(tx, run, &head, opened, &green, Check::Proven).await
        })
        .await
    };
    let release_later = async {
        tokio::time::sleep(Duration::from_secs(1)).await;
        release.send(()).unwrap();
    };
    let (written, recorded, ()) = tokio::join!(writer, record, release_later);
    written.unwrap();

    assert!(!recorded);
    let seen = c.seen(run).await;
    assert_eq!(
        (seen.state.as_str(), seen.cause.as_str(), seen.pull_request),
        ("unverified", "held", None)
    );
    assert_eq!(
        (
            c.count("pull_requests").await,
            c.count("pull_request_checks").await
        ),
        (0, 0)
    );
}

#[tokio::test]
async fn a_code_run_of_a_repository_that_is_not_an_area_of_the_forge_stays_checking() {
    let mut c = Ctx::setup("elsewhere").await;
    let head = "0123456789abcdef0123456789abcdef01234567";
    // Not this forge's address, and a repository of this forge that no goal has as its area.
    for repo in [
        "https://git.example.test/team/other.git".to_owned(),
        c.repo_url("stray"),
    ] {
        let task = c.code_task(&repo, None).await;
        let run = c.run_ended(task, head, Some(RESULT)).await;

        c.drive().await;

        let seen = c.seen(run).await;
        assert_eq!(
            (seen.state.as_str(), seen.pull_request),
            ("checking", None),
            "{repo}"
        );
    }
    assert_eq!(c.count("pull_requests").await, 0);
}

#[tokio::test]
async fn a_second_branch_of_one_task_opens_a_second_pull_request_and_leaves_the_first_as_it_was() {
    let mut c = Ctx::setup("branches").await;
    let task = c.code_task(&c.repo_url("album"), None).await;
    let branch = format!("lina/{}", task.0);
    c.push_branch("origin/main", &branch, "b.txt", "two\n");
    // A rejected first run leaves the task planned, so it can run again.
    let unpushed = "0123456789abcdef0123456789abcdef01234567";
    let first = c.run_ended(task, unpushed, Some(RESULT)).await;
    c.drive().await;
    let seen = c.seen(first).await;
    assert_eq!(seen.state, "rejected");
    let link = seen.pull_request.unwrap();
    let before = c.pull_request(&link).await;

    let other_head = c.push_branch("origin/main", "lina/later", "c.txt", "three\n");
    let second = c.run_ended(task, &other_head, Some(RESULT)).await;
    let opened = Opened {
        repo: "album",
        branch: "lina/later",
        base: "main",
    };
    let recorded = c
        .shared(async |tx| {
            goals::pull_request_record(tx, second, &other_head, opened, &[], Check::Proven).await
        })
        .await;
    assert!(recorded);

    let other_link = c.seen(second).await.pull_request.unwrap();
    assert_ne!(other_link, link);
    assert_eq!(c.count("pull_requests").await, 2);
    let after = c.pull_request(&link).await;
    assert_eq!(
        (after.id, &after.repo, &after.branch, &after.head),
        (before.id, &before.repo, &before.branch, &before.head)
    );
    assert_eq!(after.opened_at, before.opened_at);
    assert_eq!(after.checks.len(), before.checks.len());
    assert_eq!(after.reviews.len(), 1);
    let later = c.pull_request(&other_link).await;
    assert_eq!(
        (later.branch.as_str(), later.head.as_str()),
        ("lina/later", other_head.as_str())
    );
    assert_eq!(later.reviews.len(), 1);
}

async fn get(base: &str, path: &str, token: bool) -> (StatusCode, Value) {
    let mut request = reqwest::Client::new().get(format!("{base}{path}"));
    if token {
        request = request.header("x-lina-token", TOKEN);
    }
    let response = request.send().await.unwrap();
    let status = response.status();
    (status, response.json().await.unwrap_or(Value::Null))
}

#[tokio::test]
async fn the_core_opens_the_pull_request_by_itself_and_serves_it_and_the_branches_it_reads() {
    let c = Ctx::setup("served").await;
    let task = c.code_task(&c.repo_url("album"), None).await;
    let branch = format!("lina/{}", task.0);
    let head = c.push_branch("origin/main", &branch, "b.txt", "two\n");
    let run = c.run_ended(task, &head, Some(RESULT)).await;
    let magpie = Magpie::start(Vec::new());
    let core = Core::launch(
        &c.database,
        &magpie,
        &[("LINA_HOME", c.home.to_str().unwrap())],
        &["--forge", &forge_url(&c.forge_dir)],
    );
    let base = core.agents.strip_suffix("/agents").unwrap().to_owned();
    until("the core did not check the run", async || {
        c.seen(run).await.state == "unverified"
    })
    .await;
    let link = c.seen(run).await.pull_request.unwrap();
    let id = pull_request_id(&link);

    let (status, body) = get(&base, &link, true).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["id"], id.to_string());
    assert_eq!(
        (&body["repo"], &body["branch"], &body["base"], &body["head"]),
        (
            &Value::from("album"),
            &Value::from(branch.as_str()),
            &Value::from("main"),
            &Value::from(head.as_str())
        )
    );
    assert_eq!(
        body["runs"][0],
        serde_json::json!({"run": run.0, "head": head})
    );
    assert_eq!(body["checks"].as_array().unwrap().len(), 3);
    assert_eq!(body["reviews"], serde_json::json!([]));
    c.accept(run).await;
    let (_, body) = get(&base, &link, true).await;
    eprintln!("{}", serde_json::to_string_pretty(&body).unwrap());
    assert_eq!(body["reviews"][0]["verdict"], "approved");
    assert_eq!(body["reviews"][0]["note"], ACCEPTED);
    assert_eq!(
        body["reviews"][0]["by"],
        serde_json::json!({"kind": "agent", "name": "alpha"})
    );

    // The route takes nothing from the caller but the id.
    let (status, same) = get(&base, &format!("{link}?repo=stray&url=file:///etc"), true).await;
    assert_eq!((status, same), (StatusCode::OK, body));
    let (status, missing) = get(&base, &format!("{LINK}{}", Uuid::new_v4()), true).await;
    assert_eq!(
        (status, &missing["error"]["code"]),
        (StatusCode::NOT_FOUND, &Value::from("unknown_pull_request"))
    );
    let (status, bad) = get(&base, &format!("{LINK}not-a-uuid"), true).await;
    assert_eq!(
        (status, &bad["error"]["code"]),
        (StatusCode::NOT_FOUND, &Value::from("unknown_pull_request"))
    );

    let (status, branches) = get(&base, "/forge/repos/album/branches", true).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(branches["default"], "main");
    let held: Vec<_> = branches["branches"]
        .as_array()
        .unwrap()
        .iter()
        .map(|b| (b["name"].as_str().unwrap(), b["head"].as_str().unwrap()))
        .collect();
    assert!(
        held.contains(&(branch.as_str(), head.as_str()))
            && held.iter().any(|(name, _)| *name == "main")
    );
    // A folder of the forge is no Desk repository until it is the inbox, an area or the brain.
    let (status, stray) = get(&base, "/forge/repos/stray/branches", true).await;
    assert_eq!(
        (status, &stray["error"]["code"]),
        (StatusCode::NOT_FOUND, &Value::from("unknown_repo"))
    );

    for path in [link.as_str(), "/forge/repos/album/branches"] {
        let (status, _) = get(&base, path, false).await;
        assert_eq!(status, StatusCode::UNAUTHORIZED, "{path}");
    }
}

fn bare(dir: &Path, repo: &str, hash: &str) {
    fs::create_dir_all(dir).unwrap();
    let (hashed, name) = (format!("--object-format={hash}"), format!("{repo}.git"));
    let main = "--initial-branch=main";
    git(dir, &["init", "--quiet", "--bare", &hashed, main, &name]);
}

/// A clone of `host`'s repository under `root`, to push to it from.
fn clone_of(root: &Path, host: &Path, repo: &str, into: &str) -> PathBuf {
    let from = host.join(format!("{repo}.git")).display().to_string();
    git(root, &["clone", "--quiet", &from, into]);
    let work = root.join(into);
    git(&work, &["checkout", "--quiet", "-B", "main"]);
    work
}

fn push(work: &Path, branch: &str, file: &str, text: &str) -> String {
    fs::write(work.join(file), text).unwrap();
    git(work, &["add", "--all"]);
    git(work, &["commit", "--quiet", "--message", "Work"]);
    let refspec = format!("HEAD:refs/heads/{branch}");
    git(work, &["push", "--quiet", "origin", &refspec]);
    git(work, &["rev-parse", "HEAD"])
}

fn tip(host: &Path, repo: &str, branch: &str) -> Option<String> {
    let name = format!("refs/heads/{branch}");
    let out = Command::new("git")
        .current_dir(host.join(format!("{repo}.git")))
        .args(["rev-parse", "--quiet", "--verify", &name])
        .output()
        .unwrap();
    out.status
        .success()
        .then(|| String::from_utf8_lossy(&out.stdout).trim().to_owned())
}

#[test]
fn the_forge_is_copied_nowhere_unless_the_address_and_the_repositories_are_both_named() {
    let url = "file:///outside/{repo}.git";
    let album = || vec!["album".to_owned()];
    assert!(matches!(OutsideSync::new(None, Vec::new(), true), Ok(None)));
    assert!(matches!(
        OutsideSync::new(Some(url), album(), true),
        Ok(Some(_))
    ));
    for (url, repos, forge) in [
        (Some(url), Vec::new(), true),
        (None, album(), true),
        (Some(url), album(), false),
        (Some("file:///outside/album.git"), album(), true),
    ] {
        assert!(OutsideSync::new(url, repos, forge).is_err(), "{url:?}");
    }
}

#[test]
fn serve_refuses_an_outside_address_with_no_repositories_and_does_not_repeat_it() {
    let address = "https://someone:synthetic-sign-in@git.example.com/{repo}.git";
    let out = Command::new(env!("CARGO_BIN_EXE_lina-core"))
        .args([
            "serve",
            "--listen",
            "127.0.0.1:0",
            "--engine",
            "lina-engine",
        ])
        .args([
            "--forge",
            "file:///nowhere/{repo}.git",
            "--forge-sync",
            address,
        ])
        .output()
        .unwrap();
    let said = String::from_utf8_lossy(&out.stderr);
    assert!(!out.status.success(), "{said}");
    assert!(
        said.contains("--forge-sync and --forge-sync-repos go together"),
        "{said}"
    );
    assert!(!said.contains("synthetic-sign-in"), "{said}");
}

#[tokio::test]
async fn the_branches_of_a_named_repository_go_outside_and_a_branch_moved_there_stays() {
    let root = folder("sync");
    let (forge_dir, outside) = (root.join("forge"), root.join("outside"));
    for host in [&forge_dir, &outside] {
        bare(host, "album", "sha1");
        bare(host, "notes", "sha1");
    }
    let album = clone_of(&root, &forge_dir, "album", "album");
    let notes = clone_of(&root, &forge_dir, "notes", "notes");
    let main = push(&album, "main", "a.txt", "one\n");
    let branch = push(&album, "lina/work", "b.txt", "two\n");
    push(&notes, "main", "n.txt", "kept inside\n");
    let forge = Git::new(&forge_url(&forge_dir), &root.join("home"));
    let address = forge_url(&outside);
    let mut sync = OutsideSync::new(Some(&address), vec!["album".to_owned()], true)
        .unwrap()
        .unwrap();

    sync.drive(&forge).await;

    assert_eq!(tip(&outside, "album", "main"), Some(main));
    assert_eq!(tip(&outside, "album", "lina/work"), Some(branch));
    assert_eq!(tip(&outside, "notes", "main"), None);

    let moved = push(&album, "lina/work", "c.txt", "three\n");
    sync.drive(&forge).await;
    assert_eq!(tip(&outside, "album", "lina/work"), Some(moved));

    let theirs = clone_of(&root, &outside, "album", "theirs");
    git(&theirs, &["reset", "--quiet", "--hard", "origin/main"]);
    let outside_main = push(&theirs, "main", "d.txt", "made outside\n");
    git(
        &album,
        &["checkout", "--quiet", "-B", "main", "origin/main"],
    );
    push(&album, "main", "e.txt", "made inside\n");
    sync.drive(&forge).await;
    assert_eq!(tip(&outside, "album", "main"), Some(outside_main));
}

#[tokio::test]
async fn the_branches_of_a_sha_256_repository_go_outside() {
    let root = folder("sync-sha256");
    let (forge_dir, outside) = (root.join("forge"), root.join("outside"));
    for host in [&forge_dir, &outside] {
        bare(host, "album", "sha256");
    }
    let album = clone_of(&root, &forge_dir, "album", "album");
    let main = push(&album, "main", "a.txt", "one\n");
    assert_eq!(main.len(), 64);
    let forge = Git::new(&forge_url(&forge_dir), &root.join("home"));
    let address = forge_url(&outside);
    let mut sync = OutsideSync::new(Some(&address), vec!["album".to_owned()], true)
        .unwrap()
        .unwrap();

    sync.drive(&forge).await;

    assert_eq!(tip(&outside, "album", "main"), Some(main));
}
