//! Large-file S3 store, Desk/node presigned uploads, bucket listing, removal pass, and CORS probe (lina#1588, #1591, #1592, #1594).

use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

use axum::http::{Method, StatusCode};
use lina_core::goals::{self, GoalId, RunId, TaskId};
use lina_core::large_files::{Address, Bucket, For, LARGEST, LargeFiles, Object, POINTER_LIMIT};
use lina_core::store::Store;
use serde_json::{Value, json};
use sha2::{Digest as _, Sha256};
use uuid::Uuid;

use super::lina_node::{self, Runner, Scratch, git};
use super::magpie::Magpie;
use super::server::{self, Core, OWNER_ADDRESS, TOKEN, owner_args};
use super::support::Database;
use super::{
    ScriptedRunner, TaskOpts, env, eventually, join_machine, queue_one, run_state, shared,
};

use super::support::s3::{DAY, Fake, KEY_ID, SECRET, base64_sha256, hex, unix_now};
const BIG_SIZE: u64 = POINTER_LIMIT + 100;

async fn queued_task(store: &Store, brief: &str) -> (GoalId, TaskId, RunId) {
    let opts = TaskOpts {
        title: "film",
        purpose: "film",
        done_when: "it is filmed",
        brief,
        ..Default::default()
    };
    queue_one(store, "film", opts).await
}

fn with_store(db: &Database, magpie: &Magpie, fake: &Fake, args: &[&str]) -> Core {
    let addr = fake.address();
    let args = [&["--large-files", addr.as_str()], args].concat();
    Core::launch(
        db,
        magpie,
        &[
            ("LINA_LARGE_FILES_KEY_ID", KEY_ID),
            ("LINA_LARGE_FILES_SECRET", SECRET),
        ],
        &args,
    )
}

impl ScriptedRunner {
    async fn take(&self) -> (String, String) {
        let g = &self.poll(1, &[]).await["run"];
        (
            g["run"].as_str().unwrap().into(),
            g["claim"].as_str().unwrap().into(),
        )
    }
    async fn ask(
        &self,
        run: &str,
        claim: &str,
        name: &str,
        sha256: &str,
        size: u64,
    ) -> reqwest::Response {
        self.client
            .post(format!("{}/runs/{run}/large-artifacts/{name}", self.base))
            .bearer_auth(&self.token)
            .header("x-lina-claim", claim)
            .json(&json!({"sha256": sha256, "size": size}))
            .send()
            .await
            .unwrap()
    }
    async fn send(&self, run: &str, claim: &str, name: &str, body: Vec<u8>) -> reqwest::Response {
        self.client
            .put(format!("{}/runs/{run}/artifacts/{name}", self.base))
            .bearer_auth(&self.token)
            .header("x-lina-claim", claim)
            .header("x-lina-sha256", hex(&Sha256::digest(&body)))
            .body(body)
            .send()
            .await
            .unwrap()
    }
    async fn download(&self, sha256: &str) -> reqwest::Response {
        self.client
            .get(format!("{}/large-files/{sha256}", self.base))
            .bearer_auth(&self.token)
            .send()
            .await
            .unwrap()
    }
}

async fn refused(resp: reqwest::Response, status: StatusCode, code: &str) {
    assert_eq!(resp.status(), status);
    let body: Value = resp.json().await.unwrap();
    assert_eq!(body["error"]["code"], code, "{body}");
    assert!(body["error"]["message"].is_string(), "{body}");
}

fn sizes(folder: &Path) -> Vec<u64> {
    let Ok(entries) = fs::read_dir(folder) else {
        return Vec::new();
    };
    entries
        .map(|e| e.unwrap().path())
        .flat_map(|p| {
            if p.is_dir() {
                sizes(&p)
            } else {
                vec![fs::metadata(&p).unwrap().len()]
            }
        })
        .collect()
}

/// A Desk write that makes a new file.
fn desk_write(core: &Core, method: Method, path: &str) -> reqwest::RequestBuilder {
    reqwest::Client::new()
        .request(method, format!("{}/api/lina{path}", lina_node::base(core)))
        .header("x-lina-token", TOKEN)
        .header("x-forwarded-for", OWNER_ADDRESS)
        .header("if-none-match", "*")
}

async fn desk_read(core: &Core, path: &str) -> reqwest::Response {
    let r = reqwest::Client::new()
        .get(format!("{}/api/lina{path}", lina_node::base(core)))
        .header("x-lina-token", TOKEN)
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), StatusCode::OK, "{path}");
    r
}

async fn put_signed(answer: &Value, body: &[u8]) -> StatusCode {
    let mut req = reqwest::Client::new()
        .put(answer["url"].as_str().unwrap())
        .body(body.to_vec());
    for (h, v) in answer["headers"].as_object().unwrap() {
        req = req.header(h, v.as_str().unwrap());
    }
    req.send().await.unwrap().status()
}

async fn assert_large_read(
    resp: reqwest::Response,
    sha: &str,
    size: u64,
    url_prefix: Option<&str>,
    expected: &[u8],
) {
    assert_eq!(
        (
            resp.status(),
            resp.headers()["content-type"].to_str().unwrap()
        ),
        (StatusCode::OK, "application/vnd.lina.large-file+json")
    );
    let answer: Value = resp.json().await.unwrap();
    let mut fields: Vec<&str> = answer
        .as_object()
        .unwrap()
        .keys()
        .map(String::as_str)
        .collect();
    fields.sort_unstable();
    assert_eq!(fields, ["expires_at", "sha256", "size", "url"]);
    assert_eq!(
        (answer["sha256"].as_str(), answer["size"].as_u64()),
        (Some(sha), Some(size))
    );
    assert!(answer["expires_at"].is_i64(), "{answer}");
    let url = answer["url"].as_str().unwrap();
    if let Some(prefix) = url_prefix {
        assert!(url.starts_with(prefix), "{answer}");
    }
    let fetched = reqwest::get(url).await.unwrap();
    assert_eq!(fetched.status(), StatusCode::OK);
    assert_eq!(fetched.bytes().await.unwrap().as_ref(), expected);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_runs_file_over_8_mib_goes_to_the_store_and_the_forge_holds_its_pointer() {
    const BIG_AND_SMALL: &str = "yes lina | head -c 8388708 > big.mp4; echo notes > notes.md\nprintf 'result: done\\nstands: It is filmed.\\nnext: Watch the film.\\nartifacts: big.mp4, notes.md\\n\\nSee the files.\\n' > RESULT.md\n";
    let (db, store, magpie) = env("large_files_run").await;
    let scratch = Scratch::new("large-files");
    let forge = scratch.0.join("forge");
    fs::create_dir_all(&forge).unwrap();
    git(&forge, &["init", "--quiet", "--bare", "inbox.git"]);
    let forge_url = format!("file://{}/{{repo}}.git", forge.display());
    let opts = TaskOpts {
        title: "film",
        purpose: "film",
        done_when: r#"{"nonempty_files":["big.mp4","notes.md"]}"#,
        brief: BIG_AND_SMALL,
        ..Default::default()
    };
    let (goal, task, run) = queue_one(&store, "film", opts).await;
    let (_, token) = join_machine(&store, "filmer").await;
    let fake = Fake::start().await;
    let core = with_store(&db, &magpie, &fake, &["--forge", &forge_url]);
    let bin = lina_node::stand_in(&scratch.0);
    let _runner = Runner::start(&scratch.0.join("machine"), &core, &token, 1, &bin, &[]);

    eventually("run not proven", async || {
        (run_state(&store, run).await == "proven").then_some(())
    })
    .await;
    let work = scratch.0.join(format!("machine/tasks/{}/work", task.0));
    let (big, small) = (
        fs::read(work.join("big.mp4")).unwrap(),
        fs::read(work.join("notes.md")).unwrap(),
    );
    assert_eq!(big.len() as u64, BIG_SIZE);
    let big_hex = hex(&Sha256::digest(&big));
    assert_eq!(fake.keys("files"), std::slice::from_ref(&big_hex));
    assert!(!sizes(&core.home.join("artifacts")).contains(&BIG_SIZE));
    let row = async |name: &str| {
        shared(&store, async |tx| goals::artifact(tx, run, name).await)
            .await
            .unwrap()
    };
    let big_row = row("big.mp4").await;
    assert_eq!(
        (big_row.sha256, big_row.bytes, big_row.large),
        (Sha256::digest(&big).to_vec(), BIG_SIZE.cast_signed(), true)
    );
    assert!(!row("notes.md").await.large);

    eventually("files not committed", async || {
        (row("big.mp4").await.commit.is_some() && row("notes.md").await.commit.is_some())
            .then_some(())
    })
    .await;
    let inbox = forge.join("inbox.git");
    let shown = |name: &str| {
        let out = std::process::Command::new("git")
            .current_dir(&inbox)
            .args(["show", &format!("HEAD:{}/{name}", goal.0)])
            .output()
            .unwrap();
        assert!(out.status.success(), "{out:?}");
        out.stdout
    };
    assert_eq!(
        shown("big.mp4"),
        format!("lina-large-file 1\nsha256 {big_hex}\nsize {BIG_SIZE}\n").into_bytes()
    );
    assert_eq!(shown("notes.md"), small);

    let resp = reqwest::Client::new()
        .get(format!(
            "{}/api/lina/runs/{}/artifacts/big.mp4",
            lina_node::base(&core),
            run.0
        ))
        .header("x-lina-token", TOKEN)
        .send()
        .await
        .unwrap();
    assert_large_read(resp, &big_hex, BIG_SIZE, None, &big).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_large_file_is_fetched_once_for_the_machine_and_linked_read_only_into_work_large() {
    let (db, store, magpie) = env("large_files_fetch").await;
    let scratch = Scratch::new("large-files-fetch");
    let film: Vec<u8> = (0..300_000_u32).map(|at| (at % 251) as u8).collect();
    let sha256 = hex(&Sha256::digest(&film));
    let fake = Fake::start().await;
    fake.put("files", &sha256, &film);
    let runner_bin = env!("CARGO_BIN_EXE_lina-node");
    let brief = |before: &str, target: &str| {
        format!(
            "{before}mkdir -p sub && cd sub\nif '{runner_bin}' fetch {target} 2> ../said; then said=fetched; else said=$(cat ../said); fi\nprintf 'result: done\\nstands: It is fetched.\\nnext: none\\n\\n%s\\n' \"$said\" > ../RESULT.md\n"
        )
    };
    let (_, by_hash, _) = queued_task(&store, &brief("", &sha256)).await;
    let (_, token) = join_machine(&store, "fetcher").await;
    let core = with_store(&db, &magpie, &fake, &[]);
    let bin = lina_node::stand_in(&scratch.0);
    let folder = scratch.0.join("machine");
    let _runner = Runner::start(&folder, &core, &token, 1, &bin, &[]);
    let outcome = async |task: TaskId| {
        let res = folder.join(format!("tasks/{}/work/RESULT.md", task.0));
        eventually("no RESULT.md", async || {
            fs::read_to_string(&res)
                .ok()
                .filter(|r| r.lines().count() >= 5)
        })
        .await
    };
    let kept = |task: TaskId, under: &str| {
        let copy = fs::canonicalize(&folder)
            .unwrap()
            .join("files")
            .join(&sha256);
        let link = folder.join(format!("tasks/{}/work/large/{under}", task.0));
        assert_eq!(fs::read_link(link).unwrap(), copy);
        assert_eq!(fs::read(&copy).unwrap(), film);
        assert_eq!(
            fs::metadata(&copy).unwrap().permissions().mode() & 0o777,
            0o444
        );
    };

    let said = outcome(by_hash).await;
    assert!(said.ends_with("\nfetched\n"), "{said}");
    kept(by_hash, &sha256);
    assert!(
        fs::read_to_string(folder.join(format!("tasks/{}/brief.md", by_hash.0)))
            .unwrap()
            .contains(" fetch --disk 50 ")
    );

    fake.objects.lock().unwrap().clear();
    let pointer = format!(
        "mkdir clips; printf 'lina-large-file 1\\nsha256 {sha256}\\nsize {}\\n' > clips/film.mp4\n",
        film.len()
    );
    let (_, by_pointer, _) = queued_task(&store, &brief(&pointer, "../clips/film.mp4")).await;
    assert!(outcome(by_pointer).await.ends_with("\nfetched\n"));
    kept(by_pointer, "clips/film.mp4");
}

#[tokio::test]
async fn the_core_refuses_what_is_not_a_large_file_and_records_one_only_once_the_store_holds_it() {
    let (db, store, magpie) = env("large_files_refusals").await;
    queued_task(&store, "sleep 20").await;
    let (_, token) = join_machine(&store, "scripted").await;
    let fake = Fake::start().await;
    let core = with_store(&db, &magpie, &fake, &[]);
    let m = ScriptedRunner::of(&core, token);
    let (run, claim) = m.take().await;
    let bytes: Vec<u8> = (0..=BIG_SIZE).map(|at| (at % 251) as u8).collect();
    let size = bytes.len() as u64;
    let sha256 = hex(&Sha256::digest(&bytes));
    let name = "film.mp4";

    refused(
        m.ask(&run, &claim, name, &sha256, POINTER_LIMIT).await,
        StatusCode::UNPROCESSABLE_ENTITY,
        "small_file",
    )
    .await;
    refused(
        m.ask(&run, &claim, name, &sha256, LARGEST + 1).await,
        StatusCode::PAYLOAD_TOO_LARGE,
        "too_large",
    )
    .await;
    refused(
        m.ask(&run, &Uuid::new_v4().to_string(), name, &sha256, size)
            .await,
        StatusCode::CONFLICT,
        "stale_claim",
    )
    .await;
    let unauth = m
        .client
        .post(format!("{}/runs/{run}/large-artifacts/{name}", m.base))
        .body("not json")
        .send()
        .await
        .unwrap();
    refused(unauth, StatusCode::UNAUTHORIZED, "unauthorized").await;

    let upload = async || {
        let r = m.ask(&run, &claim, name, &sha256, size).await;
        assert_eq!(r.status(), StatusCode::ACCEPTED);
        let ans: Value = r.json().await.unwrap();
        assert!(ans["expires_at"].is_i64(), "{ans}");
        ans
    };
    let first = upload().await;
    let mut wrong = bytes.clone();
    wrong[0] ^= 1;
    assert_eq!(put_signed(&first, &wrong).await, StatusCode::BAD_REQUEST);
    assert!(fake.keys("files").is_empty());
    let again = upload().await;
    assert_eq!(put_signed(&again, &bytes).await, StatusCode::OK);
    assert_eq!(
        m.ask(&run, &claim, name, &sha256, size).await.status(),
        StatusCode::NO_CONTENT
    );

    let pointer = format!("lina-large-file 1\nsha256 {sha256}\nsize {size}\n");
    refused(
        m.send(&run, &claim, "fake.mp4", pointer.into_bytes()).await,
        StatusCode::UNPROCESSABLE_ENTITY,
        "pointer_as_file",
    )
    .await;
    refused(
        m.send(
            &run,
            &claim,
            "big.bin",
            vec![b'x'; POINTER_LIMIT as usize + 1],
        )
        .await,
        StatusCode::PAYLOAD_TOO_LARGE,
        "large_file",
    )
    .await;
}

#[tokio::test]
async fn a_core_with_no_store_takes_a_file_over_8_mib_as_before_and_one_without_its_key_does_not_start()
 {
    let (db, store, magpie) = env("large_files_off").await;
    queued_task(&store, "sleep 20").await;
    let (_, token) = join_machine(&store, "plain").await;
    let scratch = Scratch::new("large-files-off");
    git(&scratch.0, &["init", "--quiet", "--bare", "inbox.git"]);
    let mut args = vec![
        "--forge".to_owned(),
        format!("file://{}/{{repo}}.git", scratch.0.display()),
    ];
    args.extend(owner_args(&scratch.0));
    let args: Vec<&str> = args.iter().map(String::as_str).collect();
    let core = Core::launch(&db, &magpie, &[], &args);
    let line = "lina-core: no --large-files: a file of up to 64 MiB goes through the core into git, as before";
    eventually("startup line missing", async || {
        core.stderr().iter().any(|s| s == line).then_some(())
    })
    .await;
    let m = ScriptedRunner::of(&core, token);
    let (run, claim) = m.take().await;
    let sha256 = hex(&Sha256::digest(b"anything"));

    refused(
        m.ask(&run, &claim, "film.mp4", &sha256, BIG_SIZE).await,
        StatusCode::SERVICE_UNAVAILABLE,
        "large_files_off",
    )
    .await;
    refused(
        m.download(&sha256).await,
        StatusCode::SERVICE_UNAVAILABLE,
        "large_files_off",
    )
    .await;
    let big = vec![b'x'; BIG_SIZE as usize];
    assert_eq!(
        m.send(&run, &claim, "big.bin", big.clone()).await.status(),
        StatusCode::NO_CONTENT
    );

    let ask = desk_write(
        &core,
        Method::POST,
        "/desk/large-file?repo=inbox&path=talk.mp4",
    )
    .json(&json!({"sha256": sha256, "size": BIG_SIZE}))
    .send()
    .await
    .unwrap();
    refused(ask, StatusCode::SERVICE_UNAVAILABLE, "large_files_off").await;
    assert_eq!(
        desk_write(&core, Method::PUT, "/desk/file?repo=inbox&path=big.bin")
            .body(big)
            .send()
            .await
            .unwrap()
            .status(),
        StatusCode::OK
    );

    let out = server::command(&db, &magpie)
        .args(["--large-files", "http://127.0.0.1:9/files"])
        .env_remove("LINA_LARGE_FILES_KEY_ID")
        .env_remove("LINA_LARGE_FILES_SECRET")
        .output()
        .unwrap();
    assert!(!out.status.success());
    let said = String::from_utf8(out.stderr).unwrap();
    assert!(
        said.lines()
            .any(|l| l == "lina-core: LINA_LARGE_FILES_KEY_ID must be set"),
        "{said}"
    );
}

#[tokio::test]
async fn a_desk_file_over_8_mib_goes_to_the_store_and_the_forge_holds_its_pointer() {
    let (db, _, magpie) = env("large_files_desk").await;
    let scratch = Scratch::new("large-files-desk");
    for repo in ["inbox.git", "brain.git"] {
        git(&scratch.0, &["init", "--quiet", "--bare", repo]);
        git(
            &scratch.0.join(repo),
            &["config", "uploadpack.allowFilter", "true"],
        );
    }
    let fake = Fake::start().await;
    let app_base = fake.base.replace("127.0.0.1", "localhost");
    let mut args = vec![
        "--forge".into(),
        format!("file://{}/{{repo}}.git", scratch.0.display()),
        "--large-files-app".into(),
        format!("{app_base}/files"),
    ];
    args.extend(owner_args(&scratch.0));
    let args: Vec<&str> = args.iter().map(String::as_str).collect();
    let core = with_store(&db, &magpie, &fake, &args);

    let bytes: Vec<u8> = (0..9 * 1024 * 1024).map(|at| (at % 251) as u8).collect();
    let size = bytes.len() as u64;
    let sha256 = hex(&Sha256::digest(&bytes));
    let path = "media/talk.mp4";
    let ask = async |repo: &str, size: u64| {
        desk_write(
            &core,
            Method::POST,
            &format!("/desk/large-file?repo={repo}&path={path}"),
        )
        .json(&json!({"sha256": sha256, "size": size}))
        .send()
        .await
        .unwrap()
    };
    refused(
        ask("inbox", POINTER_LIMIT).await,
        StatusCode::UNPROCESSABLE_ENTITY,
        "small_file",
    )
    .await;

    let pointer = format!("lina-large-file 1\nsha256 {sha256}\nsize {size}\n");
    for (repo, bucket) in [("inbox", "files"), ("brain", "files-brain")] {
        let first = ask(repo, size).await;
        assert_eq!(first.status(), StatusCode::ACCEPTED, "{repo}");
        let upload: Value = first.json().await.unwrap();
        let signed = format!("{app_base}/{bucket}/{sha256}?");
        assert!(
            upload["url"].as_str().unwrap().starts_with(&signed),
            "{}",
            upload["url"]
        );
        assert_eq!(
            upload["headers"],
            json!({"content-type": "video/mp4", "x-amz-checksum-sha256": base64_sha256(&bytes)})
        );
        assert!(upload["expires_at"].is_i64(), "{upload}");
        assert_eq!(put_signed(&upload, &bytes).await, StatusCode::OK);
        assert_eq!(fake.keys(bucket), std::slice::from_ref(&sha256));

        let saved = ask(repo, size).await;
        assert_eq!(saved.status(), StatusCode::OK, "{repo}");
        let bare = scratch.0.join(format!("{repo}.git"));
        assert_eq!(
            saved.json::<Value>().await.unwrap(),
            json!({"commit": git(&bare, &["rev-parse", "HEAD"])})
        );
        let held = std::process::Command::new("git")
            .current_dir(&bare)
            .args(["show", &format!("HEAD:{path}")])
            .output()
            .unwrap();
        assert_eq!(held.stdout, pointer.as_bytes());

        let read = desk_read(&core, &format!("/desk/file?repo={repo}&path={path}")).await;
        let version = git(&bare, &["rev-parse", &format!("HEAD:{path}")]);
        assert_eq!(read.headers()["etag"], format!("\"{version}\"").as_str());
        assert_large_read(read, &sha256, size, Some(&signed), &bytes).await;
    }

    assert_eq!(
        desk_write(&core, Method::PUT, "/desk/file?repo=inbox&path=note.txt")
            .body("check the sha256\n")
            .send()
            .await
            .unwrap()
            .status(),
        StatusCode::OK
    );
    let search = async |q: &str| {
        desk_read(&core, &format!("/desk/search?q={q}"))
            .await
            .json::<Value>()
            .await
            .unwrap()["hits"]
            .clone()
    };
    let by_name = |repo: &str| json!({"repo": repo, "path": path, "line": null, "text": null});
    assert_eq!(
        search("talk").await,
        json!([by_name("inbox"), by_name("brain")])
    );
    assert_eq!(search("lina-large-file").await, json!([]));
    assert_eq!(
        search("sha256").await,
        json!([{"repo": "inbox", "path": "note.txt", "line": 1, "text": "check the sha256"}])
    );
    let through = desk_write(
        &core,
        Method::PUT,
        &format!("/desk/file?repo=inbox&path={path}"),
    )
    .body(bytes)
    .send()
    .await
    .unwrap();
    refused(through, StatusCode::PAYLOAD_TOO_LARGE, "large_file").await;
}

#[tokio::test]
async fn a_brain_pointer_is_refused_on_a_runners_download_path() {
    let (db, store, magpie) = env("large_files_brain").await;
    let (_, token) = join_machine(&store, "reader").await;
    let fake = Fake::start().await;
    let core = with_store(&db, &magpie, &fake, &[]);
    let m = ScriptedRunner::of(&core, token);
    let (brain, film) = (b"a page of the brain", b"a film");
    let (brain_hex, film_hex) = (hex(&Sha256::digest(brain)), hex(&Sha256::digest(film)));
    fake.put("files-brain", &brain_hex, brain);
    fake.put("files", &film_hex, film);

    let fetch = async |sha256: &str| {
        let resp = m.download(sha256).await;
        assert_eq!(resp.status(), StatusCode::OK);
        let url = resp.json::<Value>().await.unwrap()["url"]
            .as_str()
            .unwrap()
            .to_owned();
        assert_eq!(
            reqwest::Url::parse(&url).unwrap().path(),
            format!("/files/{sha256}")
        );
        assert!(!url.contains("files-brain"), "{url}");
        reqwest::get(url).await.unwrap()
    };
    assert_eq!(fetch(&brain_hex).await.status(), StatusCode::NOT_FOUND);
    let fetched = fetch(&film_hex).await;
    assert_eq!(fetched.status(), StatusCode::OK);
    assert_eq!(fetched.bytes().await.unwrap().to_vec(), film);
}

fn s3_client(fake: &Fake) -> LargeFiles {
    LargeFiles::new(
        Address::parse(&fake.address()).unwrap(),
        None,
        "us-east-1",
        KEY_ID.into(),
        SECRET.into(),
    )
}

#[tokio::test]
async fn the_core_lists_a_bucket_across_its_pages_and_deletes_an_object() {
    let fake = Fake::start().await;
    let lf = s3_client(&fake);
    for size in 1..=5 {
        let bytes = vec![b'a'; size * 10];
        let sha256 = lina_core::large_files::Sha256(Sha256::digest(&bytes).into());
        let up = lf.upload(
            For::Machine,
            Bucket::Files,
            &sha256,
            "application/octet-stream",
        );
        let mut req = reqwest::Client::new().put(up.url).body(bytes);
        for (h, v) in up.headers {
            req = req.header(h, v);
        }
        assert_eq!(req.send().await.unwrap().status(), StatusCode::OK);
    }
    let held = || {
        fake.objects
            .lock()
            .unwrap()
            .iter()
            .map(|((_, k), (b, p))| Object {
                key: k.clone(),
                size: b.len() as u64,
                modified: p.timestamp(),
            })
            .collect::<Vec<_>>()
    };
    let listed = lf.list(Bucket::Files).await.unwrap();
    assert_eq!(listed.len(), 5);
    assert_eq!(listed, held());
    let gone = listed[2].key.clone();
    lf.delete(Bucket::Files, &gone).await.unwrap();
    let listed = lf.list(Bucket::Files).await.unwrap();
    assert_eq!(listed.len(), 4);
    assert!(listed.iter().all(|o| o.key != gone));
    assert_eq!(listed, held());
}

async fn large_row(store: &Store, run: RunId, bytes: &[u8], state: &str, days: i64) {
    let sha = Sha256::digest(bytes).to_vec();
    shared(store, async |tx| {
        tx.execute("INSERT INTO goals.artifacts (run_id, name, sha256, bytes, large) VALUES ($1, 'film.mp4', $2, $3, true)", &[&run.0, &sha, &(bytes.len() as i64)]).await?;
        if state != "queued" {
            let sql = format!("UPDATE goals.runs SET state = $2, state_at = now() - interval '{days} days' WHERE run_id = $1");
            tx.execute(&sql, &[&run.0, &state]).await?;
        }
        Ok(())
    }).await;
}

fn staged_blob(home: &Path, run: RunId) -> PathBuf {
    let p = lina_core::artifacts::blob(home, run, &Sha256::digest(b"notes"));
    fs::create_dir_all(p.parent().unwrap()).unwrap();
    fs::write(&p, b"notes").unwrap();
    p
}

fn written_ago(top: &Path, path: &Path, days: i64) {
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(path, b"output").unwrap();
    let at = SystemTime::now() - Duration::from_secs((days * DAY).cast_unsigned());
    let mut place = Some(path);
    while let Some(here) = place.filter(|h| h.starts_with(top)) {
        fs::File::open(here).unwrap().set_modified(at).unwrap();
        place = here.parent();
    }
}

fn init_repo(forge: &Path, name: &str, pointer_bytes: Option<&[u8]>) {
    git(
        forge,
        &["init", "--quiet", "--bare", &format!("{name}.git")],
    );
    let Some(pointer) = pointer_bytes else { return };
    let work = forge.join(format!("{name}-work"));
    git(
        forge,
        &[
            "clone",
            "--quiet",
            &format!("{name}.git"),
            &work.display().to_string(),
        ],
    );
    let id = ["-c", "user.name=t", "-c", "user.email=t@example.com"];
    fs::write(work.join("film.mp4"), pointer).unwrap();
    git(&work, &["add", "film.mp4"]);
    git(
        &work,
        &[&id[..], &["commit", "--quiet", "-m", "film"]].concat(),
    );
    git(&work, &["rm", "--quiet", "film.mp4"]);
    git(
        &work,
        &[&id[..], &["commit", "--quiet", "-m", "gone"]].concat(),
    );
    git(&work, &["push", "--quiet", "origin", "HEAD"]);
}

fn pointer(bytes: &[u8]) -> Vec<u8> {
    format!(
        "lina-large-file 1\nsha256 {}\nsize {}\n",
        hex(&Sha256::digest(bytes)),
        bytes.len()
    )
    .into_bytes()
}

#[tokio::test]
async fn the_removal_pass_removes_what_nothing_has_named_for_7_days() {
    let (_db, store, _magpie) = env("removal_named").await;
    let scratch = Scratch::new("removal-named");
    let (home, forge_dir) = (scratch.0.join("home"), scratch.0.join("forge"));
    fs::create_dir_all(&forge_dir).unwrap();
    init_repo(&forge_dir, "inbox", Some(&pointer(b"committed")));
    let forge = lina_core::forge::Git::new(
        &format!("file://{}/{{repo}}.git", forge_dir.display()),
        &home,
    );
    let fake = Fake::start().await;

    let committed = fake.put_ago("files", b"committed", 30);
    let (_, _, live) = queued_task(&store, "film").await;
    let live_key = fake.put_ago("files", b"live", 30);
    large_row(&store, live, b"live", "queued", 0).await;
    let (_, _, lately) = queued_task(&store, "film").await;
    let lately_key = fake.put_ago("files", b"lately", 30);
    large_row(&store, lately, b"lately", "cancelled", 1).await;
    let (_, _, long_ago) = queued_task(&store, "film").await;
    fake.put_ago("files", b"long ago", 30);
    large_row(&store, long_ago, b"long ago", "cancelled", 8).await;
    fake.put_ago("files", b"never recorded", 8);
    let fresh = fake.put_ago("files", b"just uploaded", 0);
    let brain = fake.put_ago("files-brain", b"a page", 30);
    let (staged_live, staged_lately, staged_long_ago) = (
        staged_blob(&home, live),
        staged_blob(&home, lately),
        staged_blob(&home, long_ago),
    );
    let (old_output, new_output) = (
        home.join("tool-results/old.txt"),
        home.join("tool-results/new.txt"),
    );
    written_ago(&home, &old_output, 31);
    written_ago(&home, &new_output, 29);
    let (old_conv, new_conv) = (home.join("scratch/old"), home.join("scratch/new"));
    written_ago(&home, &old_conv.join("deep/a.txt"), 31);
    written_ago(&home, &new_conv.join("a.txt"), 31);
    written_ago(&home, &new_conv.join("b.txt"), 1);

    lina_core::removal::pass(
        &store,
        &home,
        Some(&forge),
        Some(&s3_client(&fake)),
        unix_now(),
    )
    .await;

    let mut kept = vec![committed, live_key, lately_key, fresh];
    kept.sort();
    assert_eq!(fake.keys("files"), kept);
    assert_eq!(fake.keys("files-brain"), vec![brain]);
    assert!(
        staged_live.exists()
            && staged_lately.exists()
            && !staged_long_ago.parent().unwrap().exists()
    );
    assert!(!old_output.exists() && new_output.exists());
    assert!(!old_conv.exists() && new_conv.exists());
}

async fn message_naming(db: &Database, uid: &str, bytes: &[u8]) {
    let (owner, connection) = tokio_postgres::connect(&db.owner_dsn(), tokio_postgres::NoTls)
        .await
        .unwrap();
    tokio::spawn(connection);
    let native = json!({"input": {"client": "web", "parts": [
        {"type": "text"},
        {"type": "file", "name": "film.mp4", "media_type": "video/mp4", "size": bytes.len(),
         "sha256": hex(&Sha256::digest(bytes))},
    ]}});
    let q = "INSERT INTO talk.messages (uid, source, agent_id, role, scope, content, content_sha256, ts, native) VALUES ($1, 'agent', 'alpha', 'user', 'agent', 'see the film', 'x', now(), $2::text::jsonb)";
    owner
        .execute(q, &[&uid, &native.to_string()])
        .await
        .unwrap();
}

fn forge_of(scratch: &Scratch) -> (PathBuf, lina_core::forge::Git) {
    let (home, forge_dir) = (scratch.0.join("home"), scratch.0.join("forge"));
    fs::create_dir_all(&forge_dir).unwrap();
    init_repo(&forge_dir, "inbox", None);
    init_repo(&forge_dir, "brain", None);
    let forge = lina_core::forge::Git::new(
        &format!("file://{}/{{repo}}.git", forge_dir.display()),
        &home,
    );
    (home, forge)
}

#[tokio::test]
async fn the_removal_pass_removes_nothing_from_the_files_bucket_when_it_cannot_read_the_messages() {
    let (db, store, _magpie) = env("removal_message_closed").await;
    let scratch = Scratch::new("removal-message-closed");
    let (home, forge) = forge_of(&scratch);
    let fake = Fake::start().await;
    let old = fake.put_ago("files", b"named by a message", 30);
    let brain = fake.put_ago("files-brain", b"a page nothing names", 30);
    message_naming(&db, "alpha:film", b"named by a message").await;
    let (owner, connection) = tokio_postgres::connect(&db.owner_dsn(), tokio_postgres::NoTls)
        .await
        .unwrap();
    tokio::spawn(connection);
    owner
        .batch_execute("DROP FUNCTION talk.stored_files()")
        .await
        .unwrap();

    lina_core::removal::pass(
        &store,
        &home,
        Some(&forge),
        Some(&s3_client(&fake)),
        unix_now(),
    )
    .await;

    assert_eq!(fake.keys("files"), vec![old]);
    assert!(
        !fake.keys("files-brain").contains(&brain),
        "the brain bucket does not depend on the messages"
    );
}

#[tokio::test]
async fn the_removal_pass_removes_nothing_on_a_day_a_repository_cannot_be_read() {
    let (_db, store, _magpie) = env("removal_closed").await;
    let scratch = Scratch::new("removal-closed");
    let (home, forge_dir) = (scratch.0.join("home"), scratch.0.join("forge"));
    fs::create_dir_all(&forge_dir).unwrap();
    init_repo(&forge_dir, "inbox", None);
    let forge = lina_core::forge::Git::new(
        &format!("file://{}/{{repo}}.git", forge_dir.display()),
        &home,
    );
    let fake = Fake::start().await;
    let (goal, _, run) = queued_task(&store, "film").await;
    large_row(&store, run, b"long ago", "cancelled", 8).await;
    shared(&store, async |tx| {
        tx.execute(
            "UPDATE goals.goals SET area = 'film' WHERE goal_id = $1",
            &[&goal.0],
        )
        .await?;
        Ok(())
    })
    .await;
    let old = fake.put_ago("files", b"long ago", 30);
    let path = staged_blob(&home, run);
    let lf = s3_client(&fake);

    lina_core::removal::pass(&store, &home, Some(&forge), Some(&lf), unix_now()).await;
    assert_eq!(fake.keys("files"), vec![old]);
    assert!(path.exists());

    init_repo(&forge_dir, "film", None);
    lina_core::removal::pass(&store, &home, Some(&forge), Some(&lf), unix_now()).await;
    assert!(fake.keys("files").is_empty());
    assert!(!path.exists());
}

#[tokio::test]
async fn the_forge_reads_a_history_of_many_pointers() {
    const MANY: usize = 20_000;
    let scratch = Scratch::new("removal-many");
    let forge_dir = scratch.0.join("forge");
    fs::create_dir_all(&forge_dir).unwrap();
    init_repo(&forge_dir, "inbox", None);
    let mut stream = Vec::new();
    for at in 1..=MANY {
        let bytes = pointer(at.to_string().as_bytes());
        stream.extend(format!("blob\nmark :{at}\ndata {}\n", bytes.len()).into_bytes());
        stream.extend(bytes);
        stream.push(b'\n');
    }
    stream.extend(b"commit refs/heads/main\ncommitter t <t@example.com> 0 +0000\ndata 5\nfiles\n");
    for at in 1..=MANY {
        stream.extend(format!("M 100644 :{at} {at}.mp4\n").into_bytes());
    }
    let mut import = std::process::Command::new("git")
        .args(["fast-import", "--quiet"])
        .current_dir(forge_dir.join("inbox.git"))
        .stdin(std::process::Stdio::piped())
        .spawn()
        .unwrap();
    std::io::Write::write_all(&mut import.stdin.take().unwrap(), &stream).unwrap();
    assert!(import.wait().unwrap().success());
    let forge = lina_core::forge::Git::new(
        &format!("file://{}/{{repo}}.git", forge_dir.display()),
        &scratch.0.join("home"),
    );
    let read = tokio::time::timeout(Duration::from_secs(60), forge.pointers("inbox")).await;
    assert_eq!(read.expect("the read finished").unwrap().len(), MANY);
}

#[cfg(feature = "real-large-files")]
#[tokio::test]
async fn a_real_stores_cors_answer_lets_the_app_upload_and_download() {
    let var = |name: &str| std::env::var(name).unwrap_or_else(|_| panic!("{name} must be set"));
    let address = |text: String| Address::parse(&text).expect("<url>/<bucket>");
    let large_files = LargeFiles::new(
        address(var("LINA_TEST_LARGE_FILES")),
        std::env::var("LINA_TEST_LARGE_FILES_APP").ok().map(address),
        "us-east-1",
        var("LINA_LARGE_FILES_KEY_ID"),
        var("LINA_LARGE_FILES_SECRET"),
    );
    let origin = var("LINA_TEST_APP_ORIGIN");
    let bytes = b"a CORS probe of lina-core's tests";
    let sha256 = lina_core::large_files::Sha256(Sha256::digest(bytes).into());
    let upload = large_files.upload(For::App, Bucket::Files, &sha256, "text/plain");
    let client = reqwest::Client::new();
    let allowed = |resp: &reqwest::Response| {
        assert!(resp.status().is_success(), "{}", resp.status());
        let allow = resp
            .headers()
            .get("access-control-allow-origin")
            .and_then(|v| v.to_str().ok());
        assert!(
            allow == Some(origin.as_str()) || allow == Some("*"),
            "Access-Control-Allow-Origin: {allow:?}"
        );
    };
    let preflight = client
        .request(Method::OPTIONS, upload.url.clone())
        .header("origin", &origin)
        .header("access-control-request-method", "PUT")
        .header(
            "access-control-request-headers",
            "content-type,x-amz-checksum-sha256",
        )
        .send()
        .await
        .unwrap();
    allowed(&preflight);
    let covers = |name: &str, wanted: &str| {
        let items: Vec<_> = preflight
            .headers()
            .get_all(name)
            .iter()
            .flat_map(|v| v.to_str().unwrap().split(','))
            .map(|s| s.trim().to_ascii_lowercase())
            .collect();
        assert!(
            items.iter().any(|i| i == wanted || i == "*"),
            "{name}: {items:?} does not cover {wanted}"
        );
    };
    covers("access-control-allow-methods", "put");
    covers("access-control-allow-headers", "content-type");
    covers("access-control-allow-headers", "x-amz-checksum-sha256");

    let mut put = client
        .put(upload.url)
        .header("origin", &origin)
        .body(bytes.to_vec());
    for (h, v) in upload.headers {
        put = put.header(h, v);
    }
    allowed(&put.send().await.unwrap());
    let download = large_files.download(For::App, Bucket::Files, &sha256);
    allowed(
        &client
            .get(download.url)
            .header("origin", &origin)
            .send()
            .await
            .unwrap(),
    );
}
