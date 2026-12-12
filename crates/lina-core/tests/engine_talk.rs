//! The talk route of `lina-core serve` with each turn on the real engine (`lina-engine lina`, built from `engine/`),
//! against a test store and the scripted model (lina#117): what the person sees of a turn, held at the frame boundary.
//! The ordinary Rust lane builds no engine and does not build these tests: the target needs the `engine` feature. The
//! `Engine contract` job runs them, with `LINA_ENGINE` set to the binary.

use lina_mock_magpie as magpie;
mod server;
mod support;

// What the modules share.
#[allow(dead_code, reason = "the modules use the helpers they need")]
#[allow(unused_macros, reason = "the modules use the macros they need")]
#[macro_use]
#[path = "talk/harness.rs"]
mod harness;
#[allow(unused_imports, reason = "the modules use the helpers they need")]
use harness::*;

#[path = "talk/act_grant.rs"]
mod act_grant;
#[path = "talk/agent_first.rs"]
mod agent_first;
#[path = "talk/approval_retry.rs"]
mod approval_retry;
#[path = "talk/asked_again.rs"]
mod asked_again;
#[path = "talk/awaiting.rs"]
mod awaiting;
#[path = "talk/briefing.rs"]
mod briefing;
#[path = "talk/call_records.rs"]
mod call_records;
#[path = "talk/channels.rs"]
mod channels;
#[path = "talk/compact.rs"]
mod compact;
#[path = "talk/compress.rs"]
mod compress;
#[path = "talk/embed_calls.rs"]
mod embed_calls;
#[path = "talk/engine_masks.rs"]
mod engine_masks;
#[path = "talk/engine_skill_view.rs"]
mod engine_skill_view;
#[path = "talk/engine_sources.rs"]
mod engine_sources;
#[path = "talk/external.rs"]
mod external;
#[path = "talk/failure.rs"]
mod failure;
#[path = "talk/images.rs"]
mod images;
#[path = "talk/input.rs"]
mod input;
#[path = "talk/kept.rs"]
mod kept;
#[path = "talk/mcp_servers.rs"]
mod mcp_servers;
#[path = "talk/memory.rs"]
mod memory;
#[path = "talk/nightly.rs"]
mod nightly;
#[path = "talk/pages.rs"]
mod pages;
#[path = "talk/point.rs"]
mod point;
#[path = "talk/question_default.rs"]
mod question_default;
#[path = "talk/read_file.rs"]
mod read_file;
#[path = "talk/references.rs"]
mod references;
#[path = "talk/refine.rs"]
mod refine;
#[path = "talk/remember.rs"]
mod remember;
#[path = "talk/repeat.rs"]
mod repeat;
#[path = "talk/result_bound.rs"]
mod result_bound;
#[path = "talk/round.rs"]
mod round;
#[path = "talk/safe_retry.rs"]
mod safe_retry;
#[path = "talk/secrets.rs"]
mod secrets;
#[path = "talk/skills.rs"]
mod skills;
#[path = "talk/steer.rs"]
mod steer;
#[path = "talk/stop.rs"]
mod stop;
#[path = "talk/subagent_calls.rs"]
mod subagent_calls;
#[path = "talk/subagent_rules.rs"]
mod subagent_rules;
#[path = "talk/terminal.rs"]
mod terminal;
#[path = "talk/todo_own.rs"]
mod todo_own;
#[path = "talk/todo_prepare.rs"]
mod todo_prepare;
#[path = "talk/turn.rs"]
mod turn;
#[path = "talk/unanswered_card.rs"]
mod unanswered_card;
#[path = "talk/vectors.rs"]
mod vectors;
#[path = "talk/work_list.rs"]
mod work_list;
#[path = "talk/write_field.rs"]
mod write_field;
