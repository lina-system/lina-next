//! Daily removal pass (docs/core/storage.md): prunes unreferenced large-file objects and staging folders after
//! [`UNNAMED_FOR`], scratch and work folders after [`SCRATCH_FOR`], and the files an engine's sessions keep under its home
//! after [`ENGINE_SESSIONS_FOR`]. Never deletes from buckets or staging on partial read errors.

use std::collections::{HashMap, HashSet};
use std::fs;
use std::io;
use std::path::Path;
use std::time::{Duration, SystemTime};

use uuid::Uuid;

use crate::forge::{self, Git};
use crate::goals;
use crate::large_files::{Bucket, LargeFiles, Sha256};
use crate::permissions::{keep, policy};
use crate::store::{Store, StoreError};

pub const UNNAMED_FOR: Duration = Duration::from_secs(7 * 24 * 3600);
pub const SCRATCH_FOR: Duration = Duration::from_secs(30 * 24 * 3600);
/// A conversation's files in the engine's home (a saved command output, a file written to `local://`) are there for
/// following up within the day, and nothing in them is worth more than that. A file an engine left unmasked when it was
/// killed mid-command is not kept longer either.
pub const ENGINE_SESSIONS_FOR: Duration = Duration::from_secs(24 * 3600);
pub const EVERY: Duration = Duration::from_secs(24 * 3600);
const SCRATCH: [&str; 3] = ["tool-results", "scratch", keep::WORK];
/// The folder of the engine's sessions under its home (`engine/lina/host.ts`).
const ENGINE_SESSIONS: &str = "sessions";

const ROWS: &str = "SELECT a.sha256, bool_or(r.state NOT IN ('rejected', 'cancelled')),
        extract(epoch FROM max(r.state_at))::bigint
    FROM goals.artifacts a JOIN goals.runs r USING (run_id)
    WHERE a.large AND a.commit IS NULL GROUP BY a.sha256";

const STAGED_RUNS: &str = "SELECT u.run_id, r.state, extract(epoch FROM r.state_at)::bigint,
        EXISTS (SELECT 1 FROM goals.artifacts a WHERE a.run_id = u.run_id AND a.commit IS NULL)
    FROM unnest($1::uuid[]) AS u(run_id) LEFT JOIN goals.runs r USING (run_id)";

/// Row-level security hides every agent's messages from this role, so `talk.stored_files()` reads only the pointers.
const STORED: &str = "SELECT sha256 FROM talk.stored_files()";

type StagedRun = (String, i64, bool);

#[derive(Default)]
struct Rows {
    live: HashSet<Sha256>,
    /// Epoch when the last run naming an object was rejected or cancelled, when no live run names it.
    ended: HashMap<Sha256, i64>,
}

struct Named {
    files: Result<HashSet<Sha256>, String>,
    brain: Result<Option<HashSet<Sha256>>, String>,
}

pub async fn daily(store: &Store, home: &Path, forge: Option<&Git>, large_files: &LargeFiles) {
    loop {
        pass(store, home, forge, large_files, unix(SystemTime::now())).await;
        tokio::time::sleep(EVERY).await;
    }
}

pub async fn pass(
    store: &Store,
    home: &Path,
    forge: Option<&Git>,
    large_files: &LargeFiles,
    now: i64,
) {
    sweep_scratch(home, now).await;
    sweep_engine_sessions(home, now).await;
    crate::permissions::decision::sweep(store, &home.join(crate::permissions::keep::FOLDER), now)
        .await;
    let Some(forge) = forge else { return };
    // Reset pins and snapshot uncommitted artifact rows BEFORE reading the forge so concurrent commits/reuses cannot slip between.
    large_files.begin_gc().await;
    let (rows_res, stored) = (rows(store).await, stored_files(store).await);
    let named = read_forge(store, forge).await;
    match rows_res {
        Ok(rows) => {
            let files = named.files.clone().and_then(|mut files| {
                files.extend(stored?);
                Ok(files)
            });
            remove_objects(large_files, Bucket::Files, files, &rows, now).await;
            let brain = named.brain.as_ref().map_err(Clone::clone).and_then(|p| {
                p.clone()
                    .ok_or_else(|| "the forge has no brain repository".to_owned())
            });
            remove_objects(large_files, Bucket::Brain, brain, &Rows::default(), now).await;
        }
        Err(why) => {
            for bucket in [Bucket::Files, Bucket::Brain] {
                removed_nothing(&large_files.name(bucket), &why);
            }
        }
    }
    match named.files.and(named.brain) {
        Ok(_) => remove_staged(store, home, now).await,
        Err(why) => removed_nothing("staging", &why),
    }
}

fn removed_nothing(from: &str, why: &str) {
    eprintln!("lina-core: the removal pass removed nothing from {from}: {why}");
}

fn store_err(error: StoreError) -> String {
    format!("the store could not be read: {error}")
}

async fn read_pointers(forge: &Git, repo: &str) -> Result<HashSet<Sha256>, (bool, String)> {
    forge
        .pointers(repo)
        .await
        .map(|ps| ps.into_iter().map(|p| p.sha256).collect())
        .map_err(|e| {
            (
                forge::repository_absent(&e),
                format!("{repo} could not be read: {e}"),
            )
        })
}

async fn read_forge(store: &Store, forge: &Git) -> Named {
    let files = async {
        let (current, repos) = store
            .shared(async |tx| Ok((goals::areas(tx).await?, goals::area_repos(tx).await?)))
            .await
            .map_err(store_err)?;
        let mut named = read_pointers(forge, forge::INBOX)
            .await
            .map_err(|(_, why)| why)?;
        for repo in repos {
            match read_pointers(forge, &repo).await {
                Ok(ps) => named.extend(ps),
                // A goal's deleted/uncreated area repository names nothing.
                Err((true, _)) if !current.iter().any(|one| one == &repo) => {}
                Err((_, why)) => return Err(why),
            }
        }
        Ok(named)
    };
    let brain = match read_pointers(forge, forge::BRAIN).await {
        Ok(ps) => Ok(Some(ps)),
        Err((true, _)) => Ok(None),
        Err((_, why)) => Err(why),
    };
    Named {
        files: files.await,
        brain,
    }
}

async fn rows(store: &Store) -> Result<Rows, String> {
    let found = store
        .shared(async |tx| Ok(tx.query(ROWS, &[]).await?))
        .await
        .map_err(store_err)?;
    let mut rows = Rows::default();
    for row in found {
        let Ok(sha) = <[u8; 32]>::try_from(row.get::<_, Vec<u8>>(0)).map(Sha256) else {
            continue;
        };
        if row.get(1) {
            rows.live.insert(sha);
        } else {
            rows.ended.insert(sha, row.get(2));
        }
    }
    Ok(rows)
}

async fn stored_files(store: &Store) -> Result<HashSet<Sha256>, String> {
    let found = store
        .shared(async |tx| Ok(tx.query(STORED, &[]).await?))
        .await
        .map_err(store_err)?;
    found
        .iter()
        .map(|row| {
            row.get::<_, String>(0)
                .parse()
                .map_err(|_| "a message names a file by something that is not a sha256".to_owned())
        })
        .collect()
}

async fn remove_objects(
    large_files: &LargeFiles,
    bucket: Bucket,
    pointers: Result<HashSet<Sha256>, String>,
    rows: &Rows,
    now: i64,
) {
    let name = large_files.name(bucket);
    let objects = match large_files.list(bucket).await {
        Ok(objects) => objects,
        Err(e) => return removed_nothing(&name, &e.to_string()),
    };
    if objects.is_empty() {
        return;
    }
    let pointers = match pointers {
        Ok(p) => p,
        Err(why) => return removed_nothing(&name, &why),
    };
    let unnamed_for = UNNAMED_FOR.as_secs().cast_signed();
    for obj in objects {
        let sha = obj.key.parse::<Sha256>().ok();
        if sha.is_some_and(|s| pointers.contains(&s) || rows.live.contains(&s)) {
            continue;
        }
        let ended = sha.and_then(|s| rows.ended.get(&s).copied());
        let since = ended.map_or(obj.modified, |e| e.max(obj.modified));
        if now - since >= unnamed_for
            && let Err(error) = large_files.delete_if_unpinned(bucket, &obj.key).await
        {
            eprintln!("lina-core: removing {} from {name}: {error}", obj.key);
        }
    }
}

async fn remove_staged(store: &Store, home: &Path, now: i64) {
    let staging = home.join("artifacts");
    let runs: Vec<Uuid> = match fs::read_dir(&staging) {
        Ok(entries) => entries
            .filter_map(|e| e.ok()?.file_name().to_str()?.parse().ok())
            .collect(),
        Err(e) if e.kind() == io::ErrorKind::NotFound => return,
        Err(e) => return removed_nothing("staging", &e.to_string()),
    };
    if runs.is_empty() {
        return;
    }
    let rows = match store
        .shared(async |tx| Ok(tx.query(STAGED_RUNS, &[&runs]).await?))
        .await
    {
        Ok(rows) => rows,
        Err(e) => return removed_nothing("staging", &store_err(e)),
    };
    let known: HashMap<Uuid, StagedRun> = rows
        .into_iter()
        .filter_map(|r| {
            Some((
                r.get(0),
                (
                    r.get::<_, Option<String>>(1)?,
                    r.get::<_, Option<i64>>(2)?,
                    r.get(3),
                ),
            ))
        })
        .collect();
    prune_staged_dirs(&staging, &runs, &known, now).await;
}

async fn folder_modified(folder: &Path) -> Option<i64> {
    tokio::fs::symlink_metadata(folder)
        .await
        .ok()?
        .modified()
        .ok()
        .map(unix)
}

async fn prune_staged_dirs(
    staging: &Path,
    runs: &[Uuid],
    known: &HashMap<Uuid, StagedRun>,
    now: i64,
) {
    let unnamed_for = UNNAMED_FOR.as_secs().cast_signed();
    let old = |at| now - at >= unnamed_for;
    for run in runs {
        let folder = staging.join(run.to_string());
        let remove = match known.get(run) {
            None => folder_modified(&folder).await.is_some_and(old),
            Some((state, at, _)) if matches!(state.as_str(), "rejected" | "cancelled") => old(*at),
            Some((state, at, false))
                if matches!(state.as_str(), "proven" | "accepted") && old(*at) =>
            {
                folder_modified(&folder).await.is_some_and(old)
            }
            Some(_) => false,
        };
        if remove && let Err(error) = tokio::fs::remove_dir_all(&folder).await {
            eprintln!("lina-core: removing {}: {error}", folder.display());
        }
    }
}

async fn sweep_scratch(home: &Path, now: i64) {
    let home = home.to_owned();
    let swept = tokio::task::spawn_blocking(move || {
        let limit = now - SCRATCH_FOR.as_secs().cast_signed();
        for folder in SCRATCH {
            let Ok(entries) = fs::read_dir(home.join(folder)) else {
                continue;
            };
            for entry in entries.filter_map(Result::ok) {
                let path = entry.path();
                if last_write(&path).is_ok_and(|at| at <= limit)
                    && let Err(error) = remove(&path)
                {
                    eprintln!("lina-core: removing {}: {error}", path.display());
                }
            }
        }
    })
    .await;
    if let Err(error) = swept {
        eprintln!("lina-core: sweeping the scratch folders: {error}");
    }
}

async fn sweep_engine_sessions(home: &Path, now: i64) {
    let folder = home.join(policy::ENGINE).join(ENGINE_SESSIONS);
    let swept = tokio::task::spawn_blocking(move || {
        let limit = now - ENGINE_SESSIONS_FOR.as_secs().cast_signed();
        for session in fs::read_dir(&folder).into_iter().flatten().flatten() {
            sweep_files(&session.path(), limit);
        }
    })
    .await;
    if let Err(error) = swept {
        eprintln!("lina-core: sweeping the engine's session folders: {error}");
    }
}

/// Removes each file under `folder` last written at or before `limit`, one log line each, and then each folder that is
/// left empty and had nothing written in it since `limit`, so a folder an engine has just made is never taken from it.
fn sweep_files(folder: &Path, limit: i64) {
    let Ok(newest) = last_write(folder) else {
        return;
    };
    let Ok(entries) = fs::read_dir(folder) else {
        return;
    };
    for entry in entries.filter_map(Result::ok) {
        let path = entry.path();
        if entry.file_type().is_ok_and(|kind| kind.is_dir()) {
            sweep_files(&path, limit);
        } else if last_write(&path).is_ok_and(|at| at <= limit) {
            match fs::remove_file(&path) {
                Ok(()) => eprintln!(
                    "lina-core: removed {}, a file of an engine session last written more than {} hours ago",
                    path.display(),
                    ENGINE_SESSIONS_FOR.as_secs() / 3600
                ),
                Err(error) => eprintln!("lina-core: removing {}: {error}", path.display()),
            }
        }
    }
    // An error here means the folder still holds a file, or an engine wrote in it since the pass began.
    if newest <= limit {
        let _ = fs::remove_dir(folder);
    }
}

fn last_write(path: &Path) -> io::Result<i64> {
    let meta = fs::symlink_metadata(path)?;
    let mut newest = unix(meta.modified()?);
    if meta.is_dir() {
        for entry in fs::read_dir(path)? {
            newest = newest.max(last_write(&entry?.path())?);
        }
    }
    Ok(newest)
}

fn remove(path: &Path) -> io::Result<()> {
    if fs::symlink_metadata(path)?.is_dir() {
        fs::remove_dir_all(path)
    } else {
        fs::remove_file(path)
    }
}

fn unix(time: SystemTime) -> i64 {
    time.duration_since(SystemTime::UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
        .cast_signed()
}

#[cfg(test)]
#[rustfmt::skip]
mod tests {
    use super::*;
    use std::path::PathBuf;

    struct TempDir(PathBuf);
    impl Drop for TempDir { fn drop(&mut self) { let _ = fs::remove_dir_all(&self.0); } }

    #[tokio::test]
    async fn prune_staged_dirs_removes_old_orphans_and_preserves_live_or_fresh_ones() {
        let root = TempDir(std::env::temp_dir().join(format!("lina-removal-test-{}", Uuid::new_v4())));
        fs::create_dir_all(&root.0).unwrap();
        let (now_sys, now) = (SystemTime::now(), unix(SystemTime::now()));
        let (old_t, fresh_t) = (now_sys - UNNAMED_FOR - Duration::from_secs(60), now_sys - Duration::from_secs(60));
        let (old_e, fresh_e) = (now - UNNAMED_FOR.as_secs().cast_signed() - 60, now - 60);
        let cases = [
            (old_t, None, true),
            (fresh_t, None, false),
            (old_t, Some(("running", old_e, false)), false),
            (fresh_t, Some(("cancelled", old_e, false)), true),
            (old_t, Some(("cancelled", fresh_e, false)), false),
            (old_t, Some(("proven", old_e, false)), true),
            (old_t, Some(("proven", old_e, true)), false),
        ];
        let (mut known, mut runs, mut checks) = (HashMap::new(), Vec::new(), Vec::new());
        for (modified, info, expect_removed) in cases {
            let run = Uuid::new_v4();
            let dir = root.0.join(run.to_string());
            fs::create_dir_all(&dir).unwrap();
            fs::write(dir.join("blob"), b"staged").unwrap();
            fs::File::open(&dir).unwrap().set_modified(modified).unwrap();
            if let Some((s, at, uncomm)) = info { known.insert(run, (s.to_owned(), at, uncomm)); }
            runs.push(run);
            checks.push((dir, expect_removed));
        }
        prune_staged_dirs(&root.0, &runs, &known, now).await;
        for (dir, expect_removed) in checks {
            assert_eq!(!dir.exists(), expect_removed, "{}", dir.display());
        }
    }
}
