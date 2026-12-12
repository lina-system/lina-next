//! Coding-tool upkeep (version, vendor updates, confined/unconfined/GPU proofs) and node probes
//! (GPUs, permissions).

use std::env;
use std::ffi::OsString;
use std::fs::{self, File};
use std::io::{self, ErrorKind};
use std::path::{Path, PathBuf};
use std::process::{ExitStatus, Output, Stdio};
use std::time::{Duration, Instant};

use lina_core::goals::node_tools::{Brief, Mode, Tool, UPDATE, VERSION};
use lina_core::nodes::{Failure, FailureKind, Gpu, Permissions};
use rustix::process::Signal;
use serde_json::Value;
use tokio::process::Command;
use tokio::sync::mpsc::UnboundedSender;
use tokio::time;
use uuid::Uuid;

use crate::drive::{child_group, held_command, kill_group};
use crate::protocol::Failing;

const UPDATE_LIMIT: Duration = Duration::from_secs(10 * 60);
const VERSION_LIMIT: Duration = Duration::from_secs(30);
const PROOF_LIMIT: Duration = Duration::from_secs(5 * 60);
const PROBE_LIMIT: Duration = Duration::from_secs(10);
const TAIL_MAX: usize = 2000;
const DRIVER: &str = "/Applications/LINA Helper.app/Contents/Helpers/cua-driver";

enum TimedErr {
    Io(io::Error),
    Timeout,
}

async fn run_timed(
    mut cmd: Command,
    limit: Duration,
    capture_stderr: bool,
) -> Result<Output, TimedErr> {
    let stderr = if capture_stderr {
        Stdio::piped()
    } else {
        Stdio::null()
    };
    cmd.stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(stderr)
        .kill_on_drop(true);
    let child = cmd.spawn().map_err(TimedErr::Io)?;
    match time::timeout(limit, child.wait_with_output()).await {
        Ok(res) => res.map_err(TimedErr::Io),
        Err(_) => Err(TimedErr::Timeout),
    }
}

pub async fn read_gpus(offered: Option<&[u32]>, memory: u64) -> Vec<Gpu> {
    let found = if cfg!(all(target_os = "macos", target_arch = "aarch64")) {
        vec![(0, Some(memory))]
    } else if cfg!(target_os = "linux") {
        ask_gpus(Command::new("nvidia-smi"), PROBE_LIMIT).await
    } else {
        Vec::new()
    };
    keep_gpus(found, offered)
}

fn keep_gpus(found: Vec<(u32, Option<u64>)>, offered: Option<&[u32]>) -> Vec<Gpu> {
    found
        .into_iter()
        .filter(|(idx, _)| offered.is_none_or(|o| o.contains(idx)))
        .filter_map(|(index, mem)| {
            if mem.is_none() {
                eprintln!("lina-node: GPU {index} is left out: its memory could not be read");
            }
            Some(Gpu {
                index,
                memory: mem?,
            })
        })
        .collect()
}

async fn ask_gpus(mut cmd: Command, limit: Duration) -> Vec<(u32, Option<u64>)> {
    cmd.args([
        "--query-gpu=index,memory.total",
        "--format=csv,noheader,nounits",
    ]);
    match run_timed(cmd, limit, false).await {
        Ok(out) => String::from_utf8_lossy(&out.stdout)
            .lines()
            .filter_map(|l| {
                let (i, m) = l.split_once(',')?;
                Some((i.trim().parse().ok()?, m.trim().parse().ok()))
            })
            .collect(),
        Err(TimedErr::Io(e)) if e.kind() == ErrorKind::NotFound => Vec::new(),
        Err(TimedErr::Io(e)) => {
            eprintln!("lina-node: no GPU is read: nvidia-smi failed: {e}");
            Vec::new()
        }
        Err(TimedErr::Timeout) => {
            eprintln!("lina-node: no GPU is read: nvidia-smi did not answer in {limit:?}");
            Vec::new()
        }
    }
}

pub async fn read_permissions() -> Permissions {
    if !cfg!(target_os = "macos") || !Path::new(DRIVER).is_file() {
        return Permissions::default();
    }
    ask_permissions(Command::new(DRIVER), PROBE_LIMIT).await
}

async fn ask_permissions(mut cmd: Command, limit: Duration) -> Permissions {
    cmd.args(["permissions", "status", "--json"]).env_clear();
    for var in ["HOME", "USER"] {
        if let Some(val) = env::var_os(var) {
            cmd.env(var, val);
        }
    }
    cmd.env("PATH", "/usr/bin:/bin")
        .env(
            "TMPDIR",
            env::var_os("TMPDIR").unwrap_or_else(|| OsString::from("/tmp")),
        )
        .env("CUA_DRIVER_RS_TELEMETRY_ENABLED", "0")
        .env("CUA_DRIVER_CLI_TELEMETRY_CHILD", "1")
        .env("CUA_DRIVER_HOST_BUNDLE_ID", "app.lina-os.helper");
    let Ok(out) = run_timed(cmd, limit, false).await else {
        return Permissions::default();
    };
    let Ok(Value::Object(obj)) = serde_json::from_slice::<Value>(&out.stdout) else {
        return Permissions::default();
    };
    let holds = |k| obj.get(k).and_then(Value::as_bool) == Some(true);
    Permissions::new(holds("screen_recording"), holds("accessibility"))
}

#[derive(Clone, Copy)]
pub struct Every {
    pub update: Duration,
    pub retry: Duration,
}

#[derive(Clone)]
pub struct Proof {
    version: String,
    at: Instant,
    failed: Option<Failure>,
    gone: bool,
    mode: Mode,
}

pub enum Note {
    Proving,
    Waiting(String),
    Checked(Option<Proof>),
}

pub struct Kept {
    pub tool: &'static Tool,
    pub binary: PathBuf,
    pub gpu: Option<u32>,
    proof: Option<Proof>,
    /// Node start counts as updated so the first vendor update runs one period later.
    updated: Instant,
    checking: bool,
    proving: bool,
    waiting: Option<String>,
    unfit: bool,
}

impl Kept {
    pub fn new(tool: &'static Tool, binary: PathBuf) -> Self {
        Self {
            tool,
            binary,
            gpu: None,
            proof: None,
            updated: Instant::now(),
            checking: false,
            proving: false,
            waiting: None,
            unfit: false,
        }
    }

    pub fn mode(&self) -> Option<Mode> {
        (!self.proving).then(|| self.passed()).flatten()
    }

    pub(crate) fn passed(&self) -> Option<Mode> {
        let proof = self.proof.as_ref()?;
        // A pass at an older version does not count while the new version's proof waits for a GPU.
        let stale = self.waiting.as_ref().is_some_and(|v| *v != proof.version);
        (!self.unfit && !stale && proof.failed.is_none() && !proof.gone).then_some(proof.mode)
    }

    pub fn failing(&self) -> Option<Failing> {
        if self.unfit {
            return None;
        }
        Some(Failing {
            tool: self.tool.name,
            failure: self.proof.as_ref()?.failed.clone()?,
        })
    }

    pub fn apply(&mut self, note: Note) {
        if matches!(note, Note::Proving) {
            self.proving = true;
            return;
        }
        (self.checking, self.proving, self.gpu) = (false, false, None);
        match note {
            Note::Waiting(v) => self.waiting = Some(v),
            Note::Checked(proof) => {
                self.waiting = None;
                if proof.is_some() {
                    self.proof = proof;
                }
            }
            Note::Proving => unreachable!(),
        }
    }
}

pub struct Gpus<'a> {
    pub offered: &'a [Gpu],
    pub free: Vec<u32>,
}

pub fn round(
    tools: &mut [Kept],
    busy: &[&str],
    mut gpus: Gpus<'_>,
    folder: &Path,
    every: Every,
    unconfined: bool,
    notes: &UnboundedSender<(usize, Note)>,
) {
    for (index, kept) in tools.iter_mut().enumerate() {
        let need = kept.tool.needs.gpu_memory;
        kept.unfit = need.is_some_and(|m| gpus.offered.iter().all(|g| g.memory < m));
        if kept.unfit || kept.checking {
            continue;
        }
        let update = kept.updated.elapsed() >= every.update && !busy.contains(&kept.tool.name);
        if update {
            kept.updated = Instant::now();
            kept.proving = true;
        }
        // Updaters need no GPU; only a waiting proof claims one.
        kept.gpu = need
            .filter(|_| kept.waiting.is_some() && !update)
            .and_then(|m| {
                let idx = gpus
                    .offered
                    .iter()
                    .filter(|g| g.memory >= m && gpus.free.contains(&g.index))
                    .min_by_key(|g| g.memory)?
                    .index;
                gpus.free.retain(|&f| f != idx);
                Some(idx)
            });
        kept.checking = true;
        let job = Job {
            tool: kept.tool,
            binary: kept.binary.clone(),
            proof: kept.proof.clone(),
            update,
            every,
            unconfined,
            gpu: kept.gpu,
            folder: folder.join(format!("proof-{}", kept.tool.name)),
        };
        tokio::spawn(check(index, job, notes.clone()));
    }
}

struct Job {
    tool: &'static Tool,
    binary: PathBuf,
    proof: Option<Proof>,
    update: bool,
    every: Every,
    unconfined: bool,
    gpu: Option<u32>,
    folder: PathBuf,
}

fn fail(kind: FailureKind, exit_code: Option<i32>, tail: impl Into<String>) -> Failure {
    Failure {
        kind,
        exit_code,
        tail: tail.into(),
    }
}

async fn check(index: usize, job: Job, notes: UnboundedSender<(usize, Note)>) {
    let name = job.tool.name;
    if job.update {
        update(name, &job.binary).await;
    }
    let due = |ver: &str| {
        job.proof.as_ref().is_none_or(|p| {
            let age = if p.failed.is_none() && !p.gone {
                job.every.update
            } else {
                job.every.retry
            };
            p.version != ver || p.at.elapsed() >= age
        })
    };
    let proof = match version(&job.binary).await {
        Err(f)
            if job
                .proof
                .as_ref()
                .is_some_and(|p| p.failed == f && p.gone == f.is_none()) =>
        {
            None
        }
        Err(failure) => {
            match &failure {
                None => eprintln!("lina-node: {name} is not on this machine"),
                Some(f) => eprintln!("lina-node: {name} failed: {f:?}"),
            }
            Some(Proof {
                version: String::new(),
                at: Instant::now(),
                gone: failure.is_none(),
                failed: failure,
                mode: Mode::Confined,
            })
        }
        Ok(ver) if !due(&ver) => None,
        Ok(ver) if job.tool.needs.gpu_memory.is_some() && job.gpu.is_none() => {
            let _ = notes.send((index, Note::Waiting(ver)));
            return;
        }
        Ok(ver) => {
            let _ = notes.send((index, Note::Proving));
            let passed = prove(&job).await;
            match &passed {
                Ok(Mode::Confined) => eprintln!("lina-node: {name} {ver} proven"),
                Ok(Mode::Unconfined) => {
                    eprintln!("lina-node: {name} {ver} proven without its sandbox")
                }
                Err(f) => eprintln!("lina-node: {name} {ver} failed: {f:?}"),
            }
            Some(Proof {
                version: ver,
                at: Instant::now(),
                mode: *passed.as_ref().unwrap_or(&Mode::Confined),
                failed: passed.err(),
                gone: false,
            })
        }
    };
    let _ = notes.send((index, Note::Checked(proof)));
}

async fn run_arg(binary: &Path, arg: &str, limit: Duration) -> Result<Output, Failure> {
    let mut cmd = Command::new(binary);
    cmd.arg(arg);
    match run_timed(cmd, limit, true).await {
        Ok(out) => Ok(out),
        Err(TimedErr::Io(e)) => Err(fail(FailureKind::NoStart, None, e.to_string())),
        Err(TimedErr::Timeout) => Err(fail(FailureKind::Timeout, None, "")),
    }
}

fn tail(text: &str) -> &str {
    &text[text.ceil_char_boundary(text.len().saturating_sub(TAIL_MAX))..]
}

fn combined(out: &Output) -> String {
    format!(
        "{}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    )
}

async fn update(name: &str, binary: &Path) {
    match run_arg(binary, UPDATE, UPDATE_LIMIT).await {
        Ok(out) if out.status.success() => {
            eprintln!("lina-node: {name} updated: {}", tail(combined(&out).trim()))
        }
        Ok(out) => eprintln!(
            "lina-node: {name} update ended with {}: {}",
            out.status,
            tail(combined(&out).trim())
        ),
        Err(f) => eprintln!("lina-node: {name} update: {f:?}"),
    }
}

async fn version(binary: &Path) -> Result<String, Option<Failure>> {
    if !binary.exists() {
        return Err(None);
    }
    let out = run_arg(binary, VERSION, VERSION_LIMIT)
        .await
        .map_err(Some)?;
    // 127 (Linux) or 126 (macOS bash exec) means a stale shim whose underlying binary is gone.
    if matches!(out.status.code(), Some(126 | 127)) {
        return Err(None);
    }
    if !out.status.success() {
        let msg = combined(&out);
        return Err(Some(fail(
            FailureKind::Version,
            out.status.code(),
            tail(msg.trim()),
        )));
    }
    Ok(String::from_utf8_lossy(&out.stdout).trim().to_owned())
}

async fn prove(job: &Job) -> Result<Mode, Failure> {
    let missed = match attempt(job, Mode::Confined).await {
        Ok(()) => return Ok(Mode::Confined),
        Err(m) => m,
    };
    let Some(refused) = job
        .tool
        .unconfined
        .as_ref()
        .and_then(|u| missed.1.lines().find(|l| l.contains(u.refused)))
    else {
        return Err(missed.0);
    };
    if !job.unconfined {
        return Err(fail(
            FailureKind::Sandbox,
            missed.0.exit_code,
            refused.trim(),
        ));
    }
    attempt(job, Mode::Unconfined)
        .await
        .map(|()| Mode::Unconfined)
        .map_err(|m| m.0)
}

async fn attempt(job: &Job, mode: Mode) -> Result<(), (Failure, String)> {
    let token = Uuid::new_v4().to_string();
    let brief = match &job.tool.proof {
        Some(proof) => proof.brief.to_owned(),
        None => format!(
            "# LINA proves this tool works. Run the one shell command below in this folder, \
             exactly as written, then stop.\nprintf '%s\\n' {token} > proof.txt\n"
        ),
    };
    let ended = proof_run(job, mode, &brief).await.map_err(|e| {
        (
            fail(FailureKind::NoStart, None, e.to_string()),
            String::new(),
        )
    })?;
    let passed = match &job.tool.proof {
        Some(p) => {
            ended.is_some_and(|s| s.success())
                && fs::metadata(job.folder.join(p.file)).is_ok_and(|f| f.is_file() && f.len() > 0)
        }
        None => fs::read_to_string(job.folder.join("proof.txt")).is_ok_and(|t| t.trim() == token),
    };
    if passed {
        let _ = fs::remove_dir_all(&job.folder);
        return Ok(());
    }
    let raw = fs::read(job.folder.join("output.log")).unwrap_or_default();
    let output = String::from_utf8_lossy(&raw).trim().to_owned();
    let kind = if ended.is_some() {
        FailureKind::NoToken
    } else {
        FailureKind::Timeout
    };
    Err((
        fail(kind, ended.and_then(|s| s.code()), tail(&output)),
        output,
    ))
}

async fn proof_run(job: &Job, mode: Mode, brief: &str) -> io::Result<Option<ExitStatus>> {
    let folder = &job.folder;
    if folder.exists() {
        fs::remove_dir_all(folder)?;
    }
    fs::create_dir_all(folder)?;
    let stdin = match job.tool.brief {
        Brief::Stdin => {
            fs::write(folder.join("brief.md"), brief)?;
            Stdio::from(File::open(folder.join("brief.md"))?)
        }
        Brief::After(_) => Stdio::null(),
    };
    let output = File::create(folder.join("output.log"))?;
    let mut cmd = held_command(&job.binary, job.tool, mode, &[folder])?;
    cmd.args(job.tool.args(mode, brief, false))
        .current_dir(folder)
        .process_group(0)
        .kill_on_drop(true)
        .stdin(stdin)
        .stdout(output.try_clone()?)
        .stderr(output);
    if let Some(gpu) = job.gpu {
        cmd.env("CUDA_DEVICE_ORDER", "PCI_BUS_ID")
            .env("CUDA_VISIBLE_DEVICES", gpu.to_string());
    }
    let mut child = cmd.spawn()?;
    let group = child_group(&child);
    let ended = time::timeout(PROOF_LIMIT, child.wait()).await;
    kill_group(group, Signal::KILL);
    match ended {
        Ok(status) => Ok(Some(status?)),
        Err(_) => {
            let _ = child.wait().await;
            Ok(None)
        }
    }
}

#[cfg(test)]
#[rustfmt::skip]
mod tests {
    use serde_json::json;

    use super::*;
    use crate::test_support::{TempDir, stand_in_cmd};

    const FIRST: Gpu = Gpu { index: 0, memory: 24564 };
    const THIRD: Gpu = Gpu { index: 2, memory: 49140 };

    #[tokio::test]
    async fn gpus_and_permissions_probes_handle_valid_invalid_missing_and_timeouts() {
        let temp = TempDir::new("probes");
        let found = ask_gpus(stand_in_cmd(temp.path(), "smi", "printf '0, 24564\\n1, [N/A]\\n2, 49140\\n'\n"), Duration::from_secs(2)).await;
        assert_eq!(keep_gpus(found.clone(), None), [FIRST, THIRD]);
        assert_eq!(keep_gpus(found.clone(), Some(&[1, 2, 5])), [THIRD]);
        assert_eq!(keep_gpus(found, Some(&[])), []);
        assert_eq!(ask_gpus(stand_in_cmd(temp.path(), "smi-sleep", "exec sleep 30\n"), Duration::from_millis(200)).await, []);
        assert_eq!(ask_gpus(Command::new(temp.path().join("missing")), Duration::from_secs(2)).await, []);

        let one = "printf '%s' '{\"accessibility\": true, \"screen_recording\": false, \"screen_recording_capturable\": true}'\n";
        let both = "printf '%s' '{\"accessibility\": true, \"screen_recording\": true}'\nexit 1\n";
        let neither = "printf '%s' '{\"accessibility\": false}'\n";
        for (name, body, limit, expected) in [
            ("one", one, Duration::from_secs(2), json!(["accessibility"])),
            ("both", both, Duration::from_secs(2), json!(["screen_recording", "accessibility"])),
            ("neither", neither, Duration::from_secs(2), json!([])),
            ("garbage", "printf '%s' 'nope'\n", Duration::from_secs(2), json!([])),
            ("asleep", "exec sleep 30\n", Duration::from_millis(200), json!([])),
        ] {
            let got = ask_permissions(stand_in_cmd(temp.path(), name, body), limit).await;
            assert_eq!(serde_json::to_value(&got).unwrap(), expected, "{name}");
        }
        let missing = ask_permissions(Command::new(temp.path().join("missing-driver")), Duration::from_secs(2)).await;
        assert_eq!(serde_json::to_value(&missing).unwrap(), json!([]));
        if !cfg!(target_os = "macos") {
            assert_eq!(read_permissions().await, Permissions::default());
        }
    }
}
