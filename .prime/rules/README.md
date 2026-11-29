# Project rules

The rules `prime-agent rules check` runs over this tree (`make rules`, part of `make check`), and
that sessions in this workspace apply as the agent works (crates/pa-rules, `docs/rules-design.md`).
One YAML document per rule; the schema is in `crates/pa-rules/README.md`. Each rule carries `bad`
examples it must match and `good` examples it must not: a rule that fails that self-test does not
load, and `rules check` fails.

They were ported from the codegraph rules (`codegraph analyze rules`, removed with the codegraph
dependency on 2026-11-20); every tree-sitter query and `where` predicate is unchanged.

## Running them

```sh
prime-agent rules self-test          # each rule's bad/good examples
prime-agent rules check              # the tree; exit 1 on a new refusing finding or a broken rule
prime-agent rules check --changed    # only files changed against HEAD, and untracked ones
prime-agent rules check --json crates/pa-core
prime-agent rules list
prime-agent rules baseline [<id>...] # rewrite baselines/ from the current tree
```

A finding is a lead: each rule's `review:` list says what to read to confirm or dismiss it.
Findings already in the tree are listed in `baselines/<id>.txt` (path plus a hash of the matched
text, so a site that moves stays covered); `rules check` fails only on new ones. To keep a new
site on purpose, say why at the site: `// pa: allow-rule <id> -- <reason>` on the line or the line
above. An override without a reason is itself a refusing finding.

`warn` rules print their findings but never fail the gate; `refuse` rules fail it, and in a
session refuse the write that adds a site (the model must fix it or override it with a reason).

## The rules

Baselined counts are distinct sites on the tree the baselines were written against.

| Rule | File | Action | Catches | Baselined |
| --- | --- | --- | --- | --- |
| `pa-lock-unwrap-outside-tests` | `locks.yaml` | refuse | `.lock()/.read()/.write()` + `unwrap`/`expect` outside tests | 118 |
| `pa-std-guard-across-await` | `locks.yaml` | refuse | a sync guard bound by `let` in async code, with a later statement that awaits | 5 |
| `pa-spawn-without-text-busy-retry` | `process.yaml` | warn | `Command::new(<computed path>)` in a function that never calls `*_retrying_text_busy` | 49 |
| `pa-unvalidated-name-path-join` | `paths.yaml` | warn | `dir.join(name)` / `dir.join(format!("{id}.jsonl"))` with no validator in the function | 91 |
| `pa-float-parse-js-parity` | `floats.yaml` | warn | `parse::<f64>()`, `f64::from_str`, `from_str::<f64>` outside tests | 18 |

### `pa-lock-unwrap-outside-tests`

A panic while any holder has the guard poisons a std lock, and every later
`.lock().unwrap()` then panics too. In the daemon, supervisor and session worker
(long-lived processes; tokio catches the first panic per task) that cascades.
The convention is `pa_types::sync::{MutexExt::lock_or_recover,
RwLockExt::read_or_recover, RwLockExt::write_or_recover}`, which recover the
guard through `PoisonError::into_inner`; the leaf crates with no pa-types
dependency (pa-agent, pa-telemetry) spell it
`.unwrap_or_else(PoisonError::into_inner)`. `fix-lockpoison` migrated all 748
product sites (pa-daemon 508, pa-core 95, pa-agent 62, pa-tui 31, pa-ai 26,
pa-cli 12, pa-models 9, pa-telemetry 3, pa-mermaid 2); no site was kept as an
unrecoverable invariant. A new hit is a regression: convert it, or, if a
panicking holder can leave the value half-updated and unsafe to read, keep the
`expect` with an override saying so: `// pa: allow-rule pa-lock-unwrap-outside-tests -- <why>`.

The baseline holds the sites the tree had when the rules moved here (2026-11-20): product
code written since `fix-lockpoison`, helpers in test modules gated at their `mod` declaration
(`cloud_guest/tests_support.rs`, which `is-test` cannot see), and
`docs/evidence/stall-2026-09-07/historical-eventbus-deadlock.rs` (a historical excerpt, not
compiled).

### `pa-std-guard-across-await`

`clippy::await_holding_lock` catches std guards at compile time. This rule also
reaches the `lock(&m)` wrappers and needs no build. It skips tokio guards
(`.lock().await`), guards consumed in the `let` (`lock(..).clone()`,
`{ *m.lock().unwrap() }`), statements after a `drop(..)`, and awaits inside a
spawned `async` block. Product code has no hits. The 22 test sites are the
crate-wide test serialization locks (`FAUX_TEST_LOCK`, the kernel test locks),
which are held across the test body on purpose.

### `pa-spawn-without-text-busy-retry`

Executing a file that is open for writing fails with ETXTBSY. In a
multi-threaded process a fork can hold an inherited write handle until its exec,
and a concurrent bootstrap may be rewriting a venv interpreter. Fresh binaries
should be spawned through
`pa_core::platform::process::{spawn_retrying_text_busy, status_retrying_text_busy}`.
Literal programs (`"git"`) are skipped. The hits that matter are the ones whose
path can name a just-written file: kernel and venv interpreters, staged update
binaries, and test shims. Already fixed: the kernel start (`kernel/manager/startup.rs`).
Still open: the toolforge gate and ravo runner spawn the kernel venv python. The
rest spawn the running binary (`current_exe`, already executing), a binary
probed once before (safe after one successful exec), user tools (shell, editor,
browser, clipboard), or PATH tools.

### `pa-unvalidated-name-path-join`

Names reach paths from the kernel (`HostRequestPayload` data the agent's Python
writes), daemon socket frames, model tool-call arguments and files on disk.
Found with this rule and fixed: `prepare_update_restart`'s `updateId` named a
directory that an abort or expiry deleted with `remove_dir_all`. Validated or
derived elsewhere (false positives): toolforge names (`validate_name`), dream ids
(numeric seeds, enum tasks, allowed arms), worker/session ids the daemon mints,
and names read back from directory listings.

### `pa-float-parse-js-parity`

Rust's float parser is not JavaScript's `Number()`. It rejects `" 1"`, `""` and
`0x1f`, and it accepts `inf`, `infinity` and `nan` in any case. serde_json
without `float_roundtrip` parses best-effort, 1 ULP off for many TS-written
numbers. The workspace now enables `float_roundtrip`. Small deltas remain open at
the sites that document `Number(...)` parity: `supervisor_lost::lost_exit_ms_from`
(`""` reads as 0 in JS), `tailscale::args::js_number` and
`pa-trace::health::js_number_arg` (`"inf"` is NaN in JS).
