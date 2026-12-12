//! The node protocol (docs/api/platform-node.yaml): a node joins with its join code, polls for a run (renewing
//! its leases), and reports each run's end under its claim. A silent node's run is held for it.

use std::path::Path as FsPath;
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use axum::extract::{DefaultBodyLimit, FromRef, FromRequestParts, Path, State};
use axum::http::request::Parts;
use axum::http::{HeaderMap, StatusCode, header};
use axum::routing::{post, put};
use axum::{Json, Router};
use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use super::large_files::{FileBody, header_claim, pointer_as_file, stored};
use super::{App, AppState, JsonRes, Refusal, Res, hex, mint};
use crate::artifacts::{self, KeepError};
use crate::goals::run_after::{self, AfterFile};
use crate::goals::run_result::RunResult;
use crate::goals::run_skills::{self, Folder, Skills};
use crate::goals::{self, AfterRow, Claim, Claimed, End, RunId, guidance, verify};
use crate::large_files::Pointer;
use crate::nodes::{self, MachineId};
use crate::permissions::secrets::{self, Secrets, SecretsError, Used, Vault};
use crate::permissions::{self, SecretAction, SecretBy, SecretUse};
use crate::skills;
use crate::store::{self, Store, StoreError, Transaction};

const SECRETS_WAIT: Duration = Duration::from_secs(5 * 60);
/// Under the node's 30s request timeout so the node gets the poll's answer before giving up.
const READ_LIMIT: Duration = Duration::from_secs(20);
/// Under lina-node's 5m poll timeout so what is left carries the files to it.
const AFTER_READ_LIMIT: Duration = Duration::from_secs(120);
pub(super) const TICK: Duration = Duration::from_secs(10);

const AGENT: &str = "SELECT goals.agent FROM goals.runs AS runs
    JOIN goals.tasks USING (task_id) JOIN goals.goals AS goals USING (goal_id) WHERE runs.run_id = $1";
const KIND: &str =
    "SELECT t.kind FROM goals.runs r JOIN goals.tasks t USING (task_id) WHERE r.run_id = $1";

#[derive(Deserialize)]
struct Join {
    code: String,
}

#[derive(Serialize)]
struct Joined {
    node: Uuid,
    token: String,
}

#[derive(Deserialize)]
struct Poll {
    room: u32,
    #[serde(default)]
    free_gpus: Vec<u32>,
    tools: Vec<String>,
    claims: Vec<Held>,
    facts: nodes::Facts,
    #[serde(default)]
    failing: Vec<nodes::FailingTool>,
}

#[derive(Deserialize)]
struct Held {
    run: Uuid,
    claim: Uuid,
}

#[derive(Serialize)]
struct Answer {
    run: Option<Given>,
    stop: Vec<Uuid>,
    notes: Vec<Note>,
    lease: f64,
}

#[derive(Serialize)]
struct Note {
    run: Uuid,
    words: String,
}

#[derive(Serialize)]
struct Given {
    run: Uuid,
    claim: Uuid,
    task: Uuid,
    tool: Option<String>,
    /// Stored brief plus kind rules, added here so the record keeps only what the session/driver wrote.
    brief: String,
    repo: Option<String>,
    base: Option<String>,
    skills: Option<Skills>,
    after: Vec<AfterFile>,
    #[serde(skip)]
    after_rows: Vec<AfterRow>,
    secrets: Vec<Handed>,
    gpu: Option<u32>,
}

/// `file` stays on the wire for nodes that read it, always `false`: [`give`] refuses a task that asks for a file.
#[derive(Serialize)]
struct Handed {
    item: String,
    env: String,
    file: bool,
    value: String,
}

#[derive(Clone, Copy, Deserialize)]
#[serde(rename_all = "lowercase")]
enum Cause {
    Exit,
    Timeout,
    Stopped,
}

impl Cause {
    fn as_str(self) -> &'static str {
        match self {
            Cause::Exit => "exit",
            Cause::Timeout => "timeout",
            Cause::Stopped => "stopped",
        }
    }
}

#[derive(Deserialize)]
struct Report {
    claim: Uuid,
    cause: Cause,
    exit_code: Option<i32>,
    result: Option<String>,
    head: Option<String>,
    #[serde(default)]
    limit_until: Option<i64>,
    #[serde(default)]
    leak: Option<Leak>,
    #[serde(default)]
    line: Option<String>,
}

#[derive(Deserialize)]
struct Leak {
    item: String,
    file: String,
}

enum Read {
    Needless,
    Folder(Folder),
    Unread,
}

impl Read {
    fn allows_take(&self) -> bool {
        !matches!(self, Self::Unread)
    }
}

fn may_take(allows_take: bool, claimed: bool, elapsed: Duration, lease: Duration) -> bool {
    allows_take && !claimed && elapsed >= lease
}

async fn agent_role(tx: &Transaction<'_>, run: Uuid) -> Result<String, StoreError> {
    let agent: String = tx.query_one(AGENT, &[&run]).await?.get(0);
    tx.query_one("SELECT set_config('lina.agent_id', $1, true)", &[&agent])
        .await?;
    let role: String = tx
        .query_one(
            "SELECT role FROM world.agents WHERE agent_id = $1",
            &[&agent],
        )
        .await?
        .get(0);
    tx.query_one("SELECT set_config('lina.agent_id', '', true)", &[])
        .await?;
    Ok(role)
}

/// Re-joins queued tasks joined at another skills folder version so runs receive the files they were joined at.
async fn rejoin(tx: &Transaction<'_>, home: &FsPath) -> Result<Read, StoreError> {
    let waiting = goals::runs_with_skills(tx).await?;
    if waiting.is_empty() {
        return Ok(Read::Needless);
    }
    let Ok(folder) = Folder::read(&home.join("skills")) else {
        return Ok(Read::Unread);
    };
    for run in waiting
        .into_iter()
        .filter(|run| run.needs.skills.as_deref() != Some(folder.version.as_str()))
    {
        let role = agent_role(tx, run.run.0).await?;
        let joined = folder
            .gather(&run.skills, |_, text| skills::role_may_start(text, &role))
            .map_err(|error| error.to_string())
            .and_then(|given| run_skills::join(&run.needs.own, run.tool.as_deref(), &given));
        match joined {
            Ok(needs) => goals::task_needs_set(tx, run.task, &needs).await?,
            Err(refusal) => {
                goals::run_unjoined(tx, run.run, &format!("skills: {refusal}")).await?;
            }
        }
    }
    Ok(Read::Folder(folder))
}

async fn give(
    tx: &Transaction<'_>,
    home: &FsPath,
    folder: Option<&Folder>,
    mut claimed: Claimed,
) -> Result<Option<(Given, Vec<secrets::Entry>)>, StoreError> {
    let entries = std::mem::take(&mut claimed.secrets);
    // Before any vault read: no value is resolved for a run that cannot be given it.
    if let Some(entry) = entries.iter().find(|e| e.file) {
        let cause = secrets::in_a_file(&entry.item, &entry.env);
        goals::run_unstarted(tx, claimed.run, claimed.claim, &cause).await?;
        return Ok(None);
    }
    let skills = if claimed.skills.is_empty() {
        None
    } else {
        let role = agent_role(tx, claimed.run.0).await?;
        let may_start = |_: &str, text: &str| skills::role_may_start(text, &role);
        let gathered = match folder {
            Some(folder) => folder.gather(&claimed.skills, may_start),
            None => Folder::read(&home.join("skills"))
                .and_then(|f| f.gather(&claimed.skills, may_start)),
        };
        match gathered {
            Ok(skills) => Some(skills),
            Err(error) => {
                goals::run_unstarted(tx, claimed.run, claimed.claim, &format!("skills: {error}"))
                    .await?;
                return Ok(None);
            }
        }
    };
    let task = if claimed.repo.is_some() {
        guidance::Task::Code
    } else {
        guidance::Task::Other
    };
    let after_rows = goals::artifacts_after(tx, claimed.task).await?;
    let given = Given {
        run: claimed.run.0,
        claim: claimed.claim.0,
        task: claimed.task.0,
        tool: claimed.tool,
        brief: claimed.brief + &guidance::rules(task) + &after_note(&after_rows),
        repo: claimed.repo,
        base: claimed.base,
        skills,
        secrets: Vec::new(),
        after: Vec::new(),
        after_rows,
        gpu: claimed.gpu,
    };
    Ok(Some((given, entries)))
}

/// Reads secrets outside any transaction so slow vaults hold no lock, then records usage under the claim.
async fn handed(
    app: &App,
    mut given: Given,
    entries: &[secrets::Entry],
) -> Result<Option<Given>, Refusal> {
    if entries.is_empty() {
        return Ok(Some(given));
    }
    let pairs: Vec<(&str, &str)> = entries
        .iter()
        .map(|e| (e.item.as_str(), e.field.as_str()))
        .collect();
    let vault = app.services.secrets.as_deref();
    let read = read(vault, &pairs).await;
    let (run, claim) = (RunId(given.run), Claim(given.claim));
    let used = app
        .shared(async |tx| {
            // The read happened even if the claim expired meanwhile, so its connection record comes first.
            if let Some(vault) = vault {
                let titles: Vec<&str> = entries.iter().map(|e| e.item.as_str()).collect();
                permissions::connection_read(tx, vault.name(), &titles, read.as_ref().map(|_| ()))
                    .await?;
            }
            if !goals::run_renew(tx, run, claim, app.lease).await? {
                return Ok(None);
            }
            let used = match read {
                Ok(used) => used,
                Err(error) => {
                    unread(tx, run, claim, error).await?;
                    return Ok(None);
                }
            };
            let vault = vault.expect("only a vault reads a value");
            for (entry, used) in entries.iter().zip(&used) {
                let row = SecretUse {
                    action: SecretAction::Use(&entry.field),
                    title: &entry.item,
                    item: &used.item,
                    vault: vault.name(),
                    by: SecretBy::Run(run),
                };
                permissions::secret_use(tx, row).await?;
            }
            Ok(Some(used))
        })
        .await?;
    let Some(used) = used else { return Ok(None) };
    given.secrets = entries
        .iter()
        .zip(used)
        .map(|(entry, used)| Handed {
            item: entry.item.clone(),
            env: entry.env.clone(),
            file: false,
            value: STANDARD.encode(used.value.open()),
        })
        .collect();
    Ok(Some(given))
}

async fn read(vault: Option<&Vault>, pairs: &[(&str, &str)]) -> Result<Vec<Used>, SecretsError> {
    let vault = vault.ok_or(SecretsError::Off)?;
    let seconds = READ_LIMIT.as_secs();
    tokio::time::timeout(READ_LIMIT, vault.r#use(pairs))
        .await
        .unwrap_or_else(|_| {
            Err(SecretsError::Away(format!(
                "the vault did not answer within {seconds} seconds"
            )))
        })
}

async fn unread(
    tx: &Transaction<'_>,
    run: RunId,
    claim: Claim,
    error: SecretsError,
) -> Result<(), StoreError> {
    let until = SystemTime::now() + SECRETS_WAIT;
    match error {
        SecretsError::Away(line) => {
            goals::run_waits(tx, run, claim, until, &format!("secrets: {line}")).await?;
        }
        error @ SecretsError::Off => {
            goals::run_waits(tx, run, claim, until, &format!("secrets: {error}")).await?;
        }
        SecretsError::Missing(title) => {
            goals::run_unstarted(
                tx,
                run,
                claim,
                &format!("secrets: no item titled \"{title}\""),
            )
            .await?;
        }
        error => {
            goals::run_unstarted(tx, run, claim, &format!("secrets: {error}")).await?;
        }
    }
    Ok(())
}

fn after_note(rows: &[AfterRow]) -> String {
    if rows.is_empty() {
        return String::new();
    }
    let mut note = format!(
        "\n\nThe files of the tasks this task comes after are in work/{}/, read-only. Build on them; do not redo \
         their work.\n",
        run_after::FOLDER
    );
    for row in rows {
        let large = if row.artifact.large {
            ", a large file's pointer"
        } else {
            ""
        };
        note += &format!(
            "- {}: from task {}, {}{large}\n",
            run_after::path(row.task, &row.name),
            row.task,
            row.title
        );
    }
    note
}

/// Reads after-files outside the claim transaction so forge network reads do not hold the goals lock.
async fn fill(app: &App, mut given: Given) -> Result<Option<Given>, Refusal> {
    let rows = std::mem::take(&mut given.after_rows);
    if rows.is_empty() {
        return Ok(Some(given));
    }
    let read = tokio::time::timeout(AFTER_READ_LIMIT, read_after(app, rows)).await;
    let (run, claim) = (RunId(given.run), Claim(given.claim));
    let cause = match read {
        Ok(Ok(files)) => {
            given.after = files;
            let holds = app
                .shared(async |tx| goals::run_renew(tx, run, claim, app.lease).await)
                .await?;
            return Ok(holds.then_some(given));
        }
        Ok(Err(Ok(error))) => return Err(Refusal::store(error)),
        Ok(Err(Err(cause))) => cause,
        Err(_) => format!(
            "after: the files were not read within {} s",
            AFTER_READ_LIMIT.as_secs()
        ),
    };
    app.shared(async |tx| goals::run_unstarted(tx, run, claim, &cause).await)
        .await?;
    Ok(None)
}

async fn read_after(
    app: &App,
    rows: Vec<AfterRow>,
) -> Result<Vec<AfterFile>, Result<StoreError, String>> {
    let s = &app.services;
    let mut files = Vec::with_capacity(rows.len());
    for row in rows {
        let content = if row.artifact.large {
            Pointer {
                sha256: stored(&row.artifact.sha256),
                size: row.artifact.bytes.unsigned_abs(),
            }
            .bytes()
        } else {
            artifacts::read_settled(
                &s.store,
                &s.home,
                s.forge.as_deref(),
                row.run,
                &row.name,
                &row.artifact,
            )
            .await
            .map_err(Ok)?
            .map_err(|u| {
                Err(format!(
                    "after: the file {} of task {} was not read: {u}",
                    row.name, row.task
                ))
            })?
        };
        files.push(AfterFile {
            task: row.task,
            name: row.name,
            content,
        });
    }
    Ok(files)
}

fn recorded_cause(kind: &str, report: &Report) -> String {
    let readable = report
        .result
        .as_deref()
        .and_then(RunResult::parse)
        .is_some();
    let line = report
        .line
        .as_deref()
        .unwrap_or("")
        .trim()
        .replace('\0', "");
    if kind == "code" || readable || line.is_empty() {
        return report.cause.as_str().to_owned();
    }
    let mut cause = report.cause.as_str().to_owned();
    if let Some(code) = report.exit_code {
        cause.push_str(&format!(" {code}"));
    }
    cause.push_str(": ");
    cause.push_str(&line);
    cause
}

fn unauthorized() -> Refusal {
    Refusal::new(
        StatusCode::UNAUTHORIZED,
        "unauthorized",
        "the machine token is missing or wrong",
    )
}

pub(super) fn stale_claim() -> Refusal {
    Refusal::conflict("stale_claim", "the claim does not hold the run")
}

pub(super) fn invalid_name() -> Refusal {
    Refusal::unprocessable(
        "invalid_name",
        "the name is empty, absolute or leaves the run's folder",
    )
}

pub(super) fn routes(artifact_limit: usize) -> Router<Arc<App>> {
    Router::new()
        .route("/join", post(join))
        .route("/poll", post(poll))
        .route("/runs/{run}/end", post(end))
        .route(
            "/runs/{run}/artifacts/{*name}",
            put(upload).layer(DefaultBodyLimit::max(artifact_limit)),
        )
}

/// Authenticated via `FromRequestParts` so unauthenticated requests are rejected before reading any body.
pub(super) struct Machine(pub(super) MachineId);

impl FromRef<Arc<App>> for Store {
    fn from_ref(app: &Arc<App>) -> Self {
        app.services.store.clone()
    }
}

impl<S: Send + Sync> FromRequestParts<S> for Machine
where
    Store: FromRef<S>,
{
    type Rejection = Refusal;

    async fn from_request_parts(parts: &mut Parts, state: &S) -> Result<Self, Refusal> {
        let token = parts
            .headers
            .get(header::AUTHORIZATION)
            .and_then(|v| v.to_str().ok())
            .and_then(|v| v.strip_prefix("Bearer "))
            .ok_or_else(unauthorized)?;
        let machine = Store::from_ref(state)
            .shared(async |tx| nodes::machine_by_token(tx, token).await)
            .await
            .map_err(Refusal::store)?
            .ok_or_else(unauthorized)?;
        Ok(Self(machine))
    }
}

async fn join(State(app): AppState, Json(join): Json<Join>) -> JsonRes<Joined> {
    let token = mint();
    let machine = app
        .shared(async |tx| nodes::machine_join(tx, &join.code, &token).await)
        .await?
        .ok_or_else(|| {
            Refusal::new(
                StatusCode::UNAUTHORIZED,
                "bad_code",
                "the join code is unknown, used or past its time",
            )
        })?;
    Ok(Json(Joined {
        node: machine.0,
        token,
    }))
}

async fn poll(
    State(app): AppState,
    Machine(machine): Machine,
    Json(poll): Json<Poll>,
) -> JsonRes<Answer> {
    let (stop, notes, run) = app
        .shared(async |tx| {
            // machine_tools reads tools as the set that was working, before this poll replaces it.
            nodes::machine_tools(tx, machine, &poll.failing).await?;
            nodes::machine_seen(tx, machine, &poll.tools, &poll.facts).await?;
            let (mut kept, mut stop) = (Vec::new(), Vec::new());
            for held in &poll.claims {
                if goals::run_renew(tx, RunId(held.run), Claim(held.claim), app.lease).await? {
                    kept.push(held.run);
                } else {
                    stop.push(held.run);
                }
            }
            let notes = goals::run_notes_hand(tx, &kept)
                .await?
                .into_iter()
                .map(|(run, words)| Note { run, words })
                .collect();
            let (mut claimed, mut folder) = (None, None);
            if poll.room > 0 && !poll.tools.is_empty() {
                let (tools, free, lease) = (&poll.tools, &poll.free_gpus, app.lease);
                let read = rejoin(tx, &app.services.home).await?;
                let allows_take = read.allows_take();
                claimed = if allows_take {
                    if let Read::Folder(read) = read {
                        folder = Some(read);
                    }
                    goals::run_claim(tx, machine, tools, free, lease).await?
                } else {
                    goals::run_claim_without_skills(tx, machine, tools, free, lease).await?
                };
                // Wait one lease after start before taking silent runs; unread skills also skip taking so
                // skill runs do not fail immediately with `skills: ...`.
                if may_take(
                    allows_take,
                    claimed.is_some(),
                    app.started.elapsed(),
                    app.lease,
                ) {
                    claimed = goals::run_take(tx, machine, tools, free, app.hold, lease).await?;
                }
            }
            let run = match claimed {
                Some(claimed) => give(tx, &app.services.home, folder.as_ref(), claimed).await?,
                None => None,
            };
            Ok((stop, notes, run))
        })
        .await?;
    let run = match run {
        // After-files first: a run they fail receives no secrets and records no secret use.
        Some((given, entries)) => match fill(&app, given).await? {
            Some(given) => handed(&app, given, &entries).await?,
            None => None,
        },
        None => None,
    };
    Ok(Json(Answer {
        run,
        stop,
        notes,
        lease: app.lease.as_secs_f64(),
    }))
}

async fn end(
    State(app): AppState,
    Machine(_machine): Machine,
    Path(run): Path<Uuid>,
    Json(report): Json<Report>,
) -> Res<StatusCode> {
    let ended = app
        .shared(async |tx| {
            let (run, claim) = (RunId(run), Claim(report.claim));
            if let Some(leak) = &report.leak {
                let cause = format!(
                    "secrets: the value of \"{}\" was in {}",
                    leak.item, leak.file
                );
                return goals::run_unstarted(tx, run, claim, &cause).await;
            }
            if let Some(until) = report.limit_until {
                let until = UNIX_EPOCH + Duration::from_secs(u64::try_from(until).unwrap_or(0));
                return goals::run_waits(tx, run, claim, until, "usage limit").await;
            }
            let kind = tx
                .query_opt(KIND, &[&run.0])
                .await?
                .map(|r| r.get::<_, String>(0))
                .unwrap_or_default();
            let stored = recorded_cause(&kind, &report);
            let end = End {
                cause: &stored,
                exit_code: report.exit_code,
                result: report.result.as_deref(),
                head: report.head.as_deref(),
            };
            goals::run_end(tx, run, claim, end).await
        })
        .await?;
    if !ended {
        return Err(stale_claim());
    }
    if report.limit_until.is_some() || report.leak.is_some() {
        return Ok(StatusCode::NO_CONTENT);
    }
    let store = app.services.store.clone();
    tokio::spawn(async move {
        if let Err(error) = verify::one(&store, RunId(run)).await {
            store::report(&error);
        }
    });
    Ok(StatusCode::NO_CONTENT)
}

async fn upload(
    State(app): AppState,
    Machine(_machine): Machine,
    Path((run, name)): Path<(Uuid, String)>,
    headers: HeaderMap,
    FileBody(body): FileBody,
) -> Res<StatusCode> {
    if !artifacts::valid(&name) {
        return Err(invalid_name());
    }
    let sha256 = artifacts::sha256(&body);
    let sent = headers.get("x-lina-sha256").and_then(|v| v.to_str().ok());
    if sent.is_none_or(|sent| !sent.eq_ignore_ascii_case(&hex(&sha256))) {
        return Err(Refusal::unprocessable(
            "hash_mismatch",
            "x-lina-sha256 is not the hash of the body",
        ));
    }
    let claim = header_claim(&headers)?;
    let added = artifacts::keep(
        &app.services.store,
        &app.services.home,
        RunId(run),
        claim,
        &name,
        body.into(),
    )
    .await
    .map_err(|error| match error {
        KeepError::Io(error) => {
            eprintln!("lina-core: a run's file was not staged: {error}");
            Refusal::new(
                StatusCode::INTERNAL_SERVER_ERROR,
                "stage_failed",
                "the core could not write the file",
            )
        }
        KeepError::Pointer => pointer_as_file(),
        KeepError::StagingFull => Refusal::new(
            StatusCode::INSUFFICIENT_STORAGE,
            "staging_full",
            "the core's staging is full until the forge takes its files; send the file again later",
        ),
        KeepError::Store(error) => Refusal::store(error),
    })?;
    if !added {
        return Err(stale_claim());
    }
    Ok(StatusCode::NO_CONTENT)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::large_files::POINTER_LIMIT;
    use crate::permissions::secrets::StandIn;
    use axum::Extension;
    use axum::body::Bytes;
    use axum::extract::{FromRequest, Request};
    use serde_json::Value;
    use std::sync::atomic::{AtomicBool, Ordering};
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::{TcpListener, TcpStream};

    #[tokio::test(start_paused = true)]
    async fn a_read_the_vault_holds_past_the_limit_is_the_backend_away() {
        let vault = Vault::StandIn {
            name: "tests".to_owned(),
            items: StandIn::default(),
        };
        let Vault::StandIn { items, .. } = &vault else {
            unreachable!()
        };
        let _held = items.hold().await;
        assert!(matches!(
            read(Some(&vault), &[("mail", "password")]).await,
            Err(SecretsError::Away(line)) if line == "the vault did not answer within 20 seconds"
        ));
    }

    #[test]
    fn poll_skips_run_take_when_skills_folder_is_unread() {
        let lease = Duration::from_secs(60);
        let dir = std::env::temp_dir().join(format!("lina-skills-read-{}", Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let folder = Folder::read(&dir).unwrap();
        let _ = std::fs::remove_dir_all(&dir);
        assert!(
            Read::Needless.allows_take()
                && Read::Folder(folder).allows_take()
                && !Read::Unread.allows_take()
        );
        for (allows, claimed, elapsed, expected) in [
            (false, false, lease, false),
            (true, false, lease, true),
            (true, true, lease, false),
            (true, false, lease - Duration::from_secs(1), false),
        ] {
            assert_eq!(may_take(allows, claimed, elapsed, lease), expected);
        }
    }

    struct RejectOverLimit(usize);
    impl<S: Send + Sync> FromRequest<S> for RejectOverLimit {
        type Rejection = StatusCode;
        async fn from_request(request: Request, state: &S) -> Result<Self, StatusCode> {
            if let Some(called) = request.extensions().get::<Arc<AtomicBool>>() {
                called.store(true, Ordering::SeqCst);
            }
            Bytes::from_request(request, state)
                .await
                .map(|b| Self(b.len()))
                .map_err(|_| StatusCode::PAYLOAD_TOO_LARGE)
        }
    }

    #[tokio::test]
    async fn unauthenticated_large_put_is_rejected_before_reading_body() {
        let called = Arc::new(AtomicBool::new(false));
        async fn handler(_machine: Machine, body: RejectOverLimit) -> StatusCode {
            let _ = body.0;
            StatusCode::NO_CONTENT
        }
        let router = Router::new()
            .route(
                "/runs/{run}/artifacts/{*name}",
                put(handler).layer(DefaultBodyLimit::max(POINTER_LIMIT as usize)),
            )
            .layer(Extension(Arc::clone(&called)))
            .with_state(Store::unconnected());
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
        let path = format!("/runs/{}/artifacts/a", Uuid::new_v4());
        let length = POINTER_LIMIT as usize + 1;
        for (token, status, code) in [
            (None, StatusCode::UNAUTHORIZED, "unauthorized"),
            (
                Some("any-token"),
                StatusCode::INTERNAL_SERVER_ERROR,
                "store_error",
            ),
        ] {
            // The head promises an oversized body that is never sent: the answer can only come from a
            // server that did not wait for it, and no send can race the server closing the connection.
            let auth = token.map_or_else(String::new, |t| format!("Authorization: Bearer {t}\r\n"));
            let head = format!(
                "PUT {path} HTTP/1.1\r\nHost: {address}\r\nContent-Length: {length}\r\n{auth}Connection: close\r\n\r\n"
            );
            let mut stream = TcpStream::connect(address).await.unwrap();
            stream.write_all(head.as_bytes()).await.unwrap();
            let mut answer = Vec::new();
            tokio::time::timeout(Duration::from_secs(30), stream.read_to_end(&mut answer))
                .await
                .expect("the server waited for the body before answering")
                .unwrap();
            let answer = String::from_utf8(answer).unwrap();
            let (head, body) = answer.split_once("\r\n\r\n").unwrap();
            assert!(
                head.starts_with(&format!("HTTP/1.1 {}", status.as_u16())),
                "{head}"
            );
            let body: Value = serde_json::from_str(body).unwrap();
            assert_eq!(body["error"]["code"], code);
            assert!(!called.load(Ordering::SeqCst));
        }
    }
}
