# pa-ship

Ship and watch: Claude Code 2.1.330's local `/ship` and `/steward`. `/ship` puts the branch's pull request up when
it has none, reviews it, fixes the real problems, then watches the pull request (CI failures, conflicts, review
comments) until it is merged or closed; `/steward` only watches. A fork feature crate (see
`docs/fork-feature-crates.md`); built into `prime-agent` through `pa-cli`'s `ship` Cargo feature (on by default),
absent from `--no-default-features`. Design: `docs/design-ship-and-watch.md`.

## Scope

- The kernel host requests `ship.start` (bind a watch; only a turn the user typed starts one), `ship.pass` (one
  pass's look: age limit, integrity pins, checkout, merged/closed, head moves; returns the pass prompt or the ended
  prompt), `ship.stop` and `ship.status`, sent by the bundled `ship` skill (`skills/.features/ship`; `/steward` is
  `skills/.features/steward`).
- The fence over a watch's unattended turns (`review_host_request`): `bash.run` runs only plain shell lines, `gh` and
  `git` only in the forms listed for the binding, no other code host's CLI (`pa_bash::forge`), nothing naming a
  credential store; a listed `git merge` passes a pre-merge check (at most two base merges; for the base,
  `BASEREMOTE/BASE` names the commit GitHub's base branch stands at (`gh api repos/REPO/git/ref/heads/BASE`); no
  symbolic link, no never-edit file); `file.edit` never touches the never-edit files; web, MCP, computer use, other agents and skills are
  refused. Only a turn whose origin is `TurnOrigin::Typed` (`pa_core::features::session_turn_origin`) lifts it.
- The wake-up contract (`after_host_request` on `rlm.schedule_wakeup`, `on_agent_stop`, `on_wakeup_chain_end`): a
  pass that ends without arming `/steward --tend N` ends the watch (`no_wakeup`); `stop` ends it (`model_stop`); a
  wake-up with another prompt or a `/loop` the user runs ends it at once (`chain_ended`); Esc or Ctrl+C cancelling
  the pending check-in ends it at once (`wakeup_cancelled`).
- The background look's comparisons: the poller bumps a count in `<session artifacts>/ship/looks` each time it
  compares two reads of the pull request; eight passes in a row that find the count unchanged end the watch
  (`no_looks`). A session without an artifact dir does not count.
- The integrity pins (`pins`): git's config and hooks, gh's config, the gh and git programs, shell start-up files,
  the project's agent and Claude Code settings, `.mcp.json`, the steward instructions. A change ends the watch at the
  next pass (`mark_changed`).
- The left-behind notice: a resumed session whose record (`<session artifacts>/ship/watch.json`) says a watch was
  on gets one `feature_notice` (or, with no sink yet, the next prompt's context) and no wake-up.
- The `ship` feature status line (`watching #12 (3 looks)`).

## Settings

- `ship.enabled` (default true), env `PRIME_AGENT_DISABLE_SHIP=1`: off, `ship.start` refuses (`flag_off`) and a
  running watch ends at its next pass.
- `ship.pollSeconds` (120), `ship.minWakeGapSeconds` (600), `ship.maxDays` (7).

## Non-goals

- Python run directly in the kernel is not confined: it reaches `gh`, `git` and the network without the `bash()`
  checks during unattended passes. The terms tell the user so, and the rules forbid it to the model.
- Not the cloud PR Steward, ultrareview's remote ship, or the `cc-start` marker. Only github.com pull requests.
- A watch is not carried over a resume or a worker restart (Claude Code's behavior).

## Public API

`ShipFeature` (`pa_core::features::SessionFeature`; `new`, `with`), `ShipOptions`, `ShipSettings`, `SettingsReader`,
`Clock`, the request and event name constants, and the modules `fence` (`review_command`, `refused_request`,
`refused_edit`, `merge_refusal`, `never_edit`), `pins` (`Pins`, `PinScope`), `prompts` (terms, rules, pass, ended,
left-behind texts) and `watch` (`Binding`, `Watch`, `EndReason`, `LookResult`, `PassReport`).

## Seams

`SessionFeature::{register_host_handlers, review_host_request, after_host_request, prompt_context, on_session_start,
on_agent_stop, on_session_end, bundled_skills}`, `pa_core::features::{session_turn_origin, session_permission_mode,
publish_feature_status, deliver_feature_notice}`, `pa_core::workspace_trust::evaluate`, `pa_bash::forge`.

## Files

`<session artifacts>/ship/watch.json` (`{pr, state: watching|ended, reason}`), `<session artifacts>/ship/looks` (the
background look's comparison count).

## Telemetry (schema 11)

`ship_started {kind, reason, effort_level, committed, pushed, opened}`, `ship_look {cause, result, count, wait_ms}`,
`ship_ended {reason, count, duration_ms}`, `ship_merge_refused {kind, reason}`: enums, counts and durations only.
