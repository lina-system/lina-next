//! The owner allows an agent one Desk file, and takes it back (lina#26). Each call is for one agent and one file,
//! from an owner device. Nothing is allowed by itself.

use std::sync::Arc;

use axum::extract::State;
use axum::extract::rejection::JsonRejection;
use axum::http::{StatusCode, Uri};
use axum::response::IntoResponse;
use axum::routing::{get, post};
use axum::{Json, Router};
use serde::Deserialize;
use serde_json::{Value, json};

use super::desk::{areas, forge, refused};
use super::gate::Device;
use super::{App, AppState, JsonRes, Refusal, Res, query};
use crate::forge::INBOX;
use crate::store::AgentId;
use crate::views::access::{DeskAccess, From};
use crate::views::{self, Can, FileRef};

pub(super) fn routes() -> Router<Arc<App>> {
    Router::new()
        .route("/desk/access", get(allowed))
        .route("/desk/access/allow", post(allow))
        .route("/desk/access/revoke", post(revoke))
}

fn unknown_file() -> Refusal {
    Refusal::not_found("unknown_file", "the repository has no such file")
}

fn invalid(rejection: &JsonRejection) -> Refusal {
    Refusal::bad_request("invalid_access", rejection.body_text())
}

/// A file of the inbox or of an area. The brain is no place to allow an agent a file of.
async fn desk_file(
    app: &App,
    repo: Option<String>,
    path: Option<String>,
) -> Result<FileRef, Refusal> {
    let unknown_repo =
        || Refusal::not_found("unknown_repo", "the Desk has no repository of this name");
    let repo = repo.ok_or_else(unknown_repo)?;
    if repo != INBOX && !areas(app).await?.contains(&repo) {
        return Err(unknown_repo());
    }
    let path = path
        .filter(|path| !path.is_empty())
        .ok_or_else(unknown_file)?;
    Ok(FileRef { repo, path })
}

/// The file that is at the path now, named as the versions of a view name it.
async fn file_now(app: &App, file: &FileRef) -> Result<(String, String), Refusal> {
    let born = forge(app)?
        .born(&file.repo, &file.path)
        .await
        .map_err(refused)?
        .ok_or_else(unknown_file)?;
    Ok((views::file_id(file, &born), born))
}

fn word(can: Can) -> &'static str {
    match can {
        Can::Read => "read",
        Can::Edit => "edit",
    }
}

async fn allowed(State(app): AppState, uri: Uri) -> JsonRes {
    let file = desk_file(&app, query(&uri, "repo"), query(&uri, "path")).await?;
    let (id, born) = file_now(&app, &file).await?;
    let access = DeskAccess {
        store: &app.services.store,
        forge: forge(&app)?,
    };
    let agents: Vec<Value> = access
        .allowed(&file, &born)
        .await
        .map_err(Refusal::store)?
        .into_iter()
        .map(|a| {
            let by = match a.from {
                From::Owner => "owner",
                From::Core => "core",
                From::Goal => "goal",
            };
            json!({"agent": a.agent, "can": word(a.can), "by": by, "granted_at": a.at})
        })
        .collect();
    Ok(Json(
        json!({"repo": file.repo, "path": file.path, "file": id, "agents": agents}),
    ))
}

#[derive(Deserialize)]
#[serde(rename_all = "lowercase")]
enum Reach {
    Read,
    Edit,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Allow {
    repo: String,
    path: String,
    /// The file the owner's screen showed, as `GET /desk/access` named it.
    file: String,
    agent: String,
    can: Reach,
}

async fn allow(
    State(app): AppState,
    device: Device,
    body: Result<Json<Allow>, JsonRejection>,
) -> Res {
    let Json(body) = body.map_err(|rejection| invalid(&rejection))?;
    let file = desk_file(&app, Some(body.repo), Some(body.path)).await?;
    let (id, born) = file_now(&app, &file).await?;
    // The owner allowed the file its screen showed. Another file that took the path since is not that file.
    if id != body.file {
        let message = "another file is at this path now; read who is allowed it and ask again";
        let error = json!({"error": {"code": "file_replaced", "message": message}, "file": id});
        return Ok((StatusCode::CONFLICT, Json(error)).into_response());
    }
    let access = DeskAccess {
        store: &app.services.store,
        forge: forge(&app)?,
    };
    let can = match body.can {
        Reach::Read => Can::Read,
        Reach::Edit => Can::Edit,
    };
    let known = access
        .allow(&body.agent, &file, &born, can, &device.by())
        .await
        .map_err(Refusal::store)?;
    if !known {
        return Err(Refusal::unknown_agent(&AgentId::new(body.agent)));
    }
    Ok(Json(json!({"agent": body.agent, "can": word(can)})).into_response())
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Revoke {
    repo: String,
    path: String,
    agent: String,
}

async fn revoke(
    State(app): AppState,
    device: Device,
    body: Result<Json<Revoke>, JsonRejection>,
) -> JsonRes {
    let Json(body) = body.map_err(|rejection| invalid(&rejection))?;
    let file = desk_file(&app, Some(body.repo), Some(body.path)).await?;
    let access = DeskAccess {
        store: &app.services.store,
        forge: forge(&app)?,
    };
    let revoked = access
        .revoke(&body.agent, &file, &device.by())
        .await
        .map_err(Refusal::store)?;
    Ok(Json(json!({"revoked": revoked})))
}
