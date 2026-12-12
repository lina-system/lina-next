//! The one goals record: goals, tasks, runs, and to-dos. Every writer takes the caller's
//! transaction so changes and messages commit atomically, and appends an event with source `goals`.

macro_rules! str_enum {
    ($vis:vis enum $name:ident $([$($der:ident),+])? { $($var:ident => $s:literal),+ $(,)? }) => {
        $(#[derive($($der),+)])?
        $vis enum $name { $($var),+ }
        impl $name {
            $vis fn as_str(self) -> &'static str {
                match self { $(Self::$var => $s),+ }
            }
        }
    };
}

mod artifact;
pub(crate) mod attempts;
pub mod drift;
pub(crate) mod drive;
pub(crate) mod end;
mod goal;
pub(crate) mod guidance;
pub mod node_tools;
mod plan;
mod pull_request;
mod read;
mod run;
pub mod run_after;
pub mod run_result;
pub mod run_skills;
pub(crate) mod session;
mod todo;
pub mod verify;

pub(crate) use goal::goal_link;
pub(crate) use read::no_node;

use tokio_postgres::Row;
use tokio_postgres::types::{FromSql, ToSql};
use uuid::Uuid;

use crate::events;
use crate::store::{StoreError, Transaction};

pub use artifact::{
    AREA_REPOS, AfterRow, Artifact, Commit, Touch, area_repos, areas, artifact, artifact_accept,
    artifact_add, artifact_blob_used, artifact_claim_holds, artifact_kept, artifact_lookup,
    artifacts_after, result_keepers,
};
pub use drive::{go_ahead, show_held};
pub use end::admit as ends;
pub use goal::{
    AreaSet, Content, Decision, GoalFolder, Marked, Origin, Renamed, decision_add, goal_area,
    goal_area_by_person, goal_area_kept, goal_done, goal_done_by_person, goal_folders, goal_open,
    goal_rename, goal_rename_by_person, goal_resume, goal_stop, goal_wake, line_set, valid_area,
};
pub use plan::{Needs, NewTask, TaskKind, TaskNeeds, plan_change, plan_change_in};
pub use pull_request::{
    Checked, CodeRun, Opened, PullRequest, Review, Reviewer, RunCheck, RunHead, code_checking,
    pull_request, pull_request_link, pull_request_record, run_branch,
};
pub use read::{
    Agent, Filter, Item, Person, Reading, Stand, Told, agent_served, agents, item, items, person,
    stand, todo_keeper, todo_told, todo_went, todos_raised,
};
pub use run::{
    Check, Claimed, End, NewRun, Noted, StartedBy, Verdict, WithSkills, run_cancel_silent,
    run_check, run_claim, run_claim_without_skills, run_end, run_lost, run_note, run_notes_hand,
    run_queue, run_renew, run_take, run_unjoined, run_unstarted, run_verdict, run_waits,
    runs_running, runs_with_skills, task_needs_set,
};
pub use todo::{
    Answer, Answered, AskedIn, EndedBy, Ending, Held, NewTodo, OpenedBy, Reopened, Revision, Same,
    Source, goal_busy, question_answered_before, question_wait, todo_answer, todo_answered_before,
    todo_approval, todo_ask_again, todo_asked_in, todo_close, todo_default, todo_held, todo_line,
    todo_open, todo_release, todo_reopen, todo_revise, todo_same, todo_show, todo_wait,
    todos_default_due, todos_due, todos_idle, went_ahead,
};

macro_rules! id_types {
    ($($name:ident $(($($extra:ident),+))?),* $(,)?) => {
        $(#[derive(Clone, Copy, Debug, PartialEq, Eq $(, $($extra),+)?)] pub struct $name(pub Uuid);)*
    };
}

id_types!(GoalId, TaskId, RunId(Hash), TodoId);

/// The token of one claim of a run; only its holder may end the run.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Claim(pub Uuid);

str_enum!(enum Kind [Clone, Copy] {
    Goal => "goal",
    Task => "task",
    Run => "run",
    Todo => "todo",
});

type Params<'a> = &'a [&'a (dyn ToSql + Sync)];

const EVENT: &str = "INSERT INTO public.events (source, kind, id) VALUES ('goals', $1, $2)";
const TOUCH: &str = "UPDATE goals.goals SET changed_at = now(), wake_tries = 0 WHERE goal_id = $1";

/// Writers queue here before any row write so they never deadlock on lock order and `seq` order is commit order.
async fn lock(tx: &Transaction<'_>) -> Result<(), StoreError> {
    exec(tx, events::LOCK, &[]).await
}

async fn event(tx: &Transaction<'_>, kind: Kind, id: Uuid) -> Result<(), StoreError> {
    exec(tx, EVENT, &[&kind.as_str(), &id.to_string()]).await
}

/// Marks a goal changed (`changed_at` is the reading's `since`, and a change resets `wake_tries`).
async fn touch(tx: &Transaction<'_>, goal: GoalId) -> Result<(), StoreError> {
    exec(tx, TOUCH, &[&goal.0]).await
}

async fn emit(
    tx: &Transaction<'_>,
    kind: Kind,
    id: Uuid,
    goal: Option<Uuid>,
) -> Result<(), StoreError> {
    event(tx, kind, id).await?;
    if let Some(goal) = goal {
        touch(tx, GoalId(goal)).await?;
    }
    Ok(())
}

async fn exec(tx: &Transaction<'_>, sql: &str, params: Params<'_>) -> Result<(), StoreError> {
    tx.execute(sql, params).await?;
    Ok(())
}

async fn exec_hit(tx: &Transaction<'_>, sql: &str, params: Params<'_>) -> Result<bool, StoreError> {
    Ok(tx.execute(sql, params).await? > 0)
}

async fn exists(tx: &Transaction<'_>, sql: &str, params: Params<'_>) -> Result<bool, StoreError> {
    Ok(tx.query_opt(sql, params).await?.is_some())
}

async fn query_col<T: for<'a> FromSql<'a>>(
    tx: &Transaction<'_>,
    sql: &str,
    params: Params<'_>,
) -> Result<T, StoreError> {
    Ok(tx.query_one(sql, params).await?.get(0))
}

async fn query_opt_col<T: for<'a> FromSql<'a>>(
    tx: &Transaction<'_>,
    sql: &str,
    params: Params<'_>,
) -> Result<Option<T>, StoreError> {
    Ok(tx.query_opt(sql, params).await?.map(|r| r.get(0)))
}

async fn query_map<T>(
    tx: &Transaction<'_>,
    sql: &str,
    params: Params<'_>,
    f: impl FnMut(&Row) -> T,
) -> Result<Vec<T>, StoreError> {
    Ok(tx.query(sql, params).await?.iter().map(f).collect())
}

async fn lock_exec_event(
    tx: &Transaction<'_>,
    sql: &str,
    params: Params<'_>,
    kind: Kind,
    id: Uuid,
) -> Result<bool, StoreError> {
    lock(tx).await?;
    if !exec_hit(tx, sql, params).await? {
        return Ok(false);
    }
    event(tx, kind, id).await?;
    Ok(true)
}
