//! Running a conversation's turn on the engine (docs/core/engine.md).

use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::pin::pin;
use std::time::{Duration, SystemTime};
use std::{fs, future, iter, mem};

use chrono::NaiveDate;
use futures_util::StreamExt as _;
use futures_util::future::BoxFuture;
use futures_util::stream::FuturesUnordered;
use serde_json::{Map, Value, json};
use tokio::sync::mpsc::{UnboundedReceiver, UnboundedSender};
use tokio::time::Instant;
use tokio_postgres::Row;
use tokio_postgres::types::Json;
use uuid::Uuid;

use super::repeats::{self, Repeats};
use super::{Kind, Turn, compact, end_frames, send, steer, subagent};
use crate::events;
use crate::goals::session;
use crate::host::Host;
use crate::memory::sources::{self, Held, Original};
use crate::model::{self, Call, Part, Purpose};
use crate::permissions::redact;
use crate::permissions::{keep, policy};
use crate::prompt;
use crate::services::{AppTools, Services};
use crate::skills;
use crate::store::{STORE_FAILED, StoreError, Transaction};
use crate::talk::failure::{self, Cause, Failure};
use crate::talk::frames::{Frame, Step, ToolCall};
use crate::talk::running::Running;
use crate::talk::split::{Piece, Splitter};
use crate::tools::{Needs, Tools, secrets};
use crate::wire::before;
use crate::wire::frame::{
    self, Body, CommandEnv, Effort, McpServer, Open, Outcome, Tier, UnknownEffort, Usage, When,
    Words,
};
use crate::wire::kept;
use crate::wire::lines::{self, Derived, Rows};
use crate::wire::pump::{Handle, Launch, Report};
use crate::wire::servers::{self, Access, Granted};
use crate::wire::session::{End, Event};

pub struct Engine {
    pub program: PathBuf,
    pub home: PathBuf,
}

const SETUP: &str =
    "SELECT turns.model, turns.reasoning_effort, agents.workdir, agents.context_window, agents.role,
        conversations.system_prompt, agents.timezone,
        to_char(now() AT TIME ZONE agents.timezone, 'YYYY-MM-DD'), (SELECT name FROM world.person),
        EXISTS (SELECT FROM talk.messages WHERE uid = $2 AND speaker = 'owner'), agents.mcp_servers,
        EXISTS (SELECT FROM talk.messages WHERE uid = $2 AND native ? 'awaiting')
    FROM talk.turns JOIN talk.conversations USING (conversation_id)
        JOIN world.agents ON agents.agent_id = turns.agent_id
    WHERE turns.turn_id = $1";
const OPENING: &str = "SELECT message_id, content, native->'parts' FROM talk.messages WHERE turn_id = $1 AND role = 'user' ORDER BY message_id";
const SEQ: &str = "SELECT seq FROM talk.turns WHERE turn_id = $1";
/// The first call of a turn that read outside text marks it (lina#575).
const OUTSIDE: &str = "UPDATE talk.turns SET outside_tool = $2, outside_call = $3
     WHERE turn_id = $1 AND outside_call IS NULL";
const NOTES: &str = "SELECT content FROM talk.messages
    WHERE turn_id = $1 AND message_id > $2 AND native ?| array['skills', 'note'] ORDER BY message_id";
const GOAL_WORK: &str = "This call did not run: a goal session never does the work itself. Hand the work to a worker \
                         with plan.";
pub(super) const NO_OWN_TOOLS: &str = "This tool is not available here.";
const READ_ROW: &str = "SELECT message_id FROM talk.messages
    WHERE turn_id = $1 AND role = 'tool' AND tool_call_id = $2 ORDER BY message_id DESC LIMIT 1";
const SAID: &str = "SELECT uid, content FROM talk.messages
    WHERE turn_id = $1 AND role = 'assistant' AND content <> '' ORDER BY message_id";

const WAITS: [Duration; 2] = [Duration::from_secs(2), Duration::from_secs(4)];
/// How long a stopped engine may take to settle before the core ends it, so a stop ends the turn within 5 s
/// whatever the engine still has to write or abort (lina#286).
const SETTLE: Duration = Duration::from_secs(1);
/// The most of an answer's text the engine persists (`MAX_PERSIST_CHARS` in its session persistence); an answer the
/// core writes for a stopped engine keeps no more, so the write stays inside the stop's bound.
const KEPT_CHARS: usize = 500_000;
const PREVIEW: usize = 120;
const ENGINE_TOOLS: [(&str, Step, &str); 9] = [
    ("web_search", Step::SearchingTheWeb, "query"),
    ("bash", Step::RunningACommand, "command"),
    ("read", Step::ReadingAFile, "path"),
    ("ls", Step::ReadingAFile, "path"),
    ("grep", Step::ReadingAFile, "pattern"),
    ("glob", Step::ReadingAFile, "path"),
    ("find", Step::ReadingAFile, "query"),
    ("edit", Step::WritingAFile, "path"),
    ("write", Step::WritingAFile, "path"),
];

#[derive(Clone, Copy, PartialEq, Eq)]
enum Course {
    Running,
    /// Stopped by the person; the engine has until then to settle before it is ended (lina#286).
    Stopping(Instant),
}

type Cover<'a> = BoxFuture<'a, Result<bool, StoreError>>;
type Heard = Result<Option<String>, StoreError>;

enum Length<'a> {
    Idle,
    Long,
    Covering { cover: Cover<'a>, kept: Vec<Answer> },
    Holding,
    Refused { cover: Cover<'a>, outcome: Outcome },
}

impl Length<'_> {
    async fn covered(&mut self) -> Result<bool, StoreError> {
        match self {
            Self::Covering { cover, .. } | Self::Refused { cover, .. } => cover.await,
            Self::Idle | Self::Long | Self::Holding => future::pending().await,
        }
    }
}

enum Ended {
    Completed,
    Failed(Failure),
    Stopped,
}

fn fail(cause: Cause, text: impl Into<String>) -> Failure {
    Failure {
        cause,
        text: text.into(),
    }
}

fn take_heard(heard: &mut Vec<String>, text: &str) -> bool {
    match heard.iter().position(|t| t == text) {
        Some(i) => {
            heard.swap_remove(i);
            true
        }
        None => false,
    }
}

fn preview(command: &str) -> String {
    let masked = redact::file_content(command, true);
    let line = masked.lines().next().unwrap_or_default();
    match line.char_indices().nth(PREVIEW) {
        Some((end, _)) => format!("{}…", &line[..end]),
        None => line.to_owned(),
    }
}

#[derive(Default)]
pub(crate) struct Retries {
    tried: usize,
    spoke: Option<String>,
    heard: bool,
    stripped: bool,
}

impl Retries {
    pub(crate) fn piece(&mut self, answer: &str, text: &str) {
        if !text.is_empty() {
            self.spoke = Some(answer.to_owned());
        }
    }

    pub(crate) fn usage(&mut self, usage: &Usage) {
        self.heard = self.spoke.as_deref() == Some(usage.started_at.to_string().as_str());
        if !usage.failed {
            self.tried = 0;
        }
    }

    fn without_images(&mut self, outcome: &Outcome) -> bool {
        let refused = !self.stripped
            && !self.heard
            && matches!(outcome, Outcome::Failed(f) if f.model_call
                && f.images
                && matches!(f.status, Some(400..=407 | 409..=499))
                && !too_long(f));
        self.stripped |= refused;
        refused
    }

    pub(crate) fn wait(&mut self, outcome: &Outcome) -> Option<Duration> {
        let after = match outcome {
            Outcome::RateLimited {
                retry_after,
                model_call: true,
                ..
            } => *retry_after,
            Outcome::Failed(f)
                if f.model_call && matches!(f.status, None | Some(408 | 500..=599)) =>
            {
                f.retry_after
            }
            _ => return None,
        };
        if self.heard {
            return None;
        }
        let wait = *WAITS.get(self.tried)?;
        let delay = match after {
            Some(a) => (a <= WAITS[WAITS.len() - 1]).then_some(a)?,
            None => wait,
        };
        self.tried += 1;
        Some(delay)
    }
}

enum Answer {
    Result {
        id: String,
        text: String,
        is_error: bool,
        note: Option<String>,
    },
    Verdict {
        id: String,
        call: String,
        verdict: frame::Verdict,
        note: Option<String>,
    },
}

/// What the count of repeats lets a call do.
enum Gate {
    Open(Option<String>),
    Shut { reason: String, ends: bool },
}

/// A block says why in its reason, so the note joins it there.
fn noted(verdict: frame::Verdict, note: Option<String>) -> (frame::Verdict, Option<String>) {
    match (verdict, note) {
        (frame::Verdict::Block { reason }, Some(note)) => (
            frame::Verdict::Block {
                reason: format!("{reason}\n{note}"),
            },
            None,
        ),
        pair => pair,
    }
}

struct Setup {
    kind: Kind,
    said: Words,
    model: String,
    effort: String,
    /// The folder the terminal starts in ([`folder`]).
    folder: PathBuf,
    window: i32,
    role: String,
    prompt: String,
    timezone: String,
    talk: bool,
    /// The turn follows messages no reply has followed, and it ends with no words when nothing needs an answer.
    awaiting: bool,
    notes: String,
    mcp: Vec<String>,
    servers: Vec<McpServer>,
}

struct Stream<'a> {
    frames: &'a UnboundedSender<Frame>,
    running: &'a Running,
    turn: &'a Turn,
    talk: bool,
    scope: Option<Uuid>,
    answer: Option<Answering>,
    started: HashSet<String>,
    calls: HashMap<String, Shown>,
    /// The text sent of each answer whose line has not yet been read, by the engine's answer id (lina#286).
    said: HashMap<String, String>,
    /// After a stop, the lines read since; a stopped stream sends no more of an answer.
    late: Option<Vec<String>>,
}

/// Where a tool call stands on the stream. The engine asks the core before it runs one of its tools, and a call the core
/// blocks or turns into a card never runs, so the stream does not show it as started until the core allows it.
enum Shown {
    /// Seen on a line of the answer, the verdict not in.
    Held(ToolCall),
    /// Shown as started, and not ended.
    Open(ToolCall),
    /// Allowed before the line that holds it came.
    Allowed,
    /// Blocked or carded: shows nothing, started or ended.
    Refused,
}

struct Answering {
    id: String,
    splitter: Splitter,
    bubbles: usize,
}

pub(crate) fn tool_call(tools: &Tools, call: &Call) -> ToolCall {
    let args: Value = serde_json::from_str(&call.arguments).unwrap_or(Value::Null);
    let (preview, step) = match ENGINE_TOOLS.iter().find(|(n, ..)| *n == call.name) {
        // `read` takes a web address as well as a file (lina#686).
        Some(("read", ..))
            if args["path"]
                .as_str()
                .is_some_and(|p| p.starts_with("https://") || p.starts_with("http://")) =>
        {
            (
                args["path"].as_str().map(preview).unwrap_or_default(),
                Step::ReadingAPage,
            )
        }
        Some((_, step, key)) => (args[*key].as_str().map(preview).unwrap_or_default(), *step),
        None => (
            tools.preview(&call.name, &args),
            tools.step(&call.name, &args),
        ),
    };
    ToolCall {
        call_id: call.id.clone(),
        tool_name: call.name.clone(),
        preview,
        step,
    }
}

impl<'a> Stream<'a> {
    fn new(frames: &'a UnboundedSender<Frame>, running: &'a Running, turn: &'a Turn) -> Self {
        Self {
            frames,
            running,
            turn,
            talk: false,
            scope: None,
            answer: None,
            started: HashSet::new(),
            calls: HashMap::new(),
            said: HashMap::new(),
            late: None,
        }
    }

    fn late(&mut self, line: String) {
        if let Some(late) = &mut self.late {
            late.push(line);
        }
    }

    /// Ends the open answer with what it has sent, so the stored reply can be made to match it.
    fn stop(&mut self) {
        if self.late.is_none() {
            let open = self.answer.take();
            self.finish_answer(open, false);
            self.late = Some(Vec::new());
        }
    }

    fn finish_answer(&mut self, answer: Option<Answering>, tools_follow: bool) {
        if let Some(Answering {
            id,
            splitter,
            mut bubbles,
        }) = answer
        {
            self.send(&id, &mut bubbles, splitter.finish(tools_follow));
        }
    }

    fn piece(&mut self, answer: String, text: &str) {
        if self.late.is_some() {
            return;
        }
        let text = text.replace('\0', "");
        self.said.entry(answer.clone()).or_default().push_str(&text);
        let mut open = match self.answer.take() {
            Some(open) if open.id == answer => open,
            earlier => {
                self.finish_answer(earlier, false);
                Answering {
                    id: answer,
                    splitter: Splitter::new(self.talk),
                    bubbles: 0,
                }
            }
        };
        let pieces = open.splitter.push(&text);
        self.send(&open.id, &mut open.bubbles, pieces);
        self.answer = Some(open);
    }

    fn line(&mut self, line: &str, tools: &Tools) {
        if let Some(late) = &mut self.late {
            late.push(line.to_owned());
        }
        let rows = lines::derive(line, Some(self.talk));
        let (mut calls, mut answer) = (Vec::new(), false);
        for row in &rows {
            match row {
                Derived::Assistant {
                    id, calls: made, ..
                } => {
                    if self.late.is_none() {
                        self.said.remove(id);
                        self.running.stored(self.turn.conversation, id);
                    }
                    answer = true;
                    calls.extend(made);
                }
                Derived::Tool {
                    call_id,
                    failed,
                    found,
                    ..
                } => match self.calls.remove(call_id) {
                    Some(Shown::Open(call)) => {
                        send(
                            self.frames,
                            Frame::ToolEnded {
                                call,
                                failed: *failed,
                                found: found.clone(),
                            },
                        );
                    }
                    // The engine ended it without asking (a tool it does not have), so it shows as it always did.
                    Some(Shown::Held(call)) => {
                        send(self.frames, Frame::ToolStarted(call.clone()));
                        send(
                            self.frames,
                            Frame::ToolEnded {
                                call,
                                failed: *failed,
                                found: found.clone(),
                            },
                        );
                    }
                    _ => {}
                },
            }
        }
        if !answer {
            return;
        }
        let answer = self.answer.take();
        self.finish_answer(answer, !calls.is_empty());
        for call in calls {
            let call = tool_call(tools, call);
            let id = call.call_id.clone();
            let state = match self.calls.remove(&id) {
                Some(Shown::Refused) => Shown::Refused,
                Some(Shown::Allowed) => self.start(call),
                _ if tools.hosts(&call.tool_name) => self.start(call),
                _ => Shown::Held(call),
            };
            self.calls.insert(id, state);
        }
    }

    fn start(&self, call: ToolCall) -> Shown {
        send(self.frames, Frame::ToolStarted(call.clone()));
        Shown::Open(call)
    }

    /// The core's first verdict on a call decides whether it starts. A later ask on a call that runs is the search gate
    /// leaving files out of it, not a refusal of the call.
    fn verdict(&mut self, id: &str, allowed: bool) {
        let state = match (self.calls.remove(id), allowed) {
            (Some(Shown::Held(call)), true) => self.start(call),
            (None, true) => Shown::Allowed,
            (None | Some(Shown::Held(_)), false) => Shown::Refused,
            (Some(later), _) => later,
        };
        self.calls.insert(id.to_owned(), state);
    }

    fn send(&mut self, answer: &str, bubbles: &mut usize, pieces: Vec<Piece>) {
        let answer = &lines::named(self.scope, answer);
        for piece in pieces {
            let frame = match piece {
                Piece::Start => {
                    let id = lines::uid(&self.turn.agent, self.turn.conversation, answer, *bubbles);
                    *bubbles += 1;
                    self.started.insert(id.clone());
                    if self.scope.is_none() {
                        self.running
                            .start(self.turn.conversation, answer, id.clone());
                    }
                    msg_started(id)
                }
                Piece::Text(delta) => {
                    let message_id = lines::uid(
                        &self.turn.agent,
                        self.turn.conversation,
                        answer,
                        bubbles.saturating_sub(1),
                    );
                    self.running
                        .add(self.turn.conversation, &message_id, &delta);
                    Frame::AssistantDelta { message_id, delta }
                }
            };
            send(self.frames, frame);
        }
    }
}

pub async fn run(
    services: &Services,
    engine: &Engine,
    turn: Turn,
    frames: UnboundedSender<Frame>,
    stop: impl Future<Output = ()>,
) {
    let mut stop = pin!(stop);
    let started = tokio::select! {
        biased;
        () = &mut stop => None,
        started = async {
            send(&frames, Frame::RunStarted { content: turn.content.clone() });
            start(services, engine, &turn, &frames).await
        } => Some(started),
    };
    let mut stream = Stream::new(&frames, &services.running, &turn);
    let (mut usage, mut stderr, mut said, mut kept) = (None, String::new(), None, None);
    let ended = match started {
        None => Ended::Stopped,
        Some(Err(failure)) => Ended::Failed(failure),
        Some(Ok((setup, tools, servers, handle, mut reports, base))) => {
            if setup.awaiting {
                handle.may_end_empty();
            }
            handle.say(setup.said.clone(), When::Now, Some(setup.notes.clone()));
            stream.talk = setup.talk;
            stream.scope = (setup.kind == Kind::Goal).then_some(turn.id);
            let scratch = (setup.kind == Kind::App).then(|| {
                let f = secrets::scratch(&services.home, turn.conversation);
                fs::canonicalize(&f).unwrap_or(f)
            });
            let host = Host {
                store: &services.store,
                agent: &turn.agent,
                conversation: turn.conversation,
                turn: turn.id,
                tools,
                workdir: setup.folder.clone(),
                home: services.home.clone(),
                servers,
                scratch,
                role: setup.role.clone(),
                settling: std::sync::Mutex::default(),
            };
            let mut c = Conversing {
                services,
                engine,
                turn: &turn,
                setup,
                handle,
                reports,
                base,
                stream: &mut stream,
                steered: Vec::new(),
                usage: &mut usage,
                reads: HashMap::new(),
                repeats: Repeats::default(),
                repeated: None,
            };
            let ended = match (c.converse(&host, stop).await, c.repeated.take()) {
                (Ended::Stopped, Some(failure)) => Ended::Failed(failure),
                (ended, _) => ended,
            };
            if c.setup.kind == Kind::App {
                let opening = Words {
                    text: format!("{}\n\n{}", c.setup.notes, c.setup.said.text),
                    images: c.setup.said.images,
                };
                said = Some((c.base, iter::once(opening).chain(c.steered).collect()));
            }
            if matches!(ended, Ended::Failed(_)) {
                stderr = c.handle.stderr();
            }
            let stopped = matches!(ended, Ended::Stopped);
            if stopped {
                let rows = Rows {
                    turn: turn.id,
                    blank: c.setup.talk,
                    fresh: c.setup.kind == Kind::Goal,
                };
                kept = Some((rows, c.setup.model.clone()));
            }
            // Drain engine reports before closing host/ending turn so trailing lines land in store.
            drop(c.handle);
            reports = c.reports;
            // A stopped turn that ended before it read the stop's place among the reports sends what came before it.
            while let Some(report) = reports.recv().await {
                match report {
                    Report::Event(Event::Stopped) => c.stream.stop(),
                    Report::Event(Event::Piece { answer, text }) if stopped => {
                        c.stream.piece(answer, &text)
                    }
                    Report::Event(Event::Line(line)) if stopped && c.stream.late.is_none() => {
                        c.stream.line(&line, &host.tools);
                    }
                    Report::Event(Event::Line(line)) => c.stream.late(line),
                    _ => {}
                }
            }
            if stopped {
                c.stream.stop();
            }
            host.close().await;
            ended
        }
    };
    if !matches!(ended, Ended::Completed) {
        for call in stream.calls.into_values() {
            if let Shown::Open(call) = call {
                send(
                    &frames,
                    Frame::ToolEnded {
                        call,
                        failed: true,
                        found: None,
                    },
                );
            }
        }
    }
    match ended {
        Ended::Completed => completed(services, &turn, &frames, &stream.started, usage).await,
        Ended::Failed(failure) => {
            carry(services, &turn, said, false).await;
            let tail = if stderr.is_empty() {
                String::new()
            } else {
                format!("\nthe engine's last standard error:\n{stderr}")
            };
            eprintln!(
                "lina-core: turn {} failed on the engine ({}): {}{tail}",
                turn.id,
                failure.cause.name(),
                failure.text
            );
            super::fail(&services.store, &turn, &failure).await;
            end_frames(&frames, Frame::Error(failure));
        }
        Ended::Stopped => {
            if let (Some((rows, model)), Some(late)) = (kept, stream.late) {
                // Bounded like the engine's own lines after a stop, so a stalled store never holds up a stop (lina#477).
                let keep = keep_said(services, &turn, rows, &model, late, stream.said);
                if tokio::time::timeout(kept::STOPPED_KEEP, keep)
                    .await
                    .is_err()
                {
                    eprintln!("lina-core: a stopped answer the store held past a stop is not kept");
                }
            }
            carry(services, &turn, said, true).await;
            let last = interrupt(services, &turn).await;
            end_frames(&frames, Frame::RunCancelled { message_id: last });
        }
    }
    services.running.ended(turn.conversation);
}

async fn start(
    services: &Services,
    engine: &Engine,
    turn: &Turn,
    frames: &UnboundedSender<Frame>,
) -> Result<
    (
        Setup,
        Tools,
        BTreeMap<String, Access>,
        Handle,
        UnboundedReceiver<Report>,
        usize,
    ),
    Failure,
> {
    let mut setup = turn
        .scoped(&services.store, async |tx| setup(tx, services, turn).await)
        .await
        .map_err(Failure::store)?;
    let mut base = 0;
    if setup.kind == Kind::App {
        if let Some(prompt) = compact::compact(services, turn)
            .await
            .map_err(Failure::store)?
        {
            setup.prompt = prompt;
        }
        let session = turn.session();
        base = turn
            .scoped(&services.store, async |tx| lines::count(tx, &session).await)
            .await
            .map_err(Failure::store)?;
    }
    let tools = Tools::host(&Needs {
        agent: &turn.agent,
        conversation: turn.conversation,
        frames,
        kind: setup.kind,
        role: &setup.role,
        services,
        turn,
    });
    let granted = match setup.kind {
        Kind::App => servers::read(&services.home, &setup.mcp),
        Kind::Goal => Granted::default(),
    };
    setup.servers = granted.servers;
    let (handle, reports) = launch(services, engine, turn, &setup, &tools, base).await?;
    Ok((setup, tools, granted.access, handle, reports, base))
}

async fn launch(
    services: &Services,
    engine: &Engine,
    turn: &Turn,
    setup: &Setup,
    tools: &Tools,
    base: usize,
) -> Result<(Handle, UnboundedReceiver<Report>), Failure> {
    let effort: Effort = setup
        .effort
        .parse()
        .map_err(|e: UnknownEffort| fail(Cause::Store, format!("the turn's stored effort: {e}")))?;
    let window = u64::try_from(setup.window).unwrap_or(0);
    let open = Open {
        system_prompt: setup.prompt.clone(),
        tools: tools.engine_tools(setup.kind),
        models: vec![services.model.engine_model(&setup.model, window, true)],
        model: setup.model.clone(),
        effort,
        session: turn.conversation.to_string(),
        mcp_servers: setup.servers.clone(),
        tool_limit: services.tool_limit.as_secs(),
        result_max: crate::RESULT_MAX,
        env: CommandEnv(services.shells.given(turn.conversation)),
        ended_lines: base,
        subagents: subagent::LIMITS,
        agents: Vec::new(),
    };
    fs::create_dir_all(&setup.folder).map_err(|e| {
        eprintln!("lina-core: making {}: {e}", setup.folder.display());
        fail(Cause::Store, STORE_FAILED)
    })?;
    let mut launch = Launch::new(
        engine.program.clone(),
        setup.folder.clone(),
        engine.home.clone(),
    );
    launch.args = vec!["lina".into()];
    if setup.kind == Kind::App {
        launch.tmp = Some(scratch(services, turn)?);
        launch.held = true;
    }
    let session = turn.session();
    let rows = Rows {
        turn: turn.id,
        blank: setup.talk,
        fresh: setup.kind == Kind::Goal,
    };
    let started = match setup.kind {
        Kind::App => kept::start(&services.store, session, Some(rows), open, launch).await,
        Kind::Goal => kept::start_fresh(&services.store, session, rows, open, launch),
    };
    started.map_err(|e| fail(Cause::Unreachable, e.to_string()))
}

fn scratch(services: &Services, turn: &Turn) -> Result<PathBuf, Failure> {
    let folder = secrets::scratch(&services.home, turn.conversation);
    fs::create_dir_all(&folder)
        .and_then(|()| fs::canonicalize(&folder))
        .map_err(|e| {
            eprintln!("lina-core: making {}: {e}", folder.display());
            fail(Cause::Store, STORE_FAILED)
        })
}

fn words(row: &Row) -> Words {
    let parts: Option<Json<Vec<Part>>> = row.get(2);
    let images: Vec<String> = parts
        .into_iter()
        .flat_map(|Json(p)| p)
        .filter_map(|p| match p {
            Part::ImageUrl { image_url } => Some(image_url.url),
            Part::Text { .. } => None,
        })
        .collect();
    Words {
        text: model::text(row.get(1), images.len()).to_owned(),
        images,
    }
}

async fn setup(
    tx: &Transaction<'_>,
    services: &Services,
    turn: &Turn,
) -> Result<Setup, StoreError> {
    super::begin(tx, turn).await?;
    let kind = super::kind(tx, turn).await?;
    match kind {
        Kind::App => super::keep_prompt(tx, turn).await?,
        Kind::Goal => session::keep_rules(tx, turn).await?,
    }
    let opening = tx.query(OPENING, &[&turn.id]).await?;
    let (texts, images): (Vec<String>, Vec<Vec<String>>) = opening
        .iter()
        .map(words)
        .map(|w| (w.text, w.images))
        .unzip();
    let opened: i64 = opening.last().map_or(0, |r| r.get(0));
    let row = tx.query_one(SETUP, &[&turn.id, &turn.message]).await?;
    let (model, effort, role, timezone): (String, String, String, String) =
        (row.get(0), row.get(1), row.get(4), row.get(6));
    let today =
        NaiveDate::parse_from_str(row.get(7), "%Y-%m-%d").expect("to_char writes YYYY-MM-DD");
    let person: Option<String> = row.get(8);
    match kind {
        Kind::App => skills::note(tx, &services.home, turn, &role).await?,
        Kind::Goal => skills::library_note(tx, &services.home, turn, &role).await?,
    }
    session::note(tx, turn, kind, &timezone).await?;
    if kind == Kind::Goal {
        super::attempts::note(tx, turn, &timezone).await?;
    }
    let mut head = format!(
        "{}\n{}",
        prompt::calendar(today, &timezone),
        prompt::setup(&model, &effort, person.as_deref())
    );
    if let Some(forge) = &services.forge {
        head = format!("{head}\n{}", prompt::inbox(&forge.inbox));
    }
    let mut notes = vec![head];
    notes.extend(
        tx.query(NOTES, &[&turn.id, &opened])
            .await?
            .iter()
            .map(|r| r.get::<_, String>(0)),
    );
    if kind == Kind::App {
        notes.extend(crate::permissions::ask::todo::withdrawn(tx, turn.id).await?);
        notes.extend(super::awaiting::carry(tx, turn, &timezone).await?);
    }
    Ok(Setup {
        kind,
        said: Words {
            text: texts.join("\n\n"),
            images: images.concat(),
        },
        model,
        effort,
        folder: folder(services, turn, row.get(2)),
        window: row.get(3),
        role,
        prompt: row.get(5),
        timezone,
        talk: kind == Kind::App && row.get::<_, bool>(9),
        awaiting: row.get(11),
        notes: notes.join("\n\n"),
        mcp: row.get(10),
        servers: Vec::new(),
    })
}

/// The agent's own folder, else a work folder of the conversation's own (lina#692): never the engine's, whose state no
/// command may change and no undo may roll back.
fn folder(services: &Services, turn: &Turn, workdir: Option<String>) -> PathBuf {
    workdir
        .map(PathBuf::from)
        .filter(|d| d.is_dir())
        .unwrap_or_else(|| {
            services
                .home
                .join(keep::WORK)
                .join(turn.conversation.to_string())
        })
}

async fn hear(services: &Services, turn: &Turn, timezone: Option<String>) -> Heard {
    let Some(tz) = timezone else { return Ok(None) };
    turn.scoped(&services.store, async |tx| {
        session::hear(tx, turn, &tz).await
    })
    .await
}

struct Conversing<'a, 's> {
    services: &'a Services,
    engine: &'a Engine,
    turn: &'a Turn,
    setup: Setup,
    handle: Handle,
    reports: UnboundedReceiver<Report>,
    base: usize,
    stream: &'a mut Stream<'s>,
    usage: &'a mut Option<Value>,
    reads: HashMap<String, Vec<frame::Read>>,
    steered: Vec<Words>,
    repeats: Repeats,
    /// Set when the count of repeats stopped the engine, so the stop ends the turn as failed.
    repeated: Option<Failure>,
}

impl<'a> Conversing<'a, '_> {
    async fn converse(
        &mut self,
        host: &Host<'_>,
        mut stop: impl Future<Output = ()> + Unpin,
    ) -> Ended {
        let (mut course, mut pending) = (Course::Running, 1u32);
        let mut pushes = self.services.steers.pushes();
        let mut answers: FuturesUnordered<BoxFuture<'_, (Answer, Heard)>> = FuturesUnordered::new();
        match self.steers().await {
            Ok(said) => pending += said,
            Err(failure) => return Ended::Failed(failure),
        }
        let mut retries = Retries::default();
        let (mut again, mut length) = (None::<Instant>, Length::Idle);
        loop {
            tokio::select! {
                () = &mut stop, if course == Course::Running => {
                    if again.is_some() || matches!(length, Length::Refused { .. }) { return Ended::Stopped; }
                    self.stop_turn(&mut length, &mut course);
                }
                () = tokio::time::sleep_until(match course { Course::Stopping(by) => by, Course::Running => Instant::now() }), if course != Course::Running => {
                    self.handle.ender().end(End::Unsettled);
                    return Ended::Stopped;
                }
                Ok(()) = pushes.changed(), if course == Course::Running => match self.steers().await {
                    Ok(said) if said > 0 => {
                        pending += said;
                        let refused = matches!(length, Length::Refused { .. });
                        if refused { length = Length::Idle; }
                        if again.take().is_some() || refused { retries.tried = 0; }
                    }
                    Ok(_) => {}
                    Err(failure) => return Ended::Failed(failure),
                },
                () = tokio::time::sleep_until(again.unwrap_or_else(Instant::now)), if again.is_some() => {
                    again = None;
                    self.retry(false);
                    pending += 1;
                }
                covered = length.covered() => {
                    let due = match covered { Ok(due) => due, Err(e) => return Ended::Failed(Failure::store(e)) };
                    match mem::replace(&mut length, Length::Idle) {
                        Length::Covering { kept, .. } => {
                            if due && again.is_none() { self.handle.hold(); length = Length::Holding; }
                            self.flush_kept(kept);
                        }
                        Length::Refused { outcome, .. } => {
                            let end = settled(course, outcome, retries.heard);
                            match self.reopen(&host.tools, retries.stripped, &mut stop, Some(end)).await {
                                Ok(n) => pending = n,
                                Err(ended) => return ended,
                            }
                        }
                        Length::Idle | Length::Long | Length::Holding => unreachable!("only a cover ends"),
                    }
                }
                Some((answer, heard)) = answers.next() => {
                    match heard {
                        Ok(Some(note)) if course == Course::Running => {
                            let note = Words::from(note);
                            self.handle.say(note.clone(), When::Now, None);
                            self.steered.push(note);
                            pending += 1;
                        }
                        Ok(_) => {}
                        Err(e) => return Ended::Failed(Failure::store(e)),
                    }
                    self.deliver(answer, &mut length);
                }
                report = self.reports.recv() => match report {
                    Some(Report::Event(Event::ToolCall(call))) => {
                        // A subagent's host tool call was counted at its `ask`, which it passed to get here.
                        let gate = if call.subagent { Gate::Open(None) } else { self.gate(&call.tool, &call.arguments, course) };
                        match gate {
                            Gate::Open(note) => self.push_answer(&mut answers, &mut length, async move {
                                let (text, is_error) = host.tool_call(&call).await;
                                Answer::Result { id: call.id, text, is_error, note }
                            }),
                            Gate::Shut { reason, ends } => {
                                let answer = Answer::Result { id: call.id, text: reason, is_error: true, note: None };
                                self.shut(answer, ends, &mut length, &mut course);
                            }
                        }
                    }
                    Some(Report::Event(Event::Ask(ask))) => {
                        let refused = match (self.setup.kind, self.services.app_tools) {
                            (kind, app) if ask.subagent => subagent::refusal(kind, app, &host.tools, &ask),
                            (Kind::App, AppTools::All) => None,
                            (Kind::App, AppTools::Cards) => Some(NO_OWN_TOOLS),
                            // `task` starts a subagent, whose own calls are asked here as the session's are and held to reads.
                            (Kind::Goal, _) => (ask.tier != Tier::Read && ask.tool != "task").then_some(GOAL_WORK),
                        };
                        // Only a subagent asks about a host tool, which its `tool_call` holds to its own rules.
                        let hosted = host.tools.hosts(&ask.tool);
                        let gate = if ask.search { Gate::Open(None) } else { self.gate(&ask.tool, &ask.arguments, course) };
                        match gate {
                            Gate::Open(note) => self.push_answer(&mut answers, &mut length, async move {
                                let verdict = match refused {
                                    Some(reason) => frame::Verdict::Block { reason: reason.to_owned() },
                                    None if hosted => frame::Verdict::Allow,
                                    None => host.ask(&ask).await,
                                };
                                let (verdict, note) = noted(verdict, note);
                                Answer::Verdict { id: ask.id, call: ask.call, verdict, note }
                            }),
                            Gate::Shut { reason, ends } => {
                                let answer = Answer::Verdict { id: ask.id, call: ask.call, verdict: frame::Verdict::Block { reason }, note: None };
                                self.shut(answer, ends, &mut length, &mut course);
                            }
                        }
                    }
                    Some(Report::Event(Event::Stopped)) => self.stream.stop(),
                    Some(Report::Event(Event::Piece { answer, text })) => {
                        retries.piece(&answer, &text);
                        self.stream.piece(answer, &text);
                    }
                    Some(Report::Event(Event::Line(line))) => {
                        self.stream.line(&line, &host.tools);
                        self.keep_reads(host, &line).await;
                        host.ended(&line).await;
                    }
                    // A subagent's request is spent on this turn, but it says nothing about the turn's own conversation:
                    // not its retry state, its stored usage, or how long it has grown.
                    Some(Report::Event(Event::Usage(usage))) if usage.subagent => {
                        self.record(&usage).await;
                    }
                    Some(Report::Event(Event::Usage(usage))) => {
                        retries.usage(&usage);
                        *self.usage = self.record(&usage).await;
                        let window = u64::try_from(self.setup.window).unwrap_or(0);
                        if course == Course::Running
                            && matches!(length, Length::Idle)
                            && self.setup.kind == Kind::App
                            && !usage.failed
                            && prompt_tokens(&usage) * 4 >= window * 3
                        {
                            length = Length::Long;
                        }
                    }
                    Some(Report::Event(Event::Settled { says, outcome })) => {
                        pending = pending.saturating_sub(says);
                        if matches!(length, Length::Holding | Length::Long) { length = Length::Idle; }
                        if retries.stripped && matches!(outcome, Outcome::Completed) {
                            self.services.model.refuse(&self.setup.model);
                        }
                        if course == Course::Running && pending == 0 && retries.without_images(&outcome) {
                            self.retry(true);
                            pending += 1;
                        } else if course == Course::Running && pending == 0 && let Some(wait) = retries.wait(&outcome) {
                            again = Some(Instant::now() + wait);
                        } else if course != Course::Running || pending == 0 {
                            if course == Course::Running && self.setup.kind == Kind::App
                                && matches!(&outcome, Outcome::Failed(f) if too_long(f))
                            {
                                length = Length::Refused { cover: self.cover(), outcome };
                            } else {
                                return settled(course, outcome, retries.heard);
                            }
                        }
                    }
                    Some(Report::Event(Event::Rewrite { lines, .. })) => {
                        for line in &lines { self.keep_reads(host, line).await; }
                    }
                    // The call already failed, so only the end of the turn can follow from its count.
                    Some(Report::Event(Event::Unasked(call))) => {
                        if self.repeats.call(&call.tool, &call.arguments) == repeats::Step::End && course == Course::Running {
                            self.repeated = Some(repeats::failure(&call.tool));
                            // The session goes on to its next model request until it reads the stop (see `shut`).
                            self.handle.hold();
                            self.stop_turn(&mut length, &mut course);
                        }
                        // A subagent's next request waits for this, so the hold above reaches it first (lina#844).
                        if let Some(id) = call.id { self.handle.counted(id); }
                    }
                    Some(Report::Event(Event::Read(read))) => self.reads.entry(read.call.clone()).or_default().push(read),
                    Some(Report::Event(Event::Held)) => {
                        if course != Course::Running { return Ended::Stopped; }
                        length = Length::Idle;
                        match self.reopen(&host.tools, retries.stripped, &mut stop, None).await {
                            Ok(n) => pending = n,
                            Err(ended) => return ended,
                        }
                    }
                    Some(Report::End(end)) => return match course {
                        Course::Stopping(_) => Ended::Stopped,
                        Course::Running => Ended::Failed(ended_early(&end)),
                    },
                    None => return Ended::Failed(fail(Cause::EndedEarly, "the engine session ended")),
                },
            }
        }
    }

    fn flush_kept(&mut self, kept: Vec<Answer>) {
        kept.into_iter().for_each(|a| self.answer(a));
    }

    fn deliver(&mut self, answer: Answer, length: &mut Length<'_>) {
        match length {
            Length::Covering { kept, .. } => kept.push(answer),
            _ => self.answer(answer),
        }
    }

    fn stop_turn(&mut self, length: &mut Length<'_>, course: &mut Course) {
        if let Length::Covering { kept, .. } = mem::replace(length, Length::Idle) {
            self.flush_kept(kept);
        }
        // The stream stops where the kept lines do: at the stop's place among the reports.
        self.handle.stop_to_sent();
        *course = Course::Stopping(Instant::now() + SETTLE);
    }

    /// Counts a call the engine made and says what it may do. The turn ends at the second refusal of a call, but only
    /// when it still runs: a person's stop already ends it.
    fn gate(&mut self, tool: &str, args: &Map<String, Value>, course: Course) -> Gate {
        match self.repeats.call(tool, &Value::Object(args.clone())) {
            repeats::Step::Run => Gate::Open(None),
            repeats::Step::Warn => Gate::Open(Some(repeats::note(tool))),
            step @ (repeats::Step::Refuse | repeats::Step::End) => {
                let ends = step == repeats::Step::End && course == Course::Running;
                if ends {
                    self.repeated = Some(repeats::failure(tool));
                }
                Gate::Shut {
                    reason: repeats::refusal(tool),
                    ends,
                }
            }
        }
    }

    /// A turn the repeats end gets `hold` first, then the refusal, then `stop`. The refusal goes before the stop,
    /// which would cancel the engine's wait for it, and the engine may start its next model request once it has
    /// the refusal, before it reads the stop: the hold is what that request waits at.
    fn shut(&mut self, answer: Answer, ends: bool, length: &mut Length<'_>, course: &mut Course) {
        if ends {
            self.handle.hold();
            self.answer(answer);
            self.stop_turn(length, course);
        } else {
            self.deliver(answer, length);
        }
    }

    fn push_answer(
        &self,
        answers: &mut FuturesUnordered<BoxFuture<'a, (Answer, Heard)>>,
        length: &mut Length<'a>,
        fut: impl Future<Output = Answer> + Send + 'a,
    ) {
        if matches!(length, Length::Long) {
            *length = Length::Covering {
                cover: self.cover(),
                kept: Vec::new(),
            };
        }
        let tz = (self.setup.kind == Kind::Goal).then(|| self.setup.timezone.clone());
        let (services, turn) = (self.services, self.turn);
        answers.push(Box::pin(async move {
            (fut.await, hear(services, turn, tz).await)
        }));
    }

    async fn reopen(
        &mut self,
        tools: &Tools,
        stripped: bool,
        stop: &mut (impl Future<Output = ()> + Unpin),
        on_unchanged: Option<Ended>,
    ) -> Result<u32, Ended> {
        let shortened = tokio::select! { biased; () = stop => None, s = self.shorten() => Some(s) };
        let Some(res) = shortened else {
            self.handle.stop_to_sent();
            return Err(Ended::Stopped);
        };
        match res {
            Err(f) => Err(Ended::Failed(f)),
            Ok(false) if on_unchanged.is_some() => Err(on_unchanged.expect("checked")),
            Ok(_) => self.resume(tools, stripped).await.map_err(Ended::Failed),
        }
    }

    fn answer(&mut self, answer: Answer) {
        match answer {
            Answer::Result {
                id,
                text,
                is_error,
                note,
            } => self.handle.tool_result(id, text, is_error, note),
            Answer::Verdict {
                id,
                call,
                verdict,
                note,
            } => {
                self.stream
                    .verdict(&call, matches!(verdict, frame::Verdict::Allow));
                self.handle.verdict(id, verdict, note);
            }
        }
    }

    fn cover(&self) -> Cover<'a> {
        let (services, turn, window) = (self.services, self.turn, i64::from(self.setup.window));
        Box::pin(async move {
            compact::cover(services, turn, window).await?;
            compact::due(services, turn).await
        })
    }

    async fn shorten(&mut self) -> Result<bool, Failure> {
        // End explicitly instead of dropping handle so stderr stays available if compaction fails.
        self.handle.ender().end(End::Reopened);
        while let Some(report) = self.reports.recv().await {
            if let Report::End(end @ (End::Size | End::Store)) = report {
                return Err(ended_early(&end));
            }
        }
        let Some(placed) = compact::place_running(self.services, self.turn, self.base)
            .await
            .map_err(Failure::store)?
        else {
            return Ok(false);
        };
        self.setup.prompt = placed.prompt;
        self.base = placed.base;
        Ok(true)
    }

    /// Runs the turn again, on this engine or a fresh one; a turn that may end without a reply still may (lina#599).
    fn retry(&self, without_images: bool) {
        if self.setup.awaiting {
            self.handle.may_end_empty();
        }
        if without_images {
            self.handle.retry_without_images();
        } else {
            self.handle.retry();
        }
    }

    async fn resume(&mut self, tools: &Tools, stripped: bool) -> Result<u32, Failure> {
        let mut heard = compact::heard(self.services, self.turn, self.base)
            .await
            .map_err(Failure::store)?;
        (self.handle, self.reports) = launch(
            self.services,
            self.engine,
            self.turn,
            &self.setup,
            tools,
            self.base,
        )
        .await?;
        self.retry(stripped);
        let mut said = 1;
        for steer in &self.steered {
            if !take_heard(&mut heard, &steer.text) {
                self.handle.say(steer.clone(), When::Now, None);
                said += 1;
            }
        }
        Ok(said)
    }

    async fn steers(&mut self) -> Result<u32, Failure> {
        let stored = steer::take(self.services, self.turn, &self.setup.timezone).await?;
        for words in &stored {
            self.handle.say(words.clone(), When::Now, None);
        }
        let said = u32::try_from(stored.len()).unwrap_or(u32::MAX);
        self.steered.extend(stored);
        Ok(said)
    }

    async fn keep_reads(&mut self, host: &Host<'_>, line: &str) {
        if self.reads.is_empty() {
            return;
        }
        let mut secrets: Vec<String> = host
            .servers
            .values()
            .flat_map(|a| a.secrets.iter().cloned())
            .collect();
        secrets.sort_by_key(|s| std::cmp::Reverse(s.len()));
        for row in lines::derive(line, None) {
            let Derived::Tool { call_id, .. } = row else {
                continue;
            };
            let Some(reads) = self.reads.remove(&call_id) else {
                continue;
            };
            let turn = self.turn;
            for read in reads {
                let outside = (read.kind != sources::Kind::File).then(|| read.tool.clone());
                let secrets = secrets.clone();
                let orig = tokio::task::spawn_blocking(move || original(read, &secrets))
                    .await
                    .expect("masking a text does not panic");
                let res = turn
                    .scoped(&self.services.store, async |tx| {
                        if let Some(tool) = &outside {
                            tx.execute(OUTSIDE, &[&turn.id, tool, &call_id]).await?;
                        }
                        let row = tx.query_one(READ_ROW, &[&turn.id, &call_id]).await?;
                        sources::keep(tx, turn, row.get(0), &orig).await
                    })
                    .await;
                if let Err(error) = res {
                    eprintln!("lina-core: a read's source is not written: {error}");
                }
            }
        }
    }

    async fn record(&self, usage: &Usage) -> Option<Value> {
        // Zero-token failed calls store no usage so they do not trip the next turn's compaction trigger.
        let object = (prompt_tokens(usage) + usage.output > 0).then(|| gateway(usage));
        let course = model::Course {
            started: SystemTime::UNIX_EPOCH + Duration::from_millis(usage.started_at),
            duration: Duration::from_millis(usage.duration_ms),
            first_token: usage.first_token_ms.map(Duration::from_millis),
            usage: object.clone(),
            failed: usage.failed,
            texts: None,
        };
        let (agent, turn) = (&self.turn.agent, self.turn.id);
        let purpose = match self.setup.kind {
            Kind::App => Purpose::Turn { agent, turn },
            Kind::Goal => Purpose::GoalTurn { agent, turn },
        };
        let res = self
            .turn
            .scoped(&self.services.store, async |tx| {
                model::record(tx, purpose, &usage.model, &course).await
            })
            .await;
        if let Err(error) = res {
            eprintln!("lina-core: a model call's row is not written: {error}");
        }
        object
    }
}

fn original(read: frame::Read, secrets: &[String]) -> Original {
    let (origin, secret) = match read.kind {
        sources::Kind::WebPage => (redact::url_credentials(&read.source), false),
        sources::Kind::ToolResult => (read.source.clone(), false),
        sources::Kind::File => (
            read.source.clone(),
            policy::read::is_secret_file(Path::new(&read.source)),
        ),
    };
    let held = match read.body {
        Body::Text { text } => Held::text(redact::file_content(
            &redact::key_blocks(&redact::exact(secrets, &text)),
            secret,
        )),
        Body::Digest { sha256, bytes } => Held::Reference { sha256, bytes },
    };
    Original {
        kind: read.kind,
        origin: redact::file_content(&redact::exact(secrets, &origin), false),
        held,
    }
}

fn prompt_tokens(usage: &Usage) -> u64 {
    usage.input + usage.cache_read + usage.cache_write
}

pub(crate) fn gateway(usage: &Usage) -> Value {
    let prompt = prompt_tokens(usage);
    let mut object = json!({
        "prompt_tokens": prompt,
        "completion_tokens": usage.output,
        "total_tokens": prompt + usage.output,
        "prompt_tokens_details": {"cached_tokens": usage.cache_read},
    });
    if let Some(cost) = usage.cost {
        object["cost"] = json!(cost);
    }
    object
}

fn too_long(failed: &frame::Failed) -> bool {
    let msg = failed.message.to_lowercase();
    matches!(failed.status, Some(400 | 413))
        && (msg.contains("context_length_exceeded")
            || model::TOO_LONG.iter().any(|w| msg.contains(w)))
}

fn ended_early(end: &End) -> Failure {
    match end {
        End::Store => fail(Cause::Store, STORE_FAILED),
        _ => fail(
            Cause::EndedEarly,
            format!("the engine session ended: {}", end.name()),
        ),
    }
}

fn settled(course: Course, outcome: Outcome, heard: bool) -> Ended {
    match (course, outcome) {
        (Course::Stopping(_), _) | (Course::Running, Outcome::Stopped) => Ended::Stopped,
        (Course::Running, Outcome::Completed) => Ended::Completed,
        (Course::Running, Outcome::Failed(f)) => {
            let cause = match f.status {
                Some(400..=499) => Cause::Refused,
                _ if heard && f.model_call => Cause::EndedEarly,
                _ => Cause::Unreachable,
            };
            // With a status the message is the provider's own; without one it is the engine's word on the connection.
            let text = match f.status {
                Some(status) => failure::answered(status, cause, too_long(&f), &f.message),
                None => f.message,
            };
            Ended::Failed(fail(cause, text))
        }
        (
            Course::Running,
            Outcome::RateLimited {
                message,
                retry_after,
                ..
            },
        ) => {
            let cause = Cause::Limit {
                resets: retry_after.map(|w| SystemTime::now() + w),
            };
            Ended::Failed(fail(cause, failure::answered(429, cause, false, &message)))
        }
    }
}

fn msg_started(id: String) -> Frame {
    Frame::MessageStarted {
        id,
        pointer: None,
        call_id: None,
    }
}

async fn completed(
    services: &Services,
    turn: &Turn,
    frames: &UnboundedSender<Frame>,
    started: &HashSet<String>,
    usage: Option<Value>,
) {
    let committed = turn
        .scoped(&services.store, async |tx| {
            if super::complete(tx, turn, &usage).await? {
                events::append(tx, &turn.agent).await?;
            }
            let said: Vec<(String, String)> = tx
                .query(SAID, &[&turn.id])
                .await?
                .iter()
                .map(|r| (r.get(0), r.get(1)))
                .collect();
            Ok((said, super::last(tx, turn).await?))
        })
        .await;
    let (said, last) = match committed {
        Ok(c) => c,
        Err(error) => {
            let failure = Failure::store(error);
            super::fail(&services.store, turn, &failure).await;
            end_frames(frames, Frame::Error(failure));
            return;
        }
    };
    for (uid, content) in said {
        if !started.contains(&uid) {
            send(frames, msg_started(uid.clone()));
            send(
                frames,
                Frame::AssistantDelta {
                    message_id: uid.clone(),
                    delta: content.clone(),
                },
            );
        }
        send(
            frames,
            Frame::AssistantCompleted {
                message_id: uid,
                content,
            },
        );
    }
    end_frames(
        frames,
        Frame::RunCompleted {
            message_id: last.unwrap_or_else(|| turn.message.clone()),
            usage,
        },
    );
}

/// Makes a stopped turn's stored answers keep only what the stream sent of them (lina#286): the line of an answer the
/// engine wrote after the stop came already cut to it (`wire::kept`), and one the engine never wrote is added as the
/// stream sent it.
async fn keep_said(
    services: &Services,
    turn: &Turn,
    rows: Rows,
    model: &str,
    late: Vec<String>,
    mut said: HashMap<String, String>,
) {
    let session = turn.session();
    for line in &late {
        if let Some(id) = serde_json::from_str(line)
            .ok()
            .as_ref()
            .and_then(lines::answer)
        {
            said.remove(&id);
        }
    }
    let kept = turn
        .scoped(&services.store, async |tx| {
            for (id, mut text) in said.into_iter().filter(|(_, t)| !t.trim().is_empty()) {
                if let Some((end, _)) = text.char_indices().nth(KEPT_CHARS) {
                    text.truncate(end);
                }
                let at: i64 = id.parse().unwrap_or_default();
                let parent = match rows.fresh {
                    true => Value::Null,
                    false => lines::read(tx, &session).await?.iter().rev()
                        .filter_map(|l| serde_json::from_str::<Value>(l).ok())
                        .find_map(|e| e.get("id").cloned())
                        .unwrap_or(Value::Null),
                };
                let entry = Uuid::new_v4().simple().to_string()[..8].to_owned();
                let when = chrono::DateTime::from_timestamp_millis(at).unwrap_or_default();
                let message = before::assistant(vec![json!({"type": "text", "text": text})], model, "aborted", at);
                let line = json!({"type": "message", "id": entry, "parentId": parent,
                    "timestamp": when.format("%Y-%m-%dT%H:%M:%S%.3fZ").to_string(), "message": message}).to_string();
                match rows.fresh {
                    true => lines::derived(tx, &session, Some(rows), &[line]).await?,
                    false => lines::append(tx, &session, Some(rows), &line).await?,
                }
            }
            Ok(())
        })
        .await;
    if let Err(error) = kept {
        crate::store::report(&error);
    }
}

/// Preserves unsaved says and (on stop) partial aborted text in session lines for the next turn's request.
async fn carry(services: &Services, turn: &Turn, said: Option<(usize, Vec<Words>)>, stopped: bool) {
    let session = turn.session();
    let kept = turn
        .scoped(&services.store, async |tx| {
            if super::kind(tx, turn).await? == Kind::Goal { return Ok(()); }
            let mut stored = lines::read(tx, &session).await?;
            let seeded = stored.is_empty();
            if seeded {
                let seq: i64 = tx.query_one(SEQ, &[&turn.id]).await?.get(0);
                stored = before::image(tx, turn.conversation, Some(seq)).await?.lines;
                lines::seed(tx, &session, &stored).await?;
            }
            let (base, says) = match said {
                Some((_, says)) if seeded => (stored.len(), says),
                Some(said) => said,
                None => (stored.len(), tx.query(OPENING, &[&turn.id]).await?.iter().map(words).collect()),
            };
            let own = compact::parsed_entries(&stored, base);
            let mut heard = compact::user_texts(&own);
            let at = SystemTime::now().duration_since(SystemTime::UNIX_EPOCH).map_or(0, |d| i64::try_from(d.as_millis()).unwrap_or(i64::MAX));
            let timestamp = chrono::DateTime::from_timestamp_millis(at)
                .expect("now is within chrono's range")
                .format("%Y-%m-%dT%H:%M:%S%.3fZ")
                .to_string();
            let mut messages: Vec<Value> = Vec::new();
            for say in says {
                if !take_heard(&mut heard, &say.text) {
                    let content: Vec<Value> = iter::once(json!({"type": "text", "text": say.text}))
                        .chain(say.images.iter().map(|url| before::image_block(url)))
                        .collect();
                    messages.push(json!({"role": "user", "content": content, "timestamp": at}));
                }
            }
            if stopped
                && let Some(cut) = own
                    .iter()
                    .rev()
                    .find(|e| e["type"] == "message" && e["message"]["role"] == "assistant" && e["message"]["stopReason"] == "aborted")
                    .and_then(|e| mended(&e["message"]))
            {
                messages.push(cut);
            }
            let mut parent = stored
                .iter()
                .rev()
                .filter_map(|l| serde_json::from_str::<Value>(l).ok())
                .find(|e| e.get("parentId").is_some())
                .map_or(Value::Null, |e| e["id"].clone());
            let lines: Vec<String> = messages
                .into_iter()
                .map(|message| {
                    let id = Uuid::new_v4().simple().to_string()[..8].to_owned();
                    let line = json!({"type": "message", "id": id, "parentId": parent, "timestamp": timestamp, "message": message});
                    parent = json!(id);
                    line.to_string()
                })
                .collect();
            lines::carry(tx, &session, &lines).await
        })
        .await;
    if let Err(error) = kept {
        crate::store::report(&error);
    }
}

fn mended(message: &Value) -> Option<Value> {
    let parts: Vec<&Value> = message["content"]
        .as_array()?
        .iter()
        .filter(|p| p["type"] == "text" && p["text"].as_str().is_some_and(|t| !t.is_empty()))
        .collect();
    if parts.is_empty() {
        return None;
    }
    let mut mended = message.clone();
    mended["content"] = json!(parts);
    mended["stopReason"] = json!("stop");
    if let Some(fields) = mended.as_object_mut() {
        fields.remove("errorMessage");
        fields.remove("errorId");
    }
    Some(mended)
}

async fn interrupt(services: &Services, turn: &Turn) -> String {
    let res = turn
        .scoped(&services.store, async |tx| {
            // Withdraw opened cards before updating turn state (goals mutations take events lock first).
            crate::permissions::ask::todo::withdraw(tx, turn.id).await?;
            super::awaiting::stopped(tx, turn).await?;
            if super::interrupted(tx, turn).await? {
                events::append(tx, &turn.agent).await?;
            }
            super::last(tx, turn).await
        })
        .await;
    match res {
        Ok(last) => last.unwrap_or_else(|| turn.message.clone()),
        Err(error) => {
            crate::store::report(&error);
            turn.message.clone()
        }
    }
}
