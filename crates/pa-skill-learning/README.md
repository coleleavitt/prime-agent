# pa-skill-learning

Learned skills (fork feature crate, `docs/fork-feature-crates.md`). When a trajectory shows a procedure worth keeping
for a kind of task likely to recur (a workflow that took trial and error to get right, or a correction of how a
recurring kind of task should be done; a task done once does not qualify), the refiner writes it
as a Markdown skill, `<agent dir>/skills/<name>/SKILL.md`, and later revises that same skill instead of adding
near-duplicates. It is the Markdown counterpart of the harness `skill` kind, which holds installed Python callables and
sends prose procedures to prompt notes.

Wired by `pa-cli` behind `feature = "skill-learning"` (default on). Without it the refiner has no `learned-skill` kind:
nothing is written and no prompt text is added.

## Scope

- **The `learned-skill` refinement kind** (`pa_core::refinement::extension`): a create edit whose `id` is the skill name,
  `title` its one-line description (when to load it) and `content` its Markdown body, without frontmatter. Everything
  the edit does not carry is written for it: `name`, `description`, `created_by: agent`, `created_at`, `updated_at`
  and the `refinement` id that last changed it.
- **Deterministic validation**, before any gate or model judges the edit: a name of lowercase letters, digits and single
  hyphens (at most 64 characters), a one-line description (at most 1024), a body of at most 24,000 bytes with no
  frontmatter of its own, and no name another loaded skill uses (the agent directory, the project, Claude's user and
  project skill directories).
- **The change guard.** A skill is only ever changed when its frontmatter says `created_by: agent` and not
  `pinned: true`. A hand-written skill, a pinned one and a name used elsewhere are refused with the reason, recorded in
  the refinement's `extensionEdits`. There is no delete: removing or pinning a learned skill is the user's call.
- **Revising.** An edit that reuses a learned skill's `id` replaces its description and body, keeps `created_at`, and
  leaves the previous text beside it as `SKILL.md.prev`.
- **Refiner guidance.** The refiner is told when to propose a skill (trial and error, a non-trivial workflow, a
  correction of how a recurring task is done), what not to record (environment failures, one task's narrative, what a
  memory or `AGENTS.md` already holds) and which learned skills exist (name and description), so it updates one instead
  of duplicating it.

## Non-goals

- No skill deletion, no `references/` files, no scripts: a learned skill is one `SKILL.md`.
- No writes outside `<agent dir>/skills/`. Claude Code's skill directories are never written; they are read only to
  refuse a name clash.
- No review loop of its own. The refinement pipeline's gates (the automatic review, the RAVO gate when installed)
  judge the proposal like any other.
- A new or changed skill loads in new sessions; a running session keeps the skill list it started with.

## Public API

- `LEARNED_SKILL_KIND`: the edit kind, `"learned-skill"`.
- `LearnedSkills`: the `RefinementExtension` `pa-cli` registers (`install_feature_registries`).

## Files it owns

`<agent dir>/skills/<name>/SKILL.md` and its `SKILL.md.prev` backup, for skills it created.

## Telemetry

None yet. The outcome of each edit rides the refinement result under `extensionEdits`.
