//! The copy of chosen repositories' branches to an outside Git host (lina#649). It is off unless `serve` names both the
//! address and the repositories. It goes one way: the forge's branches go out, and nothing outside is read back.

use std::collections::HashMap;
use std::time::{Duration, Instant};

use super::{CommitError, ForgeError, Git, ScratchDir, cause, git};

/// How long a repository whose copy failed is left alone, so an outside host that refuses is not asked on every pass.
const RETRY: Duration = Duration::from_secs(300);

#[derive(Debug, thiserror::Error)]
#[error(
    "--forge-sync and --forge-sync-repos go together, with --forge and {{repo}} in the address: one without the others is refused"
)]
pub struct HalfSync;

/// What the last pass did with a repository: the branch tips it copied, or when and why it failed.
enum Last {
    Sent(Vec<(String, String)>),
    Failed(Instant, String),
}

pub struct OutsideSync {
    url: String,
    repos: Vec<String>,
    last: HashMap<String, Last>,
}

impl OutsideSync {
    /// `None` when neither the address nor the repositories are named: the forge is copied nowhere.
    pub fn new(
        url: Option<&str>,
        repos: Vec<String>,
        forge: bool,
    ) -> Result<Option<Self>, HalfSync> {
        match url {
            None if repos.is_empty() => Ok(None),
            Some(url) if forge && !repos.is_empty() && url.contains("{repo}") => Ok(Some(Self {
                url: url.to_owned(),
                repos,
                last: HashMap::new(),
            })),
            _ => Err(HalfSync),
        }
    }

    /// Copies the branches of each named repository that moved since its last copy.
    pub async fn drive(&mut self, forge: &Git) {
        for repo in self.repos.clone() {
            if matches!(self.last.get(&repo), Some(Last::Failed(at, _)) if at.elapsed() < RETRY) {
                continue;
            }
            if let Err(error) = self.copy(forge, &repo).await {
                // The core's own words: what git printed can name the outside address with its sign-in.
                let said = cause(&CommitError::Forge(error));
                if !matches!(self.last.get(&repo), Some(Last::Failed(_, was)) if *was == said) {
                    eprintln!("lina-core: copying {repo} to the outside host: {said}");
                }
                self.last.insert(repo, Last::Failed(Instant::now(), said));
            }
        }
    }

    async fn copy(&mut self, forge: &Git, repo: &str) -> Result<(), ForgeError> {
        let listed = forge.branches(repo).await?;
        if matches!(self.last.get(repo), Some(Last::Sent(sent)) if *sent == listed.tips) {
            return Ok(());
        }
        if !listed.tips.is_empty() {
            let scratch = ScratchDir::new(&forge.scratch).await?;
            let dir = listed.scratch_repository(&scratch.0).await?;
            let (from, to) = (forge.url(repo), self.url.replace("{repo}", repo));
            let all = "refs/heads/*:refs/heads/*";
            git(&dir, &["fetch", "--quiet", "--no-tags", "--", &from, all]).await?;
            // Not forced: a branch the outside host moved by itself is left as it is there, and the pass says so.
            git(&dir, &["push", "--quiet", "--", &to, all]).await?;
        }
        self.last.insert(repo.to_owned(), Last::Sent(listed.tips));
        Ok(())
    }
}
