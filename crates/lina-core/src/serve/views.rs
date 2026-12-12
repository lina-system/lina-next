//! The views of the Desk over HTTP (lina#26): list them, open one, and make one change to one of its sources. The
//! caller is an owner device. A definition is revised by its owning agent alone, so there is no route for that.

use std::sync::Arc;

use axum::extract::State;
use axum::http::{StatusCode, Uri};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use serde::Deserialize;
use serde_json::{Value, json};

use super::desk::{areas, forge, refused};
use super::gate::Device;
use super::{App, AppState, JsonRes, Refusal, Res, query};
use crate::forge::INBOX;
use crate::views::access::DeskAccess;
use crate::views::{self, Actor, Edit, Refused, Seen, Write};

pub(super) fn routes() -> Router<Arc<App>> {
    Router::new()
        .route("/desk/views", get(list))
        .route("/desk/view", get(open))
        .route("/desk/view/edit", post(edit))
}

fn unknown_view() -> Refusal {
    Refusal::not_found("unknown_view", "no view has this id")
}

/// The body of a 409: what the caller needs to keep both the current data and the attempted change.
fn conflict(code: &str, message: String, more: Value) -> Response {
    let mut body = json!({"error": {"code": code, "message": message}});
    body.as_object_mut()
        .expect("an object")
        .extend(more.as_object().cloned().unwrap_or_default());
    (StatusCode::CONFLICT, Json(body)).into_response()
}

fn answer(refused_as: Refused) -> Response {
    match refused_as {
        Refused::UnknownView => unknown_view().into_response(),
        Refused::Unsupported(what) => Refusal::unprocessable("unsupported", what).into_response(),
        Refused::Invalid(what) => Refusal::bad_request("invalid_edit", what).into_response(),
        Refused::NotAllowed { of } => {
            let what = of.unwrap_or_else(|| "the definition".to_owned());
            let message = format!("this caller may not change {what}");
            Refusal::new(StatusCode::FORBIDDEN, "not_allowed", message).into_response()
        }
        Refused::Conflict(c) => {
            let message = format!("{} changed since it was read", c.source);
            let more = json!({
                "source": c.source,
                "current": {"version": c.version, "records": c.records},
                "attempted": c.attempted,
            });
            conflict("conflict", message, more)
        }
        Refused::SourceMissing(source) => {
            let message =
                format!("the file of {source} is gone; its agent binds it again before a write");
            conflict("source_missing", message, json!({"source": source}))
        }
        Refused::Stale { version } => {
            let message = "the definition changed since it was read".to_owned();
            conflict(
                "conflict",
                message,
                json!({"source": "definition", "current": {"version": version, "records": []}}),
            )
        }
        Refused::Forge(error) => refused(error).into_response(),
    }
}

/// The repositories of the Desk a view can be in: the inbox and every area.
async fn repos(app: &App) -> Result<Vec<String>, Refusal> {
    let mut repos = vec![INBOX.to_owned()];
    repos.extend(areas(app).await?);
    Ok(repos)
}

async fn list(State(app): AppState) -> JsonRes {
    let forge = forge(&app)?;
    let repos = repos(&app).await?;
    let repos: Vec<&str> = repos.iter().map(String::as_str).collect();
    let views = views::list(forge, &repos).await.map_err(refused)?;
    Ok(Json(json!({"views": views})))
}

async fn open(State(app): AppState, device: Option<Device>, uri: Uri) -> Res {
    let id = query(&uri, "id").ok_or_else(unknown_view)?;
    let forge = forge(&app)?;
    let repos = repos(&app).await?;
    let repos: Vec<&str> = repos.iter().map(String::as_str).collect();
    let access = DeskAccess {
        store: &app.services.store,
        forge,
    };
    Ok(
        match views::open(forge, &access, Actor::Owner, &repos, &id).await {
            Ok(Seen::Whole(mut view)) => {
                // What the edit route would refuse is not offered: a device that is not the owner's reads.
                if device.is_none() {
                    for can in view.can.values_mut() {
                        can.retain(|action| action == "read");
                    }
                }
                Json(view.answer()).into_response()
            }
            // An owner device reads every definition.
            Ok(Seen::Part(_)) => unknown_view().into_response(),
            Err(refused_as) => answer(refused_as),
        },
    )
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct EditBody {
    id: String,
    source: String,
    base: String,
    request_id: String,
    change: Edit,
}

async fn edit(
    State(app): AppState,
    device: Device,
    body: Result<Json<EditBody>, axum::extract::rejection::JsonRejection>,
) -> Res {
    let Json(body) = body.map_err(|e| Refusal::bad_request("invalid_edit", e.body_text()))?;
    let forge = forge(&app)?;
    let repos = repos(&app).await?;
    let repos: Vec<&str> = repos.iter().map(String::as_str).collect();
    let access = DeskAccess {
        store: &app.services.store,
        forge,
    };
    let write = Write {
        source: &body.source,
        base: &body.base,
        request: &body.request_id,
        edit: body.change,
    };
    let by = device.author();
    Ok(
        match views::edit(forge, &access, Actor::Owner, &by, &repos, &body.id, write).await {
            Ok(saved) => {
                Json(json!({"version": saved.version, "record": saved.record})).into_response()
            }
            Err(refused_as) => answer(refused_as),
        },
    )
}
