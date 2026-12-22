# pa-context

The context manager: CortexKit magic-context's context features (`docs/context-manager-design.md`). Every model
request carries stable `§N§` tags on user messages and tool outputs; the model drops spent
outputs with `ctx.reduce`; a background historian folds old history into compartments rendered at a tier that decays
with age; `ctx.expand` brings any of it back. Queued changes land only on requests whose prompt cache is cold anyway.

## Scope

- The per-request pipeline (`transform`): tags, the rebuild permission (cold cache: first request, or idle past the
  lifetime the provider last sent the conversation with, `pa_ai::conversation_cache`, else 5 minutes; 65% usage;
  `ctx.flush`), applied compartments replaced by one `<session-history>` message, drops as the one
  placeholder `[dropped §N§]` (also the older outputs of a call re-run with the same arguments: `supersede`), the emergency drop of the oldest outputs at 85%, the historian's next range at 63%.
- The historian (`historian`): a side-model call (`auxiliaryModel`, else the session's model; billed as `context`)
  with a condensed magic-context compartment prompt; a reply publishes only whole and only while the history it
  continues is still the published one; failures back off 10 minutes, an hour after three.
- The decay curve (`decay`, vendored from magic-context's `crates/mc-core/src/decay.rs`, MIT,
  `LICENSE-magic-context`, matching the TS reference).
- The reduce nudge after tool batches; the `ctx.*` host requests and the `ctx` skill.

## Non-goals

- No change to the stored session, the TUI transcript or the kernel's state: only the request's copy.
- A historian for RLM children (`rlm_depth > 0`): they run magic-context's subagent mode (tags, `ctx.reduce`,
  drops, the emergency drop, nudges) without folded history.
- Assistant messages are never rewritten (signed thinking, text signatures).
- Not yet: notes, primers, caveman compression, reasoning clearing, blocking at 95% for the historian (the
  native compaction stays the last resort).

## Seams

- `pa_core::features::SessionFeature::request_context_hook`: the transform.
- `register_host_handlers`: `ctx.status`, `ctx.reduce`, `ctx.expand`, `ctx.flush`; `bundled_skills`: `ctx`.
- `after_tool_batch`: the nudge; `after_compaction`: forget compartments (their messages are gone);
  `after_branch_change`: drop, to be refolded, every compartment whose end key left the conversation (a rewind or
  tree move), and forget the gone messages' tags and queued drops.
- `pa-cli` installs `ContextFeature` behind the Cargo feature `context` (on by default; it enables `memory`, which holds
the state). `pa-context` depends on `pa-memory` for the state document.

## Public API

`ContextFeature` (`new`, the `SessionFeature` implementation), `CONTEXT_MANAGER_ENV`, `CTX_SKILL`.

## Configuration

`PRIME_AGENT_CONTEXT_MANAGER=0` turns the feature off; `PRIME_AGENT_CONTEXT_HISTORIAN=0` keeps tags and drops but
runs no historian. `PRIME_AGENT_CONTEXT_EXECUTE_PCT=<percent>` overrides the execute share (default 65), clamped
below the force band; the historian trigger and the drain-latch exit band follow it.

## Files owned

The session's state is a document of the memory database `<agent dir>/memory/memory.db` (`pa-memory`), named
`context:<session id>`: tags, dropped and queued tags, compartments, the frozen history text, the historian's backoff,
the nudge's band. The session's former file, `<session artifacts>/context/state.json`, is imported into the database
the first time the state loads and is left in place: it is never written again. When the database cannot be opened
(logged once per process), the session keeps its state in that file, as before.

## Telemetry

None yet.
