//! Talk and automations: agent/item talk SSE, stop path, per-conversation queues, routines, and goal driver.

use std::collections::hash_map::Entry;
use std::collections::{HashMap, VecDeque};
use std::convert::Infallible;
use std::sync::Arc;
use std::time::{Duration, SystemTime};

use axum::body::Bytes;
use axum::extract::rejection::BytesRejection;
use axum::extract::{DefaultBodyLimit, Path, State};
use axum::http::{HeaderMap, StatusCode, Uri};
use axum::response::IntoResponse;
use axum::response::sse::{KeepAlive, Sse};
use axum::routing::{delete, get, post};
use axum::{Json, Router};
use futures_util::stream;
use serde::Deserialize;
use serde_json::json;
use tokio::process::Command;
use tokio::sync::broadcast;
use tokio::sync::mpsc::{self, UnboundedReceiver, UnboundedSender};
use tokio::time::Instant;
use tokio_postgres::error::SqlState;
use uuid::Uuid;

use super::gate::Device;
use super::large_files::{self, Ask, check_or_upload, store_for};
use super::{App, AppState, JsonRes, Refusal, Res, etag_hash, items, query, tagged_bytes};
use crate::goals;
use crate::goals::drive;
use crate::large_files::{Bucket, For, POINTER_LIMIT, UsingGuard};
use crate::scheduler::{self, Automation, Job, Move, RoutineId, tick};
use crate::store::{AgentId, StoreError};
use crate::talk::failure::{Cause, Failure};
use crate::talk::frames::{Delivery, Envelope, Frame};
use crate::talk::history::History;
use crate::talk::input::{self, Client, Input, Refused, Sent};
use crate::talk::references::{self, Scope};
use crate::talk::steer::Steer;
use crate::talk::{self, Admission, Opener, Said, Seen, Target, Turn};

/// Room for the `input::MAX_CHARS` characters of the text, names and targets of a message with every character escaped
/// as a surrogate pair, 12 bytes each; the route adds `input::MAX_BYTES` for the images and files.
pub(super) const MAX_BODY_BYTES: usize = 64 * 1024;
const KEEPALIVE: Duration = Duration::from_secs(10);
pub(super) const STOPS: usize = 16;
const TICK: Duration = Duration::from_secs(10);
/// The goals' rules look at the store at most this often, as the events socket sends its batches.
const GAP: Duration = Duration::from_millis(300);

const PLACE: &str = "SELECT coalesce(g.agent, i.agent), g.conversation_id
    FROM goals.items i LEFT JOIN goals.goals g ON g.conversation_id = i.conversation_id WHERE i.item_id = $1";

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct TalkRequest {
    #[serde(default)]
    parts: Vec<Sent>,
    #[serde(default)]
    after_this: bool,
    id: Option<Uuid>,
    /// The client id of an earlier message of this conversation this one tries again (lina#827).
    retry_of: Option<Uuid>,
}

/// How a message asks to be taken: behind the running turn or into it, under the id the client made or a new one,
/// and as a new try of an earlier message or not.
struct Posting {
    after_this: bool,
    id: Option<Uuid>,
    retry_of: Option<Uuid>,
}

type Waiting = (Turn, UnboundedSender<Frame>, broadcast::Receiver<AgentId>);
pub(super) type Queues = HashMap<Uuid, VecDeque<Waiting>>;

pub(super) fn routes() -> Router<Arc<App>> {
    let limit = DefaultBodyLimit::max(MAX_BODY_BYTES + input::MAX_BYTES);
    Router::new()
        .route("/agents/{agent}/talk", post(talk).layer(limit).get(history))
        .route("/agents/{agent}/talk/stop", post(stop))
        .route("/agents/{agent}/talk/references", get(references))
        .route(
            "/agents/{agent}/talk/messages/{message}/images/{position}",
            get(picture),
        )
        .route("/talk/files", post(ask_file))
        .route(
            "/goals/items/{id}/talk",
            post(item_talk).layer(limit).get(item_history),
        )
        .route("/agents/{agent}/automations", get(automations))
        .route(
            "/agents/{agent}/automations/{id}",
            delete(automation_remove),
        )
        .route(
            "/agents/{agent}/automations/{id}/pause",
            post(automation_pause),
        )
        .route(
            "/agents/{agent}/automations/{id}/resume",
            post(automation_resume),
        )
        .route("/agents/{agent}/automations/{id}/run", post(automation_run))
}

fn too_large() -> Refusal {
    Refusal::too_large(
        "image_too_large",
        format!(
            "the images and files are larger than {} MiB together",
            input::MAX_BYTES / 1024 / 1024
        ),
    )
}

fn refusal(refused: Refused) -> Refusal {
    match refused {
        Refused::Empty => Refusal::bad_request("empty_message", "message is empty"),
        Refused::TooLong => Refusal::too_large(
            "message_too_long",
            format!("message is longer than {} characters", input::MAX_CHARS),
        ),
        Refused::InvalidImage => Refusal::bad_request(
            "invalid_image",
            "each image is a data URL, data:image/<type>;base64,<data>",
        ),
        Refused::TooLarge => too_large(),
        Refused::ReferencesTooLarge { limit } => Refusal::too_large(
            "references_too_large",
            format!(
                "the references and files in the message hold more than half of the model's context window, {limit} tokens"
            ),
        ),
        Refused::InvalidFile => Refusal::bad_request(
            "invalid_file",
            format!(
                "each file is its name, its media type and either its bytes in base64, at most {} MiB, or the sha256 \
                 and size of a file of more than {} MiB and at most 5 GiB that POST /talk/files took",
                POINTER_LIMIT / 1024 / 1024,
                POINTER_LIMIT / 1024 / 1024
            ),
        ),
        Refused::InvalidReference => Refusal::bad_request(
            "invalid_reference",
            "a reference to a view names it by its id, view_ and twelve hex digits",
        ),
        Refused::InvalidForwarded => Refusal::bad_request(
            "invalid_forwarded",
            "each forwarded part names where it came from, and its date, when it has one, is RFC 3339",
        ),
        Refused::FileTooLarge => Refusal::too_large(
            "file_too_large",
            format!(
                "a file sent in the message is at most {} MiB; send a larger file to the large-file store with POST \
                 /talk/files, then name it in the message by its sha256 and size",
                POINTER_LIMIT / 1024 / 1024
            ),
        ),
        Refused::FileNotUploaded => Refusal::unprocessable(
            "file_not_uploaded",
            "the large-file store does not hold this file; ask POST /talk/files for an upload address, put the bytes there, \
             and send the message again",
        ),
        Refused::LargeFilesOff => large_files::off(),
        Refused::SizeMismatch => large_files::size_mismatch(),
        Refused::StoreFailed => large_files::unreachable(),
    }
}

async fn ask_file(State(app): AppState, Json(ask): Json<Ask>) -> Res {
    let large_files = store_for(&app, ask.size)?;
    let _pin = large_files.using(ask.sha256).await;
    match check_or_upload(large_files, Bucket::Files, &ask, For::App, "").await? {
        Some(upload) => Ok(upload),
        None => Ok(StatusCode::NO_CONTENT.into_response()),
    }
}

async fn talk(
    State(app): AppState,
    client: Client,
    Path(agent): Path<String>,
    body: Result<Bytes, BytesRejection>,
) -> Res {
    let target = Target {
        conversation: None,
        item: None,
    };
    said(&app, AgentId::new(agent), target, client, body).await
}

async fn item_talk(
    State(app): AppState,
    client: Client,
    Path(id): Path<String>,
    body: Result<Bytes, BytesRejection>,
) -> Res {
    let (item, agent, conversation) = item_place(&app, &id).await?;
    let target = Target {
        conversation,
        item: Some(item),
    };
    said(&app, agent, target, client, body).await
}

async fn item_history(State(app): AppState, Path(id): Path<String>) -> JsonRes<History> {
    let (_, agent, conversation) = item_place(&app, &id).await?;
    let services = &app.services;
    let history = match conversation {
        Some(conversation) => Some(talk::history::history_of(services, &agent, conversation).await),
        None => talk::history::history(services, &agent).await.transpose(),
    };
    match history {
        Some(history) => Ok(Json(history.map_err(Refusal::store)?)),
        None => Err(Refusal::unknown_agent(&agent)),
    }
}

async fn item_place(app: &App, id: &str) -> Result<(Uuid, AgentId, Option<Uuid>), Refusal> {
    let item = Uuid::parse_str(id).map_err(|_| items::unknown_item())?;
    let place = app
        .shared(async |tx| {
            Ok(tx
                .query_opt(PLACE, &[&item])
                .await?
                .map(|row| (AgentId::new(row.get::<_, String>(0)), row.get(1))))
        })
        .await?
        .ok_or_else(items::unknown_item)?;
    Ok((item, place.0, place.1))
}

async fn said(
    app: &Arc<App>,
    agent: AgentId,
    target: Target,
    client: Client,
    body: Result<Bytes, BytesRejection>,
) -> Res {
    // The limit admits every message the contract allows, with its images and files at the most `input::MAX_BYTES`
    // allows, so a body over it is too large whatever its parts.
    let body = body.map_err(|_| too_large())?;
    let Json(request) = Json::<TalkRequest>::from_bytes(&body).map_err(|_| {
        Refusal::bad_request(
            "invalid_talk_body",
            "the body is {\"parts\": [...]} with an optional \"after_this\" and an optional \"id\", a UUID; each part has a \"type\" of text, image, \
             screen_capture, file or reference",
        )
    })?;
    // A goal's session has no tool for views: a view is named to the agent it belongs to, in its own conversation.
    let names_view = |part: &Sent| matches!(part, Sent::Reference { kind, .. } if *kind == references::Kind::View);
    if target.item.is_some() && request.parts.iter().any(names_view) {
        return Err(Refusal::bad_request(
            "view_in_item_talk",
            "a view is named in its agent's own conversation, not in an item's",
        ));
    }
    // Before the input is taken, so the turn hears a stop sent once its request began.
    let stops = app.stops.subscribe();
    let (workdir, window) = talk::workspace(&app.services.store, &agent)
        .await
        .map_err(Refusal::store)?
        .ok_or_else(|| Refusal::unknown_agent(&agent))?;
    let scope = Scope {
        home: &app.services.home,
        workdir,
        window,
    };
    // A message the core already took is answered before its parts are read: a file it names may have grown and a
    // page may be slow since, and neither changes what was taken. A new message is checked again under the lock.
    let taken = match request.id {
        Some(id) if matches!(repeat(app, &agent, id).await?, Seen::Owner) => Some(id),
        _ => None,
    };
    let (receiver, envelope) = match taken {
        Some(id) => {
            let conversation = conversation(app, &agent, &target).await?;
            duplicate(&agent, conversation, id)
        }
        None => {
            let (input, pin) = Input::take(client, request.parts, &scope, app.large_files.as_ref())
                .await
                .map_err(refusal)?;
            let posting = Posting {
                after_this: request.after_this,
                id: request.id,
                retry_of: request.retry_of,
            };
            enqueue(app, agent, target, input, pin, posting, stops).await?
        }
    };
    let events = stream::unfold((receiver, envelope), |(mut rx, mut env)| async move {
        let frame = rx.recv().await?;
        Some((Ok::<_, Infallible>(env.seal(frame)), (rx, env)))
    });
    let keepalive = KeepAlive::new().interval(KEEPALIVE).text("keepalive");
    Ok((
        [("x-accel-buffering", "no")],
        Sse::new(events).keep_alive(keepalive),
    )
        .into_response())
}

/// Stops all turns for the agent without taking a lock or hitting the store.
async fn stop(State(app): AppState, Path(agent): Path<String>) -> StatusCode {
    let _ = app.stops.send(AgentId::new(agent));
    StatusCode::NO_CONTENT
}

/// Steers or queues a message. The lock is held from before admission to push so queue order matches `seq`, and
/// admission runs detached so a disconnect after commit still pushes the turn. The pin of a stored file moves into
/// the detached task: a client that disconnects drops `said` before the row commits, and the pin must outlive that.
async fn enqueue(
    app: &Arc<App>,
    agent: AgentId,
    target: Target,
    input: Input,
    pin: Option<UsingGuard>,
    posting: Posting,
    stops: broadcast::Receiver<AgentId>,
) -> Result<(UnboundedReceiver<Frame>, Envelope), Refusal> {
    let app = Arc::clone(app);
    tokio::spawn(async move {
        let _pin = pin;
        let mut waiting = app.waiting.lock().await;
        let conversation = conversation(&app, &agent, &target).await?;
        let session_id = conversation.to_string();
        let started = |message_id, delivery| Frame::TalkStarted {
            agent: agent.as_str().to_owned(),
            session_id: session_id.clone(),
            message_id,
            delivery,
        };
        let (frames, receiver) = mpsc::unbounded_channel();
        let id = posting.id.unwrap_or_else(Uuid::new_v4);
        if posting.id.is_some() {
            // Under the lock that orders every take, so two retries that arrive together post once.
            match repeat(&app, &agent, id).await? {
                Seen::Fresh => {}
                Seen::Owner => return Ok(duplicate(&agent, conversation, id)),
                Seen::Other => return Err(id_in_use()),
            }
        }
        let alive = waiting.contains_key(&conversation);
        // A message with a stored file is never steered: its row commits here, under the pin.
        // A new try of an earlier message is never steered: its admission checks what it names.
        if !posting.after_this && alive && !input.holds_stored_file() && posting.retry_of.is_none()
        {
            let steer = Steer {
                agent: agent.clone(),
                target,
                id,
                input,
                frames,
                stops,
            };
            talk::send(
                &steer.frames,
                started(Some(talk::opening(&agent, id)), Some(Delivery::Steered)),
            );
            let envelope = Envelope::new(session_id, id.to_string());
            app.services.steers.push(conversation, steer);
            return Ok((receiver, envelope));
        }
        let admitted = talk::admit(
            &app.services.store,
            &agent,
            target,
            id,
            &input,
            posting.retry_of,
        )
        .await;
        let turn = match admitted.map_err(|error| match posting.id {
            Some(_) if clashes(&error) => id_in_use(),
            _ => Refusal::store(error),
        })? {
            Admission::Admitted(turn) => turn,
            Admission::UnknownAgent => return Err(Refusal::unknown_agent(&agent)),
            Admission::UnknownRetry => return Err(unknown_retry()),
        };
        talk::send(
            &frames,
            started(
                Some(turn.message.clone()),
                alive.then_some(Delivery::Queued),
            ),
        );
        let envelope = Envelope::new(session_id, id.to_string());
        push(&app, &mut waiting, (turn, frames, stops));
        Ok((receiver, envelope))
    })
    .await
    .map_err(|error| {
        eprintln!("lina-core: talk admission failed: {error}");
        Refusal::new(
            StatusCode::INTERNAL_SERVER_ERROR,
            "talk_admission_failed",
            "talk admission failed",
        )
    })?
}

/// The conversation a message goes to: the one its target names, or the agent's own.
async fn conversation(app: &App, agent: &AgentId, target: &Target) -> Result<Uuid, Refusal> {
    match target.conversation {
        Some(conversation) => Ok(conversation),
        None => talk::conversation(&app.services.store, agent)
            .await
            .map_err(Refusal::store)?
            .ok_or_else(|| Refusal::unknown_agent(agent)),
    }
}

/// The answer to a repeat of a message the core already took: its message id, marked duplicate, and the end.
fn duplicate(
    agent: &AgentId,
    conversation: Uuid,
    id: Uuid,
) -> (UnboundedReceiver<Frame>, Envelope) {
    let (frames, receiver) = mpsc::unbounded_channel();
    let session_id = conversation.to_string();
    let started = Frame::TalkStarted {
        agent: agent.as_str().to_owned(),
        session_id: session_id.clone(),
        message_id: Some(talk::opening(agent, id)),
        delivery: Some(Delivery::Duplicate),
    };
    talk::end_frames(&frames, started);
    (receiver, Envelope::new(session_id, id.to_string()))
}

/// Where a client-made id stands for this agent: in memory as a steer that waits, then in the store.
async fn repeat(app: &App, agent: &AgentId, id: Uuid) -> Result<Seen, Refusal> {
    match app.services.steers.holder(id) {
        Some(holder) if holder == *agent => Ok(Seen::Owner),
        Some(_) => Ok(Seen::Other),
        None => talk::seen(&app.services.store, agent, id)
            .await
            .map_err(Refusal::store),
    }
}

fn unknown_retry() -> Refusal {
    Refusal::conflict(
        "retry_of_unknown",
        "retry_of names no message of yours in this conversation; send it without retry_of as a new message",
    )
}

fn id_in_use() -> Refusal {
    Refusal::conflict(
        "id_in_use",
        "this id already names a turn or a message of something else; make a new id for a new message",
    )
}

/// A turn of another agent holds the id, which row-level security hides from the lookup.
fn clashes(error: &StoreError) -> bool {
    matches!(error, StoreError::Postgres(error) if error.code() == Some(&SqlState::UNIQUE_VIOLATION))
}

fn push(app: &Arc<App>, waiting: &mut Queues, turn: Waiting) {
    let conversation = turn.0.conversation;
    match waiting.entry(conversation) {
        Entry::Occupied(mut queue) => queue.get_mut().push_back(turn),
        Entry::Vacant(entry) => {
            entry.insert(VecDeque::from([turn]));
            tokio::spawn(work(Arc::clone(app), conversation));
        }
    }
}

/// Queues a turn that has no client reading its SSE frames.
pub(super) fn push_quiet(app: &Arc<App>, waiting: &mut Queues, turn: Turn) {
    let (frames, _) = mpsc::unbounded_channel();
    push(app, waiting, (turn, frames, app.stops.subscribe()));
}

pub(super) async fn routines(app: Arc<App>) {
    let mut interval = tokio::time::interval(TICK);
    loop {
        interval.tick().await;
        for job in tick::jobs(&app.services.store, SystemTime::now().into()).await {
            match job {
                Job::Keep => keep(&app),
                // The refine loop runs it, so no refiner runs twice at once.
                Job::Nightly => app.night.notify_one(),
            }
        }
        let mut waiting = app.waiting.lock().await;
        for turn in tick::tick(&app.services.store, SystemTime::now().into()).await {
            push_quiet(&app, &mut waiting, turn);
        }
    }
}

fn keep(app: &Arc<App>) {
    let Some(spool) = app.spool.clone() else {
        return;
    };
    let app = Arc::clone(app);
    tokio::spawn(async move {
        let ended = match std::env::current_exe() {
            Ok(core) => Command::new(core).arg("keep").arg(&spool).output().await,
            Err(error) => Err(error),
        };
        match ended {
            Ok(output) => {
                eprint!("{}", String::from_utf8_lossy(&output.stdout));
                eprint!("{}", String::from_utf8_lossy(&output.stderr));
                if !output.status.success() {
                    eprintln!("lina-core: the keep job ended with {}", output.status);
                }
            }
            Err(error) => eprintln!("lina-core: the keep job did not start: {error}"),
        }
        app.services.refine.notify_one();
    });
}

pub(super) async fn goals(app: Arc<App>) {
    let store = &app.services.store;
    let mut commits = store.subscribe();
    let mut interval = tokio::time::interval(TICK);
    let mut passed = None;
    let mut looked = Instant::now();
    loop {
        let ticked = tokio::select! {
            _ = interval.tick() => true,
            _ = commits.changed() => false,
        };
        // The commits of one step of a turn come close together, so they are looked at once.
        tokio::time::sleep_until(looked + GAP).await;
        looked = Instant::now();
        let last = store.last_event().await.ok();
        if !ticked && last.is_some() && last == passed {
            continue;
        }
        passed = last;
        let mut waiting = app.waiting.lock().await;
        let (turns, says) = drive::pass(store, app.services.forge.is_some()).await;
        for turn in turns {
            push_quiet(&app, &mut waiting, turn);
        }
        // Phrase/tell run detached after dropping the lock so model calls do not stall admission.
        drop(waiting);
        for say in says {
            let app = Arc::clone(&app);
            tokio::spawn(async move { drive::phrase(&app.services, say).await });
        }
        for owed in drive::owed(store).await {
            let app = Arc::clone(&app);
            tokio::spawn(async move { drive::tell(&app.services, owed).await });
        }
    }
}

/// The turn that ended last. Its stream stays open until the check of what it left unanswered is done, so a client
/// that reads it to the end finds the conversation free or the extra turn already queued (lina#599).
struct Ended {
    agent: AgentId,
    turn: Uuid,
    stream: UnboundedSender<Frame>,
    owed: Option<bool>,
}

async fn work(app: Arc<App>, conversation: Uuid) {
    let mut ended: Option<Ended> = None;
    loop {
        let mut waiting = app.waiting.lock().await;
        let next = match waiting.get_mut(&conversation).and_then(VecDeque::pop_front) {
            Some(next) => next,
            None => match app.services.steers.pop(conversation) {
                Some(steer) => match open(&app, steer).await {
                    Some(next) => next,
                    None => continue,
                },
                None => match ended.take() {
                    // The check reads the store with every conversation's queue open; this one's entry stays, so a
                    // message that comes in meanwhile is the next turn and carries what awaits.
                    Some(Ended {
                        agent,
                        turn,
                        stream,
                        owed: None,
                    }) => {
                        drop(waiting);
                        let owed =
                            talk::awaiting::owed(&app.services.store, &agent, conversation, turn)
                                .await;
                        ended = Some(Ended {
                            agent,
                            turn,
                            stream,
                            owed: Some(owed),
                        });
                        continue;
                    }
                    // Nothing came in since the check: the extra turn is queued under the lock, so no message the
                    // person sends meanwhile is stored before it and left unseen by it (lina#599).
                    Some(Ended {
                        agent,
                        turn,
                        stream: _open,
                        owed: Some(true),
                    }) => match more(&app, conversation, (agent, turn)).await {
                        Some(next) => next,
                        None => {
                            waiting.remove(&conversation);
                            return;
                        }
                    },
                    rest => {
                        waiting.remove(&conversation);
                        drop(rest);
                        return;
                    }
                },
            },
        };
        drop(waiting);
        drop(ended.take());
        ended = Some(turn(&app, next).await);
    }
}

/// Runs one turn of the conversation.
async fn turn(app: &App, (turn, frames, stops): Waiting) -> Ended {
    let ended = Ended {
        agent: turn.agent.clone(),
        turn: turn.id,
        stream: frames.clone(),
        owed: None,
    };
    let stop = stopped(stops, turn.agent.clone());
    talk::run::run(&app.services, &app.engine, turn, frames, stop).await;
    // However the turn ended, its rows may make a summary due; the loop runs beside this task, never in it.
    app.services.refine.notify_one();
    ended
}

/// The turn for the person's messages the turn that just ended left without a reply (lina#599), run with no client
/// reading its frames.
async fn more(app: &App, conversation: Uuid, (agent, ended): (AgentId, Uuid)) -> Option<Waiting> {
    let turn = talk::awaiting::extra(&app.services.store, &agent, conversation, ended).await?;
    let (frames, _) = mpsc::unbounded_channel();
    Some((turn, frames, app.stops.subscribe()))
}

async fn open(app: &App, steer: Steer) -> Option<Waiting> {
    let admitted = talk::admit(
        &app.services.store,
        &steer.agent,
        steer.target,
        steer.id,
        &steer.input,
        None,
    )
    .await;
    let failure = match admitted {
        Ok(Admission::Admitted(turn)) => return Some((turn, steer.frames, steer.stops)),
        Ok(Admission::UnknownAgent | Admission::UnknownRetry) => {
            let text = format!("no agent {}", steer.agent.as_str());
            eprintln!("lina-core: {text}");
            Failure {
                cause: Cause::Store,
                text,
            }
        }
        Err(error) => Failure::store(error),
    };
    talk::end_frames(&steer.frames, Frame::Error(failure));
    None
}

async fn stopped(mut stops: broadcast::Receiver<AgentId>, agent: AgentId) {
    while stops.recv().await.is_ok_and(|stopped| stopped != agent) {}
}

/// A message's picture never changes, so the browser may keep it for as long as it keeps an agent's avatar.
const PICTURE_CACHE: &str = "private, max-age=3600";

async fn picture(
    State(app): AppState,
    Path((agent, message, position)): Path<(String, String, String)>,
    headers: HeaderMap,
) -> Res {
    let missing =
        || Refusal::not_found("unknown_image", "no such picture in this agent's messages");
    let position = position.parse().map_err(|_| missing())?;
    let agent = AgentId::new(agent);
    let picture = talk::picture::of(&app.services.store, &agent, &message, position)
        .await
        .map_err(Refusal::store)?
        .ok_or_else(missing)?;
    Ok(tagged_bytes(
        &headers,
        etag_hash(picture.bytes.as_slice()),
        picture.media,
        picture.bytes,
        Some(PICTURE_CACHE),
    ))
}

async fn references(State(app): AppState, Path(agent): Path<String>, uri: Uri) -> JsonRes {
    let agent = AgentId::new(agent);
    let (workdir, _) = talk::workspace(&app.services.store, &agent)
        .await
        .map_err(Refusal::store)?
        .ok_or_else(|| Refusal::unknown_agent(&agent))?;
    let q = query(&uri, "q").unwrap_or_default();
    let home = app.services.home.clone();
    let files = match workdir {
        Some(workdir) => {
            tokio::task::spawn_blocking(move || references::files(&workdir, &home, &q))
                .await
                .unwrap_or_default()
        }
        None => Vec::new(),
    };
    Ok(Json(
        json!({"files": files.iter().map(|path| json!({"path": path})).collect::<Vec<_>>()}),
    ))
}

async fn history(State(app): AppState, Path(agent): Path<String>) -> JsonRes<History> {
    let agent = AgentId::new(agent);
    talk::history::history(&app.services, &agent)
        .await
        .map_err(Refusal::store)?
        .map(Json)
        .ok_or_else(|| Refusal::unknown_agent(&agent))
}

fn unknown_automation() -> Refusal {
    Refusal::not_found(
        "unknown_automation",
        "the agent has no automation with this id",
    )
}

fn routine(id: &str) -> Result<RoutineId, Refusal> {
    Uuid::parse_str(id)
        .map(RoutineId)
        .map_err(|_| unknown_automation())
}

async fn automations(State(app): AppState, Path(agent): Path<String>) -> JsonRes {
    let agent = AgentId::new(agent);
    let automations = app
        .shared(async |tx| {
            if !goals::agent_served(tx, &agent).await? {
                return Ok(Err(Refusal::unknown_agent(&agent)));
            }
            Ok(Ok(scheduler::automations(tx, &agent).await?))
        })
        .await??;
    Ok(Json(json!({"automations": automations})))
}

async fn move_automation(app: &App, agent: String, id: &str, change: Move) -> JsonRes<Automation> {
    let (agent, id) = (AgentId::new(agent), routine(id)?);
    let line = app
        .shared(async |tx| {
            if !goals::agent_served(tx, &agent).await? {
                return Ok(Err(Refusal::unknown_agent(&agent)));
            }
            if scheduler::automation(tx, &agent, id).await?.is_none() {
                return Ok(Err(unknown_automation()));
            }
            scheduler::routine_move(tx, &agent, id, change, SystemTime::now().into()).await?;
            Ok(scheduler::automation(tx, &agent, id)
                .await?
                .ok_or_else(unknown_automation))
        })
        .await??;
    Ok(Json(line))
}

async fn automation_pause(
    State(app): AppState,
    _device: Device,
    Path((agent, id)): Path<(String, String)>,
) -> JsonRes<Automation> {
    move_automation(&app, agent, &id, Move::Pause).await
}

async fn automation_resume(
    State(app): AppState,
    _device: Device,
    Path((agent, id)): Path<(String, String)>,
) -> JsonRes<Automation> {
    move_automation(&app, agent, &id, Move::Resume).await
}

async fn automation_remove(
    State(app): AppState,
    _device: Device,
    Path((agent, id)): Path<(String, String)>,
) -> Res<StatusCode> {
    let (agent, id) = (AgentId::new(agent), routine(&id)?);
    app.shared(async |tx| {
        if !goals::agent_served(tx, &agent).await? {
            return Ok(Err(Refusal::unknown_agent(&agent)));
        }
        let moved =
            scheduler::routine_move(tx, &agent, id, Move::Remove, SystemTime::now().into()).await?;
        Ok(moved.then_some(()).ok_or_else(unknown_automation))
    })
    .await??;
    Ok(StatusCode::NO_CONTENT)
}

async fn automation_run(
    State(app): AppState,
    _device: Device,
    Path((agent, id)): Path<(String, String)>,
) -> JsonRes<Automation> {
    let (agent, id) = (AgentId::new(agent), routine(&id)?);
    let (turn_id, mut waiting) = (Uuid::new_v4(), app.waiting.lock().await);
    let (line, turn) = app
        .scoped(&agent, async |tx| {
            let Some(row) = crate::talk::agent(tx, &agent).await? else {
                return Ok(Err(Refusal::unknown_agent(&agent)));
            };
            let Some((conversation, prompt)) =
                scheduler::routine_run(tx, &agent, id, turn_id, SystemTime::now().into()).await?
            else {
                return Ok(Err(unknown_automation()));
            };
            let line = scheduler::automation(tx, &agent, id)
                .await?
                .expect("a routine that fired is listed");
            let turn = crate::talk::queue(
                tx,
                &agent,
                &row,
                conversation,
                turn_id,
                Said::Core(Opener::Routine, &prompt),
                None,
            )
            .await?;
            Ok(Ok((line, turn)))
        })
        .await??;
    push_quiet(&app, &mut waiting, turn);
    Ok(Json(line))
}
