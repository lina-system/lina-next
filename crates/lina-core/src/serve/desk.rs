//! The Desk (lina#1422), run artifact reads and forge background syncs (artifacts + brain).
//! This file is the Desk's boundary: repository, path and commits are checked here once before reaching git.

use std::collections::HashMap;
use std::ffi::OsStr;
use std::fmt::Display;
use std::sync::Arc;

use axum::body::Bytes;
use axum::extract::{Path, State};
use axum::http::{HeaderMap, HeaderValue, StatusCode, Uri, header};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use serde::Deserialize;
use serde_json::{Value, json};
use uuid::Uuid;

use super::gate::Device;
use super::large_files::{
    Ask, FileBody, check_or_upload, large_answer, large_artifact, pointer_as_file, store_for,
};
use super::node::TICK;
use super::{App, AppState, JsonRes, Refusal, Res, query};
use crate::artifacts::{self, Unread};
use crate::forge::sync::OutsideSync;
use crate::forge::{self, Author, Forge as _, ForgeError, Git, Listed, ListedKind};
use crate::goals::{self, GoalFolder, RunId};
use crate::large_files::{Bucket, For, Pointer};
use crate::memory::pages;
use crate::store;

const MAX_HITS: usize = 200;

const MEDIA_TYPES: &[(&str, &str)] = &[
    ("csv", "text/csv; charset=utf-8"),
    (
        "docx",
        "application/vnd.openxmlformats-officedocument.wordprocessingml.document",
    ),
    ("flac", "audio/flac"),
    ("gif", "image/gif"),
    ("jpeg", "image/jpeg"),
    ("jpg", "image/jpeg"),
    ("json", "application/json"),
    ("m4a", "audio/mp4"),
    ("md", "text/markdown; charset=utf-8"),
    ("mov", "video/quicktime"),
    ("mp3", "audio/mpeg"),
    ("mp4", "video/mp4"),
    ("ogg", "audio/ogg"),
    ("pdf", "application/pdf"),
    ("png", "image/png"),
    (
        "pptx",
        "application/vnd.openxmlformats-officedocument.presentationml.presentation",
    ),
    ("svg", "image/svg+xml"),
    ("txt", "text/plain; charset=utf-8"),
    ("wav", "audio/wav"),
    ("webm", "video/webm"),
    ("webp", "image/webp"),
    (
        "xlsx",
        "application/vnd.openxmlformats-officedocument.spreadsheetml.sheet",
    ),
];

pub(super) fn routes() -> Router<Arc<App>> {
    Router::new()
        .route("/desk/accept", post(accept))
        .route("/desk/diff", get(diff))
        .route("/desk/file", get(file).put(save))
        .route("/desk/history", get(history))
        .route("/desk/large-file", post(save_large))
        .route("/desk/lookup", get(lookup))
        .route("/desk/restore", post(restore))
        .route("/desk/search", get(search))
        .route("/desk/tree", get(tree))
        .route("/runs/{run}/artifacts/{*name}", get(artifact))
}

fn unknown_repo() -> Refusal {
    Refusal::not_found("unknown_repo", "the Desk has no repository of this name")
}

fn unknown_artifact() -> Refusal {
    Refusal::not_found("unknown_artifact", "the run uploaded no file of this name")
}

/// The detail goes to stderr, never into the answer.
fn forge_error(context: &str, message: &str, error: &dyn Display) -> Refusal {
    eprintln!("lina-core: {context}: {error}");
    Refusal::new(StatusCode::BAD_GATEWAY, "forge_error", message)
}

pub(super) fn refused(error: ForgeError) -> Refusal {
    match error {
        ForgeError::Missing => {
            Refusal::not_found("unknown_file", "the repository has no such file or version")
        }
        error @ ForgeError::NoRepository(_) => Refusal::new(
            StatusCode::BAD_GATEWAY,
            "missing_repository",
            error.to_string(),
        ),
        error => forge_error(
            "the Desk's forge",
            "the forge that holds the Desk cannot be reached",
            &error,
        ),
    }
}

pub(super) fn forge(app: &App) -> Result<&Git, Refusal> {
    app.services.forge.as_deref().ok_or_else(|| {
        forge_error(
            "the Desk's forge",
            "the forge that holds the Desk cannot be reached",
            &"the core runs with no --forge",
        )
    })
}

fn file_path(value: Option<String>) -> Result<String, Refusal> {
    value.filter(|path| artifacts::valid(path)).ok_or_else(|| {
        Refusal::bad_request(
            "invalid_path",
            "path must be a file's path inside the repository",
        )
    })
}

/// Lowercase hex digits only, so a commit never reaches git as an option or revision expression.
fn hex_commit(value: Option<String>) -> Result<String, Refusal> {
    value
        .filter(|c| {
            matches!(c.len(), 40 | 64) && c.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
        })
        .ok_or_else(|| Refusal::bad_request("invalid_commit", "a commit is 40 or 64 hex digits"))
}

pub(super) async fn areas(app: &App) -> Result<Vec<String>, Refusal> {
    app.shared(async |tx| goals::area_repos(tx).await).await
}

pub(super) async fn desk_repo(app: &App, repo: Option<String>) -> Result<String, Refusal> {
    let repo = repo.ok_or_else(unknown_repo)?;
    if repo == forge::INBOX || (goals::valid_area(&repo) && areas(app).await?.contains(&repo)) {
        return Ok(repo);
    }
    if repo == forge::BRAIN && brain_present(app).await? {
        return Ok(repo);
    }
    Err(unknown_repo())
}

async fn forge_target<'a>(app: &'a App, uri: &Uri) -> Result<(&'a Git, String, String), Refusal> {
    let path = file_path(query(uri, "path"))?;
    let forge = forge(app)?;
    let repo = desk_repo(app, query(uri, "repo")).await?;
    Ok((forge, repo, path))
}

async fn brain_present(app: &App) -> Result<bool, Refusal> {
    match forge(app)?.head(forge::BRAIN).await {
        Ok(_) => Ok(true),
        Err(error) if forge::repository_absent(&error) => Ok(false),
        Err(error) => Err(refused(error)),
    }
}

/// The brain's objects live in a bucket of their own, so no file of an area keeps a forgotten one alive.
fn bucket(repo: &str) -> Bucket {
    if repo == forge::BRAIN {
        Bucket::Brain
    } else {
        Bucket::Files
    }
}

pub(super) fn media_type(path: &str) -> &'static str {
    let ext = std::path::Path::new(path)
        .extension()
        .and_then(OsStr::to_str)
        .unwrap_or_default();
    MEDIA_TYPES
        .iter()
        .find(|(known, _)| known.eq_ignore_ascii_case(ext))
        .map_or("application/octet-stream", |(_, media)| media)
}

fn author(author: &Author) -> Value {
    let kind = if author.is_core() { "agent" } else { "person" };
    json!({"kind": kind, "name": author.name})
}

fn listed(repo: &str, mut entries: Vec<Listed>, goals: &HashMap<Uuid, GoalFolder>) -> Value {
    for folder in goals.values() {
        let id = folder.goal.to_string();
        if forge::repo(folder.area.as_deref()) != repo || entries.iter().any(|e| e.path == id) {
            continue;
        }
        // git lists a folder's own path with a `/` after it when it orders the root's names.
        let key = format!("{id}/");
        let at = entries
            .iter()
            .position(|entry| {
                let root = match entry.path.split_once('/') {
                    Some((root, _)) => format!("{root}/"),
                    None if matches!(entry.kind, ListedKind::Folder) => format!("{}/", entry.path),
                    None => entry.path.clone(),
                };
                root > key
            })
            .unwrap_or(entries.len());
        entries.insert(
            at,
            Listed {
                path: id,
                changed_at: folder.started_at,
                kind: ListedKind::Folder,
            },
        );
    }
    let entries: Vec<Value> = entries
        .iter()
        .map(|entry| {
            let mut value = json!({"path": entry.path, "changed_at": entry.changed_at});
            match &entry.kind {
                ListedKind::Folder => {
                    value["kind"] = json!("folder");
                    if let Some(goal) = Uuid::parse_str(&entry.path)
                        .ok()
                        .and_then(|id| goals.get(&id))
                    {
                        value["goal"] = json!({
                            "id": goal.goal, "title": goal.title, "started_at": goal.started_at,
                            "state": if goal.done { "done" } else { "open" },
                        });
                    }
                }
                ListedKind::File { size, changed_by } => {
                    value["kind"] = json!("file");
                    value["size"] = json!(size);
                    value["changed_by"] = author(changed_by);
                }
            }
            value
        })
        .collect();
    json!({"repo": repo, "entries": entries})
}

async fn tree(State(app): AppState) -> JsonRes {
    let forge = forge(&app)?;
    let goals: HashMap<Uuid, GoalFolder> = app
        .shared(async |tx| goals::goal_folders(tx).await)
        .await?
        .into_iter()
        .map(|f| (f.goal, f))
        .collect();
    let mut areas_listed = Vec::new();
    for area in areas(&app).await? {
        let repo = forge::repo(Some(&area));
        let entries = match forge.listing(repo).await {
            Ok(entries) => entries,
            // An uncreated area repo still shows the folders of goals currently in that area.
            Err(error)
                if forge::repository_absent(&error)
                    && goals.values().any(|g| g.area.as_deref() == Some(&area)) =>
            {
                Vec::new()
            }
            Err(error) if forge::repository_absent(&error) => continue,
            Err(error) => return Err(refused(error)),
        };
        areas_listed.push(json!({"area": area, "repos": [listed(repo, entries, &goals)]}));
    }
    let inbox = forge.listing(forge::INBOX).await.map_err(refused)?;
    let mut body = json!({"areas": areas_listed, "inbox": listed(forge::INBOX, inbox, &goals)});
    if brain_present(&app).await? {
        let entries = forge.listing(forge::BRAIN).await.map_err(refused)?;
        body["brain"] = listed(forge::BRAIN, entries, &goals);
    }
    Ok(Json(body))
}

/// A file version as an ETag: its git blob id, quoted.
fn etag(version: &str) -> HeaderValue {
    HeaderValue::from_str(&format!("\"{version}\"")).expect("a blob id is hex")
}

/// The version a writer read: `If-Match: "<version>"` to replace a file, `If-None-Match: *` to make one. A write
/// names one or the other, so it never replaces a file its writer did not read (ARCHITECTURE.md, concurrency).
fn precondition(headers: &HeaderMap) -> Result<Option<String>, Refusal> {
    if let Some(held) = headers.get(header::IF_MATCH) {
        let held = held.to_str().unwrap_or_default().trim();
        let version = held
            .strip_prefix('"')
            .and_then(|h| h.strip_suffix('"'))
            .filter(|v| {
                matches!(v.len(), 40 | 64)
                    && v.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
            });
        return version.map(|v| Some(v.to_owned())).ok_or_else(|| {
            Refusal::bad_request(
                "invalid_precondition",
                "If-Match must be one ETag the file was read with",
            )
        });
    }
    match headers
        .get(header::IF_NONE_MATCH)
        .map(HeaderValue::as_bytes)
    {
        Some(b"*") => Ok(None),
        _ => Err(Refusal::new(
            StatusCode::PRECONDITION_REQUIRED,
            "precondition_required",
            "send the file's ETag as If-Match, or If-None-Match: * to make a new file",
        )),
    }
}

async fn write_version(
    forge: &Git,
    (repo, path): (&str, String),
    bytes: Vec<u8>,
    was: Option<String>,
    device: &Device,
    message: &str,
) -> Res {
    match forge
        .replace(
            repo,
            &path,
            bytes,
            was.as_deref(),
            &device.author(),
            message,
        )
        .await
    {
        Ok((commit, version)) => Ok((
            [(header::ETAG, etag(&version))],
            Json(json!({"commit": commit})),
        )
            .into_response()),
        Err(ForgeError::Stale(now)) => {
            let refusal = Refusal::new(
                StatusCode::PRECONDITION_FAILED,
                "stale",
                "the file changed since it was read; read it again and keep your text",
            );
            let mut answer = refusal.into_response();
            if let Some(now) = now {
                answer.headers_mut().insert(header::ETAG, etag(&now));
            }
            Ok(answer)
        }
        Err(error) => Err(refused(error)),
    }
}

async fn file(State(app): AppState, uri: Uri) -> Res {
    let commit = query(&uri, "commit")
        .map(|c| hex_commit(Some(c)))
        .transpose()?;
    let (forge, repo, path) = forge_target(&app, &uri).await?;
    let (bytes, version) = forge
        .read_version(&repo, commit.as_deref(), &path)
        .await
        .map_err(refused)?;
    let mut answer: Response = match Pointer::parse(&bytes) {
        Some(pointer) => large_answer(&app, bucket(&repo), &path, &pointer.sha256, pointer.size)?,
        None => ([(header::CONTENT_TYPE, media_type(&path))], bytes).into_response(),
    };
    answer.headers_mut().insert(header::ETAG, etag(&version));
    Ok(answer)
}

async fn save(
    State(app): AppState,
    device: Device,
    uri: Uri,
    headers: HeaderMap,
    FileBody(body): FileBody,
) -> Res {
    let path = file_path(query(&uri, "path"))?;
    let was = precondition(&headers)?;
    if Pointer::parse(&body).is_some() {
        return Err(pointer_as_file());
    }
    let forge = forge(&app)?;
    let repo = desk_repo(&app, query(&uri, "repo")).await?;
    let message = format!("Save {path}");
    write_version(forge, (&repo, path), body.to_vec(), was, &device, &message).await
}

async fn save_large(
    State(app): AppState,
    device: Device,
    uri: Uri,
    headers: HeaderMap,
    Json(ask): Json<Ask>,
) -> Res {
    let path = file_path(query(&uri, "path"))?;
    let was = precondition(&headers)?;
    let large_files = store_for(&app, ask.size)?;
    let forge = forge(&app)?;
    let repo = desk_repo(&app, query(&uri, "repo")).await?;
    let bucket = bucket(&repo);
    let _pin = large_files.using(ask.sha256).await;
    if let Some(answer) = check_or_upload(large_files, bucket, &ask, For::App, &path).await? {
        return Ok(answer);
    }
    let pointer = Pointer {
        sha256: ask.sha256,
        size: ask.size,
    };
    let message = format!("Save {path}");
    write_version(
        forge,
        (&repo, path),
        pointer.bytes(),
        was,
        &device,
        &message,
    )
    .await
}

async fn history(State(app): AppState, uri: Uri) -> JsonRes {
    let (forge, repo, path) = forge_target(&app, &uri).await?;
    let versions: Vec<Value> = forge
        .history(&repo, &path)
        .await
        .map_err(refused)?
        .into_iter()
        .map(|v| json!({"commit": v.commit, "at": v.at, "author": author(&v.author), "message": v.message}))
        .collect();
    Ok(Json(json!({"versions": versions})))
}

async fn diff(State(app): AppState, uri: Uri) -> JsonRes {
    let (from, to) = (
        hex_commit(query(&uri, "from"))?,
        hex_commit(query(&uri, "to"))?,
    );
    let (forge, repo, path) = forge_target(&app, &uri).await?;
    let diff = forge
        .diff(&repo, &path, &from, &to)
        .await
        .map_err(refused)?;
    Ok(Json(json!({"diff": diff})))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Restore {
    repo: String,
    path: String,
    commit: String,
}

async fn restore(State(app): AppState, device: Device, headers: HeaderMap, body: Bytes) -> Res {
    let Json(restore) = Json::<Restore>::from_bytes(&body).map_err(|_| {
        Refusal::bad_request("invalid_body", "the body must be {repo, path, commit}")
    })?;
    let path = file_path(Some(restore.path))?;
    let commit = hex_commit(Some(restore.commit))?;
    let was = precondition(&headers)?;
    let forge = forge(&app)?;
    let repo = desk_repo(&app, Some(restore.repo)).await?;
    let bytes = forge
        .read(&repo, Some(&commit), &path)
        .await
        .map_err(refused)?;
    let message = format!("Restore {path} to {}", &commit[..12]);
    write_version(forge, (&repo, path), bytes, was, &device, &message).await
}

fn once_each(ids: impl Iterator<Item = Uuid>) -> Vec<Uuid> {
    let mut seen = Vec::new();
    for id in ids {
        if !seen.contains(&id) {
            seen.push(id);
        }
    }
    seen
}

fn run_file(path: &str) -> Option<(Uuid, &str)> {
    path.split_once('/')
        .and_then(|(goal, name)| Some((Uuid::parse_str(goal).ok()?, name)))
        .filter(|(goal, name)| forge::path(*goal, name) == path)
}

/// Reads only the store, so it answers with no forge.
async fn lookup(State(app): AppState, uri: Uri) -> JsonRes {
    let path = file_path(query(&uri, "path"))?;
    let repo = desk_repo(&app, query(&uri, "repo")).await?;
    looked_up(&app, repo, path).await
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Accept {
    repo: String,
    path: String,
}

async fn accept(State(app): AppState, _device: Device, body: Bytes) -> JsonRes {
    let Json(accept) = Json::<Accept>::from_bytes(&body)
        .map_err(|_| Refusal::bad_request("invalid_body", "the body must be {repo, path}"))?;
    let path = file_path(Some(accept.path))?;
    let repo = desk_repo(&app, Some(accept.repo)).await?;
    if let Some((goal, name)) = run_file(&path) {
        app.shared(async |tx| goals::artifact_accept(tx, &repo, goal, name).await)
            .await?;
    }
    looked_up(&app, repo, path).await
}

async fn looked_up(app: &App, repo: String, path: String) -> JsonRes {
    let touches = match run_file(&path) {
        Some((goal, name)) => {
            app.shared(async |tx| goals::artifact_lookup(tx, &repo, goal, name).await)
                .await?
        }
        None => Vec::new(),
    };
    let artifacts: Vec<Value> = touches
        .iter()
        .map(|t| {
            json!({
                "run": t.run, "task": t.task, "goal": t.goal, "repo": repo, "path": path,
                "commit": t.commit, "kind": if t.accepted { "final" } else { "draft" },
            })
        })
        .collect();
    Ok(Json(json!({
        "repo": repo, "path": path, "artifacts": artifacts,
        "runs": once_each(touches.iter().map(|t| t.run)),
        "tasks": once_each(touches.iter().map(|t| t.task)),
        "goals": once_each(touches.iter().map(|t| t.goal)),
    })))
}

async fn search(State(app): AppState, uri: Uri) -> JsonRes {
    let q = query(&uri, "q")
        .filter(|q| !q.is_empty())
        .ok_or_else(|| Refusal::bad_request("invalid_query", "q must not be empty"))?;
    let forge = forge(&app)?;
    let areas = areas(&app).await?;
    let mut repos = Vec::with_capacity(areas.len() + 2);
    repos.push(forge::INBOX.to_owned());
    if brain_present(&app).await? {
        repos.push(forge::BRAIN.to_owned());
    }
    repos.extend(areas);
    let mut hits = Vec::new();
    for repo in repos {
        let found = match forge.search(&repo, &q).await {
            Ok(found) => found,
            Err(error) if forge::repository_absent(&error) && repo != forge::INBOX => continue,
            Err(error) => return Err(refused(error)),
        };
        hits.extend(
            found
                .into_iter()
                .take(MAX_HITS - hits.len())
                .map(|h| json!({"repo": repo, "path": h.path, "line": h.line, "text": h.text})),
        );
        if hits.len() == MAX_HITS {
            break;
        }
    }
    Ok(Json(json!({"hits": hits})))
}

async fn artifact(State(app): AppState, Path((run, name)): Path<(Uuid, String)>) -> Res {
    let run = RunId(run);
    let artifact = app
        .shared(async |tx| goals::artifact(tx, run, &name).await)
        .await?
        .ok_or_else(unknown_artifact)?;
    if artifact.large {
        return large_artifact(&app, &name, &artifact.sha256, artifact.bytes);
    }
    let bytes = artifacts::read_settled(
        &app.services.store,
        &app.services.home,
        app.services.forge.as_deref(),
        run,
        &name,
        &artifact,
    )
    .await
    .map_err(Refusal::store)?
    .map_err(|unread| match unread {
        Unread::Missing => unknown_artifact(),
        Unread::Forge(error) => forge_error(
            "reading a file from the forge",
            "the forge that holds the file cannot be read",
            &error,
        ),
    })?;
    Ok(([(header::CONTENT_TYPE, "application/octet-stream")], bytes).into_response())
}

pub(super) async fn committing(app: Arc<App>, mut sync: Option<OutsideSync>) {
    let forge = app
        .services
        .forge
        .as_deref()
        .expect("the core commits only to a forge");
    if let Err(error) = forge.check_out_inbox().await {
        eprintln!("lina-core: checking out the inbox: {error}");
    }
    let mut interval = tokio::time::interval(TICK);
    let mut pulls_failed = HashMap::new();
    loop {
        interval.tick().await;
        forge::drive(&app.services.store, &app.services.home, forge).await;
        forge::pulls::drive(&app.services.store, forge, &mut pulls_failed).await;
        if let Some(sync) = &mut sync {
            sync.drive(forge).await;
        }
    }
}

/// Indexes the brain repo every TICK; logs only when the failure message changes so absent brain repos do not spam.
pub(super) async fn indexing(app: Arc<App>) {
    let forge = app
        .services
        .forge
        .as_deref()
        .expect("the core indexes only a forge");
    let mut interval = tokio::time::interval(TICK);
    let mut failed = None;
    loop {
        interval.tick().await;
        let failure = pages::sync(&app.services.store, forge)
            .await
            .err()
            .map(|e| store::detail(&e));
        if let Some(failure) = failure.as_ref().filter(|_| failure != failed) {
            eprintln!("lina-core: the brain's index: {failure}");
        }
        failed = failure;
    }
}
