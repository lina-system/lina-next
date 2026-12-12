//! Routines: cron slot calculation and per-agent routine updates.

use chrono::{DateTime, Utc};
use chrono_tz::Tz;
use croner::parser::{CronParser, FixedTimeRule, Seconds, Year};

use crate::scheduler::{self, RoutineChange, RoutineId};
use crate::store::{AgentId, Store, StoreError};
use crate::talk;

#[derive(Debug, thiserror::Error)]
pub enum RoutineError {
    #[error("bad cron expression {0:?}: {1}")]
    Cron(String, String),
    #[error("unknown time zone {0:?}")]
    Zone(String),
    #[error("a new routine needs a cron expression, a time zone and a prompt")]
    Incomplete,
    #[error("no agent {0}")]
    Agent(String),
}

/// The first instant strictly after `after` at which `cron` matches the wall clock of `zone`.
pub fn next_slot(
    cron: &str,
    zone: &str,
    after: DateTime<Utc>,
) -> Result<DateTime<Utc>, RoutineError> {
    let bad = |why: String| RoutineError::Cron(cron.to_owned(), why);
    // croner expands an @nickname to five fields before it counts the fields.
    if cron.contains('@') {
        return Err(bad("a nickname is not a five-field expression".to_owned()));
    }
    let pattern = CronParser::builder()
        .seconds(Seconds::Disallowed)
        .year(Year::Disallowed)
        // FixedTimeRule::NoWildcard matches Vixie cron (one pass at 01:30 on fall-back day).
        .fixed_time_rule(FixedTimeRule::NoWildcard)
        .build()
        .parse(cron)
        .map_err(|e| bad(e.to_string()))?;
    let tz: Tz = zone
        .parse()
        .map_err(|_| RoutineError::Zone(zone.to_owned()))?;
    pattern
        .find_next_occurrence(&after.with_timezone(&tz), false)
        .map(|slot| slot.with_timezone(&Utc))
        .map_err(|e| bad(e.to_string()))
}

/// Sets the agent's routine `name` in its app conversation, creating one when the agent has none.
pub async fn set(
    store: &Store,
    agent: &AgentId,
    name: &str,
    change: RoutineChange<'_>,
    now: DateTime<Utc>,
) -> Result<Result<RoutineId, RoutineError>, StoreError> {
    store
        .scoped(agent, async |tx| {
            let Some(row) = talk::agent(tx, agent).await? else {
                return Ok(Err(RoutineError::Agent(agent.as_str().to_owned())));
            };
            // Roll back any newly created app conversation if routine_set refuses the change.
            tx.batch_execute("SAVEPOINT unset").await?;
            let conv = talk::app_conversation(tx, agent, &row).await?;
            let set = scheduler::routine_set(tx, agent, conv, name, change, now).await?;
            if set.is_err() {
                tx.batch_execute("ROLLBACK TO unset").await?;
            }
            Ok(set)
        })
        .await
}
