# Design: diffs for files a `bash()` command changed

Port of Claude Code 2.1.330's "bash edit diff": after a shell command finishes, show the user a per-file
diff of the working-tree changes the command made, the way an edit tool's result shows its diff.
Companion to `docs/claude-code-2.1.329-330-flags.md` (gates `tengu_cozy_babbage`, `tengu_goofy_moonbeam`,
`tengu_quiet_badger`).

Status: **commits 1-4 and 6 implemented** (pa-bash `edit_diff/`, the pa-core attach seam, the pa-tui label, `/rewind` checkpoints of bash changes); see section 7 for where the implementation departs from this design. The rest of this paragraph is the original design note: Claude Code was read from its 2.1.330 bundle
(`scratchpad/cc/seg0.deob.js`, the deobfuscated 6 MB segment, and `cli.js`, of the session that wrote this
doc). Bundle names are mangled per build: match them by what they do. Bundle line numbers refer to
`seg0.deob.js`. Statements marked **(inferred)** come from reading around the code, not from code that says
so directly. prime-agent references are `file:line` at commit `e6a7432db`; callers and callees were taken
from the codeflow tools.

## 1. What Claude Code does

### 1.1 Mechanism in one paragraph

Before a Bash command runs, Claude Code snapshots the repository's working tree as a git tree object in a
**private git directory** that borrows the repository's objects through `objects/info/alternates`. After the
command, it snapshots again and runs `git diff-tree -r -p` between the two trees. The result is a list of
changed files with hunks, attached to the tool result as `bashEditDiff`. It is for the user's display and for
`PostToolUse` hooks; it is **not sent to the model**. On Linux an inotify watcher over the repository's
directories can narrow the check to the paths actually written during the command.

### 1.2 When it is on

`AGo` (line 259766) decides per command:

```js
if (v45.CLAUDE_CODE_BASH_EDIT_DIFF !== undefined) return v45.CLAUDE_CODE_BASH_EDIT_DIFF;
const v52 = sH("bashEditDiffEnabled")[0] ?? (El("userSettings")?.bashEditDiffEnabled === false ? false : undefined);
if (v52 === false || Et().bashEditDiffEnabled === false) return false;
if (v52 === true) return true;
if (v51 !== "auto" && v51 !== "bypassPermissions") return false;
if (wvr()) return true;
return HT("bash_edit_diff", v53, v54);
```

- Env `CLAUDE_CODE_BASH_EDIT_DIFF` wins, then the `bashEditDiffEnabled` setting (a `false` in user settings
  turns it off even when another layer says nothing).
- Without either, it only applies in the `auto` and `bypassPermissions` permission modes. **(inferred)** In
  the asking modes the user has just approved the command and the diff adds little; in the modes where
  commands run unasked, the diff is the user's only view of what changed.
- `HT("bash_edit_diff", canonical, model)` is a per-model capability table imported from another chunk
  (`chunk-z4m6ne6g.js`, not in the extracted text). **(inferred)** It enables the feature per model family.
  `wvr()` comes from the same chunk and short-circuits to on. **(inferred)** an internal-user or experiment
  check.

Then `AWi` (line 259787) gives a skip reason, or `undefined` to go ahead:

| Order | Reason | Condition |
|---|---|---|
| 1 | `ungated` | neither `CWi()` nor `mqt()` holds |
| 2 | `turned_on` | explicitly on by env or setting: go ahead whatever follows (the reason is counted, not a skip) |
| 3 | `claude_code_client` | the prompt came from Claude Code's own client (`ownClientSentPrompt`, set for `claude_code_*` sources, line ~259732) |
| 4 | `plugin_loaded`, `plugins_loading`, `post_tool_use_hook` | `_4s` (line 187614): a plugin or a `PostToolUse` hook reads the result, and might not expect the new field |
| 5 | `sandbox_on` | Claude Code's sandbox is enabled |
| 6 | `remote_control_on` | the `goofy_moonbeam` arm with remote control on |
| 7 | `subagent_at_work` | the `goofy_moonbeam` arm while a subagent is running |
| 8 | `watch_running` | a ship-and-watch is running (`docs/design-ship-and-watch.md`) |

The three gates (lines 259778-259785):

```js
function CWi() { const v51 = hn();
  return !(!(v51 || sg()) || sq() || uq().status !== "ok" || !Se() ||
           !(v51 ? v34("tengu_quiet_badger", false) : v34("tengu_cozy_babbage", true))); }
function mqt() { return i0s() && v34("tengu_goofy_moonbeam", false); }
```

- `tengu_cozy_babbage` (default **on**) gates the local CLI, `tengu_quiet_badger` (default off) the cloud
  session. `hn()` is the cloud-session check (elsewhere it explains DNS failures "in this cloud session").
- `tengu_goofy_moonbeam` (default off) gates a third environment, `i0s()`. **(inferred)** The desktop or
  VS Code host: the extra skip reasons (remote control, subagent at work) only apply in that arm.

Never diffed, whatever the gates say (call site, lines 263228-263240 and 263447):

- `run_in_background` commands and commands moved to the background while running (`backgroundTaskId`).
- Interrupted commands.
- A whole command that is one git working-tree operation, matched by regex `xWi` (line 259825):
  `checkout switch stash pull merge rebase reset restore clean cherry-pick revert`, optionally after `sudo`.
  The result is `{files: [], moreFiles: 0, skipped: true}`. The diff of a branch switch is noise.

### 1.3 The private snapshot directory

`MWi` (line 260286) creates it once per repository per session:

- Path: `<root>/<a>-<b>-<16 hex>`, made with mode `0700` (`mode: 448`). `<root>` comes from `qCi()`, in a
  chunk not extracted. On this machine Claude Code created `/tmp/claude-1000/bash-edit-diff/`, which is
  **empty** (`find` lists only the directory). **(inferred)** `qCi()` returns `<Claude Code temp
  dir>/bash-edit-diff`, and the per-repository subdirectories are removed at exit: `qWi` (line 260739) is
  registered as a cleanup (`xt(qWi)`) and removes every one within 300 ms; `Oqt` (line 260721) removes one
  after a failure. The empty root is what that leaves behind.
- Contents written exclusively (`flag: "wx"`): `HEAD` (`refs/heads/main`), `config` (`bare = false`,
  `logallrefupdates = false`, `untrackedCache = true`, behind `tengu_snug_catmull` also `fsync = none` and
  `index.skipHash = true`, `objectformat = sha256` when the repository uses it),
  `objects/info/alternates` (the repository's object directory), `info/exclude` (the repository's),
  `config.global` (only `core.excludesFile`, copied from the user's), and
  `info/attributes` = `* -filter -working-tree-encoding -text -eol -ident !diff`.
- The attributes line turns off clean/smudge filters, encodings and end-of-line conversion. **(inferred)**
  Its purpose is that hashing a file never runs a repository-configured filter program (git-lfs or anything
  a `.gitattributes` names) and that the snapshot is the bytes on disk.
- The repository's own `.git/config` is never read, because every git call runs with `GIT_DIR` set to the
  private directory and its own `config.global`. Repository hooks and `core.fsmonitor` do not run.
- The repository's index is copied in when it is at most 256 MB (`uGo`) and every entry is a stage-0 entry
  with a safe path (`FWi`); otherwise the private index starts empty.
- Before every git step the directory is re-verified (`Ybe`, line ~260520): each written file still has
  its exact content, the directory holds only the expected names, and the alternates chain has no symbolic
  links, is at most 5 levels deep (`RWi`) and does not loop. A changed directory gives up the snapshot.
- Paths are filtered by `l$`: relative, no control characters, no `.`/`..`/empty segments, no `.git`
  segment (including Windows short names `git~N`).

### 1.4 Taking a snapshot

`UWi` (line 260535) turns the working tree into a tree id, incrementally:

1. `git status --porcelain=v2 -z --untracked-files=normal --ignored=no --no-renames --ignore-submodules=all`
   against the private index, with `GIT_OPTIONAL_LOCKS=1`. This lists only what changed since the
   **previous** snapshot. With nothing changed and a cached tree, the cached tree is returned at once.
2. Untracked directories are expanded with `ls-files --others --exclude-standard`.
3. Each candidate file is opened `O_RDONLY | O_NOFOLLOW | O_NONBLOCK` and stat'ed (`zWi`). Symbolic links,
   non-files and missing files are skipped. Files over 20 MB (`vWi`) or unreadable are **oversized**: not
   hashed, only counted and listed by path.
4. `git update-index --force-remove` for deletions and `--add --remove` for the rest, paths on stdin,
   batched at 28,000 bytes (`EWi`).
5. `git write-tree`, then `git commit-tree -m snapshot` with a fixed identity
   (`bash-edit-diff <bash-edit-diff@localhost>`, date 1000000000) written to `refs/heads/main`
   (`BGo`, line 260820). **(inferred)** The commit keeps the new blobs reachable so a `gc` in the private
   directory, if one ever ran, would not drop them.

Timeouts: 750 ms per git step (2 s on Windows, `z5`), 10 s for a snapshot's status and write-tree (`Cre`),
2 s for the brief ignored-directory listing (`bWi`), 5 MB output cap per git call (`TWi`). Two failures for
one repository give up for the rest of the session (`CGo = 2`, `dqt`, event `snapshot_given_up`). Waits over
10 s, 60 s and 300 s are counted (`OGo`). Concurrent snapshots of the same repository are serialized by a
per-key promise chain (`Ire`), and behind `tengu_lovely_locket` concurrent commands share one tree read
(`vqt`).

### 1.5 The diff

`IGo` (line 259894) snapshots again and `hGo` (line 260034) diffs:

- `git diff-tree -r --raw -p --no-color --no-renames <before> <after>` (`W9e`, line 259982), with
  `GIT_INDEX_FILE` pointed at a nonexistent file so the private index is not touched.
- If that times out or passes the output cap, it falls back to `--raw` (paths only) and reports the paths
  without hunks.
- Paths whose only change is end-of-line style are dropped (`--numstat --ignore-cr-at-eol` recheck, `gGo`).
- Caps: hunks for at most **5 files** (`G9e`); a file's hunks only when at most **400 lines and 64,000
  characters** (`cqt`, `_Wi`, `SWi`); `changedFiles` lists at most **200** absolute paths (`Bbe`). Created
  and deleted empty files appear without hunks (`SGo` recognizes the empty blob's SHA-1 and SHA-256 ids).

The result shape (tool output schema, lines 262600-262612):

```js
bashEditDiff: { files: [{ filePath, hunks, created?, deleted? }], moreFiles, changedFiles?,
                unavailable?, skipped?, shared? }
// "@internal Per-file diff of the working-tree changes this command made, for rendering and for
//  PostToolUse Bash hooks ...; not surfaced to the model."
```

- `shared: true` when another command ran in the same repository at the same time (`LGo`/`Eqt`): the
  changes cannot be attributed to one command.
- `unavailable: true` when the snapshot failed, a file was oversized, or the diff fell back to paths.
- `dUi` (line 255159) decides whether a transcript row has a diff worth rendering (not skipped, and not an
  empty unavailable one). The renderer itself is in another chunk and was not read.

### 1.6 The Linux write observer

On Linux (`ZGo`, line 261003) a second path, "bashEditRecorder", narrows the work:

- `$qt` (line 261007) starts a `fs.watch` (inotify) watcher on every non-ignored directory of the
  repository, skipping `.git` and the ignored directories `git status --ignored=matching` lists. The
  number of directories is capped at `min(/proc/sys/fs/inotify/max_user_watches, 30000)` (`S1i`, `QGo`);
  a larger tree fails the observer (`watch_failed`).
- A command's written paths are collected per tool call (`nqo`, `Bqt`), capped at 5,000 (`YGo`, `jqt`).
- `N1i` (line 261639) reads each written path (at most 2 MB per file, 64 MB per call: `tTe`, `Yqt`) and
  diffs it in memory against the base snapshot's blob, with a 500 ms diff budget (`L1i`). Overflowing the
  path cap, or a base taken after the command started, falls back to `unavailable`.

### 1.7 What else consumes it

- **File history.** After the command, `applyFileHistoryOp({kind: "touch", untracked?, diffSkipped?})`
  (line ~263590). When the diff listed every changed file (`RGo`), the touch is tracked; otherwise it is
  marked `untracked`. **(inferred)** `/rewind` then knows whether a checkpoint's code state is complete.
- **Model.** Not shown. A separate field, `staleReadFileStateHint` ("This command modified N files you've
  previously read: ... Call Read before editing.", line ~263573), tells the model when a command changed a
  file it had read.
- **Telemetry.** Counters `bash_edit_diff`, `bash_edit_diff_shared`, `bash_edit_diff_skip` (with the reason),
  `bash_edit_diff_wait`, and outcomes `unavailable`, `interrupted`, `snapshot_given_up`, `watch_failed`.

## 2. What prime-agent has today

### 2.1 How a `bash()` command runs

- The model's `bash()` is a thin Python client (`prime-agent-runtime/src/rlm/bash.py`) that sends `bash.*`
  host requests (kernel protocol 5, `CLAUDE.md`).
- The kernel manager resolves them in `dispatch_host_request`
  (`crates/pa-core/src/kernel/manager/host_requests.rs:193`): a `pa_bash::REQUEST_TYPES` request runs
  `pa_bash::handle_cancellable` on a blocking thread (`host_requests.rs:209-238`). codeflow callers of
  `handle_cancellable` (`crates/pa-bash/src/service.rs:99`): `dispatch_host_request` (host_requests.rs:223),
  `handle` (service.rs:92) and the kernel-process sidecar `serve_stdio` (`crates/pa-bash/src/sidecar.rs:63`).
- Every host request first passes the session gate (`host_request_future`, host_requests.rs:118): review
  before, `gate.after(&request_type, &data, observed)` after (host_requests.rs:187). This is the seam
  pa-hooks uses for `PostToolUse` on `bash.run` (`crates/pa-hooks/src/kernel_bash.rs:128`).
- `bash.run` is `run` (`crates/pa-bash/src/service.rs:375`): parse, guards (`check`, line 398),
  **spawn** (`table.start(&spawn)`, line 412), then follow the job for the request's `waitMs` window
  (`follow_window`, `crates/pa-bash/src/run.rs:87`). A short command answers its whole life, through the
  reaped event, in one reply (`done: true`, service.rs:433). A longer one continues through `bash.follow`
  (service.rs:118-127) until a reply says `done`. A command can also move to the background
  (`bash(timeout=)`, `BashResult.backgrounded`) and end after its cell.
- The host-request path knows the running cell: `host_request_future` reads
  `guarded.active_execution` (host_requests.rs:129-131) to answer `rlm.end_turn`.

### 2.2 What the host knows about written files

- **Python writes only.** `rlm.file_access` (`prime-agent-runtime/src/rlm/file_access.py:1-20`) is an
  audit hook on Python `open`. It never sees a write made by a `bash()` subprocess. The cell's `done` frame
  carries it as `fileAccess` (`repl.py:1299`), parsed into `KernelFileAccess`
  (`crates/pa-core/src/kernel/shared.rs:242`).
- The tool turns the writes into the `fileWrites` host fact (`cell_host_facts`,
  `crates/pa-core/src/tools/ipython.rs:739-760`). Its readers: pa-lsp's diagnostics after a write
  (`written_paths`, `crates/pa-lsp/src/lib.rs:238`), pa-rules (`crates/pa-rules/src/feature.rs:641`) and
  pa-guards (`crates/pa-guards/src/feature.rs:161`).
- The changed-file reminders (`crates/pa-core/src/session_engine/file_tracker.rs:1-12`) re-check every file
  the model read at each turn boundary. A file a `bash()` command changed after the model read it is
  reported to the model as changed, with its changed lines when small. This is prime-agent's counterpart of
  Claude Code's `staleReadFileStateHint`, and it already covers bash writes.

### 2.3 Diffs in the result today

- The `edit` skill sends a display payload (`DIFF_DISPLAY_MIME`) per edit; the manager collects it into the
  running cell's buffers (`crates/pa-core/src/kernel/manager/events.rs:228-231`) as
  `KernelDiffDisplay { path, old_str, new_str, start_line }` (`kernel/shared.rs:113-119`).
- The tool renders each into the result details as `{"path", "diff"}` with
  `generate_diff_string(old, new, 4, start_line)` (`tools/ipython.rs:694-709`; the differ is
  `crates/pa-core/src/tools/ipython/diff/mod.rs:8`, its only caller is `ipython.rs:706`).
- pa-tui reads `details.diffs` (`crates/pa-tui/src/tool_card/ipython_details.rs:195`) and draws a
  `╰─ <path> +N -M` summary per file, with numbered, syntax-colored rows when expanded
  (`render_diffs`, `crates/pa-tui/src/tool_card/ipython/diffs.rs:38`, called at
  `crates/pa-tui/src/tool_card/ipython.rs:256-263`).
- Compaction's edited-files list reads the same `details.diffs` paths
  (`crates/pa-core/src/session_engine/compaction_utils.rs:47-55`).
- The details are display data: the model gets the tool result's content, not its details.

### 2.4 Checkpoints

`pa-core::file_history` (`crates/pa-core/src/file_history/mod.rs:1-33`) backs up a file's prior bytes
before each `edit` skill write (`file_history.before_write` / `after_write`,
`file_history/host.rs:14-40`). Its module doc says it plainly: "a file changed by `bash()`, by plain Python
I/O, or by hand is not" tracked (mod.rs:24-27). `/rewind` cannot restore a bash change and does not say so.

### 2.5 Gaps

1. No record of which files a `bash()` command changed.
2. No diff for them in the TUI.
3. pa-lsp, pa-rules and pa-guards never look at files a command wrote (a `cargo fmt`, a code generator, a
   `sed` the guard let through).
4. `/rewind` silently misses bash changes.

## 3. Proposed design

### 3.1 Ownership

| Concern | Owner | Why |
|---|---|---|
| Private snapshot directory, git calls, change list, before/after bytes | `pa-bash`, new module `edit_diff/` (`mod.rs`, `snapshot.rs`, `private_dir.rs`, `diff.rs`) | pa-bash owns the job's start and reap (service.rs:412, run.rs:87); a leaf crate, no new dependency (git is run as a process, like `pa_core::worktree`) |
| Attaching a finished job's diff to the running cell | `pa-core::kernel::manager` (`host_requests.rs`, beside the `rlm.end_turn` answer) | the manager already knows the active execution and sees every `bash.*` reply |
| Rendering the diff text, caps, `fileWrites`-style host fact | `pa-core::tools::ipython` (reuses `generate_diff_string`) | the one place details are built |
| Setting, env, telemetry event | `pa-core::settings`, `pa-telemetry` catalog | as every feature |
| Display | `pa-tui` `tool_card/ipython/diffs.rs`: a small label change only | the entries already render |
| Checkpoints of bash changes | `pa-core::file_history` (later commit) | owns the history |

No new crate and no new dependency. One new `pub` surface: `pa_bash::JobTable::take_edit_diff(&str) ->
Option<EditDiff>` and the `EditDiff` type, an architectural change to state in the PR (pa-core already
depends on pa-bash).

### 3.2 Flow

1. **Decide** in `service::run` before the spawn (service.rs:412). Skip when: the feature is off; the
   request is a background start; the command is one git working-tree operation (Claude Code's list, matched
   on the parsed argv from `pa_bash::syntax`, not a regex); the cwd is not inside a git work tree; the
   repository was given up for this session. The request carries a new optional field `editDiff: true`,
   set by the host (3.4), so pa-bash makes no settings decision of its own.
2. **Snapshot before** with the incremental private index (1.4). Run in the blocking thread that already
   runs `bash.run`, so the command starts after it, as in Claude Code.
3. **Run** the command unchanged.
4. **Snapshot after** when the job's reaped event is collected, in whichever request sees it (`bash.run`
   or `bash.follow`). Interrupted (cancelled) and killed jobs get no diff, as in Claude Code.
5. **Diff** with `git diff-tree -r --raw --no-renames` for the change list, then `git cat-file --batch`
   for each shown file's before blob, and the file on disk for after. The bytes, not git's patch text,
   go to pa-core, so the TUI keeps its own numbered rows.
6. **Store** the result on the `Job` (`EditDiff { repo_root, files: Vec<FileChange { path, status, before,
   after }>, more_files, changed_files, unavailable, shared }`). The reply gets only a summary,
   `editDiff: { changedFiles, moreFiles, unavailable?, shared?, skipped? }`, so pa-hooks' `PostToolUse`
   sees `changedFiles` through the existing `gate.after` observation, as Claude Code's hooks do.
7. **Attach** in `host_request_future`: after a `bash.run`/`bash.follow` reply with `done: true` and an
   `editDiff`, the manager calls `bash_jobs.take_edit_diff(job_id)` and pushes each file into the active
   execution's buffers as a `KernelDiffDisplay` with a new `source: DiffSource::Bash` field. A reply that
   arrives with no active execution (a job reaped after its cell settled) drops the diff: Claude Code shows
   none for backgrounded commands either.
8. **Render** in `execute_ipython`: bash entries become `{"path", "diff", "source": "bash"}` in
   `details.diffs`, and their paths join a new host fact `bashFileWrites`. Claude Code's caps apply: hunks
   for at most 5 files, a file's diff only up to 400 lines and 64,000 characters, at most 200 changed paths
   listed; the rest are counted in a `{"source": "bash", "moreFiles": N}` entry.

Why bytes rather than git's patch: `generate_diff_string` already produces the numbered rows pa-tui draws
and tests pin (`crates/pa-core/src/tools/golden_replay.rs:267`), and end-of-line or filter handling stays
off because the private attributes disable them.

### 3.3 The private directory

- Location: `<session artifacts>/bash-edit-diff/<repo key>/`, created through
  `crate::platform::private_fs`-style pinned handles (0700 directory, 0600 files). pa-bash cannot reach
  pa-core's `private_fs`; the host passes the directory in the request (like `spillDir`,
  service.rs:365-370) and pa-bash re-verifies it before each step as Claude Code's `Ybe` does. Not the
  session scratchpad: the model writes there.
- Contents as in 1.3, including the `info/attributes` line and a private `config.global`, so no repository
  filter, hook, fsmonitor or config ever runs. Every git call sets `GIT_DIR`, `GIT_WORK_TREE`,
  `GIT_CONFIG_GLOBAL`, `GIT_CONFIG_NOSYSTEM=1`, `GIT_OPTIONAL_LOCKS=1`, `GIT_TERMINAL_PROMPT=0` and
  `--literal-pathspecs`.
- Removed when the worker ends the session (the `on_session_end` seam), and swept at worker start for
  directories whose session is gone. Bounded: snapshot objects are only the blobs of changed files.

### 3.4 Switch and defaults

- Setting `bashEditDiffEnabled` (Claude Code's key, also read through the opt-in `claude_code` settings
  reader), env `PRIME_AGENT_BASH_EDIT_DIFF`, with `CLAUDE_CODE_BASH_EDIT_DIFF` honored after it like the
  prompt-cache variables.
- Default: **on**. Claude Code limits the default to `auto` and `bypassPermissions`; prime-agent runs
  `bash()` unasked unless pa-permissions has rules, which is the bypass case. With pa-permissions in
  `default` or `acceptEdits` mode, follow Claude Code and default off. **(inferred)** This reading of
  Claude Code's reason is not stated in its code.
- Off under the OS sandbox (`pa-os-sandbox` confinement on) until the snapshot is shown to run inside the
  same confinement; Claude Code skips with `sandbox_on`.

### 3.5 Model, LSP, rules, checkpoints

- **Model:** nothing new. The file tracker's changed-file reminder (2.2) already tells the model about a
  read file a command changed. Claude Code does not show the model the diff either.
- **LSP:** pa-lsp's `written_paths` (`pa-lsp/src/lib.rs:238`) also reads `bashFileWrites`, so a command
  that rewrites source gets new diagnostics. A separate fact keeps pa-guards (slop guard) and pa-rules from
  running on generated output until someone decides they should (open question 3).
- **Checkpoints** (separate commit): the before blobs are exactly what `file_history` needs. The manager
  records each shown or listed bash-changed file as a write (`before_write` with the snapshot's bytes,
  `after_write` with the disk's), so `/rewind` restores bash changes; files with no before bytes
  (oversized, unavailable) are recorded as not restorable, so `/rewind` can say so. This goes past Claude
  Code, which only marks the touch tracked or untracked.

### 3.6 Wire and protocol impact

| Surface | Change | Class |
|---|---|---|
| Kernel `bash.run` request | optional `editDiff`, `editDiffDir` from the host | backward-compatible: pa-bash treats absence as off; the kernel does not send them (the host adds them in `host_request_future` before dispatch) |
| `bash.run` / `bash.follow` reply | optional `editDiff` summary | backward-compatible: `bash.py` reads named keys only **(inferred, not yet read; commit 1 confirms it)**; no `REPL_PROTOCOL_VERSION` bump |
| Kernel sidecar (`serve_stdio`) | never sets `editDiffDir`, so never diffs | no change |
| Tool result `details.diffs` entries | additive `source` and `moreFiles` keys | backward-compatible: an older TUI renders bash entries as edit diffs and skips entries without `diff` (diffs.rs:45-50) |
| Host facts | new `bashFileWrites` | in-process only, never persisted |
| Daemon wire | none | details already travel in tool-result rows |
| Session files | `details.diffs` entries with `source: "bash"` | backward-compatible, additive |

### 3.7 Telemetry

One adoption event, `bash_edit_diff` (schema 8 to 9), fired per diffed command from the manager seam:
`outcome` (`shown`, `empty`, `unavailable`, `shared`, `skipped`), `skip_reason` (`off`, `git_operation`,
`not_a_repo`, `given_up`, `sandbox`, `background`, `interrupted`), `files_changed` (clamped count),
`snapshot_ms` (clamped). Primitives only; no paths.

### 3.8 Cost

- A clean repository: one `git status` against the private index before and one after (Claude Code's cached
  tree makes "nothing changed" a status call only). On this checkout's size **(inferred, not measured)**
  tens of milliseconds each with the untracked cache on.
- First command per repository: copying the index and one `write-tree`; seconds on a very large
  repository, bounded by the 10 s cap, after which the repository is given up for the session (two
  failures, as Claude Code).
- Commands in `target/`-heavy trees: build output is ignored by `.gitignore` and so never hashed; a
  repository without ignores is the expensive case, bounded by the 20 MB per-file skip and the timeouts.
- The Linux inotify narrowing (1.6) is **not** in the first version: it costs a watch per directory for the
  session's life and needs `max_user_watches` headroom. Add it only if measured snapshot cost demands it.

## 4. Commits

1. **pa-bash: snapshot a working tree in a private git directory.** `edit_diff/private_dir.rs` and
   `snapshot.rs`: create and verify the directory, incremental status/update-index/write-tree, timeouts,
   give-up after two failures. Unit tests over temp repositories. Also confirm and document that `bash.py`
   ignores unknown reply keys.
2. **pa-bash: diff a command's changes.** `diff.rs` and the `run`/`follow` wiring: snapshot before the
   spawn, diff at reap, the git-operation skip, `Job` storage, `JobTable::take_edit_diff`, the reply
   summary.
3. **pa-core: attach bash diffs to the cell.** Settings and env switch, the request fields added in
   `host_request_future`, `DiffSource`, the caps, `details.diffs` entries, the `bashFileWrites` fact, the
   private directory's lifecycle, the telemetry event (pa-telemetry catalog and schema bump in the same
   commit).
4. **pa-tui: label bash diffs.** The summary line names the source (`╰─ <path> +N -M (bash)`) and a
   `… and N more files changed` row.
5. **pa-lsp: diagnostics for files a command wrote.** Read `bashFileWrites`.
6. **pa-core: checkpoint bash changes.** `file_history` records them; `/rewind` lists unrestorable ones.
   Update `file_history/mod.rs`'s module doc (it says bash writes are untracked).

Commits 1-4 are the feature; 5 and 6 are independent follow-ups.

## 5. Tests

Each fails without its commit.

- pa-bash (temp repositories, `GIT_CONFIG_GLOBAL=/dev/null`, `core.excludesFile=/dev/null`, `TZ=UTC`, per
  `.claude/rules/testing.md`):
  - `a_command_that_edits_a_tracked_file_reports_its_before_and_after` (whole `EditDiff` equality).
  - `a_created_and_a_deleted_file_are_reported_with_their_status`.
  - `an_ignored_file_written_by_a_command_is_not_reported`.
  - `a_repository_filter_never_runs_during_a_snapshot`: a `.gitattributes` `filter=evil` whose clean
    command writes a marker file; the marker must not exist after a diffed command.
  - `a_git_checkout_command_is_skipped`.
  - `a_tampered_private_directory_gives_up_the_snapshot`: rewrite its `objects/info/alternates` between
    commands; the next diff is `unavailable` and nothing reads the planted path.
  - `a_command_answered_through_follow_still_gets_its_diff` (a command longer than the `waitMs` window).
- pa-core:
  - `bash_diffs_reach_the_cell_details_as_numbered_rows` beside `ipython_details_carry_the_cell_edit_diffs`
    (`tools/golden_replay.rs:267`), whole `details.diffs` equality.
  - `bash_diffs_past_the_caps_collapse_to_a_more_files_entry`.
  - `a_job_reaped_after_its_cell_settled_adds_no_diff`.
  - `the_bash_edit_diff_setting_off_sends_no_edit_diff_request_field`.
  - Kernel-backed, in `pa-core/tests/`: a real `bash("printf x > f")` cell in a temp repository gives a
    `details.diffs` entry with `source: "bash"`.
- pa-tui: `bash_diffs_show_their_source_on_the_summary_line` beside
  `edit_diffs_collapse_to_a_file_summary_line_in_overview` (`tool_card/ipython/tests.rs:626`).
- pa-lsp: `a_bash_write_triggers_new_diagnostics` beside the existing `fileWrites` test
  (`pa-lsp/src/lib.rs:448`).
- file_history: `rewind_restores_a_file_a_bash_command_changed`.

## 6. Open questions

1. **Default.** On for everyone, or only when pa-permissions is absent or in a bypass-like mode? Claude Code
   is mode-gated and per-model gated; prime-agent has no per-model reason.
2. **Concurrent writers.** The kernel's own Python writes while a `bash()` command runs land in the same
   diff. Claude Code has the same blur and marks overlapping commands `shared`. Mark a cell's diff `shared`
   whenever two bash jobs of one cwd overlap, or also when the cell writes through Python meanwhile?
3. **Guards and rules on bash writes.** Should pa-guards and pa-rules review files a command wrote, or only
   pa-lsp? A formatter's output would trigger the slop guard on code the model did not write.
4. **Backgrounded commands.** Claude Code shows nothing. prime-agent's `[bash-done]` notice could carry the
   change list (paths only). Worth it, or noise?
5. **Sandboxed sessions.** Can the snapshot's git calls run inside `pa-os-sandbox`'s confinement (read the
   repository, write only the private directory), so the feature works there too?
6. **Non-git directories.** Claude Code does nothing outside a git work tree. A plain directory could use
   an mtime scan, but the cost is unbounded; leave it out?
7. **Not read in Claude Code:** `qCi` (the snapshot root), `HT`'s model table, `wvr`, `i0s`, `sg`, the
   renderer of `bashEditDiff`, and the per-file line cap `Qfr`. They sit in chunks outside the extracted
   segment (`chunk-s2rdmf4e.js`, `chunk-z4m6ne6g.js`).

## 7. As implemented

- **Snapshot listing.** `git diff-files` plus `git ls-files --others --exclude-standard` against the private
  index instead of `git status --porcelain=v2`: neither needs a `HEAD` in the private directory, so no
  `commit-tree` is written per snapshot.
- **After bytes.** Both sides of a shown file come from `git cat-file --batch` (the after blob was just
  hashed into the private objects), so a write after the reap cannot change the displayed diff. Blobs over
  1 MB, binary or non-UTF-8 files are listed without rows.
- **Default (open question 1).** With no explicit setting or environment value the diff is on, except
  when the permissions feature asks before some commands run (an `ask` rule or the `ask` fallback,
  recorded as the `permission_prompts` session fact) and the mode is `default` or `acceptEdits`.
- **Paths in `details.diffs`.** Relative to the repository root; `bashFileWrites` carries absolute paths.
- **Lifecycle.** The private directories live in `<session scratch root>/bash-edit-diff/` and are removed
  at kernel teardown (`JobTable::clear_edit_diffs`) and with the session's artifacts. There is no worker-
  start sweep.
- **Telemetry.** `skip_reason: "off"` is in the vocabulary but never sent: a command with the switch off
  is not a diffed command.
- **Checkpoints (commit 6).** The before bytes come from a separate list, `EditDiff::priors`, not from the
  shown files: every changed path (end-of-line-only and binary changes included, past the five shown files)
  with its prior content read from the private objects (`PriorContent::{Absent, Bytes, Unavailable}`). The
  host asks for it with a third request field, `editDiffPriors: true`, only when the session keeps file
  checkpoints, so a session without them reads no extra blobs. Caps: about 5 MB per file (one `cat-file`
  answer under the 5 MB git output cap) and 32 MB per command; a file past them, a symbolic link or submodule
  before the command, or an unreadable object is `Unavailable` with a reason. An oversized file the command
  touched takes its prior from the snapshot before's tree (`ls-tree`): its bytes when it was small then,
  absent when it did not exist, unavailable when it was already oversized. A prior read failure never fails
  the diff. The manager records the list at the reap (`FileHistory::record_writes`, one pre-write record
  with the prior and one post-write record of the disk per path) whether or not a cell takes the display,
  so a backgrounded command's changes are checkpointed too. A prior the snapshot did not keep is a new log
  state, `{"kind": "unknown", "reason": ...}` (an older reader skips the line); the daemon's existing
  `unrestorable` entries carry it to the picker, which now shows each reason. No daemon wire change.
