//! Checking runs stay `checking` until verified so a crash leaves work for the next pass.

use std::collections::HashMap;

use serde::Deserialize;
use tokio_postgres::types::Json;

use crate::goals::drive::{or_report, shared_or};
use crate::goals::run_result::{Outcome, RunResult};
use crate::goals::{self, Check, End, RunId};
use crate::store::{Store, StoreError};

const RUN: &str = "SELECT t.kind, t.done_when, r.cause, r.exit_code, r.result, r.head,
        (SELECT coalesce(json_object_agg(a.name, a.bytes), '{}') FROM goals.artifacts a WHERE a.run_id = r.run_id) AS uploaded
    FROM goals.runs r JOIN goals.tasks t USING (task_id) WHERE r.run_id = $1 AND r.state = 'checking'";
const CHECKING: &str = "SELECT run_id FROM goals.runs WHERE state = 'checking' ORDER BY state_at";

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Found {
    Proven,
    Rejected(String),
    Unverified(String),
}

impl Found {
    pub fn as_check(&self) -> Check<'_> {
        match self {
            Found::Proven => Check::Proven,
            Found::Rejected(cause) => Check::Rejected(cause),
            Found::Unverified(cause) => Check::Unverified(cause),
        }
    }
}

#[derive(Deserialize)]
#[serde(rename_all = "snake_case")]
enum Condition {
    NonemptyFiles(Vec<String>),
}

fn blocked(cause: &str, needs: &str) -> Found {
    Found::Unverified(if needs.is_empty() {
        format!("{cause}: the run says it is blocked")
    } else {
        format!("{cause}: the run says it is blocked, needs {needs}")
    })
}

/// What a run's end must show before its work is looked at, whatever the task: a readable RESULT.md that does not say
/// blocked, a clean exit, and exit code 0. Otherwise what the run is found to be without looking further.
pub fn settled(
    ended: &str,
    exit_code: Option<i32>,
    report: Option<RunResult>,
) -> Result<RunResult, Found> {
    let Some(rr) = report else {
        return Err(Found::Unverified(format!(
            "{ended}: RESULT.md is missing or does not parse"
        )));
    };
    if rr.result == Outcome::Blocked {
        return Err(blocked(ended, &rr.needs));
    }
    if ended != "exit" && !ended.starts_with("exit ") {
        return Err(Found::Unverified(format!(
            "{ended}: the run did not exit cleanly"
        )));
    }
    match exit_code {
        Some(0) => Ok(rr),
        Some(c) => Err(Found::Unverified(format!(
            "{ended}: the run exited with code {c}"
        ))),
        None => Err(Found::Unverified(format!(
            "{ended}: the run has no exit code"
        ))),
    }
}

fn check(
    ended: &str,
    exit_code: Option<i32>,
    report: Option<RunResult>,
    done_when: &str,
    uploaded: &HashMap<String, i64>,
) -> Found {
    let rr = match settled(ended, exit_code, report) {
        Ok(rr) => rr,
        Err(found) => return found,
    };
    if rr.artifacts.is_empty() {
        return Found::Unverified(format!("{ended}: RESULT.md names no files"));
    }
    if let Some(name) = rr
        .artifacts
        .iter()
        .find(|name| !uploaded.contains_key(*name))
    {
        return Found::Rejected(format!("{ended}: {name} was not uploaded"));
    }
    let Ok(Condition::NonemptyFiles(files)) = serde_json::from_str(done_when) else {
        return Found::Unverified(format!(
            "{ended}: done_when needs review by the goal session"
        ));
    };
    if files.is_empty() {
        return Found::Unverified(format!("{ended}: done_when names no files"));
    }
    for name in files {
        if !rr.artifacts.contains(&name) {
            return Found::Unverified(format!("{ended}: RESULT.md does not name {name}"));
        }
        if uploaded[&name] <= 0 {
            return Found::Unverified(format!("{ended}: {name} is empty"));
        }
    }
    Found::Proven
}

pub async fn one(store: &Store, run: RunId) -> Result<(), StoreError> {
    store
        .shared(async |tx| {
            let Some(r) = tx.query_opt(RUN, &[&run.0]).await? else {
                return Ok(());
            };
            let end = End {
                cause: r.get("cause"),
                exit_code: r.get("exit_code"),
                result: r.get("result"),
                head: r.get("head"),
            };
            let report = end.result.and_then(RunResult::parse);
            let found = if let Some(rr) = report.as_ref().filter(|r| r.result == Outcome::Blocked) {
                blocked(end.cause, &rr.needs)
            } else if r.get::<_, &str>("kind") == "code" {
                return Ok(());
            } else {
                let Json(uploaded) = r.get("uploaded");
                check(
                    end.cause,
                    end.exit_code,
                    report,
                    r.get("done_when"),
                    &uploaded,
                )
            };
            goals::run_check(tx, run, found.as_check()).await?;
            Ok(())
        })
        .await
}

pub async fn drive(store: &Store) {
    for run in shared_or(store, async |tx| {
        Ok(tx
            .query(CHECKING, &[])
            .await?
            .iter()
            .map(|r| RunId(r.get(0)))
            .collect::<Vec<_>>())
    })
    .await
    {
        or_report(one(store, run).await);
    }
}
