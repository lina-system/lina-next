//! Consolidated integration tests for goals, handoffs, run briefs, verification, and routine ticks.

use lina_mock_magpie as magpie;
#[allow(dead_code)]
mod lina_node;
mod opening;
mod server;
mod support;

#[path = "goal_suite/answer_retry.rs"]
mod answer_retry;
#[path = "goal_suite/common.rs"]
mod common;
#[path = "goal_suite/goal.rs"]
mod goal;
#[path = "goal_suite/goal_area.rs"]
mod goal_area;
#[path = "goal_suite/goal_ask.rs"]
mod goal_ask;
#[path = "goal_suite/goal_card.rs"]
mod goal_card;
#[path = "goal_suite/goal_decision.rs"]
mod goal_decision;
#[path = "goal_suite/goal_files.rs"]
mod goal_files;
#[path = "goal_suite/goal_ground.rs"]
mod goal_ground;
#[path = "goal_suite/goal_meta.rs"]
mod goal_meta;
#[path = "goal_suite/goal_nodes.rs"]
mod goal_nodes;
#[path = "goal_suite/goal_origin.rs"]
mod goal_origin;
#[path = "goal_suite/goal_owner.rs"]
mod goal_owner;
#[path = "goal_suite/goal_read.rs"]
mod goal_read;
#[path = "goal_suite/goal_resend.rs"]
mod goal_resend;
#[path = "goal_suite/goal_resend_worker.rs"]
mod goal_resend_worker;
#[path = "goal_suite/goal_todos.rs"]
mod goal_todos;
#[path = "goal_suite/goal_watch.rs"]
mod goal_watch;
#[path = "goal_suite/handoff.rs"]
mod handoff;
#[path = "goal_suite/run_brief.rs"]
mod run_brief;
#[path = "goal_suite/tick.rs"]
mod tick;
#[path = "goal_suite/verify.rs"]
mod verify;
#[path = "goal_suite/view_tool.rs"]
mod view_tool;
