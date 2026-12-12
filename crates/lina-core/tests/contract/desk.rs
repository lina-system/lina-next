//! The forge the contract's core holds the Desk in: a throwaway bare `inbox` with two versions of one file, so the
//! Desk's rows can name real commits. And a large-file store that holds nothing, so a large file's save is answered
//! with an upload.

use std::fs;
use std::path::Path;
use std::process::Command;

pub(super) const PLAN: &str = "notes/plan.md";

pub(super) struct Forge {
    pub(super) url: String,
    pub(super) first: String,
    pub(super) second: String,
}

fn git(dir: &Path, args: &[&str]) -> String {
    let output = Command::new("git")
        .current_dir(dir)
        .args(args)
        .envs([
            ("GIT_AUTHOR_NAME", "Someone"),
            ("GIT_AUTHOR_EMAIL", "someone@example.com"),
            ("GIT_COMMITTER_NAME", "Someone"),
            ("GIT_COMMITTER_EMAIL", "someone@example.com"),
        ])
        .output()
        .unwrap();
    assert!(output.status.success(), "git {args:?}: {output:?}");
    String::from_utf8(output.stdout).unwrap().trim().to_owned()
}

/// A bare `inbox` under `folder` that serves partial clones, its default branch holding two versions of [`PLAN`].
pub(super) fn forge(folder: &Path) -> Forge {
    let forge = folder.join("forge");
    let _ = fs::remove_dir_all(&forge);
    fs::create_dir_all(&forge).unwrap();
    git(&forge, &["init", "--quiet", "--bare", "inbox.git"]);
    let bare = forge.join("inbox.git");
    git(&bare, &["config", "uploadpack.allowFilter", "true"]);
    let branch = git(&bare, &["symbolic-ref", "--short", "HEAD"]);
    let scratch = forge.join("seed");
    git(&forge, &["clone", "--quiet", "inbox.git", "seed"]);
    fs::create_dir_all(scratch.join("notes")).unwrap();
    let [first, second] = ["Take the train.\n", "Take the night train.\n"].map(|text| {
        fs::write(scratch.join(PLAN), text).unwrap();
        git(&scratch, &["add", "--all"]);
        git(&scratch, &["commit", "--quiet", "--message", "Plan"]);
        git(&scratch, &["rev-parse", "HEAD"])
    });
    git(
        &scratch,
        &[
            "push",
            "--quiet",
            "origin",
            &format!("HEAD:refs/heads/{branch}"),
        ],
    );
    fs::remove_dir_all(&scratch).unwrap();
    Forge {
        url: format!("file://{}/{{repo}}.git", forge.display()),
        first,
        second,
    }
}

/// The `--large-files` address of a store that answers 404 to everything: it holds no object.
pub(super) async fn empty_store() -> String {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = format!("http://{}/files", listener.local_addr().unwrap());
    let router = axum::Router::new().fallback(|| async { axum::http::StatusCode::NOT_FOUND });
    tokio::spawn(async move { axum::serve(listener, router).await });
    address
}

/// A view to seed the Desk with (lina#26): a queue that starts empty.
pub(super) fn queue() -> serde_json::Value {
    serde_json::json!({
        "title": "Review queue",
        "sources": {"items": {"kind": "records", "fields": {
            "title": {"type": "text"},
            "state": {"type": "choice", "options": [{"value": "waiting", "label": "Waiting"}, {"value": "reviewed", "label": "Reviewed"}]}}}},
        "layout": [
            {"id": "new_item", "kind": "input", "source": "items", "fields": [{"key": "title", "label": "What to review"}]},
            {"id": "queue", "label": "Queue", "kind": "collection", "source": "items", "fields": [{"key": "title", "label": "Item"}, {"key": "state", "label": "State"}]},
            {"id": "by_state", "kind": "status", "of": "queue", "source": "items", "key": "state", "filter": true}],
        "actions": {"items": ["add", "set", "remove"]}
    })
}
