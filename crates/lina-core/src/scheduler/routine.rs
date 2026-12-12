//! Routines (on/off schedules and core jobs) and their fires.

use std::time::SystemTime;

use chrono::{DateTime, Utc};
use serde::Serialize;
use uuid::Uuid;

use super::cron::{RoutineError, next_slot};
use super::{RoutineId, event, exec, exec_hit, lock, query_col, query_map};
use crate::store::{AgentId, StoreError, Transaction};

const STORED: &str = "SELECT cron, zone, prompt, state = 'on' FROM public.routines
    WHERE keeper = $1 AND name = $2 AND state <> 'removed'";
/// Existing active rows keep their id and conversation; removed rows free their name for reuse.
const SET: &str = "INSERT INTO public.routines AS s
        (routine_id, keeper, conversation_id, name, cron, zone, prompt, state, next_due)
    VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9)
    ON CONFLICT (keeper, name) WHERE state <> 'removed' DO UPDATE SET cron = excluded.cron, zone = excluded.zone,
        prompt = excluded.prompt, state = excluded.state, next_due = excluded.next_due,
        state_at = CASE WHEN s.state = excluded.state THEN s.state_at ELSE now() END
    RETURNING routine_id";
const DUE: &str = "SELECT routine_id, keeper, conversation_id, cron, zone, prompt, next_due
    FROM public.routines WHERE job IS NULL AND state = 'on' AND next_due <= $1 ORDER BY next_due, routine_id";
const JOBS_DUE: &str = "SELECT routine_id, job, cron, zone, next_due
    FROM public.routines WHERE job IS NOT NULL AND state = 'on' AND next_due <= $1 ORDER BY next_due, routine_id";
const ADVANCE: &str = "UPDATE public.routines SET next_due = $3
    WHERE routine_id = $1 AND state = 'on' AND next_due = $2";
const PAUSE: &str = "UPDATE public.routines SET state = 'off', state_at = now() WHERE routine_id = $1 AND keeper = $2 AND state = 'on'";
const RESUME_SCHEDULE: &str = "SELECT cron, zone FROM public.routines WHERE routine_id = $1 AND keeper = $2 AND state = 'off'";
const RESUME: &str = "UPDATE public.routines SET state = 'on', state_at = now(), next_due = $3
    WHERE routine_id = $1 AND keeper = $2 AND state = 'off'";
const REMOVE: &str = "UPDATE public.routines SET state = 'removed', state_at = now()
    WHERE routine_id = $1 AND keeper = $2 AND state IN ('on', 'off')";
const RUN: &str = "WITH live AS (
        SELECT routine_id, conversation_id, prompt FROM public.routines
        WHERE routine_id = $1 AND keeper = $2 AND state <> 'removed'),
    fired AS (
        INSERT INTO public.fires (routine_id, slot, missed, turn_id)
        SELECT routine_id, $3::timestamptz, 0, $4::uuid FROM live)
    SELECT conversation_id, prompt FROM live";
const AUTOMATIONS: &str = "SELECT routine_id, name, cron || ' ' || zone, state,
        CASE WHEN state = 'on' THEN extract(epoch FROM next_due)::bigint END
    FROM public.routines
    WHERE keeper = $1 AND state <> 'removed' AND ($2::uuid IS NULL OR routine_id = $2)
    ORDER BY name, routine_id";
const AUTOMATION_FIRES: &str =
    "SELECT routine_id, extract(epoch FROM slot)::bigint, missed, turn_id,
        extract(epoch FROM fired_at)::bigint
    FROM (SELECT *, row_number() OVER (PARTITION BY routine_id ORDER BY slot DESC) AS n
          FROM public.fires WHERE routine_id = ANY($1)) AS ranked
    WHERE n <= 10 ORDER BY routine_id, n";
const FIRE: &str =
    "INSERT INTO public.fires (routine_id, slot, missed, turn_id) VALUES ($1, $2, $3, $4)";

#[derive(Clone, Copy, Debug, Default)]
pub struct RoutineChange<'a> {
    pub cron: Option<&'a str>,
    pub zone: Option<&'a str>,
    pub prompt: Option<&'a str>,
    pub on: Option<bool>,
}

#[derive(Clone, Debug)]
pub struct Due {
    pub routine: RoutineId,
    pub keeper: AgentId,
    pub conversation: Uuid,
    pub cron: String,
    pub zone: String,
    pub prompt: String,
    pub next_due: DateTime<Utc>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Job {
    Keep,
    Nightly,
}

#[derive(Clone, Debug)]
pub struct JobDue {
    pub routine: RoutineId,
    pub job: Job,
    pub cron: String,
    pub zone: String,
    pub next_due: DateTime<Utc>,
}

#[derive(Clone, Copy, Debug)]
pub struct Fire {
    pub slot: DateTime<Utc>,
    pub missed: i32,
    pub next_due: DateTime<Utc>,
    pub turn: Uuid,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Move {
    Pause,
    Resume,
    Remove,
}

#[derive(Clone, Debug, Serialize)]
pub struct Fired {
    pub slot: i64,
    pub missed: i32,
    pub turn: Uuid,
    pub at: i64,
}

#[derive(Clone, Debug, Serialize)]
pub struct Automation {
    pub id: Uuid,
    pub kind: &'static str,
    pub name: String,
    pub when: String,
    pub state: String,
    pub next_run: Option<i64>,
    pub fires: Vec<Fired>,
}

/// Creates or updates a routine, always computing `next_due` from `now` so resumed routines skip missed slots.
pub async fn routine_set(
    tx: &Transaction<'_>,
    keeper: &AgentId,
    conv: Uuid,
    name: &str,
    change: RoutineChange<'_>,
    now: DateTime<Utc>,
) -> Result<Result<RoutineId, RoutineError>, StoreError> {
    lock(tx).await?;
    let stored = tx.query_opt(STORED, &[&keeper.as_str(), &name]).await?;
    let field = |given: Option<&str>, col: usize| {
        given
            .map(str::to_owned)
            .or_else(|| stored.as_ref().map(|r| r.get(col)))
    };
    let (Some(cron), Some(zone), Some(prompt)) = (
        field(change.cron, 0),
        field(change.zone, 1),
        field(change.prompt, 2),
    ) else {
        return Ok(Err(RoutineError::Incomplete));
    };
    let on = change
        .on
        .or_else(|| stored.as_ref().map(|r| r.get(3)))
        .unwrap_or(true);
    let next_due = match next_slot(&cron, &zone, now) {
        Ok(due) => due,
        Err(err) => return Ok(Err(err)),
    };
    let state = if on { "on" } else { "off" };
    let id: Uuid = query_col(
        tx,
        SET,
        &[
            &Uuid::new_v4(),
            &keeper.as_str(),
            &conv,
            &name,
            &cron,
            &zone,
            &prompt,
            &state,
            &SystemTime::from(next_due),
        ],
    )
    .await?;
    event(tx, id).await?;
    Ok(Ok(RoutineId(id)))
}

pub async fn routines_due(
    tx: &Transaction<'_>,
    now: DateTime<Utc>,
) -> Result<Vec<Due>, StoreError> {
    query_map(tx, DUE, &[&SystemTime::from(now)], |row| Due {
        routine: RoutineId(row.get(0)),
        keeper: AgentId::new(row.get::<_, String>(1)),
        conversation: row.get(2),
        cron: row.get(3),
        zone: row.get(4),
        prompt: row.get(5),
        next_due: row.get::<_, SystemTime>(6).into(),
    })
    .await
}

pub async fn jobs_due(tx: &Transaction<'_>, now: DateTime<Utc>) -> Result<Vec<JobDue>, StoreError> {
    Ok(tx
        .query(JOBS_DUE, &[&SystemTime::from(now)])
        .await?
        .iter()
        .filter_map(|row| {
            let job = match row.get::<_, &str>(1) {
                "keep" => Job::Keep,
                "nightly" => Job::Nightly,
                _ => return None,
            };
            Some(JobDue {
                routine: RoutineId(row.get(0)),
                job,
                cron: row.get(2),
                zone: row.get(3),
                next_due: row.get::<_, SystemTime>(4).into(),
            })
        })
        .collect())
}

async fn advance(
    tx: &Transaction<'_>,
    routine: RoutineId,
    from: DateTime<Utc>,
    to: DateTime<Utc>,
) -> Result<bool, StoreError> {
    exec_hit(
        tx,
        ADVANCE,
        &[&routine.0, &SystemTime::from(from), &SystemTime::from(to)],
    )
    .await
}

pub async fn routine_fire(tx: &Transaction<'_>, due: &Due, fire: Fire) -> Result<bool, StoreError> {
    lock(tx).await?;
    if !advance(tx, due.routine, due.next_due, fire.next_due).await? {
        return Ok(false);
    }
    exec(
        tx,
        FIRE,
        &[
            &due.routine.0,
            &SystemTime::from(fire.slot),
            &fire.missed,
            &fire.turn,
        ],
    )
    .await?;
    event(tx, due.routine.0).await?;
    Ok(true)
}

/// Core jobs emit no fire row or event.
pub async fn job_fire(
    tx: &Transaction<'_>,
    due: &JobDue,
    next_due: DateTime<Utc>,
) -> Result<bool, StoreError> {
    advance(tx, due.routine, due.next_due, next_due).await
}

pub async fn routine_move(
    tx: &Transaction<'_>,
    keeper: &AgentId,
    id: RoutineId,
    change: Move,
    now: DateTime<Utc>,
) -> Result<bool, StoreError> {
    lock(tx).await?;
    let keeper = keeper.as_str();
    let moved = match change {
        Move::Pause | Move::Remove => {
            let sql = if change == Move::Pause { PAUSE } else { REMOVE };
            exec_hit(tx, sql, &[&id.0, &keeper]).await?
        }
        Move::Resume => {
            let Some(stored) = tx.query_opt(RESUME_SCHEDULE, &[&id.0, &keeper]).await? else {
                return Ok(false);
            };
            // Schedule was validated on write by `routine_set`.
            let next_due = next_slot(stored.get(0), stored.get(1), now)
                .expect("a stored routine's schedule was checked when it was set");
            exec_hit(tx, RESUME, &[&id.0, &keeper, &SystemTime::from(next_due)]).await?
        }
    };
    if !moved {
        return Ok(false);
    }
    event(tx, id.0).await?;
    Ok(true)
}

pub async fn routine_run(
    tx: &Transaction<'_>,
    keeper: &AgentId,
    id: RoutineId,
    turn: Uuid,
    now: DateTime<Utc>,
) -> Result<Option<(Uuid, String)>, StoreError> {
    lock(tx).await?;
    let Some(row) = tx
        .query_opt(
            RUN,
            &[&id.0, &keeper.as_str(), &SystemTime::from(now), &turn],
        )
        .await?
    else {
        return Ok(None);
    };
    event(tx, id.0).await?;
    Ok(Some((row.get(0), row.get(1))))
}

pub async fn automations(
    tx: &Transaction<'_>,
    keeper: &AgentId,
) -> Result<Vec<Automation>, StoreError> {
    read(tx, keeper, None).await
}

pub async fn automation(
    tx: &Transaction<'_>,
    keeper: &AgentId,
    id: RoutineId,
) -> Result<Option<Automation>, StoreError> {
    Ok(read(tx, keeper, Some(id.0)).await?.pop())
}

async fn read(
    tx: &Transaction<'_>,
    keeper: &AgentId,
    id: Option<Uuid>,
) -> Result<Vec<Automation>, StoreError> {
    let mut automations = query_map(tx, AUTOMATIONS, &[&keeper.as_str(), &id], |row| {
        Automation {
            id: row.get(0),
            kind: "routine",
            name: row.get(1),
            when: row.get(2),
            state: row.get(3),
            next_run: row.get(4),
            fires: Vec::new(),
        }
    })
    .await?;
    let ids: Vec<Uuid> = automations.iter().map(|a| a.id).collect();
    for row in tx.query(AUTOMATION_FIRES, &[&ids]).await? {
        let id: Uuid = row.get(0);
        if let Some(a) = automations.iter_mut().find(|found| found.id == id) {
            a.fires.push(Fired {
                slot: row.get(1),
                missed: row.get(2),
                turn: row.get(3),
                at: row.get(4),
            });
        }
    }
    Ok(automations)
}
