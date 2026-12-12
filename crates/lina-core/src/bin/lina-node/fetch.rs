//! `lina-node fetch`: downloads a large file (pointer or sha256) into files/<sha256> and
//! links it into work/large/.

use std::env;
use std::fs::{self, Permissions};
use std::io;
use std::os::unix::fs::{PermissionsExt, symlink};
use std::path::{Path, PathBuf};
use std::process;
use std::time::SystemTime;

use lina_core::large_files::{Pointer, Sha256};
use reqwest::Response;
use sha2::{Digest as _, Sha256 as Hasher};
use tokio::fs::File;
use tokio::io::AsyncWriteExt as _;

use crate::State;
use crate::disk::{self, Full};
use crate::protocol::{CallError, Core, LargeError, unreachable};

#[derive(Debug, thiserror::Error)]
pub enum FetchError {
    #[error("fetch runs inside a task's work/")]
    Outside,
    #[error("{0} is not a large-file pointer")]
    NotPointer(String),
    #[error("{0} is not inside work/")]
    NotInWork(String),
    #[error("{0} is neither a file nor a sha256")]
    Neither(String),
    #[error("the large-file store sent bytes of another sha256")]
    Differs,
    #[error(transparent)]
    Full(#[from] Full),
    #[error(transparent)]
    Call(#[from] CallError),
    #[error(transparent)]
    Large(#[from] LargeError),
    #[error("state.json is not valid: {0}")]
    State(#[from] serde_json::Error),
    #[error(transparent)]
    Io(#[from] io::Error),
}

pub fn brief_note(disk: u64) -> io::Result<String> {
    let exe = env::current_exe()?;
    let exe_str = exe.to_string_lossy();
    let exe = shlex::try_quote(&exe_str).map_err(io::Error::other)?;
    Ok(format!(
        "\n\nA large file that a pointer in work/ or this brief names: fetch it with `{exe} \
         fetch --disk {disk} <pointer path or sha256>`. It is linked read-only into work/large/ \
         under the pointer's path, or under its sha256.\n"
    ))
}

fn places(here: &Path) -> Option<(&Path, &Path)> {
    here.ancestors().find_map(|work| {
        let tasks = work.parent()?.parent()?;
        (work.file_name()? == "work" && tasks.file_name()? == "tasks")
            .then_some((work, tasks.parent()?))
    })
}

fn wanted(work: &Path, target: &str) -> Result<(Sha256, Option<u64>, PathBuf), FetchError> {
    let path = Path::new(target);
    if !path.is_file() {
        let sha: Sha256 = target
            .parse()
            .map_err(|_| FetchError::Neither(target.to_owned()))?;
        return Ok((sha, None, sha.to_string().into()));
    }
    let ptr = Pointer::parse(&fs::read(path)?)
        .ok_or_else(|| FetchError::NotPointer(target.to_owned()))?;
    let under = path
        .canonicalize()?
        .strip_prefix(work)
        .map_err(|_| FetchError::NotInWork(target.to_owned()))?
        .to_owned();
    Ok((ptr.sha256, Some(ptr.size), under))
}

async fn write_verified(
    mut resp: Response,
    partial: &Path,
    sha256: Sha256,
) -> Result<(), FetchError> {
    let (mut file, mut hasher) = (File::create(partial).await?, Hasher::new());
    while let Some(chunk) = resp.chunk().await.map_err(unreachable)? {
        hasher.update(&chunk);
        file.write_all(&chunk).await?;
    }
    file.flush().await?;
    if Sha256(hasher.finalize().into()) != sha256 {
        return Err(FetchError::Differs);
    }
    file.set_permissions(Permissions::from_mode(0o444)).await?;
    Ok(())
}

async fn ask(folder: &Path, sha256: Sha256) -> Result<Response, FetchError> {
    let state: State = serde_json::from_slice(&fs::read(folder.join("state.json"))?)?;
    let core = Core::new(&state.core, state.token).map_err(CallError::from)?;
    let url = core.large_file_url(sha256).await?;
    // No whole-request timeout: large files may take long to transfer.
    let resp = reqwest::Client::new()
        .get(url)
        .send()
        .await
        .map_err(unreachable)?;
    if !resp.status().is_success() {
        return Err(LargeError::Status(resp.status()).into());
    }
    Ok(resp)
}

fn link(kept: &Path, dest: &Path) -> io::Result<()> {
    // Update mtime so the LRU sweep tracks last use.
    fs::File::open(kept)?.set_modified(SystemTime::now())?;
    if let Some(parent) = dest.parent() {
        fs::create_dir_all(parent)?;
    }
    if fs::symlink_metadata(dest).is_ok_and(|m| m.is_symlink()) {
        fs::remove_file(dest)?;
    }
    symlink(kept, dest)
}

pub async fn fetch(target: &str, disk: u64) -> Result<(), FetchError> {
    let here = env::current_dir()?;
    let (work, folder) = places(&here).ok_or(FetchError::Outside)?;
    let (sha256, size, under) = wanted(work, target)?;
    let files = folder.join("files");
    let (kept, at) = (
        files.join(sha256.to_string()),
        work.join("large").join(under),
    );
    let gate = disk::gate(folder)?;
    let try_link = || -> io::Result<bool> {
        gate.lock()?;
        if kept.exists() {
            link(&kept, &at)?;
            return Ok(true);
        }
        gate.unlock()?;
        Ok(false)
    };
    if try_link()? {
        return Ok(());
    }
    // Serialize downloads so each measures only its own incoming bytes.
    let downloads = disk::downloads(folder)?;
    downloads.lock()?;
    if try_link()? {
        return Ok(());
    }
    let response = ask(folder, sha256).await?;
    gate.lock()?;
    let incoming = response.content_length().or(size).unwrap_or(0);
    if !disk::sweep(folder, disk::bytes(disk), incoming, true)? {
        return Err(Full(disk).into());
    }
    gate.unlock()?;
    fs::create_dir_all(&files)?;
    let partial = files.join(format!(".{sha256}.{}", process::id()));
    let published = async {
        write_verified(response, &partial, sha256).await?;
        gate.lock()?;
        fs::rename(&partial, &kept)?;
        Ok::<_, FetchError>(link(&kept, &at)?)
    }
    .await;
    if published.is_err() {
        let _ = fs::remove_file(&partial);
    }
    published
}
