//! Lessons from fixed errors (plan parts A4 and A5,
//! `docs/plan-error-learning-and-protocol.md`): the keys that are not the
//! harness's fault, from the episodes `pa-ledger` records, written to one
//! place each.
//!
//! - [`route`]: the destination table. A project or crate fact goes to that
//!   project's memory ([`facts`]), written for prime-agent and for Claude
//!   Code; a language habit to the agent-owned companion skill
//!   `rust-lessons` ([`companion`]) and, in batches, to the user's own skill
//!   as a proposal ([`proposal`]); a CLI misused in several projects to a
//!   draft rule ([`rule`]); everything else nowhere.
//! - [`collect`]: only a fixed episode is evidence, and sessions are counted,
//!   not occurrences.
//! - [`pass`]: the consolidation pass that runs it all (`prime-agent
//!   learning lessons`, and before `prime-agent inbox` lists proposals);
//!   [`command`] is the CLI around it.

mod collect;
pub mod command;
mod companion;
mod coverage;
mod facts;
mod pass;
mod proposal;
mod route;
mod rule;
mod state;
mod text;

#[cfg(test)]
mod tests;

pub use companion::{COMPANION, MAX_LINES as MAX_COMPANION_LINES, Written};
pub use facts::{FACTS_FILE, MAX_PROJECT_FACTS};
pub use pass::{LessonEnv, LessonReport, OWNER_SKILL, ProjectMemory, consolidate_lessons};
pub use proposal::{MIN_INTERVAL_DAYS, MIN_SESSIONS as MIN_PROPOSAL_SESSIONS};
pub use route::{Destination, MIN_PROJECT_SESSIONS, MIN_SESSIONS, Spread, destination};
pub use state::state_path;
