//! Drives one run: prepares its task folder, starts the tool in its own process group (with
//! Landlock/Seatbelt confinement when unconfined), pushes the branch, tracks usage-limit resets,
//! and builds the end report. Secrets never leave the machine before being scanned or masked.

use std::env;
use std::fmt::Display;
use std::fs::{self, File};
use std::future;
use std::io::{self, BufRead, BufReader, PipeReader, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::{LazyLock, OnceLock};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use chrono::{NaiveDate, NaiveTime};
use lina_core::goals::node_tools::{Brief, Mode, Tool};
use lina_core::goals::run_result::RunResult;
use lina_core::permissions::redact::Exact;
use regex::{Captures, Regex};
use rustix::process::{self, Pid, Signal};
use serde_json::{Value, json};
use tokio::io::AsyncWriteExt as _;
use tokio::process::{Child, ChildStdin, Command};
use tokio::sync::{mpsc, oneshot};
use tokio::task::JoinHandle;
use tokio::time::{self, Instant, MissedTickBehavior};

use crate::PAUSE;
use crate::folder::{Checkout, Folder, LOG, SetUp, note};
use crate::protocol::{
    CallError, Cause, Core, Given, Handed, Held, Large, LargeError, Leak, Report,
};
use crate::secrets::{self, Search};

const GRACE: Duration = Duration::from_secs(5);
const PIPE: usize = 64 * 1024;
const RESULT_MAX: usize = 64 * 1024;
const LOG_TAIL: u64 = 16 * 1024;
const PUSH_LIMIT: Duration = Duration::from_secs(600);
const LIMIT_WAIT_SECS: i64 = 3600;

#[derive(Clone, Copy)]
pub struct Limits {
    pub push_every: Duration,
    pub wall: Duration,
    pub disk: u64,
}

pub fn child_group(child: &Child) -> Option<Pid> {
    child
        .id()
        .and_then(|id| i32::try_from(id).ok())
        .and_then(Pid::from_raw)
}

pub fn kill_group(group: Option<Pid>, signal: Signal) {
    if let Some(group) = group {
        let _ = process::kill_process_group(group, signal);
    }
}

/// Process-group drop guard for async child commands so cancelled futures kill hooks/transports.
pub struct Group(Option<Pid>);

impl Group {
    pub fn of(child: &Child) -> Self {
        Self(child_group(child))
    }
    pub fn ended(&mut self) {
        self.0 = None;
    }
}
impl Drop for Group {
    fn drop(&mut self) {
        kill_group(self.0, Signal::KILL);
    }
}

pub fn held_command(
    binary: &Path,
    tool: &Tool,
    mode: Mode,
    folders: &[&Path],
) -> io::Result<Command> {
    let state = match (mode, &tool.unconfined) {
        (Mode::Unconfined, Some(u)) => u.state,
        _ => return Ok(Command::new(binary)),
    };
    let home = env::var_os("HOME")
        .map(PathBuf::from)
        .ok_or_else(|| io::Error::other("HOME is not set"))?;
    let writable = folders
        .iter()
        .map(|f| f.to_path_buf())
        .chain([env::temp_dir(), PathBuf::from("/tmp")])
        .chain(state.iter().map(|f| home.join(f)))
        .map(|d| {
            // Confinement rules require existing canonical paths.
            fs::create_dir_all(&d)?;
            fs::canonicalize(d)
        })
        .collect::<io::Result<Vec<_>>>()?;
    confinement_command(binary, &writable)
}

#[cfg(target_os = "linux")]
fn confinement_command(binary: &Path, writable: &[PathBuf]) -> io::Result<Command> {
    let folders: Vec<&Path> = writable.iter().map(PathBuf::as_path).collect();
    let ruleset = lina_core::wire::landlock::ruleset(&folders)?.ok_or_else(|| {
        io::Error::other("this machine has no Landlock to hold a run without its sandbox")
    })?;
    let mut cmd = Command::new(binary);
    // SAFETY: `restrict` performs only two syscalls with no allocation between fork and exec.
    unsafe { cmd.pre_exec(move || ruleset.restrict()) };
    Ok(cmd)
}

#[cfg(target_os = "macos")]
fn confinement_command(binary: &Path, writable: &[PathBuf]) -> io::Result<Command> {
    let quoted = |p: &str| format!("\"{}\"", p.replace('\\', "\\\\").replace('"', "\\\""));
    let mut kept: Vec<String> = writable
        .iter()
        .map(|d| format!("(require-not (subpath {}))", quoted(&d.to_string_lossy())))
        .collect();
    for dev in ["/dev/null", "/dev/tty", "/dev/ptmx"] {
        kept.push(format!("(require-not (literal {}))", quoted(dev)));
    }
    kept.push(r##"(require-not (regex #"^/dev/ttys[0-9]+$"))"##.to_owned());
    let profile = format!(
        "(version 1)\n(allow default)\n(deny file-write* (require-all {}))\n",
        kept.join(" ")
    );
    let mut cmd = Command::new("/usr/bin/sandbox-exec");
    cmd.arg("-p").arg(profile).arg(binary);
    Ok(cmd)
}

static LIMIT: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)\b429\b|usage[ _-]limit|rate[ _-]limit|too many requests|exceeded your current quota|quota exceeded").unwrap()
});
static AT: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)reset\w*[^0-9\n]{0,40}(\d{4})-(\d{2})-(\d{2})[T ](\d{2}):(\d{2})(?::(\d{2})(?:\.\d+)?)?(Z|([+-])(\d{2}):?(\d{2}))?").unwrap()
});
static IN: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)(?:reset\w*|try again|retry)\s+(?:in|after)\s+(\d+)\s*(seconds?|secs?|s|minutes?|mins?|m|hours?|hrs?|h)\b").unwrap()
});

fn parse_reset_at(found: &Captures) -> Option<i64> {
    let num = |g: usize| found.get(g).map_or(Some(0), |m| m.as_str().parse().ok());
    let date = NaiveDate::from_ymd_opt(i32::try_from(num(1)?).ok()?, num(2)?, num(3)?)?;
    let time = NaiveTime::from_hms_opt(num(4)?, num(5)?, num(6)?)?;
    let off = i64::from(num(9)? * 60 + num(10)?);
    let off = if found.get(8).is_some_and(|s| s.as_str() == "-") {
        -off
    } else {
        off
    };
    Some(date.and_time(time).and_utc().timestamp() - off * 60)
}

fn reset_limit(text: &str, now: SystemTime) -> Option<i64> {
    if !LIMIT.is_match(text) {
        return None;
    }
    if let Some(at) = AT.captures(text).and_then(|c| parse_reset_at(&c)) {
        return Some(at);
    }
    let now_s = now
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| i64::try_from(d.as_secs()).unwrap_or(i64::MAX));
    let wait = IN.captures(text).and_then(|c| {
        let unit = match c[2].as_bytes()[0].to_ascii_lowercase() {
            b's' => 1,
            b'm' => 60,
            _ => 3600,
        };
        c[1].parse::<i64>().ok()?.checked_mul(unit)
    });
    Some(now_s.saturating_add(wait.unwrap_or(LIMIT_WAIT_SECS)))
}

fn stream_event(line: &[u8]) -> Option<Value> {
    serde_json::from_slice::<Value>(line)
        .ok()
        .filter(|e| e["type"].is_string())
}

async fn say_note(inp: &mut ChildStdin, words: &str) -> io::Result<()> {
    let msg = json!({"type": "user", "message": {"role": "user", "content": words}});
    inp.write_all(format!("{msg}\n").as_bytes()).await
}

async fn hand_notes(
    mut input: ChildStdin,
    brief: String,
    mut notes: mpsc::UnboundedReceiver<String>,
    mut result: oneshot::Receiver<()>,
    log: File,
) {
    if say_note(&mut input, &brief).await.is_err() {
        return;
    }
    loop {
        tokio::select! {
            // Check result first so no note is written after a result event already arrived.
            biased;
            _ = &mut result => break,
            Some(words) = notes.recv() => {
                if say_note(&mut input, &words).await.is_err() { return; }
                note(&log, "a note reached the tool");
            }
        }
    }
    drop(input);
    while notes.recv().await.is_some() {
        note(
            &log,
            "a note came after the tool's input was closed; it was not handed",
        );
    }
}

fn copy_output(
    mut output: PipeReader,
    mut log: File,
    mut mask: Exact,
    result: Option<oneshot::Sender<()>>,
) {
    if let Some(sender) = result {
        let (mut reader, mut sender, mut line) = (BufReader::new(output), Some(sender), Vec::new());
        while reader.read_until(b'\n', &mut line).is_ok_and(|n| n > 0) {
            let _ = log.write_all(&mask.push(&line));
            if let Some(ev) = stream_event(&line).filter(|e| e["type"] == "result") {
                if let Some(t) = ev["result"].as_str() {
                    let _ = log.write_all(&mask.push(format!("{t}\n").as_bytes()));
                }
                if let Some(tx) = sender.take() {
                    let _ = tx.send(());
                }
            }
            line.clear();
        }
    } else {
        let mut chunk = vec![0; PIPE];
        loop {
            match output.read(&mut chunk) {
                Ok(0) => break,
                Ok(n) => {
                    let _ = log.write_all(&mask.push(&chunk[..n]));
                }
                Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                Err(_) => break,
            }
        }
    }
    let _ = log.write_all(&mask.end());
}

struct Process {
    child: Child,
    group: Option<Pid>,
    log_from: u64,
    copy: Option<JoinHandle<()>>,
    events: bool,
}

impl Process {
    async fn stop(&mut self) {
        kill_group(self.group, Signal::TERM);
        let _ = time::timeout(GRACE, self.child.wait()).await;
        kill_group(self.group, Signal::KILL);
        let _ = self.child.wait().await;
        if let Some(copy) = self.copy.take() {
            // A descendant that left the process group may keep the pipe open forever.
            let _ = time::timeout(GRACE, copy).await;
        }
    }
}

enum Ending {
    Exit(Option<i32>),
    Wall,
    Stop,
    Leak(Leak),
}

async fn pushes(
    checkout: Option<&Checkout>,
    log: &File,
    every: Duration,
    secrets: &[Handed],
) -> Leak {
    let Some(checkout) = checkout else {
        return future::pending().await;
    };
    let mut ticks = time::interval_at(Instant::now() + every, every);
    ticks.set_missed_tick_behavior(MissedTickBehavior::Delay);
    loop {
        ticks.tick().await;
        if let Some(leak) = checkout.push(log, secrets).await {
            return leak;
        }
    }
}

fn leak(handed: &Handed, file: &str) -> Leak {
    Leak {
        item: handed.item.clone(),
        file: file.to_owned(),
    }
}

fn run_result(folder: &Folder, secrets: &[Handed]) -> Result<Option<String>, Leak> {
    let Ok(bytes) = fs::read(folder.work.join("RESULT.md")) else {
        return Ok(None);
    };
    let mut result = String::from_utf8_lossy(&bytes).replace('\0', "");
    if let Some(handed) = Search::new(secrets).feed(result.as_bytes()) {
        return Err(leak(handed, "RESULT.md"));
    }
    if result.len() > RESULT_MAX {
        note(
            &folder.log,
            "RESULT.md is long; the report carries its start",
        );
        result.truncate(result.floor_char_boundary(RESULT_MAX));
    }
    Ok(Some(result))
}

async fn retry_note<T, E: Display, Fut>(
    log: &File,
    name: &str,
    mut op: impl FnMut() -> Fut + Send,
    is_away: impl Fn(&E) -> bool + Send,
) -> Option<T>
where
    Fut: future::Future<Output = Result<T, E>> + Send,
{
    loop {
        match op().await {
            Ok(val) => return Some(val),
            Err(err) if is_away(&err) => {
                note(
                    log,
                    format_args!("could not upload {name}: {err}; trying again"),
                );
                time::sleep(PAUSE).await;
            }
            Err(err) => {
                note(log, format_args!("could not upload {name}: {err}"));
                return None;
            }
        }
    }
}

async fn send(core: &Core, held: Held, folder: &Folder, name: &str, path: &Path) {
    let Some(large) = retry_note(
        &folder.log,
        name,
        || core.upload_large(held, name, path),
        |e| matches!(e, LargeError::Core(c) if c.away()),
    )
    .await
    else {
        return;
    };
    if matches!(large, Large::Stored) {
        return;
    }
    let Ok(bytes) = tokio::fs::read(path)
        .await
        .inspect_err(|e| note(&folder.log, format_args!("could not upload {name}: {e}")))
    else {
        return;
    };
    let _ = retry_note(
        &folder.log,
        name,
        || core.upload(held, name, bytes.clone()),
        CallError::away,
    )
    .await;
}

async fn upload_artifacts(
    core: &Core,
    held: Held,
    folder: &Folder,
    text: &str,
    secrets: &[Handed],
) -> Option<Leak> {
    let parsed = RunResult::parse(text)?;
    let (work_c, res_c) = (
        folder.work.canonicalize().ok(),
        folder.work.join("RESULT.md").canonicalize().ok(),
    );
    for name in &parsed.artifacts {
        let Some(path) = folder
            .work
            .join(name)
            .canonicalize()
            .ok()
            .filter(|p| work_c.as_ref().is_some_and(|w| p.starts_with(w)) && p.is_file())
        else {
            note(
                &folder.log,
                format_args!("{name} is not a file of work/; not uploaded"),
            );
            continue;
        };
        if res_c.as_ref().is_some_and(|r| *r == path) {
            note(
                &folder.log,
                format_args!("{name} is the run's result, not an artifact; not uploaded"),
            );
            continue;
        }
        if secrets.is_empty() {
            send(core, held, folder, name, &path).await;
            continue;
        }
        // Snapshot beside work/ and scan as copied so lingering processes cannot alter sent bytes.
        let copy = folder.root.join("upload");
        let found = secrets::snapshot(&path, &copy, secrets).await;
        if let Ok(None) = found {
            send(core, held, folder, name, &copy).await;
        }
        let _ = fs::remove_file(&copy);
        match found {
            Ok(None) => {}
            Ok(Some(handed)) => return Some(leak(handed, name)),
            Err(e) => note(&folder.log, format_args!("could not upload {name}: {e}")),
        }
    }
    None
}

fn last_line(text: &str) -> Option<String> {
    let line = text
        .lines()
        .rev()
        .find(|l| !l.trim().is_empty())?
        .trim()
        .replace('\0', "");
    (!line.is_empty()).then_some(line)
}

fn appended(folder: &Folder, from: u64, events: bool, secrets: &[Handed]) -> io::Result<String> {
    let mut log = File::open(folder.root.join(LOG))?;
    let tail_start = from.max(log.metadata()?.len().saturating_sub(LOG_TAIL));
    // JSON escaping in secrets::mask expands up to 6x (`\u00xx`); overlap covers boundary splits.
    let max_sec = secrets
        .iter()
        .map(|h| h.value.len().saturating_mul(6))
        .max()
        .unwrap_or(0);
    let read_start =
        from.max(tail_start.saturating_sub(u64::try_from(max_sec).unwrap_or(u64::MAX)));
    log.seek(SeekFrom::Start(read_start))?;
    let mut bytes = Vec::new();
    log.read_to_end(&mut bytes)?;
    let masked = if secrets.is_empty() {
        bytes
    } else {
        let pfx = usize::try_from(tail_start - read_start)
            .unwrap_or(bytes.len())
            .min(bytes.len());
        let mut mask = secrets::mask(secrets);
        let _ = mask.push(&bytes[..pfx]);
        let mut out = mask.push(&bytes[pfx..]);
        out.extend(mask.end());
        out
    };
    let text = String::from_utf8_lossy(&masked);
    if events {
        Ok(text
            .lines()
            .skip(usize::from(tail_start > from))
            .filter(|l| stream_event(l.as_bytes()).is_none())
            .collect::<Vec<_>>()
            .join("\n"))
    } else {
        Ok(text.into_owned())
    }
}

fn failed(cause: Cause) -> Report {
    Report {
        cause,
        exit_code: None,
        result: None,
        head: None,
        limit_until: None,
        leak: None,
        line: None,
    }
}

fn spawn_piped(
    mut command: Command,
    secrets: &[Handed],
    log: &File,
    result: Option<oneshot::Sender<()>>,
) -> io::Result<(Child, JoinHandle<()>)> {
    secrets::hand(secrets, &mut command);
    let ((output, input), log) = (io::pipe()?, log.try_clone()?);
    command.stdout(input.try_clone()?).stderr(input);
    let child = command.spawn()?;
    // Drop write ends in parent so copy_output sees EOF when the tool's process tree closes them.
    drop(command);
    let mask = secrets::mask(secrets);
    Ok((
        child,
        tokio::task::spawn_blocking(move || copy_output(output, log, mask, result)),
    ))
}

async fn start(
    folder: &Folder,
    given: &Given,
    tool: Option<(&'static Tool, PathBuf, Mode)>,
    disk: u64,
    led: &OnceLock<Pid>,
    noted: mpsc::UnboundedReceiver<String>,
) -> Result<(Process, Option<Checkout>), SetUp> {
    let (tool, binary, mode) =
        tool.ok_or_else(|| SetUp::Missing(given.tool.clone().unwrap_or_default()))?;
    let prepared = folder.prepare(given, tool, disk).await?;
    let (log_from, events) = (folder.log.metadata()?.len(), tool.notes.is_some());
    let stdin = match tool.brief {
        _ if events => Stdio::piped(),
        Brief::Stdin => Stdio::from(File::open(folder.root.join("brief.md"))?),
        Brief::After(_) => Stdio::null(),
    };
    let [tasks, files] = folder.shared();
    let mut command = held_command(&binary, tool, mode, &[&folder.work, &tasks, &files])?;
    command
        .args(tool.args(mode, &prepared.brief, prepared.continued))
        .args(tool.notes.unwrap_or_default())
        .current_dir(&folder.work)
        .process_group(0)
        .stdin(stdin);
    if let Some(gpu) = given.gpu {
        // Index is nvidia-smi's PCI bus order, which can differ from CUDA's default order.
        command
            .env("CUDA_DEVICE_ORDER", "PCI_BUS_ID")
            .env("CUDA_VISIBLE_DEVICES", gpu.to_string());
    }
    let writer_log = folder.log.try_clone()?;
    let (result, resulted) = oneshot::channel();
    let (mut child, copy) = if given.secrets.is_empty() && !events {
        let out = folder.log.try_clone()?;
        (
            command
                .stdout(out)
                .stderr(folder.log.try_clone()?)
                .spawn()?,
            None,
        )
    } else {
        let (child, copy) = spawn_piped(
            command,
            &given.secrets,
            &folder.log,
            events.then_some(result),
        )?;
        (child, Some(copy))
    };
    if let Some(input) = child.stdin.take() {
        tokio::spawn(hand_notes(
            input,
            prepared.brief,
            noted,
            resulted,
            writer_log,
        ));
    }
    let group = child_group(&child);
    // No await since spawn, so a stop cannot interrupt between spawn and recording the group.
    if let Some(g) = group {
        let _ = led.set(g);
    }
    Ok((
        Process {
            child,
            group,
            log_from,
            copy,
            events,
        },
        prepared.checkout,
    ))
}

async fn read_tail_and_last(
    folder: &Folder,
    tool: &Process,
    secrets: &[Handed],
) -> (Option<String>, Option<String>) {
    let added = appended(folder, tool.log_from, tool.events, secrets).ok();
    let line = added.as_deref().and_then(last_line);
    (added, line)
}

async fn ended(
    folder: &Folder,
    mut tool: Process,
    ending: Ending,
    secrets: &[Handed],
) -> Option<Report> {
    tool.stop().await;
    let mut report = failed(Cause::Exit);
    match ending {
        Ending::Stop => return None,
        Ending::Leak(leak) => report.leak = Some(leak),
        Ending::Exit(code) => {
            let (added, line) = read_tail_and_last(folder, &tool, secrets).await;
            report.limit_until = (code != Some(0))
                .then(|| {
                    added
                        .as_deref()
                        .and_then(|t| reset_limit(t, SystemTime::now()))
                })
                .flatten();
            report.line = line;
            report.exit_code = code;
        }
        Ending::Wall => {
            // Read before the note below so `line` belongs to the tool rather than the node.
            (_, report.line) = read_tail_and_last(folder, &tool, secrets).await;
            note(&folder.log, "the tool reached the wall time; stopping it");
            report.cause = Cause::Timeout;
        }
    }
    Some(report)
}

async fn watch(
    folder: &Folder,
    mut tool: Process,
    checkout: Option<Checkout>,
    secrets: &[Handed],
    limits: Limits,
    wall: Instant,
    stop: &mut oneshot::Receiver<()>,
) -> Option<Report> {
    let before = checkout.as_ref().and_then(Checkout::pushed);
    let ending = tokio::select! {
        status = tool.child.wait() => Ending::Exit(status.ok().and_then(|s| s.code())),
        () = time::sleep_until(wall) => Ending::Wall,
        _ = &mut *stop => Ending::Stop,
        leak = pushes(checkout.as_ref(), &folder.log, limits.push_every, secrets) => Ending::Leak(leak),
    };
    let mut report = ended(folder, tool, ending, secrets).await?;
    report.line = report.line.map(|l| secrets::masked(secrets, &l));
    if let Some(checkout) = &checkout {
        if report.leak.is_none() {
            tokio::select! {
                leak = checkout.push(&folder.log, secrets) => report.leak = leak,
                () = time::sleep(PUSH_LIMIT) => note(&folder.log, "the last push did not end; it is given up"),
                _ = &mut *stop => return None,
            }
        }
        report.head = checkout.pushed().filter(|p| Some(p) != before.as_ref());
    }
    if report.leak.is_none() {
        match run_result(folder, secrets) {
            Ok(result) => report.result = result,
            Err(found) => report.leak = Some(found),
        }
    }
    if report.leak.is_some() {
        (report.result, report.limit_until) = (None, None);
    }
    Some(report)
}

pub struct Ties<'a> {
    pub led: &'a OnceLock<Pid>,
    pub notes: mpsc::UnboundedReceiver<String>,
}

pub async fn drive(
    core: &Core,
    folder: &Path,
    given: Given,
    tool: Option<(&'static Tool, PathBuf, Mode)>,
    limits: Limits,
    ties: Ties<'_>,
    stop: &mut oneshot::Receiver<()>,
) -> Option<Report> {
    let (root, task) = (folder.to_owned(), given.task);
    let opened = tokio::task::spawn_blocking(move || Folder::open(&root, task))
        .await
        .map_err(io::Error::other)
        .and_then(|r| r);
    let folder = match opened {
        Ok(folder) => folder,
        Err(error) => {
            eprintln!("lina-node: run {}: {error}", given.run);
            return Some(failed(Cause::Exit));
        }
    };
    // A core from before this node may still ask for a file; the value is dropped unwritten and no tool starts.
    if let Some(asked) = given.secrets.iter().find(|h| h.file) {
        let line = lina_core::permissions::secrets::in_a_file(&asked.item, &asked.env);
        note(&folder.log, &line);
        return Some(Report {
            line: Some(line),
            ..failed(Cause::Exit)
        });
    }
    let wall = Instant::now() + limits.wall;
    let started = tokio::select! {
        // Check stop first so a run cancelled while waiting on the previous drive starts no tool.
        biased;
        _ = &mut *stop => return None,
        () = time::sleep_until(wall) => {
            note(&folder.log, "the set-up reached the wall time");
            return Some(failed(Cause::Timeout));
        }
        res = start(&folder, &given, tool, limits.disk, ties.led, ties.notes) => match res {
            Ok(pair) => pair,
            Err(e) => {
                note(&folder.log, format_args!("the set-up failed: {e}"));
                return Some(failed(Cause::Exit));
            }
        },
    };
    let mut report = watch(
        &folder,
        started.0,
        started.1,
        &given.secrets,
        limits,
        wall,
        stop,
    )
    .await?;
    if report.limit_until.is_none()
        && let Some(text) = &report.result
    {
        let held = Held {
            run: given.run,
            claim: given.claim,
        };
        let leak = tokio::select! {
            leak = upload_artifacts(core, held, &folder, text, &given.secrets) => leak,
            _ = &mut *stop => return None,
        };
        if leak.is_some() {
            (report.result, report.leak) = (None, leak);
        }
    }
    if let Some(leak) = &report.leak {
        note(
            &folder.log,
            format_args!(
                "the value of \"{}\" was in {}; nothing more of the run leaves the machine",
                leak.item, leak.file
            ),
        );
    }
    Some(report)
}

#[cfg(test)]
#[rustfmt::skip]
mod tests {
    use uuid::Uuid;

    use super::*;
    use crate::test_support::{TempDir, handed};

    #[test]
    fn run_result_straddle_and_tail_masking() {
        let temp = TempDir::new("drive");
        let folder = Folder::open(temp.path(), Uuid::new_v4()).unwrap();
        fs::create_dir_all(&folder.work).unwrap();
        let secret = b"sk-test-secret-straddle-value";
        let secrets = [handed("API_KEY", secret)];

        for (i, mut payload) in [
            vec![b'a'; RESULT_MAX - 5],
            vec![b'a'; RESULT_MAX - 5],
            vec![b'a'; RESULT_MAX + 64],
        ].into_iter().enumerate() {
            if i == 1 { payload.extend_from_slice(&secret[..5]); payload.push(0); payload.extend_from_slice(&secret[5..]); }
            else { payload.extend_from_slice(secret); }
            fs::write(folder.work.join("RESULT.md"), payload).unwrap();
            let err = run_result(&folder, &secrets).unwrap_err();
            if i == 0 { assert_eq!((err.item.as_str(), err.file.as_str()), ("api", "RESULT.md")); }
        }
        fs::write(folder.work.join("RESULT.md"), vec![b'a'; RESULT_MAX + 64]).unwrap();
        assert_eq!(run_result(&folder, &secrets).ok().flatten().map(|s| s.len()), Some(RESULT_MAX));

        let mut base = vec![b'x'; 200];
        base.extend_from_slice(secret);
        base.extend_from_slice(&vec![b'y'; LOG_TAIL as usize - (secret.len() - 5)]);
        fs::write(folder.root.join(LOG), &base).unwrap();
        let line = last_line(&appended(&folder, 0, false, &secrets).unwrap()).map(|l| secrets::masked(&secrets, &l)).unwrap();
        assert!(!line.contains("secret-straddle-value") && line.contains("[secret API_KEY]"));
        base.extend_from_slice(b"\n{\"type\":\"assistant\",\"text\":\"ok\"}\nfinal line\n");
        fs::write(folder.root.join(LOG), base).unwrap();
        let added = appended(&folder, 0, true, &secrets).unwrap();
        assert!(!added.contains("secret-straddle-value") && added == "final line");
    }

    #[test]
    fn reset_limit_parses_timestamps_waits_and_fallbacks() {
        let now = UNIX_EPOCH + Duration::from_secs(1_796_256_000);
        for (text, expected) in [
            ("usage limit; resets at 2026-12-03T09:30:00+09:00.", Some(1_796_257_800)),
            ("429 Too Many Requests; quota will reset 2026-12-03 01:00Z", Some(1_796_259_600)),
            ("rate limit: resets 2026-12-03T02:00", Some(1_796_263_200)),
            ("Rate limit exceeded. Please try again in 20 minutes.", Some(1_796_257_200)),
            ("You have hit your usage limit; it resets in 2h", Some(1_796_263_200)),
            ("HTTP 429: retry after 30 seconds", Some(1_796_256_030)),
            ("You have exceeded your current quota.", Some(1_796_259_600)),
            ("usage limit; resets at 2026-13-03T05:30:00Z", Some(1_796_259_600)),
            ("error: the build failed", None),
            ("commit a429b1c", None),
            ("retry in 5 minutes", None),
        ] {
            assert_eq!(reset_limit(text, now), expected, "{text}");
        }
    }
}
