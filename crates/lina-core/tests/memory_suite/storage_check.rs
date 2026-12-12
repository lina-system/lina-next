use std::fs;
use std::path::{Path, PathBuf};
use std::process::Output;
use std::sync::Arc;

use axum::Router;
use axum::extract::State;
use axum::http::{Method, StatusCode, Uri};
use axum::response::{IntoResponse, Response};
use lina_core::artifacts;
use lina_core::goals::{self, NewRun, NewTask, RunId, StartedBy, TaskKind};
use lina_core::store::AgentId;
use sha2::{Digest as _, Sha256};
use tokio::net::TcpListener;
use tokio_postgres::Client;

use crate::{cli_err, cli_ok, db_init, git_cfg, open_conv, owner, store, support, tmp_dir};

const COMMITTED_AT: &str = "2026-02-03T04:05:06+09:00";
const COMMITTED_AT_UTC: &str = "2026-02-02T19:05:06Z";
const UPLOADED_AT: &str = "2026-01-02T03:04:05";
const PULLS: &str = "pull request commits the forge's history lacks";
type Objects = Arc<Vec<(&'static str, String, u64)>>;

async fn fake_store(objs: Vec<(&'static str, String, u64)>) -> String {
    let l = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = format!("http://{}/files", l.local_addr().unwrap());
    let app = Router::new().fallback(async |State(objs): State<Objects>, m: Method, uri: Uri| -> Response {
        if m != Method::GET || !uri.query().is_some_and(|q| q.contains("list-type=2")) { return StatusCode::METHOD_NOT_ALLOWED.into_response(); }
        let b = uri.path().trim_start_matches('/');
        let body: String = objs.iter().filter(|(at, ..)| *at == b).map(|(_, k, sz)| format!("<Contents><Key>{k}</Key><LastModified>{UPLOADED_AT}.000Z</LastModified><Size>{sz}</Size></Contents>")).collect();
        format!("<ListBucketResult><IsTruncated>false</IsTruncated>{body}</ListBucketResult>").into_response()
    }).with_state(Arc::new(objs));
    tokio::spawn(async move { axum::serve(l, app).await });
    addr
}

fn large(bytes: &[u8]) -> (String, String) {
    let hex: String = Sha256::digest(bytes)
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect();
    (
        hex.clone(),
        format!("lina-large-file 1\nsha256 {hex}\nsize {}\n", bytes.len()),
    )
}
fn git(dir: &Path, args: &[&str]) -> String {
    let mut full = vec!["-c", "user.name=t", "-c", "user.email=t@example.invalid"];
    full.extend_from_slice(args);
    git_cfg(
        dir,
        &[
            ("GIT_AUTHOR_DATE", COMMITTED_AT),
            ("GIT_COMMITTER_DATE", COMMITTED_AT),
        ],
        &full,
    )
}

struct Scratch {
    db: support::Database,
    o: Client,
    dir: PathBuf,
}
impl Scratch {
    async fn init(db_name: &str, name: &str, repos: &[&str]) -> (Self, RunId) {
        let db = db_init(db_name, &["alpha"]);
        let o = owner(&db).await;
        let run = run_in_films(&db, &o).await;
        let dir = tmp_dir(&format!("storage-check-{name}"));
        fs::create_dir_all(dir.join("home")).unwrap();
        let sc = Self { db, o, dir };
        for r in repos {
            sc.repo(r);
        }
        (sc, run)
    }
    fn repo(&self, name: &str) -> PathBuf {
        let (bare, work) = (
            self.dir.join(format!("{name}.git")),
            self.dir.join(format!("{name}-work")),
        );
        let (bs, ws) = (bare.to_str().unwrap(), work.to_str().unwrap());
        git(&self.dir, &["init", "-q", "--bare", "-b", "main", bs]);
        git(&self.dir, &["init", "-q", "-b", "main", ws]);
        git(&work, &["remote", "add", "origin", bs]);
        work
    }
    async fn run_in_films(&self) -> RunId {
        run_in_films(&self.db, &self.o).await
    }
    async fn row(&self, run: RunId, name: &str, bytes: &[u8], c: Option<&str>, large: bool) {
        let (sha, size, repo) = (
            Sha256::digest(bytes).to_vec(),
            i64::try_from(bytes.len()).unwrap(),
            c.map(|_| "films"),
        );
        ex! { self.o, "INSERT INTO goals.artifacts (run_id, name, sha256, bytes, repo, commit, large) VALUES ($1, $2, $3, $4, $5, $6, $7)", run.0, name, sha, size, repo, c, large };
    }
    async fn check(&self, url: &str) -> Output {
        let key = [
            ("LINA_LARGE_FILES_KEY_ID", "synthetic-key-id"),
            ("LINA_LARGE_FILES_SECRET", "synthetic-secret"),
        ];
        self.check_with(&["--large-files", url], &key).await
    }
    async fn check_with(&self, store: &[&str], key: &[(&str, &str)]) -> Output {
        let forge = format!("file://{}/{{repo}}.git", self.dir.display());
        tokio::process::Command::new(env!("CARGO_BIN_EXE_lina-core"))
            .args(["storage", "check", "--forge", &forge])
            .args(store)
            .args(["--snapshot", "snap-1"])
            .env("LINA_STORE_DSN", self.db.app_dsn())
            .env("LINA_HOME", self.dir.join("home"))
            .env_remove("LINA_LARGE_FILES_KEY_ID")
            .env_remove("LINA_LARGE_FILES_SECRET")
            .envs(key.iter().copied())
            .output()
            .await
            .unwrap()
    }
    async fn fail_rows(&self, objs: Vec<(&'static str, String, u64)>, want: &[String]) {
        let out = self.check(&fake_store(objs).await).await;
        eq! { out.status.code(), Some(1), "{out:?}" };
        let said: Vec<_> = std::str::from_utf8(&out.stdout).unwrap().lines().collect();
        let from = said
            .iter()
            .position(|l| *l == "rows whose commit the forge lacks")
            .unwrap();
        eq! { &said[from..], want };
    }
}
impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.dir);
    }
}

fn commit(work: &Path, name: &str, contents: Option<&str>) -> String {
    match contents {
        Some(c) => fs::write(work.join(name), c).unwrap(),
        None => fs::remove_file(work.join(name)).unwrap(),
    }
    for a in [
        &["add", "-A"][..],
        &["commit", "-q", "-m", name],
        &["push", "--quiet", "origin", "main"],
    ] {
        git(work, a);
    }
    git(work, &["rev-parse", "HEAD"])
}

async fn run_in_films(db: &support::Database, o: &Client) -> RunId {
    let (conv, s, id) = (
        open_conv(o, "alpha", "goal").await,
        store(db, 1).await,
        AgentId::new("alpha"),
    );
    let task = NewTask {
        title: "film".into(),
        purpose: "film".into(),
        done_when: "film is done".into(),
        kind: TaskKind::Other { doer: None },
        brief: "film".into(),
        skills: vec![],
        tool: None,
        after: vec![],
        needs: Default::default(),
        secrets: vec![],
    };
    sh! { &s, |tx| {
        let g = goals::goal_open(tx, &id, conv, "film", "do it", Some("films"), None).await?;
        let tid = goals::plan_change(tx, g, &[task], &[]).await?[0];
        Ok(goals::run_queue(tx, tid, NewRun { brief: "film", started_by: StartedBy::Plan, tool: None }).await?.unwrap())
    } }
}

#[tokio::test]
async fn a_whole_restore_exits_0_and_prints_the_three_points() {
    let (s, run) = Scratch::init("storage_check_whole", "whole", &["inbox"]).await;
    let (brain, films) = (s.repo("brain"), s.repo("films"));
    let ((film, film_ptr), (voice, voice_ptr)) = (large(b"a film"), large(b"a voice note"));
    let (bh, fh) = (
        commit(&brain, "voice.ogg", Some(&voice_ptr)),
        commit(&films, "film.mp4", Some(&film_ptr)),
    );
    s.row(run, "film.mp4", b"a film", Some(&fh), true).await;
    ex! { s.o, "INSERT INTO goals.area_repos (area) VALUES ('unused')" };
    let out = s
        .check(&fake_store(vec![("files", film, 6), ("files-brain", voice, 12)]).await)
        .await;
    cli_ok(&out);
    let mut said: Vec<_> = std::str::from_utf8(&out.stdout).unwrap().lines().collect();
    let newest = said.remove(1);
    ok! { newest.starts_with("db 2") && newest.ends_with('Z'), "{newest}" };
    eq! { said, ["snapshot snap-1".into(), "head inbox -".into(), format!("head brain {bh} {COMMITTED_AT_UTC}"), format!("head films {fh} {COMMITTED_AT_UTC}"), "rows whose commit the forge lacks".into(), "pointers whose object the store lacks".into(), PULLS.into(), "objects no pointer names".into()] };
}

#[tokio::test]
async fn what_has_nothing_behind_it_is_listed_and_the_check_exits_1() {
    let (s, run) = Scratch::init("storage_check_lacking", "lacking", &["inbox"]).await;
    let films = s.repo("films");
    let (_, gone_ptr) = large(b"gone from the store");
    let (first, head) = (
        commit(&films, "gone.mp4", Some(&gone_ptr)),
        commit(&films, "gone.mp4", None),
    );
    let lacked = "0".repeat(40);
    #[rustfmt::skip]
    let rows = [("kept.md", &b"kept"[..], Some(head.as_str()), false), ("lost.md", b"lost", Some(lacked.as_str()), false), ("staged.md", b"staged", None, false), ("unstaged.md", b"unstaged", None, false), ("uploaded.mp4", b"uploaded", None, true), ("never.mp4", b"never uploaded", None, true)];
    for (n, b, c, l) in rows {
        s.row(run, n, b, c, l).await;
    }
    let staged = artifacts::blob(&s.dir.join("home"), run, &Sha256::digest(b"staged"));
    fs::create_dir_all(staged.parent().unwrap()).unwrap();
    fs::write(staged, b"staged").unwrap();
    let ((uploaded, _), (stray, _)) = (large(b"uploaded"), large(b"stray"));
    let url = fake_store(vec![
        ("files", uploaded.clone(), 8),
        ("files-brain", stray.clone(), 5),
    ])
    .await;
    let out = s.check(&url).await;
    eq! { (out.status.code(), String::from_utf8_lossy(&out.stderr).as_ref()), (Some(1), "lina-core: the check found rows or pointers with nothing behind them\n"), "{out:?}" };
    let said: Vec<_> = std::str::from_utf8(&out.stdout).unwrap().lines().collect();
    let from = said
        .iter()
        .position(|l| *l == "rows whose commit the forge lacks")
        .unwrap();
    let r = run.0;
    eq! { &said[from..], ["rows whose commit the forge lacks".into(), format!("{r}\tlost.md\tfilms\t{lacked}"), format!("{r}\tnever.mp4\t-\t-"), format!("{r}\tunstaged.md\t-\t-"), "pointers whose object the store lacks".into(), format!("films\tgone.mp4\t{first}"), PULLS.into(), "objects no pointer names".into(), format!("files\t{uploaded}\t8\t{UPLOADED_AT}Z\t{r}"), format!("brain\t{stray}\t5\t{UPLOADED_AT}Z\t-")] };
}

#[tokio::test]
async fn a_check_with_no_store_named_reads_the_built_in_store_and_changes_nothing_in_it() {
    let (s, run) = Scratch::init("storage_check_built_in", "built-in", &["inbox"]).await;
    let (brain, films) = (s.repo("brain"), s.repo("films"));
    let ((film, film_ptr), (voice, voice_ptr)) = (large(b"a film"), large(b"a voice note"));
    let ((_, gone_ptr), (stray, _)) = (large(b"gone from the store"), large(b"stray"));
    commit(&brain, "voice.ogg", Some(&voice_ptr));
    let fh = commit(&films, "film.mp4", Some(&film_ptr));
    let gh = commit(&films, "gone.mp4", Some(&gone_ptr));
    s.row(run, "film.mp4", b"a film", Some(&fh), true).await;
    let built_in = s.dir.join("home/large-files");
    let kept: [(&str, &str, &[u8]); 3] = [
        ("files", &film, b"a film"),
        ("brain", &voice, b"a voice note"),
        ("files", &stray, b"stray"),
    ];
    for (folder, sha256, bytes) in kept {
        fs::create_dir_all(built_in.join(folder)).unwrap();
        fs::write(built_in.join(folder).join(sha256), bytes).unwrap();
    }
    let held = || {
        let mut names: Vec<String> = ["files", "brain", "partial", "."]
            .iter()
            .flat_map(|folder| fs::read_dir(built_in.join(folder)).into_iter().flatten())
            .map(|entry| entry.unwrap().path().display().to_string())
            .collect();
        names.sort();
        names
    };
    let before = held();

    let out = s.check_with(&[], &[]).await;
    eq! { out.status.code(), Some(1), "{out:?}" };
    let said: Vec<_> = std::str::from_utf8(&out.stdout).unwrap().lines().collect();
    let from = said
        .iter()
        .position(|l| *l == "pointers whose object the store lacks")
        .unwrap();
    let (unnamed, listed) = said[from..].split_last().unwrap();
    let gone = format!("films\tgone.mp4\t{gh}");
    eq! { listed, ["pointers whose object the store lacks", gone.as_str(), PULLS, "objects no pointer names"] };
    ok! { unnamed.starts_with(&format!("files\t{stray}\t5\t")) && unnamed.ends_with("Z\t-"), "{unnamed}" };
    eq! { (held(), before.len()), (before, 5) };
}

#[tokio::test]
async fn a_file_the_removal_pass_removed_is_not_lost() {
    let (s, rejected) =
        Scratch::init("storage_check_removed", "removed", &["inbox", "films"]).await;
    let (cancelled, proven) = (s.run_in_films().await, s.run_in_films().await);
    for (r, st) in [
        (rejected, "rejected"),
        (cancelled, "cancelled"),
        (proven, "proven"),
    ] {
        ex! { s.o, "UPDATE goals.runs SET state = $2, verified_by = CASE WHEN $2 IN ('proven', 'accepted', 'rejected') THEN 'alpha' END WHERE run_id = $1", r.0, st };
    }
    for (r, n, b, l) in [
        (rejected, "draft.md", &b"draft"[..], false),
        (rejected, "draft.mp4", b"draft film", true),
        (cancelled, "half.md", b"half", false),
        (proven, "done.md", b"done", false),
    ] {
        s.row(r, n, b, None, l).await;
    }
    let want = [
        "rows whose commit the forge lacks".into(),
        format!("{}\tdone.md\t-\t-", proven.0),
        "pointers whose object the store lacks".into(),
        PULLS.into(),
        "objects no pointer names".into(),
    ];
    s.fail_rows(Vec::new(), &want).await;
}

#[tokio::test]
async fn a_restore_without_the_inbox_repository_fails_the_check() {
    let (s, _) = Scratch::init("storage_check_no_inbox", "no-inbox", &["films"]).await;
    let out = s.check(&fake_store(vec![]).await).await;
    let err = String::from_utf8_lossy(&out.stderr);
    ok! { !out.status.success() && err.contains("inbox"), "{err}" };
}

const BIG: i64 = 9_000_000;

async fn message_naming(o: &Client, uid: &str, sha: &str) {
    let native = serde_json::json!({"input": {"client": "web", "parts": [
        {"type": "text"},
        {"type": "file", "name": "film.mp4", "media_type": "video/mp4", "size": BIG, "sha256": sha},
    ]}})
    .to_string();
    ex! { o, "INSERT INTO talk.messages (uid, source, agent_id, role, scope, content, content_sha256, ts, native) VALUES ($1, 'agent', 'alpha', 'user', 'agent', 'see the film', 'x', now(), $2::text::jsonb)", uid, native };
}

#[tokio::test]
async fn a_message_pointer_whose_object_the_store_lacks_is_listed_and_the_check_exits_1() {
    let (s, _) = Scratch::init(
        "storage_check_message_lost",
        "message-lost",
        &["inbox", "brain", "films"],
    )
    .await;
    let ((gone, _), (stray, _)) = (large(b"a film the store lost"), large(b"stray"));
    message_naming(&s.o, "alpha:film", &gone).await;
    let want = [
        "rows whose commit the forge lacks".into(),
        "pointers whose object the store lacks".into(),
        format!("talk\t{gone}"),
        PULLS.into(),
        "objects no pointer names".into(),
        format!("files\t{stray}\t5\t{UPLOADED_AT}Z\t-"),
    ];
    s.fail_rows(vec![("files", stray, 5)], &want).await;
}

#[tokio::test]
async fn a_check_that_cannot_read_the_messages_fails_and_prints_no_result() {
    let (s, _) = Scratch::init(
        "storage_check_message_closed",
        "message-closed",
        &["inbox", "brain", "films"],
    )
    .await;
    ex! { s.o, "DROP FUNCTION talk.stored_files()" };
    let out = s.check(&fake_store(vec![]).await).await;
    let err = cli_err(&out);
    ok! { out.stdout.is_empty() && err.contains("stored_files"), "{out:?}" };
}

#[tokio::test]
async fn a_pushed_commit_the_history_lacks_is_listed_and_one_merged_with_its_branch_gone_is_not() {
    let (s, merged_run) = Scratch::init("storage_check_pulls", "pulls", &["inbox"]).await;
    let (lost_run, red_run) = (s.run_in_films().await, s.run_in_films().await);
    let films = s.repo("films");
    commit(&films, "start.md", Some("start"));
    let branch_commit = |branch: &str, file: &str| {
        git(&films, &["checkout", "-q", "-b", branch, "main"]);
        fs::write(films.join(file), file).unwrap();
        git(&films, &["add", "-A"]);
        git(&films, &["commit", "-q", "-m", file]);
        git(&films, &["rev-parse", "HEAD"])
    };
    let merged = branch_commit("lina/merged", "merged.md");
    git(&films, &["push", "--quiet", "origin", "lina/merged"]);
    git(&films, &["checkout", "-q", "main"]);
    git(
        &films,
        &["merge", "-q", "--no-ff", "-m", "Merge", "lina/merged"],
    );
    git(&films, &["push", "--quiet", "origin", "main"]);
    git(
        &films,
        &["push", "--quiet", "origin", "--delete", "lina/merged"],
    );
    // A commit the database names and this repository never got, as after a restore to an earlier point.
    let lost = branch_commit("lina/lost", "lost.md");
    let never = "0".repeat(40);
    for (run, branch, head, passed) in [
        (merged_run, "lina/merged", &merged, true),
        (lost_run, "lina/lost", &lost, true),
        (red_run, "lina/red", &never, false),
    ] {
        let id = uuid::Uuid::new_v4();
        ex! { s.o, "INSERT INTO goals.pull_requests (pull_request_id, task_id, repo, branch, base, head) SELECT $1, task_id, 'films', $3, 'main', $4 FROM goals.runs WHERE run_id = $2", id, run.0, branch, head };
        ex! { s.o, "INSERT INTO goals.pull_request_checks (run_id, name, pull_request_id, head, passed) VALUES ($1, 'pushed', $2, $3, $4)", run.0, id, head, passed };
    }
    let out = s.check(&fake_store(Vec::new()).await).await;
    cli_ok(&out);
    let said: Vec<_> = std::str::from_utf8(&out.stdout).unwrap().lines().collect();
    let from = said.iter().position(|l| *l == PULLS).unwrap();
    eq! { &said[from..], [PULLS.to_owned(), format!("films\t{lost}"), "objects no pointer names".into()] };
}
