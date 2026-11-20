# Rules: one learned, self-checking lint store in the kernel

Status: built (2026-11-20). Phases 1-2: `crates/pa-rules`, `prime-agent rules`, the ported rules in
`.prime/rules/`, the kernel seams and `rlm.rules.*`. Phase 3: the lifecycle (`lifecycle.json`, thresholds in the
`rules` settings key, `promote`/`retire`), the `rule` refinement kind (`pa_core::refinement::extension`), the
`<rules-for-files>` encyclopedia; captured user corrections queued as explicit refiner input
(`pa_core::refinement::corrections`, fed by pa-retrieval). Phase 4: pa-bash's guards and pa-guards' checks as built-in rules
(`pa_core::features::checks`; the scaffold detector reminds after a write), codeflow `flow:` predicates (`callers-include`, `held-across`) in `rules check`.
`crates/pa-rules/README.md` has the details.

## Why

Lauren Tan's "All Code Is Slop (Except Mine)" (AI Engineer 2026; slides and transcript kept
outside the repo) argues that every time a person corrects an agent, the correction should
become a deterministic check (a lint rule, a type, the architecture itself) rather than another
line of prose. Code is copied and enforced; prose is argued around, and agents over-rotate on
one-off corrections written as rules.

This rig already enforces some corrections in code, but in five unconnected places:

| Today | What it checks | Where |
|---|---|---|
| pa-bash guards | grep/rg on source, `sed -i`, polling `sleep` loops, destructive git | host, before a `bash()` runs |
| pa-guards | text-search cells, slop and scaffold detectors, after-cell reminders | host, around a cell |
| pa-permissions | allow/ask/deny over tools, paths, hosts | host, before a call |
| pa-plugins / pa-hooks | user policy on tool calls and host requests | host seams |
| `codegraph-rules/*.yaml` | lock unwraps, paths, spawns, floats, test isolation | external `codegraph` CLI, run by hand, never in a gate |

Everything else lives in about 826 lines of prose (AGENTS.md, CLAUDE.md, `.claude/rules`,
global rules) and in memories that refinement writes as text.

## The idea

One rule store, consulted by the kernel at the points where the model's work becomes real, which
the model can add to as it learns, and which proves each rule before trusting it.

A rule is one YAML document:

```yaml
id: no-imperative-timers-in-tui-paint
scope: code            # code | bash | cell | host_request | commit
language: rust         # for scope: code
paths: ["crates/pa-tui/src/**"]
match:                 # tree-sitter query (+ where predicates), bash AST pattern, or regex
  query: |
    (call_expression function: (scoped_identifier name: (identifier) @f)
      (#match? @f "^(sleep|block_on)$")) @call
action: refuse         # refuse | warn | remind
message: >-
  The paint path never waits. Move the work to the input task and send the result as a
  UiInput event (AGENTS.md -> Performance).
bad:  ["fn draw() { std::thread::sleep(d); }"]
good: ["fn draw() { let _ = tx.send(Event::Tick); }"]
provenance: {source: correction, session: <id>, date: 2026-11-20}
lifecycle: {state: draft, hits: 0, overrides: 0}
```

`bad`/`good` are the rule's own test: a rule is admitted only if it matches every `bad` example
and none of the `good` ones. That is the deterministic gate on a model-written rule.

### Where it runs (existing seams, no new protocol)

- **Before a `bash()` command**: `scope: bash` rules beside the pa-bash guards
  (`review_host_request` on `bash.run`).
- **Before a cell runs**: `scope: cell` rules over the cell's Python source (where pa-guards'
  text-search refusal already sits).
- **After a file write** (`file.edit` and the python_repl `fileWrites` fact): `scope: code` rules
  over the changed lines only, reported like the LSP `<new-diagnostics>` reminder; `refuse` rules
  turn the write's result into an error the model must fix.
- **At a commit or a gate**: `prime-agent rules check [--changed]` runs every enforced rule over
  the tree; `make check` calls it, replacing `codegraph analyze rules`.

### The model writes to it

`rlm.rules.{search, show, add, override, stats}` (host requests `rules.*`, thin kernel client):

- `rlm.rules.search("timers")` is the encyclopedia: why a pattern is banned, with examples.
- `rlm.rules.add(yaml)` validates the YAML, runs the `bad`/`good` self-test and the rule over the
  tree (a new rule that would flag hundreds of existing sites starts as `warn` with a baseline),
  then stores it as `draft`.
- A `refuse` is overridden only in code, with a reason: `# pa: allow-rule <id> -- <why>`. Every
  override is counted.

### Trust lifecycle (what keeps it from over-rotating)

`draft` (remind only) -> `enforced` (refuse) after N hits with no override, or when the user
promotes it; `enforced` -> `retired` when overrides pass a share of hits, or the user retires it.
The refinement/RAVO loop already measures proposals: a correction it captures (CorrectionTap)
proposes a rule first and a memory only when the correction is a judgment call. This mirrors the
talk's pyramid: code and checks at the base, prose only for judgment.

### Scopes and trust

User rules: `<agent dir>/rules/*.yaml`. Project rules: `.prime/rules/*.yaml`, workspace-trust
gated like `.mcp.json`; an untrusted project's rules can only refuse or remind, never relax a
user rule. The existing pa-bash and pa-guards checks register as built-in rules with stable ids,
so they share stats, overrides and the encyclopedia without being rewritten in v1.

## Engine

A removable feature crate `pa-rules` (`docs/fork-feature-crates.md`), wired in pa-cli. Code
matching uses tree-sitter in-process (Rust bindings plus the Rust, Python, TypeScript and Bash
grammars), so the existing `codegraph-rules/*.yaml` queries port unchanged. That is four or five
new dependencies: an architectural change that needs the usual approval, `cargo deny`, and the
7-day release-age check.

Flow-sensitive predicates (a lock held across an `.await`, a value that reaches the paint path)
come in v2 from codeflow: the rule names a `flow:` predicate and the engine asks the codeflow
skill's `cfg` for the def-use or callers it needs.

## codegraph

Replaced on 2026-11-20. codeflow now has a CLI and a dependency-free stdio MCP server
(`codeflow mcp`, registered for Claude Code at user scope as `codeflow`: `codeflow_cfg`,
`codeflow_callers`, `codeflow_callees`), with a standalone LSP client standing in for `rlm.lsp`
outside the kernel. The Claude Code `bash-guard` hook, CLAUDE.md, the crate READMEs and the global
rules name codeflow; the codegraph MCP registration was removed. `codegraph-rules/` is ported into
`.prime/rules/` by phase 1.

## Phases

1. `pa-rules` engine, YAML schema, self-test, `prime-agent rules check`, the five ported
   codegraph rules, `make check` wiring; codegraph references removed.
2. Kernel seams: bash, cell and after-write checks; `rlm.rules.*`; overrides; stats.
3. Lifecycle and learning: draft/enforced/retired, CorrectionTap proposing rules, RAVO measuring
   them.
4. Built-in guards registered as rules; codeflow flow predicates.
