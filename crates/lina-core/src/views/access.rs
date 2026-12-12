//! What an agent may do with one Desk file, asked anew at each call: what Permissions holds as allowed
//! (`permissions::desk`), and besides that the files of the goals the agent keeps, which it reads as `open` already
//! lets it.

use serde_json::{Value, json};
use uuid::Uuid;

use super::{Access, Can, FileRef};
use crate::forge::Git;
use crate::goals;
use crate::permissions::desk;
use crate::store::{self, AgentId, Store, StoreError};
use crate::world;

pub struct DeskAccess<'a> {
    pub store: &'a Store,
    pub forge: &'a Git,
}

/// One agent's access to a file as it is now, and where it comes from.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Allowed {
    pub agent: String,
    pub can: Can,
    pub from: From,
    /// Seconds since the epoch; `None` for the keeper of a goal, whose access is no allowance.
    pub at: Option<i64>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum From {
    /// The owner allowed it from a device.
    Owner,
    /// The core made the file for a view of the agent.
    Core,
    /// The file is a result of a goal the agent keeps.
    Goal,
}

impl DeskAccess<'_> {
    /// The agents that keep the goal this file is a result of: `<goal id>/<name>` in the artifact's repository.
    async fn keepers(&self, file: &FileRef) -> Result<Vec<String>, StoreError> {
        let result = file
            .path
            .split_once('/')
            .and_then(|(goal, name)| Some((Uuid::parse_str(goal).ok()?, name)));
        let Some((goal, name)) = result else {
            return Ok(Vec::new());
        };
        self.store
            .shared(async |tx| goals::result_keepers(tx, goal, name, &file.repo).await)
            .await
    }

    /// The owner allows an agent the file that `born` put at its path. False when there is no such agent.
    pub async fn allow(
        &self,
        agent: &str,
        file: &FileRef,
        born: &str,
        can: Can,
        by: &Value,
    ) -> Result<bool, StoreError> {
        if !world::agent::known(self.store, &AgentId::new(agent)).await? {
            return Ok(false);
        }
        desk::allow(self.store, agent, file, born, can, by).await?;
        Ok(true)
    }

    /// Takes back what an agent was allowed at a path. False when it was allowed nothing there.
    pub async fn revoke(
        &self,
        agent: &str,
        file: &FileRef,
        by: &Value,
    ) -> Result<bool, StoreError> {
        desk::revoke(self.store, agent, file, by).await
    }

    /// Who may read or edit the file that `born` put at its path, now.
    pub async fn allowed(&self, file: &FileRef, born: &str) -> Result<Vec<Allowed>, StoreError> {
        let mut allowed: Vec<Allowed> = desk::in_force(self.store, file, born)
            .await?
            .into_iter()
            .map(|grant| Allowed {
                agent: grant.agent,
                can: grant.can,
                from: if grant.by_core {
                    From::Core
                } else {
                    From::Owner
                },
                at: Some(grant.at),
            })
            .collect();
        allowed.extend(self.keepers(file).await?.into_iter().map(|agent| Allowed {
            agent,
            can: Can::Read,
            from: From::Goal,
            at: None,
        }));
        Ok(allowed)
    }

    async fn asked(
        &self,
        agent: &str,
        file: &FileRef,
        born: &str,
        can: Can,
    ) -> Result<bool, StoreError> {
        if desk::granted(self.store, agent, file, born, can).await? {
            return Ok(true);
        }
        Ok(can == Can::Read
            && self
                .keepers(file)
                .await?
                .iter()
                .any(|keeper| keeper == agent))
    }
}

impl Access for DeskAccess<'_> {
    /// A store that cannot be read is a no.
    async fn may(&self, agent: &str, file: &FileRef, born: &str, can: Can) -> bool {
        self.asked(agent, file, born, can)
            .await
            .unwrap_or_else(|error| {
                store::report(&error);
                false
            })
    }

    async fn made(&self, agent: &str, file: &FileRef) {
        let Ok(Some(born)) = self.forge.born(&file.repo, &file.path).await else {
            return;
        };
        let by = json!({"kind": "core"});
        if let Err(error) = desk::allow(self.store, agent, file, &born, Can::Edit, &by).await {
            store::report(&error);
        }
    }
}
