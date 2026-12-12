//! The pull request the core opens for the branch a code run pushed (lina#649) and the checks it runs against the
//! pushed head. The checks say the branch is there and merges, not that the task is done: a red one rejects the run, and
//! a run they pass waits for the goal session's verdict.

use std::collections::HashMap;
use std::path::{Path, PathBuf};

use super::{Branches, ForgeError, Git, ScratchDir, git, line};
use crate::goals::drive::shared_or;
use crate::goals::run_result::RunResult;
use crate::goals::verify::{self, Found};
use crate::goals::{self, Checked, CodeRun, Opened, RunId};
use crate::store::{Store, StoreError};

/// The commits the checks look at, fetched from the forge into one scratch repository.
struct Work {
    dir: PathBuf,
    base: String,
    head: String,
}

const BASE_REF: &str = "refs/lina/base";
const BRANCH_REF: &str = "refs/lina/branch";

/// The checks of a pushed head, in the order they run. The first red one ends the run: a later check that cannot run
/// is not recorded.
#[derive(Clone, Copy)]
enum Hook {
    Pushed,
    Changes,
    Merges,
}

impl Hook {
    const ALL: [Hook; 3] = [Hook::Pushed, Hook::Changes, Hook::Merges];

    fn name(self) -> &'static str {
        match self {
            Hook::Pushed => "pushed",
            Hook::Changes => "changes",
            Hook::Merges => "merges",
        }
    }

    async fn run(self, work: &Work, branch: &str) -> Result<Checked, ForgeError> {
        let red = match self {
            Hook::Pushed => pushed(work, branch).await,
            Hook::Changes => changes(work).await,
            Hook::Merges => merges(work).await,
        }?;
        Ok(Checked {
            name: self.name().to_owned(),
            passed: red.is_none(),
            detail: red,
        })
    }
}

async fn commit_at(dir: &Path, reference: &str) -> Option<String> {
    let commit = format!("{reference}^{{commit}}");
    line(dir, &["rev-parse", "--quiet", "--verify", &commit])
        .await
        .ok()
}

/// What is red about the branch, in the core's words, or `None` when it is green.
async fn pushed(work: &Work, branch: &str) -> Result<Option<String>, ForgeError> {
    Ok(match commit_at(&work.dir, BRANCH_REF).await {
        None => Some(format!("the Forge has no branch {branch}")),
        Some(at) if at != work.head => Some(format!(
            "the branch is at {at}, the run reported {}",
            work.head
        )),
        Some(_) => None,
    })
}

async fn changes(work: &Work) -> Result<Option<String>, ForgeError> {
    if commit_at(&work.dir, BASE_REF).await.is_none() {
        return Ok(Some(format!("the Forge has no branch {}", work.base)));
    }
    let range = format!("{BASE_REF}..{}", work.head);
    let added = line(&work.dir, &["rev-list", "--count", &range]).await?;
    Ok((added == "0").then(|| format!("the branch adds no commit to {}", work.base)))
}

async fn merges(work: &Work) -> Result<Option<String>, ForgeError> {
    // Branches that share no commit are judged like any other merge, not left without a verdict.
    let merge = [
        "merge-tree",
        "--write-tree",
        "--allow-unrelated-histories",
        BASE_REF,
        &work.head,
    ];
    match git(&work.dir, &merge).await {
        Ok(_) => Ok(None),
        // A merge with conflicts exits 1 and says so on standard output, so its standard error is empty.
        Err(ForgeError::Git(_, stderr)) if stderr.is_empty() => {
            Ok(Some(format!("conflicts with {}", work.base)))
        }
        Err(error) => Err(error),
    }
}

/// Fetches the base and the branch, whichever the forge holds, into a scratch repository and runs the checks. Returns
/// them with the name of the red one, if any.
async fn hooks(
    forge: &Git,
    repo: &str,
    listed: &Branches,
    branch: &str,
    run: &CodeRun,
    base: &str,
) -> Result<(Vec<Checked>, Option<&'static str>), ForgeError> {
    let scratch = ScratchDir::new(&forge.scratch).await?;
    let dir = listed.scratch_repository(&scratch.0).await?;
    let held = |name: &str| listed.tips.iter().any(|(held, _)| held == name);
    let specs: Vec<String> = [(base, BASE_REF), (branch, BRANCH_REF)]
        .into_iter()
        .filter(|(name, _)| held(name))
        .map(|(name, reference)| format!("+refs/heads/{name}:{reference}"))
        .collect();
    if !specs.is_empty() {
        let url = forge.url(repo);
        let mut fetch = vec!["fetch", "--quiet", "--no-tags", "--", &url];
        fetch.extend(specs.iter().map(String::as_str));
        git(&dir, &fetch).await?;
    }
    let work = Work {
        dir,
        base: base.to_owned(),
        head: run.head.clone(),
    };
    let mut checks = Vec::new();
    for hook in Hook::ALL {
        let checked = hook.run(&work, branch).await?;
        let red = !checked.passed;
        checks.push(checked);
        if red {
            return Ok((checks, Some(hook.name())));
        }
    }
    Ok((checks, None))
}

#[derive(Debug, thiserror::Error)]
enum Unsettled {
    #[error(transparent)]
    Forge(#[from] ForgeError),
    #[error(transparent)]
    Store(#[from] StoreError),
    #[error("the task names no base branch and the repository has no default branch")]
    NoBase,
}

async fn settle(store: &Store, forge: &Git, run: &CodeRun, repo: &str) -> Result<(), Unsettled> {
    let branch = goals::run_branch(run.task);
    let listed = forge.branches(repo).await?;
    let base = run
        .base
        .clone()
        .or_else(|| listed.default.clone())
        .ok_or(Unsettled::NoBase)?;
    // The checks run whatever the run reported, so a run that waits for a verdict has them to be judged by.
    let (checks, red) = hooks(forge, repo, &listed, &branch, run, &base).await?;
    let report = run.result.as_deref().and_then(RunResult::parse);
    let found = match (verify::settled(&run.cause, run.exit_code, report), red) {
        (Err(found), _) => found,
        (Ok(_), Some(name)) => Found::Rejected(format!("required check red: {name}")),
        (Ok(_), None) => Found::Unverified(format!(
            "{}: the pushed branch passed its checks and needs review",
            run.cause
        )),
    };
    let opened = Opened {
        repo,
        branch: &branch,
        base: &base,
    };
    store
        .shared(async |tx| {
            goals::pull_request_record(tx, run.run, &run.head, opened, &checks, found.as_check())
                .await
        })
        .await?;
    Ok(())
}

/// Opens a pull request for each ended code run on a repository of the forge that is an area's, and ends the run's
/// check by what it reported and the checks of its head. A run of any other repository stays as it is. A failure is no
/// verdict: nothing is recorded and the next pass tries again, and `failed` keeps what each run's last pass said so a
/// message is told once.
pub async fn drive(store: &Store, forge: &Git, failed: &mut HashMap<RunId, String>) {
    let (runs, areas) = shared_or(store, async |tx| {
        Ok((
            goals::code_checking(tx).await?,
            goals::area_repos(tx).await?,
        ))
    })
    .await;
    failed.retain(|run, _| runs.iter().any(|r| r.run == *run));
    for run in &runs {
        let Some(repo) = forge.repo_named(&run.repo).filter(|r| areas.contains(r)) else {
            continue;
        };
        match settle(store, forge, run, &repo).await {
            Ok(()) => {
                failed.remove(&run.run);
            }
            Err(error) => {
                let said = error.to_string();
                if failed.get(&run.run) != Some(&said) {
                    eprintln!("lina-core: run {}: its pull request: {said}", run.run.0);
                    failed.insert(run.run, said);
                }
            }
        }
    }
}
