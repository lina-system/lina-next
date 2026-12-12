use std::fs;
use std::os::unix::fs::PermissionsExt as _;
use std::path::PathBuf;
use std::process::Command;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use lina_core::goals::{self, GoalId, RunId, TaskId};
use lina_core::large_files::{Pointer, Sha256};
use lina_core::store::Store;
use reqwest::{Method, StatusCode};
use serde_json::{Value, json};

use crate::magpie::Magpie;
use crate::server::{Core, OTHER_ADDRESS, OWNER_ADDRESS, TOKEN, owner_args};
use crate::support::Database;
use crate::{api_get, api_req, db_init, git_cmd, new_task, open_goal, plan, queue, store, tmp_dir};

const SOMEONE: (&str, &str) = ("Someone", "someone@example.com");
const CORE: (&str, &str) = ("LINA", "lina@localhost");

struct Desk {
    _db: Database,
    s: Store,
    _m: Magpie,
    core: Core,
    forge: PathBuf,
    goal: GoalId,
}

impl Desk {
    async fn open(name: &str, repos: &[&str], area: Option<&str>) -> Self {
        Self::start(name, area, |forge| {
            fs::create_dir_all(forge).unwrap();
            for n in repos {
                let repo = format!("{n}.git");
                git_cmd(forge, &["init", "--quiet", "--bare", &repo]);
                git_cmd(
                    &forge.join(&repo),
                    &["config", "uploadpack.allowFilter", "true"],
                );
            }
        })
        .await
    }
    /// A forge whose folder is a regular file: git finds no repository there and cannot make one.
    async fn blocked(name: &str, area: Option<&str>) -> Self {
        Self::start(name, area, |forge| {
            fs::write(forge, b"not a folder").unwrap()
        })
        .await
    }
    async fn start(name: &str, area: Option<&str>, prepare: impl FnOnce(&PathBuf)) -> Self {
        let db = db_init(name, &["alpha"]);
        let s = store(&db, 2).await;
        let goal = open_goal(&s, "alpha", "write", area).await;
        let root = tmp_dir(&format!("desk-{name}"));
        let forge = root.join("forge");
        prepare(&forge);
        let m = Magpie::start(Vec::new());
        let mut args = vec![
            "--forge".into(),
            format!("file://{}/{{repo}}.git", forge.display()),
        ];
        args.extend(owner_args(&root));
        let refs: Vec<&str> = args.iter().map(String::as_str).collect();
        let core = Core::launch(&db, &m, &[], &refs);
        Self {
            _db: db,
            s,
            _m: m,
            core,
            forge,
            goal,
        }
    }
    fn sa(
        &self,
        repo: &str,
        files: &[(&str, &[u8])],
        who: (&str, &str),
        msg: &str,
        at: Option<i64>,
    ) -> String {
        static NEXT: AtomicUsize = AtomicUsize::new(0);
        let bare = self.forge.join(format!("{repo}.git"));
        let br = String::from_utf8(git_cmd(&bare, &["symbolic-ref", "--short", "HEAD"])).unwrap();
        let tmp = self
            .forge
            .join(format!("seed-{}", NEXT.fetch_add(1, Ordering::Relaxed)));
        let (bs, ts) = (bare.to_str().unwrap(), tmp.to_str().unwrap());
        git_cmd(&self.forge, &["clone", "--quiet", bs, ts]);
        for (p, bytes) in files {
            let f = tmp.join(p);
            fs::create_dir_all(f.parent().unwrap()).unwrap();
            fs::write(&f, bytes).unwrap();
            if p.ends_with(".sh") {
                fs::set_permissions(&f, fs::Permissions::from_mode(0o755)).unwrap();
            }
        }
        git_cmd(&tmp, &["add", "--all"]);
        let mut c = Command::new("git");
        c.current_dir(&tmp)
            .args(["commit", "--quiet", "--message", msg])
            .envs([
                ("GIT_AUTHOR_NAME", who.0),
                ("GIT_AUTHOR_EMAIL", who.1),
                ("GIT_COMMITTER_NAME", who.0),
                ("GIT_COMMITTER_EMAIL", who.1),
            ]);
        if let Some(t) = at {
            let d = format!("@{t} +0000");
            c.env("GIT_AUTHOR_DATE", &d).env("GIT_COMMITTER_DATE", &d);
        }
        ok! { c.output().unwrap().status.success(), "git commit failed" };
        git_cmd(
            &tmp,
            &[
                "push",
                "--quiet",
                "origin",
                &format!("HEAD:refs/heads/{}", br.trim()),
            ],
        );
        let head = String::from_utf8(git_cmd(&tmp, &["rev-parse", "HEAD"])).unwrap();
        fs::remove_dir_all(&tmp).unwrap();
        head.trim().to_owned()
    }
    fn s1(&self, r: &str, p: &str, b: &[u8], m: &str) -> String {
        self.sa(r, &[(p, b)], SOMEONE, m, None)
    }
    fn git(&self, repo: &str, args: &[&str]) -> String {
        String::from_utf8(git_cmd(&self.forge.join(format!("{repo}.git")), args)).unwrap()
    }
    fn log(&self, repo: &str, fmt: &str) -> Vec<String> {
        self.git(repo, &["log", &format!("--format={fmt}")])
            .lines()
            .map(str::to_owned)
            .collect()
    }
    fn show(&self, repo: &str, args: &[&str]) -> String {
        self.git(repo, &[&["show"], args].concat())
    }
    fn assert_save(&self, repo: &str, commit: &str, verb: &str, path: &str, bytes: &str) {
        let hdr = self.show(repo, &["--format=%an <%ae>%n%s", "--name-only", commit]);
        eq! { hdr, format!("owner@example.com <owner@example.com>\n{verb}\n\n{path}\n") };
        eq! { self.show(repo, &[&format!("{commit}:{path}")]), bytes };
    }
    async fn ran(&self, g: GoalId, r: &str, c: &str) -> (TaskId, RunId) {
        let t = plan(&self.s, g, &[new_task("Write the notes", &[])]).await[0];
        let run = queue(&self.s, t, None).await.unwrap();
        ex! { &self.s, "INSERT INTO goals.artifacts (run_id, name, sha256, bytes, repo, commit) VALUES ($1, 'notes.md', '\\x00', 1, $2, $3)", run.0, r, c };
        (t, run)
    }
    async fn verified(&self, task: TaskId, run: RunId) {
        ex! { &self.s, "UPDATE goals.runs SET state = 'accepted', verified_by = 'alpha' WHERE run_id = $1", run.0 };
        ex! { &self.s, "UPDATE goals.tasks SET state = 'done' WHERE task_id = $1", task.0 };
    }
    async fn raw(&self, m: Method, p: &str, b: Vec<u8>) -> reqwest::Response {
        self.send(m, p, b, None).await
    }
    async fn send(
        &self,
        m: Method,
        p: &str,
        b: Vec<u8>,
        h: Option<(&str, &str)>,
    ) -> reqwest::Response {
        let mut r = api_req(m, &self.core, p, Some(TOKEN), Some(OWNER_ADDRESS)).body(b);
        if let Some((k, v)) = h {
            r = r.header(k, v);
        }
        r.send().await.unwrap()
    }
    /// The version a read of the file names (its ETag), or `None` when there is no such file or repository yet.
    async fn etag(&self, p: &str) -> Option<String> {
        let r = api_get(&self.core, p).await;
        if matches!(r.status(), StatusCode::NOT_FOUND | StatusCode::BAD_GATEWAY) {
            return None;
        }
        eq! { r.status(), StatusCode::OK };
        Some(tag(&r).expect("a file read names its version"))
    }
    /// The precondition a client that read the file first sends.
    async fn read_first(&self, p: &str) -> (&'static str, String) {
        match self.etag(p).await {
            Some(t) => ("if-match", t),
            None => ("if-none-match", "*".into()),
        }
    }
    fn blob(&self, repo: &str, path: &str) -> String {
        format!(
            "\"{}\"",
            self.git(repo, &["rev-parse", &format!("HEAD:{path}")])
                .trim()
        )
    }
    async fn get(&self, p: &str) -> Value {
        ok_json(api_get(&self.core, p).await).await
    }
    async fn put(&self, p: &str, b: &str) -> String {
        let (k, v) = self.read_first(p).await;
        ok_json(self.send(Method::PUT, p, b.into(), Some((k, &v))).await).await["commit"]
            .as_str()
            .unwrap()
            .to_owned()
    }
    async fn post(&self, p: &str, b: Vec<u8>) -> Value {
        ok_json(self.raw(Method::POST, p, b).await).await
    }
    async fn bytes(&self, p: &str) -> (Vec<u8>, String) {
        let r = api_get(&self.core, p).await;
        let (st, ct) = (
            r.status(),
            r.headers()["content-type"].to_str().unwrap().to_owned(),
        );
        let b = r.bytes().await.unwrap().to_vec();
        eq! { st, StatusCode::OK, "{}", String::from_utf8_lossy(&b) };
        (b, ct)
    }
    async fn tree(&self) -> Value {
        self.get("/desk/tree").await
    }
    async fn area(&self, a: &str) {
        ok! { sh! { &self.s, |tx| goals::goal_area(tx, self.goal, a).await } };
    }
    async fn kind(&self, repo: &str, goal: GoalId) -> Value {
        self.get(&format!(
            "/desk/lookup?repo={repo}&path={}/notes.md",
            goal.0
        ))
        .await["artifacts"][0]["kind"]
            .clone()
    }
}

fn furl(repo: &str, path: &str, c: Option<&str>) -> String {
    format!(
        "/desk/file?repo={repo}&path={path}{}",
        c.map(|c| format!("&commit={c}")).unwrap_or_default()
    )
}

fn tag(r: &reqwest::Response) -> Option<String> {
    r.headers()
        .get("etag")
        .map(|t| t.to_str().unwrap().to_owned())
}

/// The status, error code and ETag of a refused write.
async fn refusal(r: reqwest::Response) -> (StatusCode, Value, Option<String>) {
    let (st, t) = (r.status(), tag(&r));
    (
        st,
        r.json::<Value>().await.unwrap()["error"]["code"].clone(),
        t,
    )
}

async fn ok_json(r: reqwest::Response) -> Value {
    let (st, body) = (r.status(), r.text().await.unwrap());
    eq! { st, StatusCode::OK, "{body}" };
    serde_json::from_str(&body).unwrap()
}
fn inbox<'a>(tree: &'a Value, path: &str) -> &'a Value {
    tree["inbox"]["entries"]
        .as_array()
        .unwrap()
        .iter()
        .find(|e| e["path"] == path)
        .unwrap_or_else(|| panic!("no inbox entry {path}"))
}

#[tokio::test]
async fn the_tree_holds_every_folder_and_file_with_its_size_last_change_and_author() {
    let d = Desk::open("desk_tree", &["album", "inbox"], Some("album")).await;
    let vid = Pointer {
        sha256: Sha256([7; 32]),
        size: 5_000_000,
    }
    .bytes();
    let f1 = [
        ("lyrics/draft.md", &b"the draft"[..]),
        ("lyrics/takes/one.md", b"take one"),
        ("video.mp4", &vid),
    ];
    d.sa(
        "album",
        &f1,
        SOMEONE,
        "Write the lyrics",
        Some(1_700_000_000),
    );
    d.sa(
        "album",
        &[("lyrics/takes/one.md", b"take one, again")],
        CORE,
        "Take it again",
        Some(1_700_000_100),
    );
    d.sa(
        "inbox",
        &[("hello.md", b"hello")],
        SOMEONE,
        "Say hello",
        Some(1_700_000_200),
    );

    let (tree, id) = (d.tree().await, d.goal.0.to_string());
    let started = tree["areas"][0]["repos"][0]["entries"][0]["goal"]["started_at"].clone();
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_secs() as i64;
    ok! { (now - 600..=now).contains(&started.as_i64().unwrap()), "{started}" };
    let someone = json!({"kind": "person", "name": "Someone"});
    let want = json!({
        "areas": [{"area": "album", "repos": [{"repo": "album", "entries": [
            {"path": id, "kind": "folder", "changed_at": started, "goal": {"id": id, "title": "write", "started_at": started, "state": "open"}},
            {"path": "lyrics", "kind": "folder", "changed_at": 1_700_000_100},
            {"path": "lyrics/draft.md", "kind": "file", "size": 9, "changed_at": 1_700_000_000, "changed_by": someone},
            {"path": "lyrics/takes", "kind": "folder", "changed_at": 1_700_000_100},
            {"path": "lyrics/takes/one.md", "kind": "file", "size": 15, "changed_at": 1_700_000_100, "changed_by": {"kind": "agent", "name": "LINA"}},
            {"path": "video.mp4", "kind": "file", "size": 5_000_000, "changed_at": 1_700_000_000, "changed_by": someone},
        ]}]}],
        "inbox": {"repo": "inbox", "entries": [{"path": "hello.md", "kind": "file", "size": 5, "changed_at": 1_700_000_200, "changed_by": someone}]},
    });
    eq! { (tree, d.log("album", "%s")), (want, vec!["Take it again".into(), "Write the lyrics".into()]) };
}

#[tokio::test]
async fn desk_tree_tracks_moved_areas_absent_repos_and_opened_floor() {
    let d = Desk::open(
        "desk_left_area",
        &["album", "shelf", "inbox"],
        Some("album"),
    )
    .await;
    d.s1("album", "lyrics/draft.md", b"the draft", "Write the lyrics");
    d.s1("shelf", "note.md", b"a note", "A note");
    d.s1("inbox", "hello.md", b"hello", "Say hello");
    d.area("shelf").await;
    let tree = d.tree().await;
    let names: Vec<_> = tree["areas"]
        .as_array()
        .unwrap()
        .iter()
        .map(|a| a["area"].as_str().unwrap())
        .collect();
    eq! { (names, d.bytes("/desk/file?repo=album&path=lyrics/draft.md").await.0), (vec!["album", "shelf"], b"the draft".to_vec()) };

    let d = Desk::open("desk_tree_absent_area", &["inbox"], Some("old")).await;
    d.area("album").await;
    let (tree, id) = (d.tree().await, d.goal.0.to_string());
    let areas = tree["areas"].as_array().unwrap();
    let entries = areas[0]["repos"][0]["entries"].as_array().unwrap();
    eq! { (areas.len(), &areas[0]["area"], entries.len(), &entries[0]["path"], &entries[0]["goal"]["id"]), (1, &json!("album"), 1, &json!(id), &json!(id)), "{tree}" };

    let d = Desk::open("desk_tree_started_floor", &["inbox"], Some("album")).await;
    ex! { &d.s, "UPDATE goals.goals SET created_at = to_timestamp(1796512860.9) WHERE goal_id = $1", d.goal.0 };
    let tree = d.tree().await;
    let folder = &tree["areas"][0]["repos"][0]["entries"][0];
    eq! { (&folder["path"], &folder["goal"]["started_at"], &folder["changed_at"]), (&json!(d.goal.0.to_string()), &json!(1_796_512_860), &json!(1_796_512_860)), "{tree}" };
}

#[tokio::test]
async fn a_started_goal_has_its_folder_at_its_id_named_by_its_current_title_and_state() {
    let d = Desk::open("desk_tree_goal", &["inbox"], None).await;
    let id = d.goal.0.to_string();
    let title = "Ship the record";
    ok! { sh! { &d.s, |tx| goals::goal_rename(tx, d.goal, title).await } };
    d.s1("inbox", "hello.md", b"hello", "Say hello");
    let tree = d.get("/desk/tree").await;
    let entry = inbox(&tree, &id);
    let started = entry["goal"]["started_at"].clone();
    ok! { started.is_i64(), "{entry}" };
    eq! { entry, &json!({"path": id, "kind": "folder", "changed_at": started, "goal": {"id": id, "title": title, "started_at": started, "state": "open"}}) };
    eq! { d.log("inbox", "%s"), ["Say hello"] };

    let (notes, data) = (format!("{id}/notes.md"), format!("{id}/out/data.csv"));
    d.sa(
        "inbox",
        &[(&notes, b"the notes"), (&data, b"a,b\n")],
        SOMEONE,
        "Write the notes",
        None,
    );
    let written: i64 = d.log("inbox", "%at")[0].parse().unwrap();
    let tree = d.get("/desk/tree").await;
    eq! { inbox(&tree, &id)["changed_at"], written };
    eq! { tree["inbox"]["entries"].as_array().unwrap().iter().filter(|e| e["path"] == id).count(), 1 };
    for p in [notes, format!("{id}/out"), data, "hello.md".into()] {
        ok! { inbox(&tree, &p).get("goal").is_none(), "{p}" };
    }
    let renamed = "Ship the notes";
    ok! { sh! { &d.s, |tx| goals::goal_rename(tx, d.goal, renamed).await } };
    let tree = d.get("/desk/tree").await;
    eq! { &inbox(&tree, &id)["goal"], &json!({"id": id, "title": renamed, "started_at": started, "state": "open"}) };
    eq! { sh! { &d.s, |tx| goals::goal_done_by_person(tx, d.goal).await }, goals::Marked::Done };
    eq! { inbox(&d.get("/desk/tree").await, &id)["goal"]["state"], "done" };
}

#[tokio::test]
async fn a_file_is_saved_as_one_commit_read_at_any_version_listed_diffed_and_restored() {
    let d = Desk::open("desk_file", &["album", "inbox"], Some("album")).await;
    let draft = "lyrics/draft.md";
    let (v1, v2, v3) = (
        "first line\nsecond line\n",
        "first line\nsecond line, changed\n",
        "first line\nsecond line, changed\nthird line\n",
    );
    let pic = b"\x89PNG\r\n\x1a\n a cover";
    let c1 = d.sa(
        "album",
        &[
            (draft, v1.as_bytes()),
            ("cover.png", pic),
            ("run.sh", b"#!/bin/sh\n"),
        ],
        CORE,
        "Write the lyrics",
        None,
    );
    let save = furl("album", draft, None);
    let put1 = d.put(&save, v2).await;
    eq! { d.log("album", "%H"), [put1.clone(), c1.clone()] };
    let put2 = d.put(&save, v3).await;
    eq! { d.log("album", "%H"), [put2.clone(), put1.clone(), c1.clone()] };
    for (put, bytes) in [(&put1, v2), (&put2, v3)] {
        d.assert_save("album", put, &format!("Save {draft}"), draft, bytes);
    }
    let ptr = format!(
        "lina-large-file 1\nsha256 {}\nsize 9000000\n",
        "ab".repeat(32)
    );
    let (k, v) = d.read_first(&save).await;
    let refused = d.send(Method::PUT, &save, ptr.into(), Some((k, &v))).await;
    eq! { (refused.status(), refused.json::<Value>().await.unwrap()["error"]["code"].clone()), (StatusCode::UNPROCESSABLE_ENTITY, json!("pointer_as_file")) };
    let md = "text/markdown; charset=utf-8";
    for (c, path, wb, wct) in [
        (None, draft, v3.as_bytes(), md),
        (Some(c1.as_str()), draft, v1.as_bytes(), md),
        (Some(c1.as_str()), "cover.png", pic.as_slice(), "image/png"),
    ] {
        eq! { d.bytes(&furl("album", path, c)).await, (wb.to_vec(), wct.to_owned()) };
    }
    let times = d.log("album", "%at");
    let person = json!({"kind": "person", "name": "owner@example.com"});
    let want = json!({"versions": [
        {"commit": put2, "at": times[0].parse::<i64>().unwrap(), "author": person, "message": format!("Save {draft}")},
        {"commit": put1, "at": times[1].parse::<i64>().unwrap(), "author": person, "message": format!("Save {draft}")},
        {"commit": c1, "at": times[2].parse::<i64>().unwrap(), "author": {"kind": "agent", "name": "LINA"}, "message": "Write the lyrics"},
    ]});
    eq! { d.get(&format!("/desk/history?repo=album&path={draft}")).await, want };
    let diff = d
        .get(&format!(
            "/desk/diff?repo=album&path={draft}&from={c1}&to={put1}"
        ))
        .await;
    let lines: Vec<_> = diff["diff"].as_str().unwrap().lines().collect();
    ok! { lines.contains(&"-second line") && lines.contains(&"+second line, changed"), "{diff}" };
    let rbody = json!({"repo": "album", "path": draft, "commit": c1})
        .to_string()
        .into();
    let (k, v) = d.read_first(&save).await;
    let restored = ok_json(
        d.send(Method::POST, "/desk/restore", rbody, Some((k, &v)))
            .await,
    )
    .await["commit"]
        .as_str()
        .unwrap()
        .to_owned();
    eq! { d.log("album", "%H"), [restored.clone(), put2, put1, c1.clone()] };
    eq! { d.show("album", &["--format=%an <%ae>%n%s", "--name-only", &restored]), format!("owner@example.com <owner@example.com>\nRestore {draft} to {}\n\n{draft}\n", &c1[..12]) };
    eq! { d.bytes(&save).await.0, v1.as_bytes() };
    d.put(&furl("album", "run.sh", None), "#!/bin/sh\nexit 0\n")
        .await;
    let listed = d.git("album", &["ls-tree", "HEAD", "run.sh"]);
    ok! { listed.starts_with("100755 "), "{listed}" };
}

#[tokio::test]
async fn a_file_is_found_by_name_and_by_text_and_looked_up_to_the_runs_that_wrote_it() {
    let d = Desk::open("desk_find", &["album", "inbox"], Some("album")).await;
    d.s1(
        "inbox",
        "notes/Umbrella-list.txt",
        b"pack light\n",
        "Leave a list",
    );
    let written = d.s1(
        "album",
        "lyrics/draft.md",
        b"first line\nbring the UMBRELLA\n",
        "Write the lyrics",
    );
    let (task, run) = d.ran(d.goal, "album", &written).await;
    eq! { d.get("/desk/search?q=umbrella").await, json!({"hits": [{"repo": "inbox", "path": "notes/Umbrella-list.txt", "line": null, "text": null}, {"repo": "album", "path": "lyrics/draft.md", "line": 2, "text": "bring the UMBRELLA"}]}) };
    let path = format!("{}/notes.md", d.goal.0);
    let lookup = format!("/desk/lookup?repo=album&path={path}");
    let looked = |k: &str| json!({"repo": "album", "path": path, "artifacts": [{"run": run.0, "task": task.0, "goal": d.goal.0, "repo": "album", "path": path, "commit": written, "kind": k}], "runs": [run.0], "tasks": [task.0], "goals": [d.goal.0]});
    eq! { d.get(&lookup).await, looked("draft") };
    d.verified(task, run).await;
    eq! { d.get(&lookup).await, looked("draft") };
    let acc = json!({"repo": "album", "path": path})
        .to_string()
        .into_bytes();
    eq! { (d.post("/desk/accept", acc).await, d.get(&lookup).await), (looked("final"), looked("final")) };
}

#[tokio::test]
async fn the_person_marking_a_goal_done_accepts_its_files_and_a_goal_its_agent_ends_accepts_none() {
    let d = Desk::open("desk_goal_done", &["album", "inbox"], Some("album")).await;
    let written = d.s1("album", "notes.md", b"the notes", "Write");
    let (by_agent, by_person) = (
        d.goal,
        open_goal(&d.s, "alpha", "write", Some("album")).await,
    );
    let (t1, r1) = d.ran(by_agent, "album", &written).await;
    d.verified(t1, r1).await;
    sh! { &d.s, |tx| goals::goal_done(tx, by_agent, None, &[], &[]).await };
    let (t2, r2) = d.ran(by_person, "album", &written).await;
    d.verified(t2, r2).await;
    let item = d
        .post(&format!("/goals/items/{}/done", by_person.0), Vec::new())
        .await;
    eq! { (&item["state"], d.kind("album", by_person).await, d.kind("album", by_agent).await), (&json!("done"), json!("final"), json!("draft")) };
    eq! { d.get("/goals/items?on_person=true").await["items"], json!([]) };
}

#[tokio::test]
async fn the_brain_repository_is_listed_read_and_saved_and_the_index_takes_the_save() {
    let d = Desk::open("desk_brain", &["album", "inbox", "brain"], Some("album")).await;
    let (page, planted, ripe) = ("peach.md", "The peach is green.\n", "The peach is ripe.\n");
    d.s1("brain", page, planted.as_bytes(), "Plant the peach");
    d.s1("inbox", "hello.md", b"hello", "Say hello");
    let tree = d.tree().await;
    let pages: Vec<_> = tree["brain"]["entries"]
        .as_array()
        .unwrap()
        .iter()
        .map(|e| (&e["path"], &e["kind"]))
        .collect();
    eq! { (&tree["brain"]["repo"], pages, &tree["inbox"]["repo"], &tree["areas"][0]["area"]), (&json!("brain"), vec![(&json!(page), &json!("file"))], &json!("inbox"), &json!("album")) };
    let bpath = furl("brain", page, None);
    eq! { d.bytes(&bpath).await, (planted.into(), "text/markdown; charset=utf-8".to_owned()) };
    let commit = d.put(&bpath, ripe).await;
    d.assert_save("brain", &commit, &format!("Save {page}"), page, ripe);
    let mut compiled: Option<String> = None;
    for _ in 0..30 {
        compiled = sh! { &d.s, |tx| Ok(tx.query_opt("SELECT compiled_truth FROM memory.pages WHERE path = 'peach.md'", &[]).await?.map(|r| r.get(0))) };
        if compiled.as_deref() == Some(ripe) {
            break;
        }
        tokio::time::sleep(Duration::from_secs(1)).await;
    }
    eq! { compiled.as_deref(), Some(ripe) };
}

#[tokio::test]
async fn a_core_on_an_empty_forge_makes_the_repositories_the_desk_writes_to() {
    let d = Desk::open("desk_empty_forge", &[], Some("album")).await;
    // The core makes the inbox as it starts, after it already accepts requests.
    let mut tree = api_get(&d.core, "/desk/tree").await;
    for _ in 0..50 {
        if tree.status() == StatusCode::OK {
            break;
        }
        tokio::time::sleep(Duration::from_millis(200)).await;
        tree = api_get(&d.core, "/desk/tree").await;
    }
    let tree = ok_json(tree).await;
    eq! { &tree["inbox"]["repo"], "inbox", "{tree}" };

    let hello = furl("inbox", "hello.md", None);
    let commit = d.put(&hello, "hello").await;
    d.assert_save("inbox", &commit, "Save hello.md", "hello.md", "hello");
    eq! { d.bytes(&hello).await.0, b"hello" };

    let notes = format!("{}/notes.md", d.goal.0);
    let path = furl("album", &notes, None);
    let commit = d.put(&path, "the notes").await;
    d.assert_save(
        "album",
        &commit,
        &format!("Save {notes}"),
        &notes,
        "the notes",
    );
    eq! { (d.log("album", "%H"), d.bytes(&path).await.0), (vec![commit], b"the notes".to_vec()) };
}

#[tokio::test]
async fn a_save_where_the_core_cannot_make_the_repository_names_it() {
    let d = Desk::blocked("desk_blocked_forge", Some("album")).await;
    let path = furl("album", &format!("{}/notes.md", d.goal.0), None);
    let make = Some(("if-none-match", "*"));
    let saved = d
        .send(Method::PUT, &path, b"the notes".to_vec(), make)
        .await;
    let (status, body) = (saved.status(), saved.text().await.unwrap());
    let body: Value = serde_json::from_str(&body).unwrap();
    let message = body["error"]["message"].as_str().unwrap();
    eq! { (status, &body["error"]["code"]), (StatusCode::BAD_GATEWAY, &json!("missing_repository")), "{body}" };
    ok! { message.contains("album") && !message.contains("cannot be reached"), "{body}" };
}

#[tokio::test]
async fn a_write_names_the_version_it_read_and_a_stale_one_changes_nothing() {
    let d = Desk::open("desk_versions", &["album", "inbox", "brain"], Some("album")).await;
    let (stale, code) = (StatusCode::PRECONDITION_FAILED, json!("stale"));
    for repo in ["album", "brain"] {
        d.sa(
            repo,
            &[("draft.md", b"first\n"), ("other.md", b"other\n")],
            SOMEONE,
            "Start",
            None,
        );
        let file = furl(repo, "draft.md", None);
        let read = d.etag(&file).await.unwrap();
        eq! { &read, &d.blob(repo, "draft.md") };
        let before = d.log(repo, "%H");
        let put =
            async |h: Option<(&str, &str)>, b: &str| d.send(Method::PUT, &file, b.into(), h).await;
        for (h, want) in [
            (
                None,
                (
                    StatusCode::PRECONDITION_REQUIRED,
                    json!("precondition_required"),
                    None,
                ),
            ),
            (
                Some(("if-match", "\"abc\"")),
                (StatusCode::BAD_REQUEST, json!("invalid_precondition"), None),
            ),
            (
                Some(("if-match", "*")),
                (StatusCode::BAD_REQUEST, json!("invalid_precondition"), None),
            ),
            (
                Some(("if-none-match", "*")),
                (stale, code.clone(), Some(read.clone())),
            ),
        ] {
            eq! { refusal(put(h, "theirs\n").await).await, want, "{repo} {h:?}" };
        }
        eq! { d.log(repo, "%H"), before };

        let mine = put(Some(("if-match", &read)), "mine\n").await;
        eq! { mine.status(), StatusCode::OK };
        let now = tag(&mine).unwrap();
        eq! { (&now, d.bytes(&file).await.0), (&d.blob(repo, "draft.md"), b"mine\n".to_vec()) };
        // Another device still holds the first read: it is refused each time, and the file stays mine.
        for _ in 0..2 {
            eq! { refusal(put(Some(("if-match", &read)), "theirs\n").await).await, (stale, code.clone(), Some(now.clone())) };
            eq! { d.bytes(&file).await.0, b"mine\n" };
        }
        // Another file of the repository changing is no conflict.
        d.s1(
            repo,
            "other.md",
            b"other, changed\n",
            "Change the other file",
        );
        let again = put(Some(("if-match", &now)), "mine, again\n").await;
        eq! { again.status(), StatusCode::OK };
        let again = tag(&again).unwrap();
        // A change to the file itself from outside the Desk is.
        d.s1(repo, "draft.md", b"outside\n", "Edit it outside");
        let outside = d.blob(repo, "draft.md");
        eq! { refusal(put(Some(("if-match", &again)), "mine\n").await).await, (stale, code.clone(), Some(outside)) };
        eq! { d.bytes(&file).await.0, b"outside\n" };

        let new = furl(repo, "new.md", None);
        let make = async |b: &str| {
            d.send(Method::PUT, &new, b.into(), Some(("if-none-match", "*")))
                .await
        };
        eq! { make("made\n").await.status(), StatusCode::OK };
        eq! { refusal(make("made twice\n").await).await, (stale, code.clone(), Some(d.blob(repo, "new.md"))) };
        let gone = d
            .send(
                Method::PUT,
                &furl(repo, "gone.md", None),
                b"x".to_vec(),
                Some(("if-match", &read)),
            )
            .await;
        eq! { refusal(gone).await, (stale, code.clone(), None) };
        eq! { d.bytes(&new).await.0, b"made\n" };
    }

    let file = furl("album", "draft.md", None);
    let first = d.log("album", "%H").last().unwrap().clone();
    let body = || {
        json!({"repo": "album", "path": "draft.md", "commit": first})
            .to_string()
            .into_bytes()
    };
    let restore =
        async |h: Option<(&str, &str)>| d.send(Method::POST, "/desk/restore", body(), h).await;
    let held = d.etag(&file).await.unwrap();
    eq! { refusal(restore(None).await).await.0, StatusCode::PRECONDITION_REQUIRED };
    d.s1("album", "draft.md", b"later\n", "Edit it again");
    eq! { refusal(restore(Some(("if-match", &held))).await).await, (stale, code.clone(), Some(d.blob("album", "draft.md"))) };
    let now = d.etag(&file).await.unwrap();
    let restored = restore(Some(("if-match", &now))).await;
    eq! { (restored.status(), tag(&restored)), (StatusCode::OK, Some(d.blob("album", "draft.md"))) };
    eq! { d.bytes(&file).await.0, b"first\n" };
}

#[tokio::test]
async fn a_device_that_is_not_the_owner_s_cannot_save_or_restore_a_desk_file() {
    let d = Desk::open("desk_stranger", &["album", "inbox", "brain"], Some("album")).await;
    let refused = (StatusCode::FORBIDDEN, json!("not_owner_device"), None);
    for repo in ["inbox", "brain"] {
        let first = d.s1(repo, "draft.md", b"first\n", "Start");
        d.s1(repo, "draft.md", b"second\n", "Change");
        let file = furl(repo, "draft.md", None);
        let (k, v) = d.read_first(&file).await;
        let before = (d.log(repo, "%H"), d.blob(repo, "draft.md"));

        let put = api_req(
            Method::PUT,
            &d.core,
            &file,
            Some(TOKEN),
            Some(OTHER_ADDRESS),
        );
        let put = put.header(k, &v).body("theirs\n").send().await.unwrap();
        eq! { refusal(put).await, refused, "{repo} save" };
        let body = json!({"repo": repo, "path": "draft.md", "commit": first});
        let restore = api_req(
            Method::POST,
            &d.core,
            "/desk/restore",
            Some(TOKEN),
            Some(OTHER_ADDRESS),
        );
        let restore = restore.header(k, &v).json(&body).send().await.unwrap();
        eq! { refusal(restore).await, refused, "{repo} restore" };

        eq! { (d.log(repo, "%H"), d.blob(repo, "draft.md")), before, "{repo}" };
        eq! { d.bytes(&file).await.0, b"second\n", "{repo}" };
    }
}
