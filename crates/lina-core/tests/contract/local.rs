//! The app's reads of what lives outside the goals view (lina#1102): the status checks, the devices, an agent's picture
//! and the push key. The core runs with a `LINA_HOME` of its own, a folder of the test.

use std::fs;
use std::os::unix::fs::symlink;
use std::path::{Path, PathBuf};
use std::process::{self, Command};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use base64::{Engine as _, engine::general_purpose::URL_SAFE_NO_PAD};
use lina_core::goals;
use lina_core::nodes;
use lina_core::store::AgentId;
use serde_json::{Value, json};
use tokio::time::timeout;

use super::server::Core;
use super::{
    Magpie, WAIT, again_is_304, arr, assert_err, check, claim_run, eq, etag_of, facts_with, get,
    get_ok, goal as open_goal, join_machine, mapv, plan, queue_run, req_get, seq, setup_store, sh,
    support, table, task,
};

const PNG: &[u8] = b"\x89PNG\r\n\x1a\n and the rest of a picture";

fn home(name: &str) -> PathBuf {
    let h = Path::new(env!("CARGO_TARGET_TMPDIR")).join(format!("local-{name}-{}", process::id()));
    seq! { let _ = fs::remove_dir_all(&h); fs::create_dir_all(&h).unwrap(); }
    h
}
fn start_local(db: &support::Database, home: &Path, vars: &[(&str, &str)]) -> (Magpie, Core) {
    let magpie = Magpie::start(vec![]);
    let mut env = vec![("LINA_HOME", home.to_str().unwrap())];
    env.extend_from_slice(vars);
    let core = Core::start_with(db, &magpie, &env);
    (magpie, core)
}
fn open_local(
    db_name: &str,
    home_name: &str,
    vars: &[(&str, &str)],
) -> (support::Database, PathBuf, Magpie, Core) {
    let (db, h) = (support::database(db_name), home(home_name));
    let (m, c) = start_local(&db, &h, vars);
    (db, h, m, c)
}
fn put_png(dir: PathBuf, file: &str) {
    seq! { fs::create_dir_all(&dir).unwrap(); fs::write(dir.join(file), PNG).unwrap(); }
}

#[tokio::test]
async fn a_status_folder_reads_one_row_for_each_entry_with_its_reason_and_never_hangs() {
    let (_db, home, _m, core) = open_local("contract_status", "status", &[]);
    let folder = home.join("status");
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_secs_f64();
    let mk = |at: f64, s: u32| {
        json!({"name": "backup", "ok": false, "line": "last run failed", "at": at, "stale_after": s}).to_string()
    };
    let large = format!("{{\"pad\": \"{}\"}}", "x".repeat(70 * 1024));
    seq! {
        fs::create_dir_all(folder.join("x.json")).unwrap();
        table! { |(name, body)| { fs::write(folder.join(name), body).unwrap(); }; ("good.json", mk(now - 10.0, 3600)); ("stale.json", mk(now - 7200.0, 60)); ("malformed.json", "{not json".into()); ("large.json", large); ("note.txt", "not a status file".into()); }
        assert!(Command::new("mkfifo").arg(folder.join("fifo.json")).status().unwrap().success());
    }
    let read = timeout(WAIT, get(&core, "GET /status/checks", "/status/checks"))
        .await
        .expect("the read hung");
    let body = read.json();
    let rows = arr(&body["checks"]);
    let by_file = |f: &str| {
        rows.iter()
            .find(|r| r["file"] == f)
            .unwrap_or_else(|| panic!("no row for {f}: {rows:?}"))
    };
    let times = mapv(rows, |r| r["at"].as_f64().unwrap());
    seq! {
        eq! { read.status => 200; rows.len() => 6; by_file("stale.json")["state"] => "stale"; }
        check!(by_file("good.json"); "state" => "failing", "name" => "backup");
        table! { |(file, reason)| { check!(by_file(file); "state" => "error", "line" => format!("{file}: {reason}"), "staleAfter" => Value::Null); }; ("malformed.json", "not JSON"); ("large.json", "too large"); ("fifo.json", "not a regular file"); ("x.json", "not a regular file"); }
        assert!(times.windows(2).all(|p| p[0] >= p[1]), "{times:?}");
        again_is_304(&core, "GET /status/checks", "/status/checks", etag_of(&read)).await;
    }
}

#[tokio::test]
async fn a_home_without_a_status_folder_has_no_checks() {
    let (_db, _h, _m, core) = open_local("contract_status_none", "status_none", &[]);
    eq! { get_ok(&core, "GET /status/checks", "/status/checks").await["checks"] => json!([]); }
}

#[tokio::test]
async fn the_status_read_and_version_flag_report_one_version() {
    let (_db, _h, _m, core) = open_local("contract_status_version", "status_version", &[]);
    let read = get_ok(&core, "GET /status/checks", "/status/checks").await;
    let flag = Command::new(env!("CARGO_BIN_EXE_lina-core"))
        .arg("--version")
        .output()
        .unwrap();
    let out = String::from_utf8(flag.stdout).unwrap();
    let version = out.trim().strip_prefix("lina-core ").unwrap();
    seq! { assert!(flag.status.success()); eq! { version.starts_with("0.0.1-alpha.") => true; read["core_version"] => version; } }
}

#[tokio::test]
async fn the_devices_are_the_machines_of_the_record_not_removed_with_their_cap_and_tools() {
    let (db, store) = setup_store("contract_devices").await;
    let (alpha, lease) = (AgentId::new("alpha"), Duration::from_secs(60));
    let (box_m, gone) = sh! { store, |tx|
        let kept = nodes::machine_invite(tx, "box", &alpha, "code-1", lease).await?.unwrap();
        let gone = nodes::machine_invite(tx, "gone", &alpha, "code-2", lease).await?.unwrap();
        seq! { nodes::machine_invite(tx, "quiet", &alpha, "code-3", lease).await?; nodes::machine_join(tx, "code-1", "token-1").await?; }
        Ok((kept, gone))
    };
    let (goal, _) = open_goal(&store, "alpha", "Ship it").await;
    let first = plan(&store, goal, &[task("Write it", None)]).await[0];
    seq! {
        sh! { store, |tx| nodes::machine_remove(tx, gone).await?; let ts = ["codex".to_owned(), "claude".to_owned()]; nodes::machine_seen(tx, box_m, &ts, &facts_with(nodes::Os::Linux, &[], 2, 1, false, false)).await };
        queue_run(&store, first, None).await; claim_run(&store, box_m, &["codex"], &[], lease).await.expect("the machine takes the run");
    }
    let (_m, core) = start_local(&db, &home("devices"), &[]);
    let read = get(&core, "GET /nodes", "/nodes").await;
    let body = read.json();
    let listed = arr(&body["nodes"]);
    let by_name = |n: &str| listed.iter().find(|r| r["name"] == n).unwrap();
    let (machine, quiet) = (by_name("box"), by_name("quiet"));
    let tools = json!([{"name": "claude", "state": "passing", "failure": null, "signIn": null, "signingIn": false}, {"name": "codex", "state": "passing", "failure": null, "signIn": null, "signingIn": false}]);
    seq! {
        assert_eq!(read.status, 200); assert_eq!(listed.len(), 2, "{body}");
        check!(machine; "keeper" => "alpha", "joined" => true, "cap" => 2, "running" => 1, "os" => "linux", "arch" => "x86_64", "cpus" => 32, "memory" => 128_000, "steady" => false, "fastLink" => false);
        check!(quiet; "joined" => false, "cap" => 0);
        for f in ["os", "arch", "cpus", "memory", "steady", "fastLink"] { assert_eq!(quiet[f], Value::Null, "{f}"); }
        eq! { machine["tools"] => tools; machine["seenAt"].is_u64() => true; }
        again_is_304(&core, "GET /nodes", "/nodes", etag_of(&read)).await;
    }
}

#[tokio::test]
async fn an_agent_s_stored_picture_is_served_as_stored_and_anything_else_is_unknown_avatar() {
    let (db, _store) = setup_store("contract_avatar").await;
    let home = home("avatar");
    let assets = |a: &str| home.join("agents").join(a).join("assets");
    seq! {
        put_png(assets("alpha"), "avatar.png"); put_png(assets("beta"), "ignore"); put_png(home.clone(), "elsewhere.png"); put_png(home.join("assets"), "avatar.png");
        fs::remove_file(assets("beta").join("ignore")).unwrap(); symlink(home.join("elsewhere.png"), assets("beta").join("avatar.png")).unwrap();
        db.lina_core(&["agent", "set", "default", "--model", "test-model"]);
    }
    let (_m, core) = start_local(&db, &home, &[]);
    let read = req_get(&core, "/agents/alpha/avatar").send().await.unwrap();
    let etag = read.headers()["etag"].to_str().unwrap().to_owned();
    let def = req_get(&core, "/agents/default/avatar")
        .send()
        .await
        .unwrap();
    seq! {
        eq! { read.status() => 200; read.headers()["content-type"] => "image/png"; read.headers()["cache-control"] => "private, max-age=3600"; read.bytes().await.unwrap() => PNG; }
        again_is_304(&core, "GET /agents/{agent}/avatar", "/agents/alpha/avatar", &etag).await;
        eq! { def.status() => 200; def.bytes().await.unwrap() => PNG; }
        table! { |a| { assert_err(&get(&core, "GET /agents/{agent}/avatar", &format!("/agents/{a}/avatar")).await, 404, "unknown_avatar"); }; "beta"; "nobody"; "..%2fbeta"; "alpha%2f..%2fbeta"; }
    }
}

#[tokio::test]
async fn the_push_key_view_holds_the_public_key_of_the_key_in_the_environment_and_is_off_without_one()
 {
    let mut pk = [0u8; 32];
    pk[31] = 1;
    let private = URL_SAFE_NO_PAD.encode(pk);
    let h = "046b17d1f2e12c4247f8bce6e563a440f277037d812deb33a0f4a13945d898c2964fe342e2fe1a7f9b8ee7eb4a7c0f9e162bce33576b315ececbb6406837bf51f5";
    let hex_b = |i| u8::from_str_radix(&h[i..i + 2], 16).unwrap();
    let pt: Vec<u8> = (0..h.len()).step_by(2).map(hex_b).collect();
    let public = URL_SAFE_NO_PAD.encode(pt);
    let vars = &[("LINA_PUSH_VAPID_PRIVATE_KEY", private.as_str())];
    let (_db, _h, _m, on) = open_local("contract_push", "push", vars);
    let read = get(&on, "GET /push/key", "/push/key").await;
    seq! {
        assert_eq!(public.len(), 87);
        eq! { read.json() => json!({"version": 1, "enabled": true, "publicKey": public}); !read.text().contains(&private) => true; }
        again_is_304(&on, "GET /push/key", "/push/key", etag_of(&read)).await;
        for (n, key) in ["", "not a key", "AQ"].into_iter().enumerate() {
            let db_n = format!("contract_push_off_{n}");
            let (_db, _h, _m, off) = open_local(&db_n, "push", &[("LINA_PUSH_VAPID_PRIVATE_KEY", key)]);
            assert_eq!(get_ok(&off, "GET /push/key", "/push/key").await, json!({"version": 1, "enabled": false, "publicKey": null}), "{key:?}");
        }
    }
}

#[tokio::test]
async fn the_devices_read_shows_each_gpu_busy_while_a_batch_run_holds_it() {
    let (db, store) = setup_store("contract_devices_gpus").await;
    let gpus = &[(0, 24_000), (1, 8_000)];
    let facts = facts_with(nodes::Os::Linux, gpus, 2, 1, true, true);
    let m = join_machine(&store, "box", "code-1", "token-1", &["codex"], facts).await;
    let (goal, _) = open_goal(&store, "alpha", "Transcribe it").await;
    let needs = goals::TaskNeeds::own(goals::Needs {
        gpu_memory: Some(16_000),
        ..Default::default()
    });
    let t = goals::NewTask {
        needs,
        ..task("Transcribe", None)
    };
    let first = plan(&store, goal, &[t]).await[0];
    seq! {
        queue_run(&store, first, None).await;
        let cl = claim_run(&store, m, &["codex"], &[0, 1], Duration::from_secs(60)).await.unwrap();
        assert_eq!(cl.gpu, Some(0));
    }
    let (_m, core) = start_local(&db, &home("devices-gpus"), &[]);
    let exp = json!([{"index": 0, "memory": 24_000, "busy": true}, {"index": 1, "memory": 8_000, "busy": false}]);
    eq! { get_ok(&core, "GET /nodes", "/nodes").await["nodes"][0]["gpus"] => exp; }
}
