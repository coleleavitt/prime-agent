//! # pa-skill-learning
//!
//! Learned skills: when a trajectory shows a procedure worth keeping (work
//! that took trial and error, or a correction of how a recurring kind of task
//! should be done), the refiner writes it as a Markdown skill under
//! `<agent dir>/skills/<name>/SKILL.md`, and later revises that same skill
//! instead of adding near-duplicates. It is the `learned-skill` refinement
//! kind (`pa_core::refinement::extension`); only skills this crate created
//! (`created_by: agent` in the frontmatter, not `pinned`) are ever changed.
//!
//! Wired by `pa-cli` behind `feature = "skill-learning"`; see `README.md`.

mod learned;

pub use learned::{LEARNED_SKILL_KIND, LearnedSkills};
