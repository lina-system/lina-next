//! A goal's plan: numbered tasks, node needs, and plan changes.

use serde::{Deserialize, Serialize};
use tokio_postgres::types::Json;
use uuid::Uuid;

use super::{GoalId, Kind, RunId, TaskId, emit, exec_hit, goal_stop, lock, run};
use crate::goals::node_tools;
use crate::nodes::{Grant, Os};
use crate::permissions::secrets;
use crate::store::{AgentId, StoreError, Transaction};

/// `added_turn` and `dropped_turn` name the turn that saved the change, none outside a turn (lina#827).
const ADD: &str = "INSERT INTO goals.tasks (task_id, goal_id, n, title, done_when, kind, repo, base, brief, skills,
                                           tool, doer, after, purpose, needs, secrets, added_turn)
    SELECT $1, g.goal_id, (SELECT coalesce(max(n), 0) + 1 FROM goals.tasks WHERE goal_id = g.goal_id),
           $3, $4, $5, $6, $7, $8, $9, $10, $11, $12, $13, $14, $15, $16
    FROM goals.goals g WHERE g.goal_id = $2 AND g.state = 'open'";
const DROP: &str =
    "UPDATE goals.tasks SET state = 'dropped', state_why = $3, state_at = now(), dropped_turn = $4
    WHERE task_id = $1 AND goal_id = $2 AND state = 'planned'";
const LINKED: &str = "SELECT goal_id FROM goals.goals WHERE task_id = $1";
const LIVE_RUN: &str =
    "SELECT run_id FROM goals.runs WHERE task_id = $1 AND state IN ('queued','running')";

#[derive(Clone, Debug)]
pub struct NewTask {
    pub title: String,
    pub purpose: String,
    pub done_when: String,
    pub kind: TaskKind,
    pub brief: String,
    pub skills: Vec<String>,
    pub tool: Option<String>,
    pub after: Vec<i32>,
    pub needs: TaskNeeds,
    pub secrets: Vec<secrets::Entry>,
}

/// Unknown fields are rejected so unrecognised needs never silently drop.
#[derive(Clone, Debug, Default, PartialEq, Eq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Needs {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub os: Option<Os>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub memory: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub gpu_memory: Option<u64>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub permissions: Vec<Grant>,
    #[serde(default, skip_serializing_if = "is_false")]
    pub steady: bool,
    #[serde(default, skip_serializing_if = "is_false")]
    pub fast_link: bool,
}

impl Needs {
    pub const NONE: Needs = Needs {
        os: None,
        memory: None,
        gpu_memory: None,
        permissions: Vec::new(),
        steady: false,
        fast_link: false,
    };

    pub fn is_empty(&self) -> bool {
        *self == Needs::default()
    }

    pub fn with(&self, other: &Needs) -> Result<Needs, (Os, Os)> {
        let os = match (self.os, other.os) {
            (Some(mine), Some(theirs)) if mine != theirs => return Err((mine, theirs)),
            (mine, theirs) => mine.or(theirs),
        };
        let mut permissions = self.permissions.clone();
        for grant in &other.permissions {
            if !permissions.contains(grant) {
                permissions.push(*grant);
            }
        }
        Ok(Needs {
            os,
            memory: self.memory.max(other.memory),
            gpu_memory: self.gpu_memory.max(other.gpu_memory),
            permissions,
            steady: self.steady || other.steady,
            fast_link: self.fast_link || other.fast_link,
        })
    }

    pub fn with_tool(&self, tool: Option<&str>) -> Result<Needs, String> {
        let Some(tool) = tool else {
            return Ok(self.clone());
        };
        self.with(&node_tools::needs(tool)).map_err(|(held, os)| {
            format!(
                "the tool {tool} needs os {}, and the task already needs os {}",
                os.as_str(),
                held.as_str()
            )
        })
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Deserialize, Serialize)]
pub struct TaskNeeds {
    #[serde(default)]
    pub own: Needs,
    #[serde(default)]
    pub joined: Needs,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub skills: Option<String>,
}

impl TaskNeeds {
    pub fn own(needs: Needs) -> Self {
        TaskNeeds {
            joined: needs.clone(),
            own: needs,
            skills: None,
        }
    }

    pub fn planned(own: Needs, tool: Option<&str>) -> Result<Self, String> {
        Ok(TaskNeeds {
            joined: own.with_tool(tool)?,
            own,
            skills: None,
        })
    }
}

fn is_false(value: &bool) -> bool {
    !value
}

#[derive(Clone, Debug)]
pub enum TaskKind {
    Code { repo: String, base: Option<String> },
    Other { doer: Option<AgentId> },
}

pub async fn plan_change(
    transaction: &Transaction<'_>,
    goal: GoalId,
    add: &[NewTask],
    drop: &[(TaskId, &str)],
) -> Result<Vec<TaskId>, StoreError> {
    plan_change_in(transaction, goal, add, drop, None).await
}

/// [`plan_change`] saved by the goal turn `turn`, which each added and dropped task names.
pub async fn plan_change_in(
    transaction: &Transaction<'_>,
    goal: GoalId,
    add: &[NewTask],
    drop: &[(TaskId, &str)],
    turn: Option<Uuid>,
) -> Result<Vec<TaskId>, StoreError> {
    lock(transaction).await?;
    let mut added = Vec::new();
    for task in add {
        let id = TaskId(Uuid::new_v4());
        let (kind, repo, base, doer) = match &task.kind {
            TaskKind::Code { repo, base } => ("code", Some(repo.as_str()), base.as_deref(), None),
            TaskKind::Other { doer } => ("other", None, None, doer.as_ref().map(AgentId::as_str)),
        };
        let inserted = exec_hit(
            transaction,
            ADD,
            &[
                &id.0,
                &goal.0,
                &task.title,
                &task.done_when,
                &kind,
                &repo,
                &base,
                &task.brief,
                &task.skills,
                &task.tool,
                &doer,
                &task.after,
                &task.purpose,
                &Json(&task.needs),
                &Json(&task.secrets),
                &turn,
            ],
        )
        .await?;
        if !inserted {
            break;
        }
        emit(transaction, Kind::Task, id.0, Some(goal.0)).await?;
        added.push(id);
    }
    for (task, why) in drop {
        if !exec_hit(transaction, DROP, &[&task.0, &goal.0, why, &turn]).await? {
            continue;
        }
        emit(transaction, Kind::Task, task.0, Some(goal.0)).await?;
        for row in transaction.query(LIVE_RUN, &[&task.0]).await? {
            run::cancel(transaction, RunId(row.get(0))).await?;
        }
        for row in transaction.query(LINKED, &[&task.0]).await? {
            goal_stop(transaction, GoalId(row.get(0)), why).await?;
        }
    }
    Ok(added)
}
