//! Nodes, pairings, vault connections, server status checks, and avatars.

use std::fs::{self, File};
use std::io::Read as _;
use std::path::Path as FsPath;
use std::sync::Arc;
use std::time::{Duration, UNIX_EPOCH};

use axum::body::Bytes;
use axum::extract::rejection::BytesRejection;
use axum::extract::{Path, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::IntoResponse;
use axum::routing::{get, post};
use axum::{Json, Router};
use serde::Serialize;
use serde_json::{Map, Value, json};
use uuid::Uuid;

use super::gate::Device;
use super::{
    App, AppState, JsonRes, Refusal, Res, etag_hash, json_body, json_field, json_trimmed, mint,
    now, tagged_bytes, tagged_stamped,
};
use crate::goals;
use crate::nodes::{self, Ask, Asked};
use crate::permissions::{self, PairingId};
use crate::store::AgentId;

const SERVICES: [&str; 2] = ["worker", "proxy"];
/// 32 letters and digits with none that reads as another, so a byte % 32 picks each with the same chance.
const ALPHABET: &[u8; 32] = b"ABCDEFGHJKLMNPQRSTUVWXYZ23456789";
const CODE_LENGTH: usize = 10;
const CODE_LIFE: Duration = Duration::from_secs(600);
const NAME_LENGTH: usize = 64;
const CONNECTIONS_LIST: &str =
    "SELECT jsonb_build_object('name', title, 'vault', vault, 'ok', error IS NULL,
        'at', extract(epoch FROM read_at)::bigint, 'error', error)
    FROM permissions.connections WHERE vault = $1 ORDER BY title";
const MAX_AVATAR_BYTES: u64 = 1 << 20;
const MAX_STATUS_BYTES: u64 = 64 * 1024;
const AVATAR_CACHE: &str = "private, max-age=3600";

pub(super) fn routes() -> Router<Arc<App>> {
    Router::new()
        .route("/nodes", get(machines))
        .route("/nodes/invites", post(node_invite))
        .route("/nodes/{name}/restart", post(restart))
        .route("/nodes/{name}/sign-in", post(sign_in))
        .route("/pairings", get(pairings).post(pair_start))
        .route("/pairings/{id}/remove", post(pair_remove))
        .route("/connections", get(connections))
        .route("/status/checks", get(status_checks))
        .route("/agents/{agent}/avatar", get(agent_avatar))
        .route("/person/avatar", get(person_avatar))
}

async fn machines(State(app): AppState, headers: HeaderMap) -> Res {
    let machines = app.shared(async |tx| nodes::machines(tx).await).await?;
    Ok(tagged_stamped(&headers, json!({"nodes": machines})))
}

/// The button that joins a new node: opens the same single-use invite as `lina-core node invite`, kept by the
/// person's own agent. Asking again for a name that never joined replaces its unused code.
async fn node_invite(
    State(app): AppState,
    _d: Device,
    body: Result<Bytes, BytesRejection>,
) -> JsonRes {
    let name = json_trimmed(body, "name")
        .filter(|s| s.chars().count() <= NAME_LENGTH)
        .ok_or_else(|| Refusal::bad_request("invalid_name", "name must be 1 to 64 characters"))?;
    let code = nodes::invite_code();
    app.shared(async |tx| {
        let Some(keeper) = goals::person(tx).await?.lina_agent else {
            return Ok(Err(Refusal::conflict(
                "no_keeper",
                "the person has no agent to keep a node",
            )));
        };
        let invited =
            nodes::machine_invite(tx, &name, &AgentId::new(keeper), &code, nodes::INVITE_LIFE)
                .await?;
        Ok(invited.map(drop).ok_or_else(|| {
            Refusal::conflict("node_exists", "a node with this name has already joined")
        }))
    })
    .await??;
    Ok(Json(
        json!({"name": name, "code": code, "expires_in": nodes::INVITE_LIFE.as_secs()}),
    ))
}

async fn restart(
    State(app): AppState,
    _d: Device,
    Path(name): Path<String>,
    body: Result<Bytes, BytesRejection>,
) -> Res {
    let service = json_field(body, "service")
        .filter(|s| SERVICES.contains(&s.as_str()))
        .ok_or_else(|| {
            Refusal::bad_request("invalid_service", "service must be worker or proxy")
        })?;
    ask(&app, name, Ask::Restart { service: &service }).await
}

async fn sign_in(
    State(app): AppState,
    _d: Device,
    Path(name): Path<String>,
    body: Result<Bytes, BytesRejection>,
) -> Res {
    let fields: Map<String, Value> = json_body(body).unwrap_or_default();
    // The field was `runner` until this release; a client still sending it is told its new name.
    if fields.contains_key("runner") && !fields.contains_key("tool") {
        return Err(Refusal::bad_request(
            "renamed_field",
            "the field runner is now tool: send {\"tool\": the name of a tool}",
        ));
    }
    let tool = fields
        .get("tool")
        .and_then(Value::as_str)
        .ok_or_else(|| Refusal::bad_request("invalid_tool", "tool must be the name of a tool"))?;
    ask(&app, name, Ask::SignIn { tool }).await
}

async fn ask(app: &App, name: String, ask: Ask<'_>) -> Res {
    let asked = app
        .shared(async |tx| nodes::machine_ask(tx, &name, ask).await)
        .await?;
    let (status, action) = match ask {
        Ask::Restart { .. } => (StatusCode::OK, "restart"),
        Ask::SignIn { .. } => (StatusCode::ACCEPTED, "sign-in"),
    };
    match asked {
        Asked::Started => {}
        // A restart asked again is idempotent; a second sign-in of one coding tool would race the first.
        Asked::Open if matches!(ask, Ask::Restart { .. }) => {}
        Asked::Open => {
            return Err(Refusal::conflict(
                "sign_in_running",
                "a sign-in of this tool on this machine is already running",
            ));
        }
        Asked::NoMachine => {
            return Err(Refusal::not_found(
                "unknown_device",
                "no work machine has this name",
            ));
        }
        Asked::RunActive => {
            return Err(Refusal::conflict(
                "run_active",
                "a run is active on this machine",
            ));
        }
        Asked::NoTool => {
            return Err(Refusal::bad_request(
                "unknown_tool",
                "the machine reports no tool of this name",
            ));
        }
    }
    Ok((
        status,
        Json(json!({"ok": true, "device": name, "action": action, "state": "started"})),
    )
        .into_response())
}

fn bad_code() -> Refusal {
    Refusal::new(
        StatusCode::UNAUTHORIZED,
        "bad_code",
        "the pairing code is unknown, used or past its time",
    )
}

async fn pair_start(
    State(app): AppState,
    _d: Device,
    body: Result<Bytes, BytesRejection>,
) -> JsonRes {
    let name = json_trimmed(body, "name")
        .filter(|s| s.chars().count() <= NAME_LENGTH)
        .ok_or_else(|| Refusal::bad_request("invalid_name", "name must be 1 to 64 characters"))?;
    let mut bytes = [0u8; CODE_LENGTH];
    getrandom::fill(&mut bytes).expect("the system random source");
    let code: String = bytes
        .iter()
        .map(|b| char::from(ALPHABET[usize::from(b % 32)]))
        .collect();
    let id = app
        .shared(async |tx| permissions::pairing_start(tx, &name, &code, CODE_LIFE).await)
        .await?;
    Ok(Json(
        json!({"ok": true, "id": id.0, "name": name, "code": code, "expires_in": CODE_LIFE.as_secs()}),
    ))
}

/// Trades a code for the device's token; lower-case and dashes are stripped so typed codes still pair.
pub(super) async fn pair(State(app): AppState, body: Result<Bytes, BytesRejection>) -> JsonRes {
    let code: String = json_field(body, "code")
        .ok_or_else(|| Refusal::bad_request("invalid_code", "the body is {\"code\": text}"))?
        .chars()
        .filter(char::is_ascii_alphanumeric)
        .map(|c| c.to_ascii_uppercase())
        .collect();
    if code.len() != CODE_LENGTH || !code.bytes().all(|b| ALPHABET.contains(&b)) {
        return Err(bad_code());
    }
    let token = mint();
    let (id, name) = app
        .shared(async |tx| permissions::pairing_redeem(tx, &code, &token).await)
        .await?
        .ok_or_else(bad_code)?;
    Ok(Json(json!({"token": token, "id": id.0, "name": name})))
}

async fn pairings(State(app): AppState, headers: HeaderMap) -> Res {
    let pairings: Vec<Value> = app
        .shared(async |tx| permissions::pairings(tx).await)
        .await?
        .into_iter()
        .map(|p| json!({"id": p.id.0, "name": p.name, "paired_at": p.paired_at}))
        .collect();
    Ok(tagged_stamped(&headers, json!({"pairings": pairings})))
}

/// Non-UUIDs name no row, removing nothing idempotently.
async fn pair_remove(State(app): AppState, _d: Device, Path(id): Path<String>) -> JsonRes {
    let removed = match Uuid::parse_str(&id) {
        Ok(id) => {
            let id = PairingId(id);
            let removed = app
                .shared(async |tx| permissions::pairing_remove(tx, id).await)
                .await?;
            if removed {
                app.tickets.revoke(id).await;
            }
            removed
        }
        Err(_) => false,
    };
    Ok(Json(json!({"ok": true, "removed": removed})))
}

/// Rows of the vault the core started with: ignores items from earlier starts with another vault.
async fn connections(State(app): AppState) -> JsonRes {
    let Some(vault) = app.services.secrets.as_deref() else {
        return Ok(Json(json!({"connections": []})));
    };
    let connections = app.shared_json(CONNECTIONS_LIST, &[&vault.name()]).await?;
    Ok(Json(json!({"connections": connections})))
}

async fn status_checks(State(app): AppState, headers: HeaderMap) -> axum::response::Response {
    let folder = app.services.home.join("status");
    let checks = tokio::task::spawn_blocking(move || read_status_checks(&folder, now()))
        .await
        .unwrap_or_default();
    tagged_stamped(
        &headers,
        json!({"core_version": crate::VERSION, "checks": checks}),
    )
}

#[derive(Serialize)]
struct StatusRow {
    name: String,
    ok: bool,
    line: String,
    at: f64,
    #[serde(rename = "staleAfter")]
    stale_after: Option<f64>,
    stale: bool,
    state: &'static str,
    file: String,
}

struct StatusCheck {
    name: String,
    ok: bool,
    line: String,
    at: f64,
    stale_after: f64,
}

fn read_status_checks(folder: &FsPath, now: f64) -> Vec<StatusRow> {
    let Ok(entries) = fs::read_dir(folder) else {
        return Vec::new();
    };
    let mut files: Vec<_> = entries
        .flatten()
        .map(|e| (e.file_name().to_string_lossy().into_owned(), e.path()))
        .filter(|(name, _)| name.ends_with(".json") && !name.starts_with('.'))
        .collect();
    files.sort();
    let mut rows: Vec<StatusRow> = files
        .iter()
        .map(|(name, path)| status_row(path, name, now))
        .collect();
    rows.sort_by(|a, b| b.at.total_cmp(&a.at));
    rows
}

fn status_row(path: &FsPath, file: &str, now: f64) -> StatusRow {
    let metadata = fs::metadata(path);
    // Non-regular entries (directories, FIFOs) are refused before opening so reading never blocks.
    let read = match &metadata {
        Ok(meta) if meta.is_file() => read_check(path),
        Ok(_) => Err("not a regular file".to_owned()),
        Err(_) => Err("unreadable".to_owned()),
    };
    match read {
        Ok(c) => {
            let stale = now - c.at > c.stale_after;
            let state = if stale {
                "stale"
            } else if c.ok {
                "ok"
            } else {
                "failing"
            };
            StatusRow {
                name: c.name,
                ok: c.ok,
                line: c.line,
                at: c.at,
                stale_after: Some(c.stale_after),
                stale,
                state,
                file: file.to_owned(),
            }
        }
        Err(reason) => {
            let at = metadata.and_then(|m| m.modified()).map_or(now, |t| {
                t.duration_since(UNIX_EPOCH)
                    .unwrap_or_default()
                    .as_secs_f64()
            });
            StatusRow {
                name: file.strip_suffix(".json").unwrap_or(file).to_owned(),
                ok: false,
                line: format!("{file}: {reason}"),
                at,
                stale_after: None,
                stale: false,
                state: "error",
                file: file.to_owned(),
            }
        }
    }
}

fn read_check(path: &FsPath) -> Result<StatusCheck, String> {
    let mut raw = Vec::new();
    File::open(path)
        .and_then(|f| f.take(MAX_STATUS_BYTES + 1).read_to_end(&mut raw))
        .map_err(|_| "unreadable")?;
    if raw.len() as u64 > MAX_STATUS_BYTES {
        return Err("too large".to_owned());
    }
    let text = str::from_utf8(&raw).map_err(|_| "not UTF-8")?;
    let Value::Object(data) = serde_json::from_str(text).map_err(|_| "not JSON")? else {
        return Err("not a JSON object".to_owned());
    };
    let field = |k| data.get(k).ok_or_else(|| format!("missing {k}"));
    let str_f = |k| match field(k)? {
        Value::String(s) => Ok(s.clone()),
        _ => Err(format!("{k} is not a string")),
    };
    let bool_f = |k| match field(k)? {
        Value::Bool(b) => Ok(*b),
        _ => Err(format!("{k} is not a boolean")),
    };
    // Finite check: `1e999` parses as JSON, yet is no time the app could show.
    let num_f = |k| match field(k)? {
        Value::Number(n) => n
            .as_f64()
            .filter(|s| s.is_finite())
            .ok_or_else(|| format!("{k} is not a finite number")),
        _ => Err(format!("{k} is not a number")),
    };
    let stale_after = num_f("stale_after")?;
    if stale_after < 0.0 {
        return Err("stale_after is negative".to_owned());
    }
    Ok(StatusCheck {
        name: str_f("name")?,
        ok: bool_f("ok")?,
        line: str_f("line")?,
        at: num_f("at")?,
        stale_after,
    })
}

async fn agent_avatar(State(app): AppState, Path(agent): Path<String>, headers: HeaderMap) -> Res {
    let missing = "no picture for this agent";
    let valid = !agent.is_empty()
        && agent
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_');
    if !valid {
        return Err(Refusal::not_found("unknown_avatar", missing));
    }
    let agents = app.shared(async |tx| goals::agents(tx).await).await?;
    if agents.iter().all(|known| known.id != agent) {
        return Err(Refusal::not_found("unknown_avatar", missing));
    }
    let home = app.services.home.clone();
    let found = tokio::task::spawn_blocking(move || stored_avatar(&home, &agent)).await;
    serve_avatar(&headers, found.ok().flatten(), missing)
}

async fn person_avatar(State(app): AppState, headers: HeaderMap) -> Res {
    let home = app.services.home.clone();
    let found = tokio::task::spawn_blocking(move || stored_in(&home.join("person"))).await;
    serve_avatar(&headers, found.ok().flatten(), "no picture for the person")
}

pub(super) fn person_has_picture(home: &FsPath) -> bool {
    stored_in(&home.join("person")).is_some()
}

fn serve_avatar(
    headers: &HeaderMap,
    found: Option<(&'static str, Vec<u8>)>,
    missing: &'static str,
) -> Res {
    let (media, bytes) = found.ok_or_else(|| Refusal::not_found("unknown_avatar", missing))?;
    Ok(tagged_bytes(
        headers,
        etag_hash(bytes.as_slice()),
        media,
        bytes,
        Some(AVATAR_CACHE),
    ))
}

fn stored_avatar(home: &FsPath, agent: &str) -> Option<(&'static str, Vec<u8>)> {
    let profile = match agent {
        "default" => home.to_path_buf(),
        agent => home.join("agents").join(agent),
    }
    .canonicalize()
    .ok()?;
    let assets = profile.join("assets").canonicalize().ok()?;
    assets.starts_with(&profile).then(|| stored_in(&assets))?
}

fn stored_in(folder: &FsPath) -> Option<(&'static str, Vec<u8>)> {
    let folder = folder.canonicalize().ok()?;
    // is_file follows a link, so a FIFO or a directory is passed over and never opened.
    let file = ["avatar.png", "avatar.jpg"]
        .map(|name| folder.join(name))
        .into_iter()
        .find(|file| file.is_file())?
        .canonicalize()
        .ok()?;
    if !file.starts_with(&folder) {
        return None;
    }
    let mut bytes = Vec::new();
    File::open(file)
        .ok()?
        .take(MAX_AVATAR_BYTES + 1)
        .read_to_end(&mut bytes)
        .ok()?;
    if bytes.is_empty() || bytes.len() as u64 > MAX_AVATAR_BYTES {
        return None;
    }
    let media = if bytes.starts_with(b"\x89PNG\r\n\x1a\n") {
        "image/png"
    } else if bytes.starts_with(b"\xff\xd8\xff") {
        "image/jpeg"
    } else {
        return None;
    };
    Some((media, bytes))
}
