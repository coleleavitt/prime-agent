# pa-rules

One self-checking rule store (`docs/rules-design.md`, phases 1 to 4). A rule is a YAML document: a tree-sitter query
with `where` predicates, or a regex, that must match every one of its own `bad` examples and none of its `good` ones
before it runs. The same rules gate the tree (`prime-agent rules check`, part of `make check`) and the agent's work in
a session: commands and cells before they run, host requests before they are served, and the lines a write changed.

Wired by `pa-cli` behind `feature = "rules"` (default on). Inert without rule files: no rule runs, no reminder is
added, nothing is written. `--no-default-features` registers nothing: the kernel's `rlm.rules.*` fail with the
standard unregistered-request error and `prime-agent rules` is an unknown command.

## Rule schema

```yaml
id: pa-lock-unwrap-outside-tests   # letters, digits, `-`, `_`, `.`; names the file, baseline and stats key
scope: code            # code | bash | cell | host_request | commit
language: rust         # code rules with a query: rust | python | typescript | tsx | bash
paths: ["crates/**"]   # code: globs over the tree-relative path (a plain-text regex rule needs them)
exclude-paths: []      # code
tests: false           # code: also read test files (tests/, *_tests/, tests.rs, test_*.py, *.spec.ts, ...)
requests: ["web.*"]    # host_request: the request types it reads (default: every reviewed one)
match:                 # one pattern, or `any: [pattern, ...]`
  query: |             # tree-sitter query (#eq?, #not-eq?, #match?, #not-match?, #any-of? apply)
    ((call_expression ...) @call (#match? @acquire "^(lock|read|write)$"))
  at: call             # the capture a finding points at (default: the widest capture)
  where:
    - {capture: acquire_args, regex: '^\(\s*\)$'}       # or not-regex
    - enclosing-function:                              # the nearest function around the finding
        is-test: false                                 # #[test]-family attribute, #[cfg(test)] module, test_* (Python), or a test file
        calls: "regex"                                 # some call/macro in it has callee text matching
        calls-not: "regex"                             # none does
        contains: "(query)"                            # the query matches inside it
        contains-not: "(query)"
    - inside: "(query)"                                # the finding lies within the query's pattern root
    - not-inside: "(impl_item)"
  # or: regex: '(?m)^Co-authored-by:'                  # matched over the whole text
action: refuse         # refuse | warn | remind
message: "`.{acquire}().{unwrap}()` panics ..."       # `{capture}` expands to the capture's first line
description: ...
review: ["what to read to confirm or dismiss a finding"]
bad: ["fn f(m: &Mutex<u32>) { m.lock().unwrap(); }"]
good: ["fn f(m: &Mutex<u32>) { m.lock_or_recover(); }"]
provenance: {source: correction, session: <id>, date: 2026-11-20, note: ...}
lifecycle: {state: enforced, hits: 0, overrides: 0}   # draft | enforced (default) | retired: where it starts
flow:                  # code rules, `rules check` only (see Flow predicates)
  callers-include: "^(serve|run)$"     # the function is reachable from such a caller (depth: 3)
  held-across: {acquire: 'call (\w+::)*lock\(', across: 'discriminant of Poll', release: '...'}
```

Unknown keys are errors. Cell rules read Python and bash rules read bash (`language` may be omitted); `commit` and
`host_request` rules match with `regex` only. `host_request` rules read `"<type> <payload JSON>"`.

What a rule does is its **effective action** in its lifecycle state (`Rule::action_in`): a `draft` only reminds, an
`enforced` rule acts as written, a `retired` rule never runs (it stays listed and searchable).

## Lifecycle

The YAML states where a rule starts; every later change is recorded in `<agent dir>/rules/lifecycle.json` keyed by the
rule id and the hash of its YAML document (an edited rule starts over from its YAML). A rule file, project or user, is
never rewritten. Each change records when, by whom (`auto`, `user`, `model`), why, and the hits/overrides since the
previous change; later counts are measured from it.

- Promotion: a draft with `promoteAfterHits` (5) hits and no override since its last change is enforced; or
  `prime-agent rules promote <id>` / `rlm.rules.promote(id)`.
- Retirement: a rule whose overrides exceed `retireOverrideShare` (0.3) of its matches (hits + overrides) over at
  least `retireMinMatches` (5) matches is retired; or `prime-agent rules retire <id> --reason <why>` /
  `rlm.rules.retire(id, reason)`.
- Built-in rules never change automatically, and the model cannot change them (`code: builtin`); the user's CLI can.

Settings (`rules` key in `settings.json`; environment overrides win): `promoteAfterHits`
(`PRIME_AGENT_RULES_PROMOTE_AFTER_HITS`, 0 = never), `retireOverrideShare` (`PRIME_AGENT_RULES_RETIRE_OVERRIDE_SHARE`),
`retireMinMatches` (`PRIME_AGENT_RULES_RETIRE_MIN_MATCHES`, 0 = never), `encyclopedia` (`PRIME_AGENT_RULES_ENCYCLOPEDIA=0`
turns it off), `encyclopediaPerSession` (12, `PRIME_AGENT_RULES_ENCYCLOPEDIA_PER_SESSION`), `flowBudgetSecs` (120,
`PRIME_AGENT_RULES_FLOW_BUDGET_SECS`).

## Built-in rules

`builtin/*.yaml`, embedded: pa-bash's ten `bash()` guards (`pa-bash-destructive-git`, `-destructive-chmod`,
`-force-push`, `-secret-echo`, `-pipe-to-shell`, `-sudo`, `-self-match`, `-sleep`, `-grep`, `-sed`) and pa-guards'
checks (`pa-guards-text-search`, `-slop`, `-scaffold`; only when the `guards` feature is built). Their `match` is
`builtin: <key>` (YAML rules may not use it): `bash.<guard>` dispatches to `pa_bash::check_guard`, any other key to the
classifier registered in `pa_core::features::checks`. A finding carries the check's own message; self-tests run the
real classifier on the rule's examples. The checks keep acting where they always did, with their own bypasses
(`allow_grep=True`, `PI_BASH_ALLOW_*`, `# pa: allow-text-search`); the feature only relaxes them:

- `bash.run`/`bash.check` (`revise_host_request`): a built-in bash rule that is a draft, warn/remind or retired, or
  that the command overrides (`# pa: allow-rule pa-bash-grep -- <why>` anywhere in it) gets its guard added to the
  payload's `allow` list; a draft's finding becomes a `<rule-findings>` reminder. An override without a reason is
  refused. An enforced rule's finding is counted (hit + refusal) and refused by the guard; the call's own
  `allow_<guard>=True` counts as an override.
- pa-guards' checks ask `pa_core::features::checks::decide` before they act; this feature answers (`CheckPolicy`).
- Built-in rules are left out of the feature's own text scans (no double refusal) and of `rules check` (they have no
  tree scope). Their ids are reserved: a YAML rule of the same id does not load.

## Encyclopedia

When a cell touches files (`details.accessedPaths`, the `fileWrites` fact), the `edit` tool or `file.edit` names one,
every running code rule whose `paths` cover it is named once per session, at the next boundary, in a hidden
`<rules-for-files>` reminder (`id [action, state; paths ...]: summary`), at most `encyclopediaPerSession` per session.

## Flow predicates

`flow:` (code rules with a `language`) asks the codeflow skill's CLI (`uv run --project <codeflow> codeflow cfg <file>
<line> --json`; `<agent dir>/skills/codeflow` or `PRIME_AGENT_CODEFLOW_DIR`). Only `prime-agent rules check` evaluates
them, on findings no baseline or override covers (a clean tree runs no codeflow), each rule within `flowBudgetSecs`
(`--flow-budget`, `--no-flow`). `held-across` reads the function's MIR graph (`--level mir`): an `acquire` block at the
finding's line reaching an `across` block with no `release` block (default: a `drop` call or a drop of a named local)
in between; `callers-include` reads the `--callers <depth>` tree. Every predicate that holds keeps the finding; one that
does not drops it; one that could not run (no codeflow or `uv`, a syntax-only graph, the budget spent) keeps it and
the summary says why (`flow: <id>: N findings checked, M cleared, K not checked (<why>)`). Self-tests and the session
seams run the syntactic match alone; `baseline` writes syntactic findings.

## Rules from corrections

The `rule` refinement kind (`RuleProposals`, registered by pa-cli in `pa_core::refinement::extension`): the refiner is
told that a mechanical correction (a code pattern, a command or cell shape) becomes a rule YAML with `bad` examples
from the corrected code and `good` ones from the fix, and that judgment calls stay memories. Before RAVO (or any gate)
sees the proposal, each rule edit must parse as one document, be a draft, pass its self-test, use a new id, and (a
code rule) flag at most 50 existing sites; a refused edit is dropped and recorded under the result's
`extensionEdits`. RAVO judges the rest like any other proposal (the artifact names the edit's kind `rule`). An admitted
rule is stored as a draft user rule (`rules.add`'s path) with `provenance: {source: refinement, ...}`.

Corrections also reach the refiner as explicit input, not only through the transcript: pa-retrieval's tick queues
each user correction (its correction-tap classifier) with the tool call it corrected and the fix
(`pa_core::refinement::corrections`, `<agent dir>/harness/correction_queue.jsonl`, at most 50 kept, 5 per pass), and
the next refinement planned in that workspace gets up to 5 of them as a `<captured_corrections>` prompt section, then
removes them. Queuing never starts a refinement. `PRIME_AGENT_REFINE_CORRECTIONS=0` stops the feed.

## Locations and trust

- User rules: `<agent dir>/rules/*.yaml`. Project rules: `<workspace>/.prime/rules/*.yaml`. Several documents per
  file, separated by `---`.
- Baselines: `<rules dir>/baselines/<id>.txt`, one finding per line (`path`, a fingerprint of the rule id, path and
  matched text, the line and an excerpt). A finding is covered while an entry with its path and fingerprint is left;
  entries are a multiset, so the same text twice needs two entries.
- `pa-cli` registers `.prime/rules` as a gated workspace path
  (`pa_core::workspace_trust::register_gated_project_file`, which also takes a directory): a workspace with project
  rules needs trust, and a change to them asks again. In an untrusted workspace the project's rules still load, but
  only as restrictions the model reads: `refuse` stays, `warn` reads as `remind`, and a project rule never replaces a
  user rule of the same id. In a trusted one a project rule replaces the user rule of its id.
- `prime-agent rules` runs on the user's own tree: project rules apply in full; user rules only with `--with-user`
  (`self-test` and `list` include them).

## Overrides

`pa: allow-rule <id>[,<id>] -- <reason>` in a `#` or `//` comment on a finding's line or the line above suppresses
it. An override with no reason that suppresses something is itself a `refuse` finding (`pa-rules-override-reason`).
Overrides are counted per rule.

## In sessions (`RulesFeature`)

| seam | when | rules | `refuse` | `warn` / `remind` |
|---|---|---|---|---|
| `review_host_request` `bash.run`, `review_tool_call` `bash` | before a command runs | `bash` (tree-sitter-bash over the command) | refuses the command | queued |
| `review_tool_call` `python_repl` | before a cell runs | `cell` (Python) | refuses the cell | queued |
| `review_host_request` (any reviewed type) | before a host request | `host_request` | refuses the request | queued |
| `review_tool_result` (new generic seam) | after a call wrote files (`fileWrites`, the `edit` tool) | `code`, findings on changed lines only | the result becomes an error the model must fix | queued |
| `after_tool_batch`, `prompt_context` | the run's next boundary, else the next prompt | | | a hidden `<rule-findings>` reminder |

Changed lines: the file's content is snapshotted when the write asks permission (`file.edit` from the `edit` skill,
or the `edit` tool's call) and compared with the written file (a line LCS); a write with no snapshot (plain Python)
is compared with the committed blob; an untracked file counts as all new. Rule sets are cached per (cwd, agent dir)
and reloaded when a rule or baseline file changes.

## Host requests (`rlm.rules`)

Each answers a JSON object, or `{"error", "code"}` (the kernel client raises `RulesError`).

| type | payload | answer |
|---|---|---|
| `rules.search` | `{query}` | `{rules: [summary]}`: every word of `query` in the id, scope, message, description or review notes; at most 20 |
| `rules.show` | `{id}` | the summary plus `review`, `bad`, `good`, `tests`, `provenance`, `yaml`, `stats` |
| `rules.add` | `{yaml, scope: "user"\|"project"}` | `{id, path, state: "draft", action: "remind", dryRun: {findings, sample}, baseline}` |
| `rules.stats` | `{}` | `{rules: [{id, action, state, origin, hits, refusals, overrides, lastHitMs}], unloaded, errors}` |
| `rules.promote` | `{id, reason?}` | `{id, from, to, by, reason, counts, action}` (`builtin`, `not_found`, `unchanged`) |
| `rules.retire` | `{id, reason}` | the same; a reason is required |

`add` takes one document, refuses a `lifecycle` other than `draft`, an existing id, and a rule that fails its
self-test (`self_test_failed`); it runs a code rule over the session's tree and writes the rule (with
`lifecycle: {state: draft, ...}` appended) to `<dir>/<id>.yaml`. A project rule with dry-run findings gets a baseline
of them, so only new occurrences remind.

## Stats

`<agent dir>/rules/stats.json`: `{version: 1, rules: {<id>: {hits, refusals, overrides, lastHitMs}}}`, updated by the
session seams (never by `rules check`), written by atomic rename. Never written into a rule's YAML or a project file.

## CLI

```
prime-agent rules check [--changed] [--json] [--with-user] [--commit-message <file>] [--root <dir>] [paths...]
prime-agent rules self-test [--json]
prime-agent rules list [--json]
prime-agent rules baseline [<id>...]
prime-agent rules promote <id> [--reason <why>]
prime-agent rules retire <id> --reason <why>
```

`list` shows each rule's action, state, where the state comes from (`yaml`, or the last change's author and date),
lifetime hits and overrides, origin and file.

`check` prints `path:line:col rule-id message` per finding not covered by a baseline or an override, and a summary on
stderr; it exits 1 when a rule fails to load or its self-test, or on any refusing finding; 2 on a usage error. The
tree walk respects the tree's ignore files (not the user's global gitignore, so the result is the same on every
machine), skips hidden entries and `target/`, `node_modules/`, `vendor/`, `.git/`, and files over 2 MiB.

## Public API

- `RulesFeature` (`new`, `with_trust(TrustProbe)`; also `pa_core::features::checks::CheckPolicy`), `TrustProbe`.
- `RuleProposals`, `RULE_KIND` (the `rule` refinement kind).
- `cli::{run, RULES_USAGE, RULES_SUMMARY, RULES_DESCRIPTION, RULES_OPTIONS, RULES_EXAMPLES}`.
- `PROJECT_RULES_DIR`.

## Non-goals

- Flow predicates in the session seams (they need a MIR build), and def-use predicates beyond `held-across`.
- Rewriting code (no autofix).

## Telemetry

None yet: an adoption event (`rules_session`) needs a `pa-telemetry` schema bump and is not part of this change.

## Dependencies

`pa-bash` (native; the guards the built-in rules dispatch to). `tree-sitter` 0.27 and the `tree-sitter-{rust,python,typescript,bash}` grammars (MIT), new to the workspace;
`serde-saphyr`, `globset`, `ignore`, `regex`, `sha2` already in it.
