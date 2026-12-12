//! Engine process I/O loop: starts the engine in its own process group, streams framed lines to/from [`Session`],
//! and kills and reaps the entire process tree when the session or core shuts down ([`end_engines`]).

use std::collections::HashSet;
use std::ffi::OsString;
use std::fs::OpenOptions;
use std::future;
use std::io::{self, Read as _};
use std::os::unix::fs::OpenOptionsExt as _;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::{Arc, LazyLock, Mutex, MutexGuard, PoisonError};
use std::time::Duration;

use rustix::process::{Pid, Signal, WaitId, WaitIdOptions, kill_process_group, waitid};
use tokio::io::{
    AsyncBufRead, AsyncBufReadExt as _, AsyncRead, AsyncReadExt as _, AsyncWriteExt as _, BufReader,
};
use tokio::process::{Child, ChildStdin, ChildStdout, Command};
use tokio::signal::unix::{Signal as UnixSignal, SignalKind, signal};
use tokio::sync::{mpsc, watch};
use tokio::task::JoinHandle;
use tokio::time::{self, Instant};

use super::frame::{self, FRAME_LIMIT, FromEngine, Open, Verdict, When, Words};
use super::landlock;
use super::session::{Act, End, Event, Session, Timer};
use crate::permissions::redact;
use crate::process::kill_trees;

/// Cap drain after engine exit because orphaned descendants may keep stdout/stderr pipes open indefinitely.
const DRAIN: Duration = Duration::from_secs(1);
/// Strip store URLs, vault creds, and API keys from the engine's environment.
const INHERITED: [&str; 6] = ["PATH", "HOME", "USER", "LANG", "LC_ALL", "TMPDIR"];
const TAIL: usize = 4 << 10;

#[derive(Default)]
struct Running {
    groups: HashSet<Pid>,
    ended: bool,
}

static RUNNING: LazyLock<Mutex<Running>> = LazyLock::new(Mutex::default);

fn running() -> MutexGuard<'static, Running> {
    RUNNING.lock().unwrap_or_else(PoisonError::into_inner)
}

/// Keeps the engine PID in `RUNNING.groups` until `reap` finishes killing its tree and reaps it.
struct Listed(Pid);

impl Drop for Listed {
    fn drop(&mut self) {
        running().groups.remove(&self.0);
    }
}

/// Kill every running engine's process tree and prevent new engines from starting (called on core shutdown).
/// Engine commands run in separate sessions outside the engine's group, so `kill_trees` walks descendants first.
pub fn end_engines() {
    let mut running = running();
    running.ended = true;
    let groups: Vec<Pid> = running.groups.iter().copied().collect();
    kill_trees(&groups);
}

pub struct Launch {
    pub program: PathBuf,
    pub args: Vec<OsString>,
    pub dir: PathBuf,
    pub home: PathBuf,
    pub tmp: Option<PathBuf>,
    /// Confine engine commands to `tmp` and `/dev/null` via Landlock; engine writes remain unrestricted.
    pub held: bool,
    pub start_time: Duration,
    pub stop_time: Duration,
}

impl Launch {
    pub fn new(program: PathBuf, dir: PathBuf, home: PathBuf) -> Self {
        Self {
            program,
            args: Vec::new(),
            dir,
            home,
            tmp: None,
            held: false,
            start_time: Duration::from_secs(60),
            stop_time: Duration::from_secs(5),
        }
    }
}

#[derive(Debug, PartialEq)]
#[rustfmt::skip]
pub enum Report { Event(Event), End(End) }

/// Whether the session was stopped, and how the lines the engine writes after the stop are kept (`wire::kept`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Stop {
    Running,
    /// As the engine wrote them.
    Whole,
    /// Each answer cut to the text reported of it before [`Event::Stopped`], which is all a stream that stops there
    /// has sent (lina#286).
    ToSent,
}

#[rustfmt::skip]
enum Order {
    Say(Words, When, Option<String>), MayEndEmpty, Stop, Retry(Option<bool>), Hold, Counted(String),
    ToolResult(String, String, bool, Option<String>), Verdict(String, Verdict, Option<String>), End(End),
}

pub struct Handle {
    commands: mpsc::UnboundedSender<Order>,
    pid: Option<u32>,
    tail: Arc<Mutex<Vec<u8>>>,
    stopped: watch::Sender<Stop>,
}

#[rustfmt::skip]
impl Handle {
    pub fn say(&self, words: impl Into<Words>, when: When, notes: Option<String>) {
        let _ = self.commands.send(Order::Say(words.into(), when, notes));
    }
    /// The turn the next `say` opens may end with no words.
    pub fn may_end_empty(&self) { let _ = self.commands.send(Order::MayEndEmpty); }
    pub fn retry(&self) { let _ = self.commands.send(Order::Retry(None)); }
    pub fn retry_without_images(&self) { let _ = self.commands.send(Order::Retry(Some(false))); }
    pub fn hold(&self) { let _ = self.commands.send(Order::Hold); }
    /// Sent on the same queue as `hold`, so a hold for the count that ends the turn reaches the engine first.
    pub fn counted(&self, id: String) { let _ = self.commands.send(Order::Counted(id)); }
    pub fn stop(&self) { self.stop_with(Stop::Whole); }
    pub fn stop_to_sent(&self) { self.stop_with(Stop::ToSent); }
    fn stop_with(&self, stop: Stop) {
        self.stopped.send_if_modified(|now| { let first = *now == Stop::Running; if first { *now = stop; } first });
        let _ = self.commands.send(Order::Stop);
    }
    pub fn stopped(&self) -> watch::Receiver<Stop> { self.stopped.subscribe() }
    pub fn tool_result(&self, id: impl Into<String>, text: impl Into<String>, is_error: bool, note: Option<String>) {
        let _ = self.commands.send(Order::ToolResult(id.into(), text.into(), is_error, note));
    }
    pub fn verdict(&self, id: impl Into<String>, verdict: Verdict, note: Option<String>) {
        let _ = self.commands.send(Order::Verdict(id.into(), verdict, note));
    }
    pub fn stderr(&self) -> String {
        redacted_tail(&self.tail.lock().unwrap_or_else(PoisonError::into_inner))
    }
    pub fn pid(&self) -> Option<u32> { self.pid }
    /// Weak handle so callers like `wire::kept` can end the session without keeping it alive.
    pub fn ender(&self) -> Ender { Ender(self.commands.downgrade()) }
}

pub struct Ender(mpsc::WeakUnboundedSender<Order>);

impl Ender {
    pub fn end(&self, end: End) {
        if let Some(commands) = self.0.upgrade() {
            let _ = commands.send(Order::End(end));
        }
    }
}

/// Start the engine and its session, sending reopened `lines` before `open`. Must run inside a tokio runtime.
pub fn start(
    open: Open,
    lines: Vec<String>,
    launch: Launch,
) -> io::Result<(Handle, mpsc::UnboundedReceiver<Report>)> {
    let mut cmd = Command::new(&launch.program);
    cmd.args(&launch.args)
        .current_dir(&launch.dir)
        .env_clear()
        .envs(
            INHERITED
                .iter()
                .filter_map(|k| Some((k, std::env::var_os(k)?))),
        )
        .env("LINA_ENGINE_HOME", &launch.home)
        // Engine unpacks its native add-on into $HOME unless PI_NATIVES_DIR is set.
        .env("PI_NATIVES_DIR", launch.home.join("natives"))
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .process_group(0)
        .kill_on_drop(true);
    if let Some(tmp) = &launch.tmp {
        cmd.env("TMPDIR", tmp);
    }
    // Keep `ruleset` alive across spawn so the engine inherits the Landlock fd.
    let ruleset = if launch.held
        && let Some(tmp) = &launch.tmp
    {
        let rs = landlock::ruleset(&[tmp.as_path()])?;
        if let Some(r) = &rs {
            let (fd, inherit) = r.inherited();
            cmd.env("LINA_LANDLOCK_FD", fd.to_string())
                .env("LINA_WRITE_ROOT", tmp);
            // SAFETY: `inherit` is one fcntl, which may run between fork and exec.
            unsafe { cmd.pre_exec(inherit) };
        }
        rs
    } else {
        None
    };
    // Spawn under RUNNING lock so shutdown kills this engine or rejects the start.
    let (mut child, group) = {
        let mut r = running();
        if r.ended {
            return Err(io::Error::other("the core is shutting down"));
        }
        let child = cmd.spawn()?;
        let group = child
            .id()
            .and_then(|id| Pid::from_raw(i32::try_from(id).ok()?));
        if let Some(g) = group {
            r.groups.insert(g);
        }
        (child, group.map(Listed))
    };
    #[allow(clippy::drop_non_drop)]
    drop(ruleset);
    let (Some(stdin), Some(stdout), Some(stderr)) =
        (child.stdin.take(), child.stdout.take(), child.stderr.take())
    else {
        return Err(io::Error::other("the pipes of the engine are missing"));
    };
    let pid = child.id();
    let tail = Arc::new(Mutex::new(Vec::new()));
    let errors = tokio::spawn(keep_tail(stderr, Arc::clone(&tail)));
    let (writes, written) = mpsc::unbounded_channel();
    tokio::spawn(write(stdin, written));
    let (commands, rx) = mpsc::unbounded_channel();
    let (reports, heard) = mpsc::unbounded_channel();
    let times = (launch.start_time, launch.stop_time);
    tokio::spawn(run_pump(
        child, group, stdout, errors, writes, rx, reports, open, lines, times,
    ));
    Ok((
        Handle {
            commands,
            pid,
            tail,
            stopped: watch::Sender::new(Stop::Running),
        },
        heard,
    ))
}

fn redacted_tail(tail: &[u8]) -> String {
    let text = String::from_utf8_lossy(tail);
    let text = match text.split_once('\n') {
        Some((_, rest)) if tail.len() >= TAIL => rest,
        _ => &text,
    };
    redact::file_content(&redact::cut_key_blocks(text.trim_end()), true)
}

async fn keep_tail(mut stderr: impl AsyncRead + Unpin, tail: Arc<Mutex<Vec<u8>>>) {
    let mut chunk = [0; TAIL];
    while let Ok(read @ 1..) = stderr.read(&mut chunk).await {
        let mut t = tail.lock().unwrap_or_else(PoisonError::into_inner);
        t.extend_from_slice(&chunk[..read]);
        let over = t.len().saturating_sub(TAIL);
        t.drain(..over);
    }
}

/// Separate writer task prevents stdin backpressure from deadlocking stdout reads; drops stdin when pump drops `writes`.
async fn write(mut stdin: ChildStdin, mut lines: mpsc::UnboundedReceiver<Vec<u8>>) {
    while let Some(line) = lines.recv().await {
        if stdin.write_all(&line).await.is_err() {
            break;
        }
    }
}

/// Line reader capped at `limit + 1` bytes (so decoder returns `Oversize`); discards trailing bytes lacking `\n`.
struct Lines<R> {
    reader: R,
    limit: usize,
    line: Vec<u8>,
    complete: bool,
}

impl<R: AsyncBufRead + Unpin> Lines<R> {
    async fn next(&mut self) -> io::Result<bool> {
        if std::mem::take(&mut self.complete) {
            self.line.clear();
        }
        loop {
            let avail = self.reader.fill_buf().await?;
            if avail.is_empty() {
                return Ok(false);
            }
            let nl = avail.iter().position(|&b| b == b'\n');
            let used = nl.map_or(avail.len(), |at| at + 1);
            let part = &avail[..nl.unwrap_or(avail.len())];
            let room = (self.limit + 1).saturating_sub(self.line.len());
            self.line.extend_from_slice(&part[..part.len().min(room)]);
            self.reader.consume(used);
            if nl.is_some() {
                self.complete = true;
                return Ok(true);
            }
        }
    }
}

#[allow(clippy::too_many_arguments)]
#[rustfmt::skip]
async fn run_pump(
    child: Child, listed: Option<Listed>, stdout: ChildStdout, errors: JoinHandle<()>,
    writes: mpsc::UnboundedSender<Vec<u8>>, mut commands: mpsc::UnboundedReceiver<Order>,
    reports: mpsc::UnboundedSender<Report>, open: Open, lines: Vec<String>, (start_time, stop_time): (Duration, Duration),
) {
    let (mut session, mut acts) = Session::start(open, lines);
    let group = listed.as_ref().map(|l| l.0);
    // Register SIGCHLD before polling `waitid` so an immediate exit cannot be missed.
    let mut sigchld = signal(SignalKind::child()).ok();
    let mut drained: Option<Instant> = None;
    let mut lines = Lines { reader: BufReader::new(stdout), limit: FRAME_LIMIT, line: Vec::new(), complete: false };
    let mut deadline: Option<(Timer, Instant)> = None;
    let end = 'session: loop {
        for act in acts {
            match act {
                Act::Send(frame) => {
                    let mut line = serde_json::to_vec(&frame).expect("frame serializes");
                    line.push(b'\n');
                    let _ = writes.send(line);
                }
                Act::Emit(event) => { let _ = reports.send(Report::Event(event)); }
                Act::Arm(timer) => {
                    let wait = match timer { Timer::Start => start_time, Timer::Stop => stop_time };
                    deadline = Some((timer, Instant::now() + wait));
                }
                Act::Disarm => deadline = None,
                Act::End(end) => break 'session end,
            }
        }
        acts = tokio::select! {
            read = async { match drained { Some(by) => time::timeout_at(by, lines.next()).await.unwrap_or(Ok(false)), None => lines.next().await } } => match read {
                Ok(true) => match frame::decode(&lines.line) { Ok(frame) => session.frame(with_held(frame)), Err(broken) => session.broken(&broken) },
                Ok(false) | Err(_) => session.output_closed(),
            },
            _ = exited_unreaped(group, &mut sigchld), if drained.is_none() => { drained = Some(Instant::now() + DRAIN); Vec::new() }
            () = reports.closed() => session.hang_up(),
            cmd = commands.recv() => match cmd {
                Some(Order::Say(w, when, notes)) => session.say(w, when, notes),
                Some(Order::MayEndEmpty) => session.may_end_empty(),
                Some(Order::Stop) => session.stop(),
                Some(Order::Retry(images)) => session.retry(images),
                Some(Order::Hold) => session.hold(),
                Some(Order::Counted(id)) => session.counted(id),
                Some(Order::ToolResult(id, text, err, note)) => session.tool_result(id, text, err, note),
                Some(Order::Verdict(id, verdict, note)) => session.verdict(id, verdict, note),
                Some(Order::End(end)) => session.fail(end),
                None => session.hang_up(),
            },
            timer = async { match deadline { Some((t, at)) => { time::sleep_until(at).await; t } None => future::pending().await } } => {
                deadline = None;
                session.expired(timer)
            }
        };
    };
    reap(child, listed, writes, &end, stop_time, sigchld).await;
    drain(&mut lines, &reports).await;
    let _ = time::timeout(DRAIN, errors).await;
    let _ = reports.send(Report::End(end));
}

/// Wait until `pid` exits without reaping (`WNOWAIT`), keeping its PID pinned until tree kill completes.
async fn exited_unreaped(pid: Option<Pid>, sigchld: &mut Option<UnixSignal>) {
    let (Some(pid), Some(sigchld)) = (pid, sigchld.as_mut()) else {
        return future::pending().await;
    };
    let flags = WaitIdOptions::EXITED | WaitIdOptions::NOHANG | WaitIdOptions::NOWAIT;
    loop {
        match waitid(WaitId::Pid(pid), flags) {
            Ok(Some(_)) => return,
            Ok(None) => {}
            Err(e) if e == rustix::io::Errno::INTR => continue,
            Err(_) => return,
        }
        if sigchld.recv().await.is_none() {
            return future::pending().await;
        }
    }
}

/// Close input (on `End::Closed` only, so an engine exiting early can finish draining before kill), kill its
/// process group/tree (lina#358), drop `listed` before reaping so the PID cannot be reused mid-kill, then reap.
async fn reap(
    mut child: Child,
    listed: Option<Listed>,
    writes: mpsc::UnboundedSender<Vec<u8>>,
    end: &End,
    stop_time: Duration,
    mut sigchld: Option<UnixSignal>,
) {
    let group = listed.as_ref().map(|l| l.0);
    let exited = *end == End::Closed && {
        drop(writes);
        time::timeout(stop_time, exited_unreaped(group, &mut sigchld))
            .await
            .is_ok()
    };
    if let Some(group) = group {
        if exited {
            let _ = kill_process_group(group, Signal::KILL);
        } else {
            let _ = tokio::task::spawn_blocking(move || kill_trees(&[group])).await;
        }
    }
    drop(listed);
    let _ = child.wait().await;
}

/// Forward buffered `line`/`rewrite` frames after session end; drop interactive frames with no caller left.
async fn drain<R: AsyncBufRead + Unpin>(
    lines: &mut Lines<R>,
    reports: &mpsc::UnboundedSender<Report>,
) {
    let _ = time::timeout(DRAIN, async {
        while let Ok(true) = lines.next().await {
            let event = match frame::decode(&lines.line) {
                Ok(FromEngine::Line { line }) => Event::Line(line),
                Ok(FromEngine::Rewrite { from, lines, size }) => {
                    Event::Rewrite { from, lines, size }
                }
                _ => continue,
            };
            let _ = reports.send(Report::Event(event));
        }
    })
    .await;
}

/// A file larger than this is not read for masking: a key file is a few KiB.
const HELD_LIMIT: u64 = 1 << 20;

/// `frame` with what the files a mask frame names hold, read by the core: the engine only names them (lina#297).
fn with_held(mut frame: FromEngine) -> FromEngine {
    if let FromEngine::Mask { files, held, .. } = &mut frame {
        for text in files
            .iter()
            .filter(|f| f.is_absolute())
            .filter_map(|f| whole_file(f))
        {
            held.join(redact::Held::of(&text));
        }
    }
    frame
}

/// The text of the regular file at `path` up to [`HELD_LIMIT`]; opening never waits on a FIFO or device.
fn whole_file(path: &Path) -> Option<String> {
    let file = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NONBLOCK)
        .open(path)
        .ok()?;
    let meta = file.metadata().ok()?;
    if !meta.is_file() || meta.len() > HELD_LIMIT {
        return None;
    }
    let mut bytes = Vec::new();
    file.take(HELD_LIMIT).read_to_end(&mut bytes).ok()?;
    Some(String::from_utf8_lossy(&bytes).into_owned())
}

#[cfg(test)]
#[rustfmt::skip]
mod tests {
    use rustix::process::{kill_process, test_kill_process};

    use super::*;

    #[test]
    fn redacted_tail_and_line_limit() {
        let k = redact::KEY_MASK;
        for (input, exp) in [
            (&b"MIIEsecretbody\nmoresecret\n-----END PRIVATE KEY-----\nerror: boom\n"[..], format!("{k}\n{k}\n{k}\nerror: boom")),
            (b"error: boom\n-----BEGIN RSA PRIVATE KEY-----\nMIIEsecretbody\nmoresecret", format!("error: boom\n{k}\n{k}\n{k}")),
            (b"before\n-----BEGIN PRIVATE KEY-----\nMIIEsecretbody\n-----END PRIVATE KEY-----\nafter", format!("before\n{k}\n{k}\n{k}\nafter")),
        ] { assert_eq!(redacted_tail(input), exp); }
    }

    #[tokio::test]
    async fn line_over_limit_is_cut_and_next_line_is_read() {
        let mut lines = Lines { reader: &b"0123456789abcdef\nok\nunfinished"[..], limit: 8, line: Vec::new(), complete: false };
        assert!(lines.next().await.unwrap() && lines.line == b"012345678");
        assert!(lines.next().await.unwrap() && lines.line == b"ok");
        assert!(!lines.next().await.unwrap());
    }

    struct Cleanup { dir: PathBuf, pids: Vec<i32> }

    impl Drop for Cleanup {
        fn drop(&mut self) {
            for &pid in &self.pids {
                if !gone(pid) && let Some(pid) = Pid::from_raw(pid) { let _ = kill_process(pid, Signal::KILL); }
            }
            let _ = std::fs::remove_dir_all(&self.dir);
        }
    }

    fn gone(pid: i32) -> bool {
        let zombie = std::fs::read_to_string(format!("/proc/{pid}/stat"))
            .is_ok_and(|s| s.rsplit(')').next().is_some_and(|r| r.trim_start().starts_with('Z')));
        zombie || test_kill_process(Pid::from_raw(pid).unwrap()).is_err()
    }

    fn waitid_nowait(pid: Pid) -> rustix::io::Result<Option<rustix::process::WaitIdStatus>> {
        waitid(WaitId::Pid(pid), WaitIdOptions::EXITED | WaitIdOptions::NOHANG | WaitIdOptions::NOWAIT)
    }

    async fn until<T>(wait: Duration, mut step: impl FnMut() -> Option<T>) -> Option<T> {
        let deadline = Instant::now() + wait;
        loop {
            if let Some(v) = step() { return Some(v); }
            if Instant::now() >= deadline { return None; }
            time::sleep(Duration::from_millis(10)).await;
        }
    }

    #[tokio::test]
    async fn exited_engine_stays_unreaped_until_tree_cleanup_and_groups_removal() {
        let dir = std::env::temp_dir().join(format!("lina-core-pump-reap-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("home")).unwrap();
        let pid_file = dir.join("child.pid");
        let mut cleanup = Cleanup { dir: dir.clone(), pids: Vec::new() };
        let mut launch = Launch::new(PathBuf::from("/bin/sh"), dir.clone(), dir.join("home"));
        launch.args = vec![
            "-c".into(),
            "sleep 30 & printf '%s\\n' \"$!\" > \"$1.tmp\" && mv \"$1.tmp\" \"$1\" && printf '{\"type\":\"hello\",\"version\":1}\\n' && printf '{\"type\":\"line\",\"line\":\"ready\"}\\n' && IFS= read -r _ && IFS= read -r _ && exit 0".into(),
            "dummy-engine".into(), pid_file.clone().into_os_string(),
        ];
        let open = Open {
            system_prompt: String::new(), tools: vec![], models: vec![], model: String::new(),
            effort: frame::Effort::None, session: "unreaped-exit-test".into(), mcp_servers: vec![],
            tool_limit: 60, result_max: 1_000, env: frame::CommandEnv::default(), ended_lines: 0,
            subagents: crate::talk::subagent::LIMITS, agents: vec![],
        };
        let (handle, mut reports) = start(open, Vec::new(), launch).unwrap();
        let engine_raw = i32::try_from(handle.pid().expect("engine pid")).unwrap();
        let engine_pid = Pid::from_raw(engine_raw).unwrap();
        cleanup.pids.push(engine_raw);

        time::timeout(Duration::from_secs(5), async {
            while !matches!(reports.recv().await.expect("ready"), Report::Event(Event::Line(ref l)) if l == "ready") {}
        }).await.expect("ready timeout");
        handle.say("mid-turn", When::Now, None);
        let child_pid: i32 = until(Duration::from_secs(5), || std::fs::read_to_string(&pid_file).ok()?.trim().parse().ok()).await.expect("child pid");
        cleanup.pids.push(child_pid);
        until(Duration::from_secs(2), || waitid_nowait(engine_pid).unwrap_or_else(|e| panic!("reaped {engine_raw}: {e}"))).await.expect("exit");

        let observe_until = Instant::now() + Duration::from_millis(250);
        while Instant::now() < observe_until {
            assert!(!matches!(reports.try_recv(), Ok(Report::End(_))) && running().groups.contains(&engine_pid) && !gone(child_pid));
            assert!(matches!(waitid_nowait(engine_pid), Ok(Some(_))));
            time::sleep(Duration::from_millis(25)).await;
        }
        let end = time::timeout(Duration::from_secs(10), async {
            loop { if let Report::End(end) = reports.recv().await.expect("end") { return end; } }
        }).await.expect("end timeout");
        assert!(end == End::Exited && !running().groups.contains(&engine_pid));
        assert!(matches!(waitid_nowait(engine_pid), Err(rustix::io::Errno::CHILD)));
        assert!(until(Duration::from_secs(2), || gone(child_pid).then_some(())).await.is_some());
    }
}
