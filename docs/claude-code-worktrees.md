# How Claude Code manages git worktrees (end to end)

Reference for prime-agent's worktree work. Extracted from Claude Code **2.1.330** (the newest published
version, `npm view @anthropic-ai/claude-code version`), from its readable bundle (the minified JavaScript
inside the binary, beautified with `jsbeautify -d`). Names in `backticks` are the bundle's own function
names, which are mangled per build: match them by their description, not as stable identifiers. Line
numbers refer to that one beautified bundle and are approximate.

Status: **partly read.** Creation, the owner lock, the removal checks and the stale sweep are read.
The keep-or-remove prompt on exit (`exit_choice`-equivalent) and the `EnterWorktree`/`ExitWorktree`
tool wiring are not yet traced; see [Not yet read](#not-yet-read).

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

Entry point: `YTe` (line about 85935), called by the `EnterWorktree` flow for an agent or a session.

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

The model is told, in the worktree session's instructions:

- the worktree is an isolated copy, run every command from it, and never `cd` to the original root;
- the git stash is shared across worktrees, so bare `git stash` and `git stash pop` are not used;
- **commit before finishing, and push if there is a remote**, because the worktree can be deleted when the
  session ends and only committed work survives;
- parallel code-writing agents each get their own worktree;
- destructive actions need explicit confirmation.

In in-place mode, the model is told to skip worktrees unless the user asks.

## 7. Summary: the design, in one place

- **Owner marker:** a git lock whose reason holds the owner's PID and start time.
- **Keep rule:** anything not clean, not pushed, or still in use stays. Removal is never the default for
  unverified state.
- **Sweep rule:** old, not the current session, not live, nothing unsaved, owner gone.
- **Refusal rule:** every refusal is logged with its reason; nothing is deleted silently.
- **Location:** inside the repository, under a directory the repository ignores, so it never mixes with
  the main checkout's status.

## Not yet read

- The keep-or-remove prompt shown when a worktree session exits (the `exit_choice` equivalent), and what
  it offers.
- The `EnterWorktree` and `ExitWorktree` tool definitions, which set the flags passed to `YTe`.
- Whether the "commit before finishing" text is injected in every worktree session or only background ones
  (the bundle has it inside the background-session builder, near line 124968).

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
