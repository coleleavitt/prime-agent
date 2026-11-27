# pa-guards

Quality guards for a Prime Agent session: a post-edit **slop guard**, a
task-completion **scaffold gate**, and a turn-end **self-continuation** decision.
Ported from the standalone `agent-guards` crate (extracted from jfc), whose
`FINDINGS.md` records the corpus measurements behind the thresholds here.

## Scope

- **Slop guard** (`slop_guard`): line-level checks over the source a cell wrote,
  scoped to the changed lines (complexity, duplication, swallowed errors, blocking
  calls in async, unsafe boundaries, test smells, …). Advice only — it never
  blocks. Measured to cut ~90% of whole-file noise by scoping to the diff.
- **Self-continuation** (`continuation`): when a turn ends, decide whether the
  model stalled (announced an action it did not take, teed up output with a
  trailing colon, or — in autonomous mode — asked a bare permission question) and
  return a reason that keeps it going. Suppresses provider errors and legitimate
  background waits. Two modes: `Interactive` (default, leaves a real question for
  the user) and `Autonomous`, picked by the `experimental.continueMode` setting
  (`"interactive"` / `"autonomous"`; `PRIME_AGENT_CONTINUE_MODE` overrides it).
- **Steering reminders** (`steer`): after a python cell, reminders for what the
  `bash()` guards cannot refuse, over `pa_bash::search`: structural greps run through
  `subprocess`/`os.system` or past the guard (`allow_grep=True`; none while
  `PI_BASH_ALLOW_GREP` turns the guard off), fetches blocked by bot protection (use `camoufox-browser`),
  `sed -i` on non-source files or on run-time file lists, unbounded greps over minified
  bundles, and plain-Python writes to project source (no /rewind checkpoint; use the
  edit skill; `# pa: allow-write` marks a deliberate one). First match per session,
  then every fifth. With `PRIME_AGENT_SOURCE_WRITES=edit-only` a cell that writes
  source with plain Python is refused before it runs (`review_tool_call`). A cell that
  looks up a definition by text (`src.find("fn x")` then a slice, `if "fn x" in line`,
  `re.search(r"fn \w+")`) is always refused before it runs and pointed at
  `codeflow.tree` / `codeflow.cfg` / `rlm.lsp`; `# pa: allow-text-search` lets one through.
- **Scaffold gate** (`scaffold_detector` + `work_quality`): scan the added lines
  of a change for stub patterns, weighted by severity, and block completion over a
  threshold. The completion gate is **not wired** (see non-goals).
- **Scaffold reminder** (`scaffold_detector` after a write): the stub patterns of
  medium severity or above (`todo!()`, `unimplemented!()`, placeholders, "not
  implemented") on the lines a cell's write added (lines the committed blob did
  not have) are listed in a reminder appended to the cell's result. The detector's
  own pattern files never trip it.

## Non-goals

- The scaffold gate is not wired into the session: Prime Agent's task state lives
  in a Python skill, not a native tool, so there is no tool-call seam to gate yet.
  The logic is available for a future seam or an explicit command.
- No whole-repo audit from inside the session; use the `agent-guards sweep` CLI.

## Public API

- `GuardsFeature` — the `pa_core::features::SessionFeature` the composition root
  installs.
- `slop_guard::{run_all_checks_with_old, run_all_checks_scoped, SlopScope, format_report}`
- `continuation::{decide, assistant_text_stalls, assistant_announces_action, ContinueMode, ContinueReason, TurnEnd}`
- `scaffold_detector`, `work_quality::evaluate_work_quality`
- `builtin_checks()` / `checks::{TEXT_SEARCH, SLOP, SCAFFOLD}`: the text-search refusal, the slop guard and the
  scaffold detector as named built-in checks (`pa_core::features::checks`), their own functions unchanged

## Seams

- `SessionFeature::after_tool_call` — reads the cell result's `fileWrites` host
  fact, runs the scoped slop guard over each source file (old = `git show HEAD:…`),
  and appends the findings to the result the model sees.
- `SessionFeature::after_tool_call` also appends the steering reminders; the
  `review_tool_call` refusal of plain source writes is opt-in.
- `pa_core::features::checks::decide` — the text-search refusal, the slop advice and the scaffold reminder ask the
  installed check policy (the scaffold reminder hands it each reported line and the line above, where an
  `allow-rule pa-guards-scaffold` override sits) (pa-rules' built-in rules) before they act; with none installed they act as before.
- `SessionFeature::before_agent_stop` — runs the continuation decision over
  `last_assistant_message`; `Some(reason)` keeps the agent going.

Installed only when `pa-cli` is built with `--features guards` (on by default).

## Files

`src/{lib,checks,feature,slop_guard,scaffold_detector,work_quality,continuation,rust_lex,steer}.rs`.

## Telemetry

None yet. Findings reach the model inline via the tool result and the stop reason.

## Environment

- `PRIME_AGENT_CONTINUE_MODE=autonomous` — drive through bare questions too
  (overrides `experimental.continueMode`).
- `PA_GUARDS_CONTINUE_REPEAT=1` — allow a second continuation in one run.
