//! The forge, where a run's files are kept (lina#1472) and the Desk's repositories live (lina#1422). A proven run's
//! files are staged in `crate::artifacts` until [`drive`] commits them under the goal's folder of the area's
//! repository. Every write goes through [`Forge::commit`]. Also keeps the Brain's markdown pages in [`BRAIN`] (lina#1032).

use std::collections::{HashMap, HashSet};
use std::ffi::OsStr;
use std::io;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::Duration;

use serde_json::json;
use tokio::io::AsyncWriteExt as _;
use tokio::process::Command;
use tokio::sync::{Mutex, MutexGuard};
use tokio_postgres::Row;
use tokio_postgres::types::ToSql;
use url::Url;
use uuid::Uuid;

use crate::artifacts;
use crate::goals::RunId;
use crate::large_files::{Pointer, Sha256};
use crate::store::{self, AgentId, Store, StoreError};
use crate::talk::{self, Notice};

pub mod pulls;
pub mod sync;

pub const INBOX: &str = "inbox";
pub const BRAIN: &str = "brain";
const GIT_LIMIT: Duration = Duration::from_secs(120);
const CORE_EMAIL: &str = "lina@localhost";
const HIT_CHARS: usize = 200;
const POINTER_MAX: u64 = 128;
/// Clone of commits and trees without file contents; forges without filter support fall back to a full clone.
const NO_CONTENTS: &str = "--filter=blob:none";

#[derive(Debug, thiserror::Error)]
pub enum ForgeError {
    #[error("git {0} failed: {1}")]
    Git(String, String),
    #[error("git {0} took longer than {GIT_LIMIT:?}")]
    Timeout(String),
    #[error(transparent)]
    Io(#[from] io::Error),
    #[error("the repository has no such file or version")]
    Missing,
    #[error("the forge has no repository named {0}, and the core cannot make one there")]
    NoRepository(String),
    /// The file is no longer the version the writer read: its version now, or `None` when it is gone.
    #[error("the file changed since it was read")]
    Stale(Option<String>),
}

/// True when git reports that the target repository does not exist (as opposed to transport/auth failures).
pub fn repository_absent(error: &ForgeError) -> bool {
    let ForgeError::Git(_, detail) = error else {
        return false;
    };
    let d = detail.to_ascii_lowercase();
    d.contains("does not appear to be a git repository")
        || d.contains("not found")
        || d.contains("does not exist")
}

#[derive(Clone)]
pub struct Author {
    pub name: String,
    pub email: String,
}

impl Author {
    pub fn core() -> Self {
        Self {
            name: "LINA".to_owned(),
            email: CORE_EMAIL.to_owned(),
        }
    }
    pub fn is_core(&self) -> bool {
        self.email == CORE_EMAIL
    }
}

pub enum EntryKind {
    Folder,
    File,
}

pub struct Entry {
    pub path: String,
    pub kind: EntryKind,
}

pub struct Listed {
    pub path: String,
    pub changed_at: i64,
    pub kind: ListedKind,
}

pub enum ListedKind {
    Folder,
    File { size: u64, changed_by: Author },
}

pub struct Version {
    pub commit: String,
    pub at: i64,
    pub author: Author,
    pub message: String,
}

pub struct Hit {
    pub path: String,
    pub line: Option<u64>,
    pub text: Option<String>,
}

pub enum Change<'a> {
    Write(&'a [(String, Vec<u8>)]),
    Add(&'a [(String, Vec<u8>)]),
    Remove(&'a [(String, Vec<u8>)]),
}

pub struct Writes<'a> {
    _held: MutexGuard<'a, ()>,
}

pub trait Forge: Sync {
    fn lock(&self) -> impl Future<Output = Writes<'_>> + Send;
    fn commit_held(
        &self,
        writes: &Writes<'_>,
        repo: &str,
        change: Change<'_>,
        author: &Author,
        message: &str,
    ) -> impl Future<Output = Result<String, ForgeError>> + Send;
    fn commit(
        &self,
        repo: &str,
        change: Change<'_>,
        author: &Author,
        message: &str,
    ) -> impl Future<Output = Result<String, ForgeError>> + Send {
        async move {
            let writes = self.lock().await;
            self.commit_held(&writes, repo, change, author, message)
                .await
        }
    }
    fn read(
        &self,
        repo: &str,
        commit: Option<&str>,
        path: &str,
    ) -> impl Future<Output = Result<Vec<u8>, ForgeError>> + Send;
    fn tree(&self, repo: &str) -> impl Future<Output = Result<Vec<Entry>, ForgeError>> + Send;
    fn history(
        &self,
        repo: &str,
        path: &str,
    ) -> impl Future<Output = Result<Vec<Version>, ForgeError>> + Send;
    fn diff(
        &self,
        repo: &str,
        path: &str,
        from: &str,
        to: &str,
    ) -> impl Future<Output = Result<String, ForgeError>> + Send;
    fn search(
        &self,
        repo: &str,
        query: &str,
    ) -> impl Future<Output = Result<Vec<Hit>, ForgeError>> + Send;
    fn head(&self, repo: &str) -> impl Future<Output = Result<Option<String>, ForgeError>> + Send;
    fn files(
        &self,
        repo: &str,
        commit: &str,
        suffix: &str,
    ) -> impl Future<Output = Result<Vec<(String, Vec<u8>)>, ForgeError>> + Send;
}

/// RAII temporary folder under `scratch`, cleaned on drop (including early return or task cancellation).
struct ScratchDir(PathBuf);

impl ScratchDir {
    async fn new(root: &Path) -> io::Result<Self> {
        let path = root.join(Uuid::new_v4().to_string());
        tokio::fs::create_dir_all(&path).await?;
        Ok(Self(path))
    }
}

impl Drop for ScratchDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// What a forge's repository holds of its branches.
#[derive(Default)]
pub struct Branches {
    /// The branch the repository opens on, when it names one.
    pub default: Option<String>,
    /// Each branch with the commit at its tip.
    pub tips: Vec<(String, String)>,
}

impl Branches {
    /// An empty bare repository in `dir` to fetch the listed branches into. git refuses a fetch between repositories
    /// that name their objects by different hashes, and the length of a tip is what a listing says of the hash.
    async fn scratch_repository(&self, dir: &Path) -> Result<PathBuf, ForgeError> {
        let format = if self.tips.iter().any(|(_, tip)| tip.len() == 64) {
            "--object-format=sha256"
        } else {
            "--object-format=sha1"
        };
        git(dir, &["init", "--quiet", "--bare", format, "repo"]).await?;
        Ok(dir.join("repo"))
    }
}

pub struct Git {
    pub url: String,
    pub scratch: PathBuf,
    pub inbox: PathBuf,
    /// Serializes writes across repositories and protects the inbox working copy.
    writes: Mutex<()>,
}

impl Git {
    pub fn new(url: &str, home: &Path) -> Self {
        Self {
            url: url.to_owned(),
            scratch: home.join("forge"),
            inbox: home.join("desk").join("inbox"),
            writes: Mutex::new(()),
        }
    }

    fn url(&self, repo: &str) -> String {
        self.url.replace("{repo}", repo)
    }

    /// The inverse of [`Self::url`]: the repository `url` is this forge's address of. A `file://` address and the
    /// plain absolute path of the same folder name the same place, as in [`Self::local_folder`].
    pub fn repo_named(&self, url: &str) -> Option<String> {
        let (prefix, suffix) = self.url.split_once("{repo}")?;
        let other = match url.strip_prefix("file://") {
            Some(path) => path.to_owned(),
            None => format!("file://{url}"),
        };
        [url, other.as_str()].into_iter().find_map(|address| {
            let repo = address.strip_prefix(prefix)?.strip_suffix(suffix)?;
            (!repo.is_empty() && !repo.contains('/')).then(|| repo.to_owned())
        })
    }

    /// The name of the branch the repository opens on, and the tip of each of its branches.
    pub async fn branches(&self, repo: &str) -> Result<Branches, ForgeError> {
        let scratch = ScratchDir::new(&self.scratch).await?;
        let url = self.url(repo);
        let listed = git(&scratch.0, &["ls-remote", "--symref", "--", &url]).await?;
        let listed = String::from_utf8_lossy(&listed);
        let mut found = Branches::default();
        for entry in listed.lines() {
            let Some((left, name)) = entry.split_once('\t') else {
                continue;
            };
            if name == "HEAD" {
                // The symref line names the branch; the line after it, with the commit, names none.
                if let Some(branch) = left.strip_prefix("ref: refs/heads/") {
                    found.default = Some(branch.to_owned());
                }
            } else if let Some(branch) = name.strip_prefix("refs/heads/") {
                found.tips.push((branch.to_owned(), left.to_owned()));
            }
        }
        Ok(found)
    }

    /// Where `repo` lives on this machine, or `None` on a forge the core has no way to make a repository on.
    fn local_folder(&self, repo: &str) -> Option<String> {
        let url = self.url(repo);
        // git reads a file URL percent-decoded, so the folder made must be the decoded one.
        if url.starts_with("file://") {
            let folder = Url::parse(&url).ok()?.to_file_path().ok()?;
            return folder.into_os_string().into_string().ok();
        }
        Path::new(&url).is_absolute().then_some(url)
    }

    async fn make_repository(&self, repo: &str) -> Result<(), ForgeError> {
        let Some(folder) = self.local_folder(repo) else {
            return Err(ForgeError::NoRepository(repo.to_owned()));
        };
        tokio::fs::create_dir_all(&self.scratch).await?;
        let init = ["init", "--quiet", "--bare", "--", &folder];
        git(&self.scratch, &init).await.map_err(|error| {
            eprintln!("lina-core: making the repository {repo}: {error}");
            ForgeError::NoRepository(repo.to_owned())
        })?;
        Ok(())
    }

    /// One commit, with the version each file of it now has. With `expect`, the file at its path must still be the
    /// version the writer read (`None`: no such file), or nothing is written and `Stale` names the version it is now.
    async fn write(
        &self,
        repo: &str,
        change: Change<'_>,
        author: &Author,
        message: &str,
        expect: Option<(&str, Option<&str>)>,
    ) -> Result<(String, Option<String>), ForgeError> {
        let url = self.url(repo);
        let mut written = None;
        let commit = {
            let (scratch, dir, head) = match self.open_clone(repo, "--depth=1").await {
                Err(error) if repository_absent(&error) => {
                    self.make_repository(repo).await?;
                    self.open_clone(repo, "--depth=1").await?
                }
                opened => opened?,
            };
            let idx = scratch.0.join("index");
            if let Some((path, was)) = expect {
                let now = match &head {
                    Some(h) => line(
                        &dir,
                        &["rev-parse", "--quiet", "--verify", &format!("{h}:{path}")],
                    )
                    .await
                    .ok(),
                    None => None,
                };
                if now.as_deref() != was {
                    return Err(ForgeError::Stale(now));
                }
            }
            let branch = line(&dir, &["symbolic-ref", "HEAD"]).await?;
            let tree_arg = head.as_deref().unwrap_or("--empty");
            git_idx(&dir, &idx, &["read-tree", tree_arg]).await?;
            let (files, add) = match change {
                Change::Write(files) => (files, false),
                Change::Add(files) => (files, true),
                Change::Remove(files) => {
                    if let Some(h) = &head {
                        for (path, bytes) in files {
                            let hash = ["hash-object", "--stdin"];
                            let oid = trim_lossy(&git_in(&dir, &hash, Some(bytes), &[]).await?);
                            let at = format!("{h}:{path}");
                            let rev = ["rev-parse", "--quiet", "--verify", &at];
                            if line(&dir, &rev).await.ok() == Some(oid) {
                                git_idx(&dir, &idx, &["rm", "-q", "--cached", "--", path]).await?;
                            }
                        }
                    }
                    (&[][..], false)
                }
            };
            for (path, bytes) in files {
                let hash = ["hash-object", "-w", "--stdin"];
                let oid = trim_lossy(&git_in(&dir, &hash, Some(bytes), &[]).await?);
                if expect.is_some_and(|(at, _)| at == path) {
                    written = Some(oid.clone());
                }
                let listed = match &head {
                    Some(h) => line(&dir, &["ls-tree", h, "--", path]).await?,
                    None => String::new(),
                };
                if add && !listed.is_empty() {
                    continue;
                }
                let mode = if listed.starts_with("100755 ") {
                    "100755"
                } else {
                    "100644"
                };
                let entry = format!("{mode},{oid},{path}");
                let upd = ["update-index", "--add", "--cacheinfo", &entry];
                git_idx(&dir, &idx, &upd).await?;
            }
            let tree = trim_lossy(&git_idx(&dir, &idx, &["write-tree"]).await?);
            let mut args = vec!["commit-tree", &tree, "-m", message];
            if let Some(h) = head.as_deref()
                && line(&dir, &["rev-parse", &format!("{h}^{{tree}}")]).await? == tree
            {
                h.to_owned()
            } else {
                if let Some(h) = &head {
                    args.extend(["-p", h]);
                }
                let by = [
                    ("GIT_AUTHOR_NAME", OsStr::new(&author.name)),
                    ("GIT_AUTHOR_EMAIL", OsStr::new(&author.email)),
                ];
                let commit = trim_lossy(&git_in(&dir, &args, None, &by).await?);
                // Non-forced push: if the branch moved, fail so the next pass retries on the new head.
                let refspec = format!("{commit}:{branch}");
                git(&dir, &["push", "--quiet", "--", &url, &refspec]).await?;
                commit
            }
        };
        if repo == INBOX
            && let Err(error) = self.check_out().await
        {
            eprintln!("lina-core: checking out the inbox: {error}");
        }
        Ok((commit, written))
    }

    /// Writes one file only when it is still `was`, the version its writer read (`None`: the writer makes it).
    /// Returns the commit and the file's new version. Another file of the repository changing meanwhile is no conflict.
    pub async fn replace(
        &self,
        repo: &str,
        path: &str,
        bytes: Vec<u8>,
        was: Option<&str>,
        author: &Author,
        message: &str,
    ) -> Result<(String, String), ForgeError> {
        let writes = self.lock().await;
        self.replace_held(&writes, repo, path, bytes, was, author, message)
            .await
    }

    /// [`Git::replace`] for a writer that holds the lock already, so that what it checked first still holds.
    #[allow(clippy::too_many_arguments)]
    pub async fn replace_held(
        &self,
        _writes: &Writes<'_>,
        repo: &str,
        path: &str,
        bytes: Vec<u8>,
        was: Option<&str>,
        author: &Author,
        message: &str,
    ) -> Result<(String, String), ForgeError> {
        let files = [(path.to_owned(), bytes)];
        let (commit, version) = self
            .write(
                repo,
                Change::Write(&files),
                author,
                message,
                Some((path, was)),
            )
            .await?;
        Ok((commit, version.expect("the replaced file was written")))
    }

    /// A file's bytes and its version (the git blob id) at `commit`, or at the head.
    pub async fn read_version(
        &self,
        repo: &str,
        commit: Option<&str>,
        path: &str,
    ) -> Result<(Vec<u8>, String), ForgeError> {
        let wanted = commit.unwrap_or("HEAD");
        let (_s, dir) = self.open_fetch(repo, wanted, true).await?;
        let version = line(
            &dir,
            &[
                "rev-parse",
                "--quiet",
                "--verify",
                &format!("FETCH_HEAD:{path}"),
            ],
        )
        .await
        .map_err(|_| ForgeError::Missing)?;
        let bytes = git(&dir, &["cat-file", "blob", &version])
            .await
            .map_err(|_| ForgeError::Missing)?;
        Ok((bytes, version))
    }

    pub async fn check_out_inbox(&self) -> Result<(), ForgeError> {
        let _writes = self.writes.lock().await;
        self.check_out().await
    }

    async fn check_out(&self) -> Result<(), ForgeError> {
        let (url, inbox) = (self.url(INBOX), &self.inbox);
        tokio::fs::create_dir_all(inbox).await?;
        // Each time: git leaves a repository as it is and completes one left half made. With a `.git` here that is
        // no repository, the fetch and the reset below would act on a repository around the home.
        git(inbox, &["init", "--quiet"]).await?;
        let ls = ["ls-remote", "--", &url, "HEAD"];
        let head = match git(inbox, &ls).await {
            Ok(head) => head,
            // A repository made now is empty, so there is nothing to check out.
            Err(error) if repository_absent(&error) => return self.make_repository(INBOX).await,
            Err(error) => return Err(error),
        };
        // git fails to fetch the head of an empty repository, which has nothing to check out.
        if head.is_empty() {
            return Ok(());
        }
        git(inbox, &["fetch", "--quiet", "--depth", "1", "--", &url]).await?;
        git(inbox, &["reset", "--quiet", "--hard", "FETCH_HEAD"]).await?;
        Ok(())
    }

    async fn open_clone(
        &self,
        repo: &str,
        how: &str,
    ) -> Result<(ScratchDir, PathBuf, Option<String>), ForgeError> {
        let scratch = ScratchDir::new(&self.scratch).await?;
        let dir = bare_clone(&scratch.0, &self.url(repo), &[how]).await?;
        let head = verify_head(&dir).await;
        Ok((scratch, dir, head))
    }

    async fn open_fetch(
        &self,
        repo: &str,
        wanted: &str,
        map_missing: bool,
    ) -> Result<(ScratchDir, PathBuf), ForgeError> {
        let scratch = ScratchDir::new(&self.scratch).await?;
        let url = self.url(repo);
        git(&scratch.0, &["init", "--quiet", "--bare", "repo"]).await?;
        let dir = scratch.0.join("repo");
        let fetch = [
            "fetch",
            "--quiet",
            "--depth",
            "1",
            "--no-tags",
            "--",
            &url,
            wanted,
        ];
        if let Err(error) = git(&dir, &fetch).await {
            if map_missing && git(&dir, &["ls-remote", "--", &url]).await.is_ok() {
                return Err(ForgeError::Missing);
            }
            return Err(error);
        }
        Ok((scratch, dir))
    }

    /// Every pointer in any commit of any ref of `repo`. Fetches only blobs up to `POINTER_MAX`.
    pub async fn pointers(&self, repo: &str) -> Result<Vec<Pointer>, ForgeError> {
        let scratch = ScratchDir::new(&self.scratch).await?;
        let filter = format!("--filter=blob:limit={POINTER_MAX}");
        let url = self.url(repo);
        let clone_args = ["clone", "--quiet", "--mirror", &filter, "--", &url, "repo"];
        git(&scratch.0, &clone_args).await?;
        let dir = scratch.0.join("repo");
        let check = "--batch-check=%(objectname) %(objecttype) %(objectsize)";
        let listed = git(&dir, &["cat-file", "--batch-all-objects", check]).await?;
        let small: String = String::from_utf8_lossy(&listed)
            .lines()
            .filter_map(|l| {
                let (obj, rest) = l.split_once(' ')?;
                let size: u64 = rest.strip_prefix("blob ")?.parse().ok()?;
                (size <= POINTER_MAX).then(|| format!("{obj}\n"))
            })
            .collect();
        Ok(pointers_among(&dir, &small).await?.into_values().collect())
    }

    /// Every folder and file at the head of `repo`, racing history and head-tree clones on a consistent head.
    pub async fn listing(&self, repo: &str) -> Result<Vec<Listed>, ForgeError> {
        let url = self.url(repo);
        loop {
            let scratch = ScratchDir::new(&self.scratch).await?;
            let (history, contents) = (scratch.0.join("history"), scratch.0.join("contents"));
            tokio::fs::create_dir(&history).await?;
            tokio::fs::create_dir(&contents).await?;
            let ((head, log), (contents_head, files)) =
                tokio::try_join!(changes(&history, &url), head_files(&contents, &url))?;
            if head == contents_head {
                return listed(files, &log);
            }
        }
    }
}

async fn pointers_among(dir: &Path, objects: &str) -> Result<HashMap<String, Pointer>, ForgeError> {
    let mut pointers = HashMap::new();
    if objects.is_empty() {
        return Ok(pointers);
    }
    let batch = git_in(dir, &["cat-file", "--batch"], Some(objects.as_bytes()), &[]).await?;
    let mut rest = &batch[..];
    while let Some(end) = rest.iter().position(|&b| b == b'\n') {
        let header = String::from_utf8_lossy(&rest[..end]);
        let (object, size) = header
            .split_once(' ')
            .and_then(|(obj, tail)| Some((obj, tail.rsplit(' ').next()?.parse::<usize>().ok()?)))
            .ok_or_else(|| ForgeError::Git("cat-file".to_owned(), header.to_string()))?;
        let bytes = rest
            .get(end + 1..end + 1 + size)
            .ok_or(ForgeError::Missing)?;
        if let Some(pointer) = Pointer::parse(bytes) {
            pointers.insert(object.to_owned(), pointer);
        }
        rest = rest.get(end + 2 + size..).unwrap_or_default();
    }
    Ok(pointers)
}

fn pointer_len(size: u64) -> u64 {
    Pointer {
        sha256: Sha256([0; 32]),
        size,
    }
    .bytes()
    .len() as u64
}

async fn bare_clone(dir: &Path, url: &str, extra: &[&str]) -> Result<PathBuf, ForgeError> {
    let mut args = vec!["clone", "--quiet", "--bare"];
    args.extend_from_slice(extra);
    args.extend(["--no-tags", "--single-branch", "--", url, "repo"]);
    git(dir, &args).await?;
    Ok(dir.join("repo"))
}

async fn verify_head(dir: &Path) -> Option<String> {
    line(dir, &["rev-parse", "--quiet", "--verify", "HEAD^{commit}"])
        .await
        .ok()
}

/// Bare clone for `Git::listing`: skips fsync and hook templates because the clone is ephemeral (lina#1957).
async fn listing_clone(dir: &Path, url: &str, how: &str) -> Result<PathBuf, ForgeError> {
    bare_clone(
        dir,
        url,
        &["--config", "core.fsync=none", "--template=", how],
    )
    .await
}

fn parse_ls_tree(
    listed: &[u8],
) -> impl Iterator<Item = (String, Option<EntryKind>, String, Option<u64>, String)> + '_ {
    listed.split(|&b| b == 0).filter_map(|raw| {
        let entry = String::from_utf8_lossy(raw);
        let (meta, path) = entry.split_once('\t')?;
        let mut f = meta.split_ascii_whitespace();
        let mode = f.next()?.to_owned();
        let kind = match f.next()? {
            "tree" => Some(EntryKind::Folder),
            "blob" => Some(EntryKind::File),
            _ => None,
        };
        let obj = f.next()?.to_owned();
        let size = f.next().and_then(|s| s.parse().ok());
        Some((mode, kind, obj, size, path.to_owned()))
    })
}

async fn changes(dir: &Path, url: &str) -> Result<(Option<String>, Vec<u8>), ForgeError> {
    let dir = listing_clone(dir, url, NO_CONTENTS).await?;
    // Single-branch clone: `--all` is its head, and an unborn branch yields empty log instead of failing.
    let args = [
        "log",
        "--all",
        "--first-parent",
        "--diff-merges=first-parent",
        "--no-renames",
        "--name-status",
        "-z",
        "--format=%x01%H%x1f%at%x1f%an%x1f%ae",
    ];
    let log = git(&dir, &args).await?;
    let head = log
        .strip_prefix(b"\x01")
        .and_then(|l| l.split(|&b| b == 0x1f).next())
        .map(|h| String::from_utf8_lossy(h).into_owned());
    Ok((head, log))
}

async fn head_files(
    dir: &Path,
    url: &str,
) -> Result<(Option<String>, Vec<(String, EntryKind, u64)>), ForgeError> {
    let dir = listing_clone(dir, url, "--depth=1").await?;
    let Some(head) = verify_head(&dir).await else {
        return Ok((None, Vec::new()));
    };
    let raw = git(&dir, &["ls-tree", "-r", "-t", "-l", "-z", &head]).await?;
    let entries: Vec<_> = parse_ls_tree(&raw)
        .filter_map(|(_, kind, obj, size, path)| Some((path, kind?, obj, size.unwrap_or_default())))
        .collect();
    let (min_ptr, max_ptr) = (pointer_len(0), pointer_len(u64::MAX));
    let small: String = entries
        .iter()
        .filter(|(_, k, _, s)| matches!(k, EntryKind::File) && (min_ptr..=max_ptr).contains(s))
        .map(|(_, _, obj, _)| format!("{obj}\n"))
        .collect();
    let pointers = pointers_among(&dir, &small).await?;
    // Drop the shallow clone before `changes` finishes so `listing` does not wait for cleanup.
    let _ = tokio::fs::remove_dir_all(&dir).await;
    let files = entries
        .into_iter()
        .map(|(path, kind, obj, size)| (path, kind, pointers.get(&obj).map_or(size, |p| p.size)))
        .collect();
    Ok((Some(head), files))
}

fn listed(entries: Vec<(String, EntryKind, u64)>, log: &[u8]) -> Result<Vec<Listed>, ForgeError> {
    let mut commit_info: Vec<Option<(i64, String, String)>> = vec![None; entries.len()];
    let changes: HashMap<&str, usize> = entries
        .iter()
        .enumerate()
        .filter(|(_, (_, k, _))| matches!(k, EntryKind::File))
        .map(|(i, (p, ..))| (p.as_str(), i))
        .collect();
    let (mut commit, mut path_next): (Option<(i64, &str, &str)>, bool) = (None, false);
    let log_err = |d: String| ForgeError::Git("log".to_owned(), d);
    let log = String::from_utf8_lossy(log);
    for token in log.split('\0') {
        if std::mem::take(&mut path_next) {
            if let (Some(&idx), Some(c)) = (changes.get(token), commit)
                && commit_info[idx].is_none()
            {
                commit_info[idx] = Some((c.0, c.1.to_owned(), c.2.to_owned()));
            }
        } else if let [b'A'..=b'Z'] | [b'\n', b'A'..=b'Z'] = token.as_bytes() {
            path_next = true;
        } else if let Some(header) = token.strip_prefix('\x01') {
            let mut f = header.splitn(4, '\x1f').skip(1);
            let (Some(at), Some(name), Some(email)) = (f.next(), f.next(), f.next()) else {
                return Err(log_err(header.to_owned()));
            };
            let at = at.parse().map_err(|_| log_err(header.to_owned()))?;
            commit = Some((at, name, email));
        } else if !token.is_empty() {
            return Err(log_err(token.to_owned()));
        }
    }
    let mut folders: HashMap<String, i64> = HashMap::new();
    for (&path, &idx) in &changes {
        let Some((at, ..)) = commit_info[idx].as_ref() else {
            return Err(log_err(format!("no commit changed {path}")));
        };
        let at = *at;
        for (end, _) in path.match_indices('/') {
            let entry = folders.entry(path[..end].to_owned()).or_insert(at);
            *entry = (*entry).max(at);
        }
    }
    drop(changes);
    Ok(entries
        .into_iter()
        .zip(commit_info)
        .map(|((path, kind, size), info)| match kind {
            EntryKind::Folder => Listed {
                // Only a folder holding solely a submodule has no file under it.
                changed_at: folders.get(path.as_str()).copied().unwrap_or_default(),
                path,
                kind: ListedKind::Folder,
            },
            EntryKind::File => {
                let (changed_at, name, email) = info.unwrap();
                let changed_by = Author { name, email };
                Listed {
                    path,
                    changed_at,
                    kind: ListedKind::File { size, changed_by },
                }
            }
        })
        .collect())
}

async fn git(dir: &Path, args: &[&str]) -> Result<Vec<u8>, ForgeError> {
    git_in(dir, args, None, &[]).await
}

async fn line(dir: &Path, args: &[&str]) -> Result<String, ForgeError> {
    Ok(trim_lossy(&git(dir, args).await?))
}

async fn git_idx(dir: &Path, index: &Path, args: &[&str]) -> Result<Vec<u8>, ForgeError> {
    git_in(dir, args, None, &[("GIT_INDEX_FILE", index.as_os_str())]).await
}

fn trim_lossy(bytes: &[u8]) -> String {
    String::from_utf8_lossy(bytes).trim().to_owned()
}

async fn git_in(
    dir: &Path,
    args: &[&str],
    input: Option<&[u8]>,
    envs: &[(&str, &OsStr)],
) -> Result<Vec<u8>, ForgeError> {
    let name = args[0].to_owned();
    let mut cmd = Command::new("git");
    cmd.current_dir(dir).args(args);
    for (k, v) in [
        ("GIT_TERMINAL_PROMPT", "0"),
        // Paths from requests are literal, never pathspec magic.
        ("GIT_LITERAL_PATHSPECS", "1"),
        ("GIT_AUTHOR_NAME", "LINA"),
        ("GIT_AUTHOR_EMAIL", CORE_EMAIL),
        ("GIT_COMMITTER_NAME", "LINA"),
        ("GIT_COMMITTER_EMAIL", CORE_EMAIL),
    ] {
        cmd.env(k, v);
    }
    for k in ["GIT_DIR", "GIT_WORK_TREE", "GIT_INDEX_FILE"] {
        cmd.env_remove(k);
    }
    cmd.envs(envs.iter().copied())
        .stdin(input.map_or_else(Stdio::null, |_| Stdio::piped()))
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    let mut child = cmd.spawn()?;
    let stdin = child.stdin.take();
    // Written concurrently with reading output so interactive commands like `cat-file --batch` do not deadlock on pipe buffers.
    let write = async {
        if let (Some(mut stdin), Some(input)) = (stdin, input) {
            stdin.write_all(input).await?;
        }
        Ok::<(), io::Error>(())
    };
    let work = async { tokio::join!(write, child.wait_with_output()) };
    let (written, output) = tokio::time::timeout(GIT_LIMIT, work)
        .await
        .map_err(|_| ForgeError::Timeout(name.clone()))?;
    let output = output?;
    if !output.status.success() {
        return Err(ForgeError::Git(name, trim_lossy(&output.stderr)));
    }
    written?;
    Ok(output.stdout)
}

fn names(listed: &[u8], lowered: &str) -> (Vec<Hit>, HashMap<String, String>) {
    let longest = pointer_len(u64::MAX);
    let (mut hits, mut small) = (Vec::new(), HashMap::new());
    for (_, _, object, size, path) in parse_ls_tree(listed) {
        let name = path.rsplit('/').next().unwrap_or_default();
        if name.to_lowercase().contains(lowered) {
            hits.push(Hit {
                path: path.clone(),
                line: None,
                text: None,
            });
        }
        if size.is_some_and(|s| s <= longest) {
            small.insert(path, object);
        }
    }
    (hits, small)
}

async fn outside_pointers(
    dir: &Path,
    small: &HashMap<String, String>,
    mut lines: Vec<Hit>,
) -> Result<Vec<Hit>, ForgeError> {
    let objects: HashSet<&String> = lines.iter().filter_map(|h| small.get(&h.path)).collect();
    let mut pointers = HashSet::new();
    for object in objects {
        if Pointer::parse(&git(dir, &["cat-file", "blob", object]).await?).is_some() {
            pointers.insert(object);
        }
    }
    lines.retain(|h| !small.get(&h.path).is_some_and(|o| pointers.contains(o)));
    Ok(lines)
}

/// A file at the head of its repository.
#[derive(Clone, Debug)]
pub struct Kept {
    pub path: String,
    pub bytes: Vec<u8>,
    /// The version of the bytes, as [`Git::read_version`] names it.
    pub version: String,
    /// The commit that put the file at its path, as [`Git::born`] names it.
    pub born: String,
}

/// The newest commit that added a file at `path`, empty when none did.
async fn added(dir: &Path, path: &str) -> Result<String, ForgeError> {
    let log = ["log", "-1", "--diff-filter=A", "--format=%H", "--", path];
    line(dir, &log).await
}

impl Git {
    /// The commit that put the file at this path: the newest one that added it. `None` when the path holds no file
    /// now. A file removed and made again at the same path, and a file moved to another path, have another one.
    pub async fn born(&self, repo: &str, path: &str) -> Result<Option<String>, ForgeError> {
        let (_s, dir, head) = match self.open_clone(repo, NO_CONTENTS).await {
            Err(error) if repository_absent(&error) => return Ok(None),
            opened => opened?,
        };
        let Some(head) = head else {
            return Ok(None);
        };
        if line(&dir, &["ls-tree", "--name-only", &head, "--", path])
            .await?
            .is_empty()
        {
            return Ok(None);
        }
        let commit = added(&dir, path).await?;
        Ok((!commit.is_empty()).then_some(commit))
    }

    /// The files at the head that `wanted` picks by path, each read with its version and the commit that put it
    /// there from one state of the repository, so the three belong together. None when there is no repository yet.
    async fn keep(
        &self,
        repo: &str,
        wanted: impl Fn(&str) -> bool,
    ) -> Result<Vec<Kept>, ForgeError> {
        let (_s, dir, head) = match self.open_clone(repo, NO_CONTENTS).await {
            Err(error) if repository_absent(&error) => return Ok(Vec::new()),
            opened => opened?,
        };
        let Some(head) = head else {
            return Ok(Vec::new());
        };
        let tree = git(&dir, &["ls-tree", "-r", "-z", &head]).await?;
        let mut kept = Vec::new();
        for (mode, _, version, _, path) in parse_ls_tree(&tree) {
            // Mode `100` skips symlinks (`120`) and submodules (`160`).
            if !mode.starts_with("100") || !wanted(&path) {
                continue;
            }
            let born = added(&dir, &path).await?;
            if born.is_empty() {
                continue;
            }
            let bytes = git(&dir, &["cat-file", "blob", &version]).await?;
            kept.push(Kept {
                path,
                bytes,
                version,
                born,
            });
        }
        Ok(kept)
    }

    /// The file at `path` as it is at the head, `None` when the path holds no file.
    pub async fn kept(&self, repo: &str, path: &str) -> Result<Option<Kept>, ForgeError> {
        Ok(self.keep(repo, |p| p == path).await?.pop())
    }

    /// Every file at the head whose path ends with `suffix`.
    pub async fn kept_ending(&self, repo: &str, suffix: &str) -> Result<Vec<Kept>, ForgeError> {
        self.keep(repo, |p| p.ends_with(suffix)).await
    }
}

impl Forge for Git {
    async fn lock(&self) -> Writes<'_> {
        Writes {
            _held: self.writes.lock().await,
        }
    }

    async fn commit_held(
        &self,
        _writes: &Writes<'_>,
        repo: &str,
        change: Change<'_>,
        author: &Author,
        message: &str,
    ) -> Result<String, ForgeError> {
        let (commit, _) = self.write(repo, change, author, message, None).await?;
        Ok(commit)
    }

    async fn read(
        &self,
        repo: &str,
        commit: Option<&str>,
        path: &str,
    ) -> Result<Vec<u8>, ForgeError> {
        let wanted = commit.unwrap_or("HEAD");
        let (_s, dir) = self.open_fetch(repo, wanted, true).await?;
        git(&dir, &["cat-file", "blob", &format!("FETCH_HEAD:{path}")])
            .await
            .map_err(|_| ForgeError::Missing)
    }

    async fn tree(&self, repo: &str) -> Result<Vec<Entry>, ForgeError> {
        let (_s, dir, head) = self.open_clone(repo, NO_CONTENTS).await?;
        if head.is_none() {
            return Ok(Vec::new());
        }
        let raw = git(&dir, &["ls-tree", "-r", "-t", "-z", "HEAD"]).await?;
        Ok(parse_ls_tree(&raw)
            .filter_map(|(_, kind, _, _, path)| Some(Entry { path, kind: kind? }))
            .collect())
    }

    async fn history(&self, repo: &str, path: &str) -> Result<Vec<Version>, ForgeError> {
        let (_s, dir, head) = self.open_clone(repo, NO_CONTENTS).await?;
        head.ok_or(ForgeError::Missing)?;
        let fmt = "--format=%H%x1f%at%x1f%an%x1f%ae%x1f%s";
        let log = git(&dir, &["log", "-z", fmt, "--", path]).await?;
        let versions: Vec<Version> = log
            .split(|&b| b == 0)
            .filter_map(|rec| {
                let rec = String::from_utf8_lossy(rec);
                let mut f = rec.splitn(5, '\x1f');
                Some(Version {
                    commit: f.next()?.to_owned(),
                    at: f.next()?.parse().ok()?,
                    author: Author {
                        name: f.next()?.to_owned(),
                        email: f.next()?.to_owned(),
                    },
                    message: f.next()?.to_owned(),
                })
            })
            .collect();
        if versions.is_empty() {
            return Err(ForgeError::Missing);
        }
        Ok(versions)
    }

    async fn diff(
        &self,
        repo: &str,
        path: &str,
        from: &str,
        to: &str,
    ) -> Result<String, ForgeError> {
        let (_s, dir, head) = self.open_clone(repo, NO_CONTENTS).await?;
        head.ok_or(ForgeError::Missing)?;
        let diff = git(&dir, &["diff", from, to, "--", path])
            .await
            .map_err(|_| ForgeError::Missing)?;
        Ok(String::from_utf8_lossy(&diff).into_owned())
    }

    async fn search(&self, repo: &str, query: &str) -> Result<Vec<Hit>, ForgeError> {
        let (_s, dir, head) = self.open_clone(repo, "--depth=1").await?;
        if head.is_none() {
            return Ok(Vec::new());
        }
        let listed = git(&dir, &["ls-tree", "-r", "-z", "-l", "HEAD"]).await?;
        let (mut hits, small) = names(&listed, &query.to_lowercase());
        let args = ["grep", "-n", "-I", "-i", "-F", "-z", "-e", query, "HEAD"];
        let found = match git(&dir, &args).await {
            Ok(found) => found,
            // grep exits 1 with empty stderr when no line matched.
            Err(ForgeError::Git(_, stderr)) if stderr.is_empty() => Vec::new(),
            Err(error) => return Err(error),
        };
        let mut lines = Vec::new();
        for entry in found.split(|&b| b == b'\n') {
            let mut parts = entry.splitn(3, |&b| b == 0);
            let (Some(p), Some(ln), Some(text)) = (parts.next(), parts.next(), parts.next()) else {
                continue;
            };
            let p = p.strip_prefix(b"HEAD:").unwrap_or(p);
            let snippet = String::from_utf8_lossy(text)
                .chars()
                .take(HIT_CHARS)
                .collect();
            lines.push(Hit {
                path: String::from_utf8_lossy(p).into_owned(),
                line: String::from_utf8_lossy(ln).parse().ok(),
                text: Some(snippet),
            });
        }
        hits.extend(outside_pointers(&dir, &small, lines).await?);
        Ok(hits)
    }

    async fn head(&self, repo: &str) -> Result<Option<String>, ForgeError> {
        let scratch = ScratchDir::new(&self.scratch).await?;
        let url = self.url(repo);
        let listed = git(&scratch.0, &["ls-remote", "--", &url, "HEAD"]).await?;
        // Match the ref named HEAD itself, not refs ending in `/HEAD`.
        Ok(String::from_utf8_lossy(&listed)
            .lines()
            .find_map(|l| l.strip_suffix("\tHEAD"))
            .map(str::to_owned))
    }

    async fn files(
        &self,
        repo: &str,
        commit: &str,
        suffix: &str,
    ) -> Result<Vec<(String, Vec<u8>)>, ForgeError> {
        let (_s, dir) = self.open_fetch(repo, commit, false).await?;
        let tree = git(&dir, &["ls-tree", "-r", "-z", commit]).await?;
        let mut files = Vec::new();
        for (mode, _, object, _, path) in parse_ls_tree(&tree) {
            let tail = path.get(path.len().saturating_sub(suffix.len())..);
            // Mode `100` skips symlinks (`120`) and submodules (`160`).
            if mode.starts_with("100") && tail.is_some_and(|t| t.eq_ignore_ascii_case(suffix)) {
                files.push((path, git(&dir, &["cat-file", "blob", &object]).await?));
            }
        }
        Ok(files)
    }
}

/// The files the commit pass still owes the Desk, over `goals.artifacts a`, `goals.runs r` and `goals.tasks t`:
/// the pass commits them and a goal's end is not told while one is left (`crate::goals::end`).
macro_rules! owed {
    () => {
        "a.commit IS NULL AND r.state IN ('proven', 'accepted') AND t.kind <> 'code'"
    };
}
pub(crate) use owed;

const UNCOMMITTED: &str = concat!(
    "SELECT r.run_id, g.goal_id, g.area, t.title,
        array_agg(a.name ORDER BY a.name), array_agg(a.sha256 ORDER BY a.name),
        array_agg(CASE WHEN a.large THEN a.bytes END ORDER BY a.name), g.agent
    FROM goals.artifacts a JOIN goals.runs r USING (run_id) JOIN goals.tasks t USING (task_id)
    JOIN goals.goals g USING (goal_id)
    WHERE ",
    owed!(),
    " GROUP BY r.run_id, g.goal_id, g.area, t.title, g.agent, r.state_at ORDER BY r.state_at"
);

const COMMITTED: &str = "UPDATE goals.artifacts SET repo = $2, commit = $3, committed_at = now()
    WHERE run_id = $1 AND commit IS NULL";

/// Failed passes in a row before the person is told: one pass alone can lose to a save that moved the branch.
const TOLD_AFTER: i64 = 3;

/// Adds one failed pass to the run's record and returns how many it has had. A run's files are committed once, so
/// all its failed passes are in a row.
const FAILED: &str = "WITH last AS (
        SELECT n, cause FROM goals.commit_failures WHERE run_id = $1 ORDER BY n DESC LIMIT 1
    ), same AS (
        UPDATE goals.commit_failures f SET passes = f.passes + 1, last_at = clock_timestamp()
        FROM last WHERE f.run_id = $1 AND f.n = last.n AND last.cause = $2 RETURNING 1
    ), other AS (
        INSERT INTO goals.commit_failures (run_id, n, cause)
        SELECT $1, coalesce((SELECT n FROM last), 0) + 1, $2 WHERE NOT EXISTS (SELECT FROM same) RETURNING 1
    )
    SELECT (SELECT coalesce(sum(passes), 0) FROM goals.commit_failures WHERE run_id = $1) + 1
    FROM (SELECT FROM same UNION ALL SELECT FROM other) written";

const SAVED: &str = "UPDATE goals.commit_failures f SET saved_at = clock_timestamp()
    WHERE f.run_id = $1 AND f.n = (SELECT max(n) FROM goals.commit_failures WHERE run_id = $1)";

const MOVING: &str = "SELECT goal_id, area FROM goals.goals WHERE goal_id = ANY($1) AND area IS NOT NULL ORDER BY goal_id";

/// Goals whose area is set and whose rows still name a non-inbox repository other than that area.
const EARLIER: &str = "SELECT DISTINCT g.goal_id, g.area, a.repo
    FROM goals.artifacts a JOIN goals.runs r USING (run_id) JOIN goals.tasks t USING (task_id)
    JOIN goals.goals g ON g.goal_id = t.goal_id
    WHERE g.area IS NOT NULL AND a.repo <> $1 AND a.repo <> g.area ORDER BY 1, 3";

const MOVED: &str = "UPDATE goals.artifacts a SET repo = $3, commit = $4
    FROM goals.runs r JOIN goals.tasks t USING (task_id)
    WHERE a.run_id = r.run_id AND t.goal_id = $1 AND a.repo = $2
      AND (a.name, a.sha256) IN (SELECT * FROM unnest($5::text[], $6::bytea[]))";

const PLACED: &str = "SELECT goal_id, area FROM goals.goals WHERE area IS NOT NULL";

pub fn repo(area: Option<&str>) -> &str {
    area.unwrap_or(INBOX)
}

pub fn path(goal: Uuid, name: &str) -> String {
    format!("{goal}/{name}")
}

fn report_store<T>(result: Result<T, StoreError>) -> Option<T> {
    result.map_err(|e| store::report(&e)).ok()
}

async fn rows(store: &Store, sql: &str, params: &[&(dyn ToSql + Sync)]) -> Option<Vec<Row>> {
    let res = store.shared(async |tx| Ok(tx.query(sql, params).await?));
    report_store(res.await)
}

async fn exec(store: &Store, sql: &str, params: &[&(dyn ToSql + Sync)]) -> Result<(), StoreError> {
    store
        .shared(async |tx| {
            tx.execute(sql, params).await?;
            Ok(())
        })
        .await
}

fn goal_folders(entries: Vec<Entry>) -> Vec<Uuid> {
    entries
        .into_iter()
        .filter(|e| matches!(e.kind, EntryKind::Folder))
        .filter_map(|e| Uuid::parse_str(&e.path).ok())
        .collect()
}

async fn move_goal(store: &Store, forge: &impl Forge, goal: Uuid, from: &str, area: &str) {
    match move_files(store, forge, goal, from, area).await {
        Ok(left) if !left.is_empty() => {
            let where_from = if from == INBOX { "the inbox" } else { from };
            eprintln!(
                "lina-core: goal {goal}: left in {where_from}, as {area} holds other bytes there: {}",
                left.join(", ")
            );
        }
        Ok(_) => {}
        Err(error) => {
            let what = if from == INBOX {
                format!("the move to {area}")
            } else {
                format!("the move from {from} to {area}")
            };
            eprintln!("lina-core: goal {goal}: {what}: {error}");
        }
    }
}

/// Commits uncommitted runs in `UNCOMMITTED`, then moves goal folders from inbox and previous areas.
pub async fn drive(store: &Store, home: &Path, forge: &impl Forge) {
    let Some(uncommitted) = rows(store, UNCOMMITTED, &[]).await else {
        return;
    };
    for row in &uncommitted {
        if let Err(error) = commit(store, home, forge, row).await {
            let run_id: Uuid = row.get(0);
            eprintln!("lina-core: run {run_id}: the commit to the forge: {error}");
            report_store(failed(store, row, &cause(&error)).await);
        }
    }
    let folders = match forge.tree(INBOX).await {
        Ok(entries) => goal_folders(entries),
        Err(error) => {
            eprintln!("lina-core: reading the inbox: {error}");
            Vec::new()
        }
    };
    if !folders.is_empty()
        && let Some(goals) = rows(store, MOVING, &[&folders]).await
    {
        for r in &goals {
            move_goal(store, forge, r.get(0), INBOX, &r.get::<_, String>(1)).await;
        }
    }
    move_from_previous_area(store, forge).await;
}

async fn move_from_previous_area(store: &Store, forge: &impl Forge) {
    let Some(moves) = rows(store, EARLIER, &[&INBOX]).await else {
        return;
    };
    for r in &moves {
        let (goal, area, src): (Uuid, String, String) = (r.get(0), r.get(1), r.get(2));
        move_goal(store, forge, goal, &src, &area).await;
    }
    // Folders saved via Desk have no artifact rows, so check area repository trees directly.
    let area_repos = store.shared(async |tx| crate::goals::area_repos(tx).await);
    let Some(repos) = report_store(area_repos.await) else {
        return;
    };
    let Some(placed) = rows(store, PLACED, &[]).await else {
        return;
    };
    let goals: HashMap<Uuid, String> = placed.iter().map(|r| (r.get(0), r.get(1))).collect();
    for repo in repos {
        let entries = match forge.tree(&repo).await {
            Ok(entries) => entries,
            Err(error) => {
                eprintln!("lina-core: reading {repo}: {error}");
                continue;
            }
        };
        for goal in goal_folders(entries) {
            if let Some(area) = goals.get(&goal)
                && area != &repo
            {
                move_goal(store, forge, goal, &repo, area).await;
            }
        }
    }
}

/// Moves `goal`'s folder from `from` to `area` by content equality under the forge lock, leaving conflicting paths in `from`.
async fn move_files(
    store: &Store,
    forge: &impl Forge,
    goal: Uuid,
    from: &str,
    area: &str,
) -> Result<Vec<String>, CommitError> {
    if from == area {
        return Ok(Vec::new());
    }
    let writes = forge.lock().await;
    let folder = goal.to_string();
    let prefix = format!("{folder}/");
    let paths: Vec<String> = forge
        .tree(from)
        .await?
        .into_iter()
        .filter(|e| matches!(e.kind, EntryKind::File) && e.path.starts_with(&prefix))
        .map(|e| e.path)
        .collect();
    if paths.is_empty() {
        return Ok(Vec::new());
    }
    let source = forge.history(from, &folder).await?.swap_remove(0).commit;
    let mut files = Vec::new();
    for p in paths {
        files.push((p.clone(), forge.read(from, Some(&source), &p).await?));
    }
    let core = Author::core();
    let msg = format!("Move {folder} from {from} {source}");
    let moved = forge
        .commit_held(&writes, area, Change::Add(&files), &core, &msg)
        .await?;
    let (mut same, mut left) = (Vec::new(), Vec::new());
    for (p, bytes) in files {
        match forge.read(area, Some(&moved), &p).await {
            Ok(there) if there == bytes => same.push((p, bytes)),
            Ok(_) | Err(ForgeError::Missing) => left.push(p),
            Err(error) => return Err(error.into()),
        }
    }
    // Large files record the target sha256 from their pointer rather than the pointer's own hash.
    let (names, hashes): (Vec<&str>, Vec<Vec<u8>>) = same
        .iter()
        .map(|(p, bytes)| {
            let sha256 =
                Pointer::parse(bytes).map_or_else(|| artifacts::sha256(bytes), |ptr| ptr.sha256.0);
            (&p[prefix.len()..], sha256.to_vec())
        })
        .unzip();
    exec(
        store,
        MOVED,
        &[&goal, &from, &area, &moved, &names, &hashes],
    )
    .await?;
    let msg = format!("Move {folder} to {area} {moved}");
    forge
        .commit_held(&writes, from, Change::Remove(&same), &core, &msg)
        .await?;
    Ok(left)
}

#[derive(Debug, thiserror::Error)]
enum CommitError {
    #[error(transparent)]
    Forge(#[from] ForgeError),
    #[error("a staged file cannot be read: {0}")]
    Staged(#[from] io::Error),
    #[error(transparent)]
    Store(#[from] StoreError),
}

/// What git says of a failed commit, in the core's own words. The first that fits is taken.
const GIT_CAUSES: &[(&str, &str)] = &[
    ("no space left", "no space left on device"),
    ("disk quota", "disk quota exceeded"),
    ("read-only file system", "read-only file system"),
    ("authentication failed", "sign-in refused"),
    ("could not read username", "sign-in refused"),
    ("permission denied", "permission denied"),
    ("access denied", "permission denied"),
    ("could not resolve host", "forge not reached"),
    ("unable to connect", "forge not reached"),
    ("connection refused", "forge not reached"),
    ("hook declined", "push refused"),
    ("non-fast-forward", "the branch moved"),
    ("fetch first", "the branch moved"),
];

/// The cause the record and the notice hold: the core's own words, never git's output, which can name a URL with
/// its sign-in. The whole error stays on standard error.
fn cause(error: &CommitError) -> String {
    match error {
        CommitError::Forge(git @ ForgeError::Git(name, detail)) => {
            let said = detail.to_ascii_lowercase();
            let known = GIT_CAUSES.iter().find(|(part, _)| said.contains(part));
            let why = match known {
                Some((_, why)) => why,
                None if repository_absent(git) => "repository missing",
                None => "failed",
            };
            format!("git {name}: {why}")
        }
        CommitError::Forge(ForgeError::Timeout(name)) => format!("git {name}: timed out"),
        CommitError::Forge(ForgeError::Io(error)) => format!("git did not run: {}", error.kind()),
        CommitError::Forge(ForgeError::Missing) => "the repository has no such version".to_owned(),
        CommitError::Forge(ForgeError::NoRepository(_)) => "repository missing".to_owned(),
        CommitError::Forge(ForgeError::Stale(_)) => "the file changed since it was read".to_owned(),
        CommitError::Staged(error) => format!("a staged file cannot be read: {}", error.kind()),
        CommitError::Store(_) => "the store did not take the commit".to_owned(),
    }
}

/// Records the failed pass, and on the pass that makes `TOLD_AFTER` opens the one notice the run has.
async fn failed(store: &Store, row: &Row, cause: &str) -> Result<(), StoreError> {
    let (run, goal): (Uuid, Uuid) = (row.get(0), row.get(1));
    store
        .shared(async |tx| {
            let passes: i64 = tx.query_one(FAILED, &[&run, &cause]).await?.get(0);
            if passes == TOLD_AFTER {
                let data = json!({"run": run, "task": row.get::<_, String>(3), "cause": cause});
                let agent = AgentId::new(row.get::<_, String>(7));
                talk::notice_add(tx, &agent, Notice::DeskFailing(&data), Some(goal)).await?;
            }
            Ok(())
        })
        .await
}

async fn commit(
    store: &Store,
    home: &Path,
    forge: &impl Forge,
    row: &Row,
) -> Result<(), CommitError> {
    let (run, goal): (RunId, Uuid) = (RunId(row.get(0)), row.get(1));
    let (area, title): (Option<String>, String) = (row.get(2), row.get(3));
    let names: Vec<String> = row.get(4);
    let hashes: Vec<Vec<u8>> = row.get(5);
    let large: Vec<Option<i64>> = row.get(6);
    let mut files = Vec::new();
    for ((name, sha256), large) in names.into_iter().zip(hashes).zip(large) {
        // Large files store a pointer in the forge instead of raw bytes.
        let bytes = match large {
            Some(size) => Pointer {
                sha256: Sha256(sha256[..].try_into().expect("a stored sha256 is 32 bytes")),
                size: size.cast_unsigned(),
            }
            .bytes(),
            None => tokio::fs::read(artifacts::blob(home, run, &sha256)).await?,
        };
        files.push((path(goal, &name), bytes));
    }
    let message = format!("{title} (run {})", run.0);
    let repo = repo(area.as_deref());
    let commit = forge
        .commit(repo, Change::Write(&files), &Author::core(), &message)
        .await?;
    store
        .shared(async |tx| {
            // The lock of the events comes before the rows of the files, the order every writer of those rows
            // keeps (`goals::lock`): the other way round deadlocks with a person accepting a file.
            if tx.execute(SAVED, &[&run.0]).await? > 0 {
                talk::notice_desk_saved(tx, run.0).await?;
            }
            tx.execute(COMMITTED, &[&run.0, &repo, &commit]).await?;
            Ok(())
        })
        .await?;
    let staged = home.join("artifacts").join(run.0.to_string());
    if let Err(error) = tokio::fs::remove_dir_all(&staged).await
        && error.kind() != io::ErrorKind::NotFound
    {
        eprintln!(
            "lina-core: run {}: removing the staged files: {error}",
            run.0
        );
    }
    Ok(())
}
