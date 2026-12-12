//! Turn failure cause (client-visible) and detail text (kept on talk.turns.error and core log, lina#1720).

use std::time::SystemTime;

use crate::store::{self, StoreError};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Cause {
    Refused,
    Unreachable,
    Limit { resets: Option<SystemTime> },
    EndedEarly,
    Repeated,
    Store,
}

impl Cause {
    pub fn name(self) -> &'static str {
        match self {
            Self::Refused => "refused",
            Self::Unreachable => "unreachable",
            Self::Limit { .. } => "limit",
            Self::EndedEarly => "ended_early",
            Self::Repeated => "repeated",
            Self::Store => "store",
        }
    }

    pub fn resets(self) -> Option<SystemTime> {
        match self {
            Self::Limit { resets } => resets,
            _ => None,
        }
    }
}

#[derive(Debug)]
pub struct Failure {
    pub cause: Cause,
    pub text: String,
}

/// What the core keeps of a provider's answer that ended a turn as failed. The message of such an answer can repeat
/// what the request held, so only its size is kept, with the HTTP status and what the core itself made of the answer:
/// a refusal, a refusal of a request that was too long, or a limit.
pub fn answered(status: u16, cause: Cause, too_long: bool, message: &str) -> String {
    let what = match cause {
        Cause::Refused if too_long => "the provider refused the request as too long",
        Cause::Refused => "the provider refused the request",
        Cause::Limit { .. } => "the provider limited the request",
        _ => "the model call failed",
    };
    format!(
        "HTTP {status}: {what}; its message of {} characters is not kept",
        message.chars().count()
    )
}

impl Failure {
    pub fn store(error: StoreError) -> Self {
        Self {
            cause: Cause::Store,
            text: store::stored(error),
        }
    }
}
