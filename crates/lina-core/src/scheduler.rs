//! The scheduler, part of the shared core platform (ARCHITECTURE.md, core domain rules): routines (on/off schedules
//! and core jobs), their cron slots, and the tick that fires them. It owns `public.routines` and `public.fires`, and
//! reaches a domain only through that domain's code.

pub mod cron;
mod routine;
pub mod tick;

use tokio_postgres::Row;
use tokio_postgres::types::{FromSql, ToSql};
use uuid::Uuid;

use crate::events;
use crate::store::{StoreError, Transaction};

pub use routine::{
    Automation, Due, Fire, Fired, Job, JobDue, Move, RoutineChange, automation, automations,
    job_fire, jobs_due, routine_fire, routine_move, routine_run, routine_set, routines_due,
};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct RoutineId(pub Uuid);

/// A routine change reaches clients as before the scheduler left the goals domain: source `goals`, kind `routine`
/// (`ChangeEvent` in docs/api/platform.yaml).
const EVENT: &str = "INSERT INTO public.events (source, kind, id) VALUES ('goals', 'routine', $1)";

type Params<'a> = &'a [&'a (dyn ToSql + Sync)];

/// Writers queue on the events lock before any row write, as every domain writer does, so they never deadlock on
/// lock order and `seq` order is commit order.
async fn lock(tx: &Transaction<'_>) -> Result<(), StoreError> {
    exec(tx, events::LOCK, &[]).await
}

async fn event(tx: &Transaction<'_>, id: Uuid) -> Result<(), StoreError> {
    exec(tx, EVENT, &[&id.to_string()]).await
}

async fn exec(tx: &Transaction<'_>, sql: &str, params: Params<'_>) -> Result<(), StoreError> {
    tx.execute(sql, params).await?;
    Ok(())
}

async fn exec_hit(tx: &Transaction<'_>, sql: &str, params: Params<'_>) -> Result<bool, StoreError> {
    Ok(tx.execute(sql, params).await? > 0)
}

async fn query_col<T: for<'a> FromSql<'a>>(
    tx: &Transaction<'_>,
    sql: &str,
    params: Params<'_>,
) -> Result<T, StoreError> {
    Ok(tx.query_one(sql, params).await?.get(0))
}

async fn query_map<T>(
    tx: &Transaction<'_>,
    sql: &str,
    params: Params<'_>,
    f: impl FnMut(&Row) -> T,
) -> Result<Vec<T>, StoreError> {
    Ok(tx.query(sql, params).await?.iter().map(f).collect())
}
