//! Reads of the forge's pull requests and branches (lina#649). Both only read: the core opens a pull request by
//! itself when a code run ends (`crate::forge::pulls`), and never from a caller's request.

use std::sync::Arc;

use axum::Json;
use axum::Router;
use axum::extract::{Path, State};
use axum::routing::get;
use serde_json::{Value, json};
use uuid::Uuid;

use super::desk::{desk_repo, forge, refused};
use super::{AppState, JsonRes, Refusal};
use crate::goals::{self, PullRequest, Review, Reviewer, RunCheck, RunHead};

pub(super) fn routes() -> Router<Arc<super::App>> {
    Router::new()
        .route("/forge/pulls/{id}", get(pull_request))
        .route("/forge/repos/{repo}/branches", get(branches))
}

fn unknown_pull_request() -> Refusal {
    Refusal::not_found(
        "unknown_pull_request",
        "the core has no pull request of this id",
    )
}

fn run_json(r: &RunHead) -> Value {
    json!({"run": r.run.0, "head": r.head})
}

fn check_json(c: &RunCheck) -> Value {
    json!({"run": c.run.0, "name": c.name, "head": c.head, "passed": c.passed, "detail": c.detail, "at": c.at})
}

fn review_json(r: &Review) -> Value {
    let by = match &r.by {
        Reviewer::Core => json!({"kind": "core"}),
        Reviewer::Agent(name) => json!({"kind": "agent", "name": name}),
    };
    let verdict = if r.approved { "approved" } else { "rejected" };
    json!({"run": r.run.0, "head": r.head, "by": by, "verdict": verdict, "note": r.note, "at": r.at})
}

fn pull_request_json(p: &PullRequest) -> Value {
    json!({
        "id": p.id, "repo": p.repo, "branch": p.branch, "base": p.base, "head": p.head, "opened_at": p.opened_at,
        "runs": p.runs.iter().map(run_json).collect::<Vec<_>>(),
        "checks": p.checks.iter().map(check_json).collect::<Vec<_>>(),
        "reviews": p.reviews.iter().map(review_json).collect::<Vec<_>>(),
    })
}

/// The id is taken as text so that anything that is not the id of a pull request answers like an unknown one.
async fn pull_request(State(app): AppState, Path(id): Path<String>) -> JsonRes {
    let id = Uuid::parse_str(&id)
        .ok()
        .filter(|parsed| parsed.to_string() == id)
        .ok_or_else(unknown_pull_request)?;
    let found = app
        .shared(async |tx| goals::pull_request(tx, id).await)
        .await?;
    let found = found.ok_or_else(unknown_pull_request)?;
    Ok(Json(pull_request_json(&found)))
}

async fn branches(State(app): AppState, Path(repo): Path<String>) -> JsonRes {
    let forge = forge(&app)?;
    let repo = desk_repo(&app, Some(repo)).await?;
    let held = forge.branches(&repo).await.map_err(refused)?;
    let tips: Vec<Value> = held
        .tips
        .iter()
        .map(|(name, head)| json!({"name": name, "head": head}))
        .collect();
    Ok(Json(json!({"default": held.default, "branches": tips})))
}
