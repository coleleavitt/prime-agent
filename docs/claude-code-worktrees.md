# How Claude Code manages git worktrees (end to end)

Reference for prime-agent's worktree work. Extracted from Claude Code **2.1.330** (the newest published
version, `npm view @anthropic-ai/claude-code version`), from its readable bundle (the minified JavaScript
inside the binary, beautified with `jsbeautify -d`). Names in `backticks` are the bundle's own function
names, which are mangled per build: match them by their description, not as stable identifiers. Line
numbers refer to that one beautified bundle and are approximate.

Status: **read.** Creation, the owner lock, the removal checks, the stale sweep, the
`EnterWorktree`/`ExitWorktree` tools and the keep-or-remove prompt on exit are read (section 8
below, located by byte offset in the binary `~/.local/share/claude/versions/2.1.330`, `@N`).

## 1. Where things live

| Thing | Location |
|---|---|
| Agent worktrees | `<repo>/.claude/worktrees/<name>` (built with `path.join(root, ".claude", …)`, around line 41066) |
| Temp files | the OS temp directory, or `CLAUDE_CODE_TMPDIR` / `TMPDIR` when set (the bundle warns to point them at another volume if the default is elsewhere) |
| Worktree lock (owner marker) | git's own worktree lock, in the repository's `worktrees/<name>/locked` |
| Hooks path of a worktree | `core.hooksPath` is pointed back at the main repository's hooks when the main repository sets one (`dgt`, about line 84992) |

Worktrees are never created under `/tmp`. A worktree is a normal git worktree of the repository, so its
build output is wherever that project's build tool puts it (for a Rust project, `target/` inside the
worktree unless `CARGO_TARGET_DIR` says otherwise).

## 2. Creation

Entry point for an **agent** worktree (`Agent` with `isolation: "worktree"`): `YTe` (line about
85935; @382863385), which logs "Created agent worktree at" and locks with kind `agent`. A
**session** worktree (`EnterWorktree`) does not go through `YTe`: it goes through a session wrapper
(`nzr`, @330848322) to a sibling maker (`blr`, @382847107) that shares the same steps (hook,
`lgt`, `dgt`, `OHt` with kind `session`, `OAe`); see section 8.

1. **Hook first.** If a `WorktreeCreate` hook is configured, it makes the directory and prints its path
   as the last line of stdout. The result is validated (absolute, existing directory, not a network path).
   The hook replaces git entirely (`TQo`, line about 85905). Without a hook and outside a git repository,
   creation fails with "not in a git repository and no WorktreeCreate hooks are configured".
2. **Name.** A new random name unless one is given. A name that is already taken for a *new* worktree is
   refused ("a worktree named ... appeared while Claude Code ..."), so two sessions cannot both claim it.
3. **Resume or create** (`lgt`, line about 84352). If the path already exists as a registered worktree of
   the same repository (same device and inode as the recorded common directory), it is **resumed**, not
   recreated. A path that exists but is not registered, or whose git link points elsewhere, is refused.
4. **Base.** The branch starts from the base chosen by settings (`worktree.baseRef`): `origin/HEAD` by
   default, or the current `HEAD` when set to `head`, or the requesting directory's `HEAD` for a
   `fromHead` request. The base commit is recorded (`rgt`), so later checks can count commits made on top
   of it.
5. **Setup** (`dgt`): copies the paths listed in `.worktreeinclude`, and repoints `core.hooksPath`.
6. **Lock.** `git worktree lock --reason "claude <kind> <pid> (pid N start S)"` (`OHt`, line about 85150).
   The reason names the owning process: its PID and its start time, which tells a reused PID apart from
   the original. Behind a feature flag the lock is written differently (`tengu_mighty_sprout`), after
   checking the worktree is vetted (same common directory, not the main working tree).
7. **Root check** (`OAe`). The worktree's own root is validated before the agent uses it; a root that
   fails is refused ("root rejected").

Telemetry: `git_worktree_create` is the operation name for failures (`v41`), and a success is logged as
"Created agent worktree at: <path> on branch: <branch>".

## 3. Use during a session

- The session's working directory moves into the worktree. Commands run from there.
- A command that tries to leave the worktree is blocked and logged (`tengu_agent_worktree_cwd_escape_blocked`).
- A request made from a subdirectory of the repository lands in the same subdirectory of the worktree when
  it exists there, else in the worktree root.
- Resuming a session that had a worktree is logged (`tengu_worktree_resume_reset`, and
  `tengu_resume_worktree_fallback` when the saved worktree is gone). A stale lock that a crashed process
  left behind is released (`tengu_worktree_stale_lock_released`).

## 4. Removal

Two entry points reach the same core function, `Xmt` ("removeAgentWorktree", line about 86347):

- `QJ`, the general wrapper, used by the sweep (`uci`) and by the workflow tool's cleanup.
- `Gmt`, the forced-removal path for a worktree that is being discarded explicitly.

`Xmt` checks, in order, and refuses with a logged reason at the first failure:

1. the path is absolute and not a network path (UNC or automount);
2. no ancestor is a symlink (`unverifiable symlinked ancestor`);
3. the path is a directory, and its canonical path is the one that was vetted when the worktree was made;
4. the path is directly under a `.claude/worktrees` directory ("it isn't directly under a .claude/worktrees
   directory, so it is never deleted automatically");
5. **normal removal:** the worktree is clean (no uncommitted changes to tracked files) and has no commits
   the base does not have. Otherwise it is kept (`Agent worktree ... kept`).
6. **forced removal** (`--force` semantics, used for an explicit discard): refused for a standalone
   repository (its own `.git` directory, which would destroy the only copy of its history), a worktree
   whose `.git` file does not link back to a repository, a `.git` that cannot be verified, a git status
   that fails (cannot verify tracked files), and any uncommitted change to tracked files.

Removal then runs `git worktree remove`, deletes the folder if git leaves it, and logs
`tengu_worktree_removed` with the outcome and whether files changed. An unremovable reparse point
aborts the removal.

A worktree whose removal does not finish within the allowed time is reported as partly deleted, with
the line "it may be partly deleted. Delete the folder if you no longer need it."

## 5. The stale sweep (`uci`, line about 87252)

Runs as part of the retention sweep (the same pass that prunes old transcripts), with
`cleanupPeriodDays` as the cutoff, and logs `tengu_worktree_cleanup` with the count removed. For each
folder under `.claude/worktrees`:

0. skip any name the agent did not generate (`Ogn`): only `agent-a<16 hex>`, `agent-a<7 hex>`,
   `wf_<8 hex>-<3 hex>-<n>`, `wf-<n>`, `bridge-...`, `job-<name>-<8 hex>` and `bg-<name>-<8 hex>` are ever
   swept. A worktree a person named is never removed by the sweep;
1. skip the current session's own worktree;
2. skip anything whose folder modification time is at or after the cutoff (the sweep takes a date and
   removes only what is older);
3. skip a worktree that a per-worktree marker file still reports as not `gone` (the sweep reads that
   file's state through a helper, `var_5`; what writes it is not traced yet);
4. skip anything with work that is not saved (`PNn`, the same check as the clean-removal check);
5. skip anything still **locked by a live Claude Code process**: the lock reason is read and the PID and
   start time checked (`s1e` / `uDe`). A lock whose process is gone is released, and the worktree becomes
   eligible. A lock it cannot read is kept, with the reason logged;
6. remove through `QJ` with origin `stale_cleanup`.

The sweep logs `removed N stale worktree(s)` and one line per kept worktree with its reason.

## 6. What the model is told

Two different places, with different reach:

- **Every worktree session and worktree agent** (the `# Environment` section, whenever its
  `isWorktree` is true; `k5t` returns `[Ger, Wer]` for git, @381203407): "This is a git worktree, an
  isolated copy of the repository. Run all commands from this directory. Do NOT `cd` to the original
  repository root." and the stash note: the stash stack is shared with the main checkout and every
  other worktree, so never bare `git stash` / `git stash pop`; prefer a WIP commit, or
  `git stash push -u -m "<unique-tag>"`, capture its SHA, `git stash apply <sha>`, then drop it
  (@381197956).
- **Background sessions only** (`# Background Session`, built only when
  `CLAUDE_CODE_SESSION_KIND === "bg"` and `CLAUDE_JOB_DIR` is set; @383786645): the isolation rule
  (`worktree-first`: call `EnterWorktree` first; `worktree-before-edits`: before the first edit,
  "This is enforced: file edits in the shared checkout are rejected until you isolate"; `in-place`:
  skip worktrees unless the user asks) and, **unless in place**, "If you made code changes in a
  worktree you entered, commit before finishing, you don't need to ask, and push if the repository
  has a remote: the worktree can be deleted along with the session, and committed, pushed work
  survives", with the exceptions that the user reserved git, or the job did not enter the worktree
  itself. So the commit instruction is **not** in an interactive `EnterWorktree` session; there the
  `EnterWorktree` result only says "Use ExitWorktree to leave mid-session, or exit the session to be
  prompted."

The earlier claims here that parallel code-writing agents each get a worktree and that
destructive actions need confirmation were not re-found in these two texts.

## 7. Summary: the design, in one place

- **Owner marker:** a git lock whose reason holds the owner's PID and start time.
- **Keep rule:** anything not clean, not pushed, or still in use stays. Removal is never the default for
  unverified state.
- **Sweep rule:** old, not the current session, not live, nothing unsaved, owner gone.
- **Refusal rule:** every refusal is logged with its reason; nothing is deleted silently.
- **Location:** inside the repository, under a directory the repository ignores, so it never mixes with
  the main checkout's status.

## 8. The tools and the exit prompt

### `EnterWorktree({name?, path?})` (@331010877 onward)

- Schema: `name` (each `/`-separated segment letters, digits, `.`, `_`, `-`; max 64) or `path`
  (an existing worktree listed by `git worktree list` for this repo, or on first entry a repo nested
  in a multi-repo launch directory); not both.
- Prompt: use **only** when the user or CLAUDE.md/memory explicitly says "worktree"; not for
  branch work. Creates `.claude/worktrees/<name>` on a new branch from `worktree.baseRef`
  (`fresh`, the default, is `origin/<default-branch>`; `head` is the current HEAD), or delegates
  to `WorktreeCreate`/`WorktreeRemove` hooks outside git. "On session exit, if still in the
  worktree, the user will be prompted to keep or remove it."
- Refusals: already in a worktree without `path`; from a subagent with a pinned cwd
  (`isolation: "worktree"` or explicit `cwd`) unless switching by `path` into a managed worktree,
  which then moves only that agent. A `path` outside `.claude/worktrees/` asks the user (a
  `safetyCheck` that the auto classifier may not approve).
- What it passes when creating: `nzr(name ?? <random name from the session slug>, cwd,
  {repoRoot, slugPick: undefined, fromHead: undefined, storageV5, credentials},
  {parentAgentId, origin, signal, refuseGitWorktree})`. `slugPick` and `fromHead` are behind a
  constant `false` in this build, so the base always comes from the setting (`XJ()`), never from
  `fromHead`. `nzr` builds the `vcs.isolate` request `{name, from, for: "session", base}` (a mod
  can serve it) and otherwise calls `blr(sessionId, name, tmuxSessionName, {...flags, fromCwd})`,
  which records `originalCwd`, `preEnterOriginalCwd`, `worktreeBranch`, `originalBranch`,
  `originalHeadCommit`, `hookBased`, `resumedExisting`, `resetToFreshBase` in the session's
  worktree state (`WU`). An existing worktree of that name that is fully merged upstream is reset to
  the current base ("Reused"); otherwise it is resumed as-is with a warning.

### `ExitWorktree({action: "keep"|"remove", discard_changes?})` (@331009279 onward)

- Only for a worktree this session made with `EnterWorktree`; otherwise a no-op that changes
  nothing. Do not call proactively.
- `remove` refuses, with a listing, when there are uncommitted files or commits not on the original
  branch (or unknown state) unless `discard_changes: true`, which the prompt says to set only after
  the user confirms; also refuses while a task may run in the worktree, when another Claude Code
  session runs there (even with `discard_changes`), and when the worktree was entered by `path` or
  is held by another session's liveness lock ("not the owner").
- Restores the cwd (falling back if the original folder is gone or outside the launch), clears
  cwd-dependent caches, kills the attached tmux session on `remove` and leaves it on `keep`.

### On session exit (the worktree exit dialog, @323473377)

- If the worktree has no uncommitted files, no new commits, no connector downloads, no copies, the
  session is unnamed and nothing is unverifiable, it is **removed without asking**: "Cleaning up
  worktree (no pending changes)", then "Worktree removed (no changes)".
- Otherwise the user picks: **Keep worktree** ("Stays at <path>") or **Remove worktree** (with
  what will be lost: "All changes and commits will be lost.", "Commits only on <branch> will be
  lost.", and so on). With a tmux session attached: "Keep worktree and tmux session" (reattach
  with `tmux attach -t ...`), "Keep worktree, end tmux session", "Remove worktree and tmux
  session". A named session gets "Keep the worktree to resume it later".
- Removal from the dialog logs `tengu_worktree_removed` with `source: "exit_dialog"`; a removal
  stopped by a late check logs `tengu_worktree_kept` with `kept_at_removal: true`.

## Not yet read

- What writes the per-worktree marker file the sweep reads (section 5, step 3).
- `lgt`'s reset-to-fresh-base decision ("fully merged upstream") in detail.
- The `vcs.isolate` / `vcs.list` mod hooks that can replace git for session worktrees.

## Relation to prime-agent

`crates/pa-core/src/worktree/` implements the same creation, base marker, clean-removal and
branch-deletion rules. It differs in these ways (checked against `mod.rs` on 2026-11-21):

| Topic | Claude Code 2.1.330 | prime-agent |
|---|---|---|
| Location | `<repo>/.claude/worktrees/` | `<repo>/.prime/worktrees/` |
| Owner marker | git lock with PID and start time | git lock with session id, PID and start identity (`worktree::owner`, 2026-11-21) |
| Who is using it | live session registry (`tengu_tingly_wall`) | any live process whose cwd is inside it (`/proc`, Linux; elsewhere the sweep keeps it) |
| Stale sweep | retention sweep, auto-named worktrees only | when a child's worktree is created, `agent-<8 hex>` only, 30 days (`worktree::sweep`) |
| Removal refusal logging | yes, each reason | yes, each reason (`tracing`) |
| Another tool's lock | kept | kept (`WorktreeError::Locked`) unless discarding |
| Forced removal checks | standalone repo, unlinked `.git`, unverifiable `.git` | `discard` flag, no structural checks |
| Hook replacement | `WorktreeCreate` / `WorktreeRemove` | the same (`install_hooks`) |

Still open: the structural checks before a forced removal, and a sweep at session start (prime-agent's
daemon does not know which repositories a session's worktrees live in, so the sweep runs where agent
worktrees are made).
