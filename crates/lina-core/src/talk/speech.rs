//! Core event notice speech table; kinds not listed here are asked in the agent's voice.

use serde_json::Value;

use super::desk_notice as dn;
use super::tool_notice as tn;
use crate::memory::channel_notice as cn;

pub(crate) struct Speech {
    pub asking: &'static str,
    pub request: fn(&Value, &str) -> String,
    pub sentence: fn(&Value, &str) -> String,
}

macro_rules! entry {
    ($k:literal, $a:expr, $r:path, $s:path) => {
        (
            $k,
            Speech {
                asking: $a,
                request: $r,
                sentence: $s,
            },
        )
    };
}

const SPEECH: &[(&str, Speech)] = &[
    entry!("tool_failing", tn::ASKING, tn::request, tn::sentence),
    entry!(
        "channel_failing",
        cn::ASKING,
        cn::failing_request,
        cn::failing_sentence
    ),
    entry!(
        "channel_silent",
        cn::ASKING,
        cn::silent_request,
        cn::silent_sentence
    ),
    entry!("desk_failing", dn::ASKING, dn::request, dn::sentence),
];

pub(crate) fn speech(kind: &str) -> Option<&'static Speech> {
    SPEECH
        .iter()
        .find(|(name, _)| *name == kind)
        .map(|(_, s)| s)
}
