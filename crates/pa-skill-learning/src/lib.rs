//! # pa-skill-learning
//!
//! Learned skills and teammates. When a trajectory shows a procedure worth
//! keeping for a kind of task likely to recur (a workflow that took trial
//! and error to get right, or a correction of how a recurring kind of task
//! should be done), the refiner writes it as a
//! Markdown skill under `<agent dir>/skills/<name>/SKILL.md` (the
//! `learned-skill` kind); when it shows a recurring delegation role, it
//! writes a teammate — an agent definition under `<agent dir>/agents/` that
//! any session spawns by name (the `teammate` kind, which takes over the
//! native `subagent` kind). Later trajectories revise the same definition
//! instead of adding near-duplicates. Definitions this crate created
//! (`created_by: agent`) change directly; the user's own get the change as
//! a proposal they review (`prime-agent proposals`); pinned ones never
//! change. Every save is scanned and kept as a version.
//!
//! Wired by `pa-cli` behind `feature = "skill-learning"`; see `README.md`.

mod learned;
mod teammates;

pub use learned::{LEARNED_SKILL_KIND, LearnedSkills};
pub use teammates::{LearnedTeammates, TEAMMATE_KIND};
