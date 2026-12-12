//! `lina-node`: polls the core, drives runs in task folders, renews leases, and reports outcomes.

mod disk;
mod drive;
mod fetch;
mod folder;
mod protocol;
mod seal;
mod secrets;
mod skills;
mod upkeep;

use std::collections::HashMap;
use std::env;
use std::fs::{self, File, OpenOptions, Permissions, TryLockError};
use std::io::{self, Write};
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt, symlink};
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::sync::{Arc, OnceLock};
use std::time::Duration;

use lina_core::goals::node_tools::{self, Mode};
use lina_core::nodes::{Facts, Gpu, Os, Permissions as HostPermissions};
use rustix::io::Errno;
use rustix::process::{self, Pid};
use serde::{Deserialize, Serialize};
use tokio::sync::{mpsc, oneshot};
use tokio::task::{AbortHandle, JoinHandle};
use uuid::Uuid;

use disk::Full;
use drive::Limits;
use fetch::FetchError;
use protocol::{CallError, Core, Failing, Given, Held};
use upkeep::{Every, Kept, Note};

const USAGE: &str = "\
usage: lina-node --version
       lina-node join <core url> <code> [--room <n>] [--gpu <indexes>|none] [--gpu-slots <n>]
                        [--unsteady] [--slow-link] [--unconfined] [--folder <path>]
       lina-node run [<folder>] [--push-every <seconds>] [--wall <seconds>]
                        [--update-every <seconds>] [--retry-every <seconds>] [--disk <GiB>]
       lina-node fetch [--disk <GiB>] <pointer path | sha256>";

const DEFAULT_LIMITS: Limits = Limits {
    push_every: Duration::from_secs(600),
    wall: Duration::from_secs(12 * 60 * 60),
    disk: 50,
};
const DEFAULT_EVERY: Every = Every {
    update: Duration::from_secs(24 * 60 * 60),
    retry: Duration::from_secs(60 * 60),
};
const DEFAULT_ROOM: u32 = 2;
pub(crate) const PAUSE: Duration = Duration::from_secs(5);

#[derive(Debug, thiserror::Error)]
enum Error {
    #[error("{USAGE}")]
    Usage,
    #[error("could not read state.json: {0}")]
    Read(#[from] io::Error),
    #[error("state.json is not valid: {0}")]
    State(#[from] serde_json::Error),
    #[error(transparent)]
    Client(#[from] reqwest::Error),
    #[error("the join failed: {0}")]
    Join(#[from] CallError),
    #[error("there is no home directory; name the folder with --folder")]
    NoHome,
    #[error("could not write state.json: {0}")]
    Write(io::Error),
    #[error("could not move ~/.lina-runner to ~/.lina-node: {0}")]
    Moved(io::Error),
    #[error(transparent)]
    Fetch(#[from] FetchError),
    #[error("could not remove the secrets an earlier run left: {0}")]
    Secrets(io::Error),
}

#[derive(Deserialize, Serialize)]
struct State {
    core: String,
    token: String,
    room: u32,
    #[serde(default = "yes")]
    steady: bool,
    #[serde(default = "yes")]
    fast_link: bool,
    #[serde(default)]
    unconfined: bool,
    #[serde(default)]
    gpus: Option<Vec<u32>>,
    #[serde(default = "one")]
    gpu_slots: u32,
}

fn yes() -> bool {
    true
}
fn one() -> u32 {
    1
}

fn read_facts(slots: u32, gpu_slots: u32, steady: bool, fast_link: bool) -> Facts {
    // SAFETY: sysconf takes a name and touches no memory of ours.
    let sys = |name| u64::try_from(unsafe { libc::sysconf(name) }).unwrap_or_default();
    Facts {
        os: if cfg!(target_os = "macos") {
            Os::Macos
        } else {
            Os::Linux
        },
        arch: env::consts::ARCH.to_owned(),
        cpus: u32::try_from(sys(libc::_SC_NPROCESSORS_ONLN)).unwrap_or_default(),
        memory: sys(libc::_SC_PHYS_PAGES) * sys(libc::_SC_PAGESIZE) / (1024 * 1024),
        gpus: Vec::new(),
        permissions: HostPermissions::default(),
        unconfined: Vec::new(),
        user_setup: Vec::new(),
        slots,
        gpu_slots,
        steady,
        fast_link,
        hostname: hostname(),
    }
}

fn hostname() -> String {
    let mut name = [0u8; 256];
    // SAFETY: gethostname writes at most the buffer's length into the buffer we own.
    if unsafe { libc::gethostname(name.as_mut_ptr().cast(), name.len()) } != 0 {
        return String::new();
    }
    let end = name.iter().position(|&b| b == 0).unwrap_or(name.len());
    String::from_utf8_lossy(&name[..end]).into_owned()
}

/// Keeps a stopped batch drive's GPU reserved until its process group exits.
struct Batch {
    gpu: u32,
    drive: AbortHandle,
    group: Arc<OnceLock<Pid>>,
}

impl Batch {
    fn running(&self) -> bool {
        !self.drive.is_finished()
            || self
                .group
                .get()
                .is_some_and(|&g| process::test_kill_process_group(g) != Err(Errno::SRCH))
    }
}

fn room(facts: &Facts, held: impl Iterator<Item = Option<u32>>) -> u32 {
    held.fold(facts.slots, |free, gpu| {
        free.saturating_sub(gpu.map_or(1, |_| facts.gpu_slots))
    })
}

fn free_gpus(
    offered: &[Gpu],
    held: impl Iterator<Item = u32>,
    batches: &mut Vec<Batch>,
) -> Vec<u32> {
    batches.retain(Batch::running);
    let taken: Vec<u32> = held.chain(batches.iter().map(|b| b.gpu)).collect();
    offered
        .iter()
        .map(|g| g.index)
        .filter(|i| !taken.contains(i))
        .collect()
}

struct Holding {
    claim: Uuid,
    stop: oneshot::Sender<()>,
    tool: Option<String>,
    gpu: Option<u32>,
    notes: mpsc::UnboundedSender<String>,
}

struct Runner {
    folder: PathBuf,
    core: Arc<Core>,
    facts: Facts,
    offered: Option<Vec<u32>>,
    limits: Limits,
    every: Every,
    unconfined: bool,
    tools: Vec<Kept>,
    held: HashMap<Uuid, Holding>,
    batches: Vec<Batch>,
    full: bool,
    drives: HashMap<Uuid, JoinHandle<()>>,
    reported: mpsc::UnboundedSender<Uuid>,
    notes: mpsc::UnboundedSender<(usize, Note)>,
}

fn try_lock(file: &File) -> io::Result<bool> {
    match file.try_lock() {
        Ok(()) => Ok(true),
        Err(TryLockError::WouldBlock) => Ok(false),
        Err(TryLockError::Error(e)) => Err(e),
    }
}

impl Runner {
    fn standing(&self) -> (Vec<&'static str>, Vec<Failing>) {
        (
            self.tools
                .iter()
                .filter(|k| k.mode().is_some())
                .map(|k| k.tool.name)
                .collect(),
            self.tools.iter().filter_map(Kept::failing).collect(),
        )
    }

    fn free_gpus(&mut self) -> Vec<u32> {
        let held = self.held.values().filter_map(|h| h.gpu);
        let proofs = self.tools.iter().filter_map(|k| k.gpu);
        free_gpus(&self.facts.gpus, held.chain(proofs), &mut self.batches)
    }

    async fn fits(&mut self) -> bool {
        let (folder, gib) = (self.folder.clone(), self.limits.disk);
        let swept = tokio::task::spawn_blocking(move || {
            let gate = disk::gate(&folder)?;
            if !try_lock(&gate)? {
                return Ok(None);
            }
            // Take after `gate` to avoid deadlocking with fetch (`downloads` then `gate`).
            let downloads = disk::downloads(&folder)?;
            disk::sweep(&folder, disk::bytes(gib), 0, try_lock(&downloads)?).map(Some)
        })
        .await;
        let fits = match swept.map_err(io::Error::other).and_then(|r| r) {
            Ok(Some(fits)) => fits,
            Ok(None) => !self.full,
            Err(e) => {
                eprintln!("lina-node: could not measure the disk: {e}");
                true
            }
        };
        if !fits && !self.full {
            eprintln!("lina-node: {}", Full(gib));
        }
        self.full = !fits;
        fits
    }

    async fn poll(&mut self) -> Duration {
        self.facts.permissions = upkeep::read_permissions().await;
        let names_if = |pred: fn(&Kept) -> bool| -> Vec<String> {
            self.tools
                .iter()
                .filter(|k| pred(k))
                .map(|k| k.tool.name.to_owned())
                .collect()
        };
        self.facts.unconfined = names_if(|k| k.passed() == Some(Mode::Unconfined));
        self.facts.user_setup = names_if(|k| k.passed().is_some() && k.tool.reads_user);
        let mut avail = room(&self.facts, self.held.values().map(|h| h.gpu));
        // Poll with room=0 when full so held leases still renew.
        if avail > 0 && !self.fits().await {
            avail = 0;
        }
        let (gpus, (names, failing)) = (self.free_gpus(), self.standing());
        let claims: Vec<Held> = self
            .held
            .iter()
            .map(|(&run, h)| Held {
                run,
                claim: h.claim,
            })
            .collect();
        let answer = match self
            .core
            .poll(&self.facts, avail, &gpus, &names, &failing, &claims)
            .await
        {
            Ok(answer) => answer,
            Err(error) => {
                eprintln!("lina-node: {error}");
                return PAUSE;
            }
        };
        for run in answer.stop {
            if let Some(h) = self.held.remove(&run) {
                let _ = h.stop.send(());
            }
        }
        for noted in answer.notes {
            if let Some(h) = self.held.get(&noted.run) {
                let _ = h.notes.send(noted.words);
            }
        }
        if let Some(given) = answer.run {
            self.start(given);
        }
        Duration::try_from_secs_f64(answer.lease / 3.0).unwrap_or(PAUSE)
    }

    fn start(&mut self, given: Given) {
        let (run, task) = (given.run, given.task);
        let tool = self
            .tools
            .iter()
            .filter(|k| given.tool.as_deref() == Some(k.tool.name))
            .find_map(|k| Some((k.tool, k.binary.clone(), k.mode()?)));
        let held = Held {
            run,
            claim: given.claim,
        };
        let (stop, mut stopped) = oneshot::channel();
        let (notes, noted) = mpsc::unbounded_channel();
        self.held.insert(
            run,
            Holding {
                claim: given.claim,
                stop,
                tool: given.tool.clone(),
                gpu: given.gpu,
                notes,
            },
        );
        let (folder, limits) = (self.folder.clone(), self.limits);
        let (core, reported) = (Arc::clone(&self.core), self.reported.clone());
        let before = self.drives.remove(&task);
        self.drives.retain(|_, d| !d.is_finished());
        let (gpu, group) = (given.gpu, Arc::new(OnceLock::new()));
        let led = Arc::clone(&group);
        let drive = tokio::spawn(async move {
            if let Some(before) = before {
                let _ = before.await;
            }
            let ties = drive::Ties {
                led: &led,
                notes: noted,
            };
            let Some(report) =
                drive::drive(&core, &folder, given, tool, limits, ties, &mut stopped).await
            else {
                return;
            };
            // Deliver in a detached task so a slow core does not block the task's next run.
            tokio::spawn(async move {
                loop {
                    tokio::select! {
                        _ = &mut stopped => return,
                        res = core.end(held, &report) => match res {
                            Ok(()) => break,
                            Err(e) => eprintln!("lina-node: run {}: {e}", held.run),
                        },
                    }
                    tokio::select! {
                        _ = &mut stopped => return,
                        () = tokio::time::sleep(PAUSE) => {}
                    }
                }
                let _ = reported.send(held.run);
            });
        });
        if let Some(gpu) = gpu {
            self.batches.push(Batch {
                gpu,
                drive: drive.abort_handle(),
                group,
            });
        }
        self.drives.insert(task, drive);
        eprintln!("lina-node: took run {run} of task {task}");
    }

    async fn serve(
        mut self,
        mut reported: mpsc::UnboundedReceiver<Uuid>,
        mut notes: mpsc::UnboundedReceiver<(usize, Note)>,
    ) {
        loop {
            self.facts.gpus = upkeep::read_gpus(self.offered.as_deref(), self.facts.memory).await;
            let free = self.free_gpus();
            let busy: Vec<&str> = self
                .held
                .values()
                .filter_map(|h| h.tool.as_deref())
                .collect();
            upkeep::round(
                &mut self.tools,
                &busy,
                upkeep::Gpus {
                    offered: &self.facts.gpus,
                    free,
                },
                &self.folder,
                self.every,
                self.unconfined,
                &self.notes,
            );
            let standing = self.standing();
            let sleep = tokio::time::sleep(self.poll().await);
            tokio::pin!(sleep);
            loop {
                tokio::select! {
                    () = &mut sleep => break,
                    Some(run) = reported.recv() => { self.held.remove(&run); break; }
                    Some((index, note)) = notes.recv() => {
                        self.tools[index].apply(note);
                        if self.standing() != standing { break; }
                    }
                }
            }
        }
    }
}

fn gib(text: &str) -> Option<u64> {
    text.parse().ok().filter(|&n| n > 0)
}
fn seconds(text: &str) -> Option<Duration> {
    text.parse::<f64>()
        .ok()
        .filter(|s| *s > 0.0)
        .and_then(|s| Duration::try_from_secs_f64(s).ok())
}

fn parse_join(core: &str, flags: &[String]) -> Option<(State, Option<PathBuf>)> {
    let (mut room, mut folder) = (DEFAULT_ROOM, None);
    let (mut steady, mut fast_link, mut unconfined) = (true, true, false);
    let (mut gpus, mut gpu_slots) = (None, None);
    let mut it = flags.iter();
    while let Some(flag) = it.next() {
        match flag.as_str() {
            "--room" => room = it.next()?.parse().ok()?,
            "--gpu" => {
                let v = it.next()?;
                let list = if v == "none" {
                    Vec::new()
                } else {
                    v.split(',')
                        .map(|s| s.parse().ok())
                        .collect::<Option<_>>()?
                };
                gpus = Some(list);
            }
            "--gpu-slots" => gpu_slots = Some(it.next()?.parse().ok()?),
            "--unsteady" => steady = false,
            "--slow-link" => fast_link = false,
            "--unconfined" => unconfined = true,
            "--folder" => folder = Some(PathBuf::from(it.next()?)),
            _ => return None,
        }
    }
    if gpu_slots.is_some_and(|s| !(1..=room).contains(&s)) {
        return None;
    }
    let state = State {
        core: core.to_owned(),
        token: String::new(),
        room,
        steady,
        fast_link,
        unconfined,
        gpus,
        gpu_slots: gpu_slots.unwrap_or_else(one),
    };
    Some((state, folder))
}

async fn dispatch(args: &[String]) -> Result<(), Error> {
    match args {
        [cmd, core, code, flags @ ..] if cmd == "join" => {
            let (state, folder) = parse_join(core, flags).ok_or(Error::Usage)?;
            join(code, state, folder).await
        }
        [cmd, rest @ ..] if cmd == "run" => {
            let (folder, flags) = match rest {
                [folder, flags @ ..] if !folder.starts_with("--") => (PathBuf::from(folder), flags),
                flags => (home_folder()?, flags),
            };
            let (mut limits, mut every) = (DEFAULT_LIMITS, DEFAULT_EVERY);
            for pair in flags.chunks(2) {
                let [flag, val] = pair else {
                    return Err(Error::Usage);
                };
                match flag.as_str() {
                    "--disk" => limits.disk = gib(val).ok_or(Error::Usage)?,
                    "--push-every" => limits.push_every = seconds(val).ok_or(Error::Usage)?,
                    "--wall" => limits.wall = seconds(val).ok_or(Error::Usage)?,
                    "--update-every" => every.update = seconds(val).ok_or(Error::Usage)?,
                    "--retry-every" => every.retry = seconds(val).ok_or(Error::Usage)?,
                    _ => return Err(Error::Usage),
                }
            }
            run(&folder, limits, every).await
        }
        [cmd, flags @ .., target] if cmd == "fetch" => {
            let disk = match flags {
                [] => DEFAULT_LIMITS.disk,
                [flag, val] if flag == "--disk" => gib(val).ok_or(Error::Usage)?,
                _ => return Err(Error::Usage),
            };
            fetch::fetch(target, disk).await.map_err(Error::from)
        }
        _ => Err(Error::Usage),
    }
}

/// The folder of a node that names none: `~/.lina-node`. A machine joined while the program was `lina-runner`
/// keeps its state, task folders and file cache in `~/.lina-runner`; that folder is moved here once, whole.
fn home_folder() -> Result<PathBuf, Error> {
    let home = env::home_dir().ok_or(Error::NoHome)?;
    let (folder, former) = (home.join(".lina-node"), home.join(".lina-runner"));
    if !folder.join("state.json").exists() && former.join("state.json").is_file() {
        // Links first: a move cut short is taken up again, and a link already turned is left alone.
        for task in fs::read_dir(former.join("tasks")).into_iter().flatten() {
            let large = task.map_err(Error::Moved)?.path().join("work/large");
            if fs::symlink_metadata(&large).is_ok_and(|m| m.is_dir()) {
                relink(&large, &former, &folder).map_err(Error::Moved)?;
            }
        }
        fs::rename(&former, &folder).map_err(Error::Moved)?;
        eprintln!(
            "lina-node: moved {} to {}",
            former.display(),
            folder.display()
        );
    }
    Ok(folder)
}

/// Turns the large-file links under `dir` to the file cache's place after the move: each holds the cache's full path.
fn relink(dir: &Path, former: &Path, folder: &Path) -> io::Result<()> {
    for entry in fs::read_dir(dir)? {
        let path = entry?.path();
        let kind = fs::symlink_metadata(&path)?;
        if kind.is_dir() {
            relink(&path, former, folder)?;
        } else if kind.is_symlink()
            && let Ok(kept) = fs::read_link(&path)?.strip_prefix(former)
        {
            fs::remove_file(&path)?;
            symlink(folder.join(kept), &path)?;
        }
    }
    Ok(())
}

/// Opens state.json mode 0600 before calling join so an unwritable folder fails while the code is
/// still valid.
async fn join(code: &str, mut state: State, folder: Option<PathBuf>) -> Result<(), Error> {
    let folder = match folder {
        Some(f) => f,
        None => home_folder()?,
    };
    let mut file = (|| {
        fs::create_dir_all(&folder)?;
        let f = OpenOptions::new()
            .create(true)
            .write(true)
            .truncate(false)
            .mode(0o600)
            .open(folder.join("state.json"))?;
        f.set_permissions(Permissions::from_mode(0o600))?;
        Ok(f)
    })()
    .map_err(Error::Write)?;
    let joined = protocol::join(&state.core, code).await?;
    state.token = joined.token;
    let bytes = serde_json::to_vec(&state)?;
    file.set_len(0)
        .and_then(|()| file.write_all(&bytes))
        .map_err(Error::Write)?;
    drop(file);
    eprintln!(
        "lina-node: joined as node {}; its folder is {}",
        joined.node,
        folder.display()
    );
    run(&folder, DEFAULT_LIMITS, DEFAULT_EVERY).await
}

async fn run(folder: &Path, limits: Limits, every: Every) -> Result<(), Error> {
    let state: State = serde_json::from_slice(&fs::read(folder.join("state.json"))?)?;
    let ((reported, reports), (notes, noted)) =
        (mpsc::unbounded_channel(), mpsc::unbounded_channel());
    let tools: Vec<Kept> = node_tools::found()
        .into_iter()
        .map(|(t, b)| Kept::new(t, b))
        .collect();
    let names: Vec<&str> = tools.iter().map(|k| k.tool.name).collect();
    eprintln!("lina-node: tools on PATH: {}", names.join(" "));
    let runner = Runner {
        folder: folder.to_owned(),
        core: Arc::new(Core::new(&state.core, state.token)?),
        facts: read_facts(state.room, state.gpu_slots, state.steady, state.fast_link),
        offered: state.gpus,
        limits,
        every,
        unconfined: state.unconfined,
        tools,
        held: HashMap::new(),
        batches: Vec::new(),
        full: false,
        drives: HashMap::new(),
        reported,
        notes,
    };
    secrets::clear(folder).map_err(Error::Secrets)?;
    runner.serve(reports, noted).await;
    Ok(())
}

#[tokio::main]
async fn main() -> ExitCode {
    let args: Option<Vec<String>> = env::args_os()
        .skip(1)
        .map(|a| a.into_string().ok())
        .collect();
    if args.as_deref() == Some(&["--version".to_owned()]) {
        println!("lina-node {}", lina_core::VERSION);
        return ExitCode::SUCCESS;
    }
    let result = match args.as_deref() {
        Some(args) => dispatch(args).await,
        None => Err(Error::Usage),
    };
    match result {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("lina-node: {error}");
            ExitCode::FAILURE
        }
    }
}

#[cfg(test)]
#[rustfmt::skip]
pub(crate) mod test_support {
    use std::path::{Path, PathBuf};
    use std::process::Command;
    use std::{env, fs};

    use uuid::Uuid;

    use crate::protocol::Handed;

    pub struct TempDir(PathBuf);
    impl TempDir {
        pub fn new(tag: &str) -> Self {
            let p = env::temp_dir().join(format!("lina-node-{tag}-{}-{}", std::process::id(), Uuid::new_v4()));
            let _ = fs::remove_dir_all(&p);
            fs::create_dir_all(&p).unwrap();
            Self(p)
        }
        pub fn path(&self) -> &Path { &self.0 }
    }
    impl Drop for TempDir { fn drop(&mut self) { let _ = fs::remove_dir_all(&self.0); } }

    pub fn write(path: &Path, data: impl AsRef<[u8]>) {
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, data).unwrap();
    }
    pub fn git_init(dir: &Path) { fs::create_dir_all(dir).unwrap(); git(dir, &["init", "-q"]); }
    pub fn git(dir: &Path, args: &[&str]) -> String {
        let out = Command::new("git").current_dir(dir).args(args).envs([
            ("GIT_AUTHOR_NAME", "Stand-in"), ("GIT_AUTHOR_EMAIL", "stand-in@example.invalid"),
            ("GIT_COMMITTER_NAME", "Stand-in"), ("GIT_COMMITTER_EMAIL", "stand-in@example.invalid"),
            ("GIT_CONFIG_GLOBAL", "/dev/null"), ("GIT_CONFIG_NOSYSTEM", "1"),
        ]).output().unwrap();
        assert!(out.status.success(), "git {args:?}: {}", String::from_utf8_lossy(&out.stderr));
        String::from_utf8_lossy(&out.stdout).trim().to_owned()
    }
    pub fn handed(env: &str, value: &[u8]) -> Handed {
        Handed { item: "api".into(), env: env.into(), file: false, value: value.to_vec() }
    }
    pub fn stand_in_cmd(dir: &Path, name: &str, body: &str) -> tokio::process::Command {
        let path = dir.join(name);
        fs::write(&path, body).unwrap();
        let mut cmd = tokio::process::Command::new("/bin/sh");
        cmd.arg(path);
        cmd
    }
}

#[cfg(test)]
#[rustfmt::skip]
mod tests {
    use std::iter;
    use std::os::unix::process::CommandExt;
    use std::process::Command;

    use super::*;

    #[test]
    fn slots_and_stopped_gpu_release() {
        let facts = read_facts(4, 3, true, true);
        for (held, exp) in [(vec![None, None], 2), (vec![Some(0)], 1), (vec![None, Some(0)], 0), (vec![Some(0), Some(1)], 0)] {
            assert_eq!(room(&facts, held.into_iter()), exp);
        }
    }

    #[tokio::test]
    async fn a_stopped_runs_gpu_is_free_only_when_its_process_group_is_gone() {
        let offered = [0, 1].map(|index| Gpu { index, memory: 24564 });
        let mut tool = Command::new("sleep").arg("30").process_group(0).spawn().unwrap();
        let group = Pid::from_raw(i32::try_from(tool.id()).unwrap()).unwrap();
        let drive = tokio::spawn(async {});
        let mut batches = vec![Batch { gpu: 0, drive: drive.abort_handle(), group: Arc::new(OnceLock::from(group)) }];
        drive.await.unwrap();
        let while_alive = free_gpus(&offered, iter::empty(), &mut batches);
        tool.kill().unwrap();
        tool.wait().unwrap();
        assert_eq!(while_alive, [1]);
        assert_eq!(free_gpus(&offered, iter::empty(), &mut batches), [0, 1]);
    }
}
