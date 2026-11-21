# Claude Code 2.1.329 and 2.1.330: new `tengu_*` names

What changed in Claude Code's internal flag and telemetry names across the last two releases, and what
the code around each name does. Companion to `docs/claude-code-worktrees.md`.

## Method

- Every `tengu_[a-z0-9_]*` string was pulled from the three installed binaries
  (`~/.local/share/claude/versions/2.1.328`, `2.1.329`, `2.1.330`) with `grep -a -o`, deduplicated and
  diffed with `comm`. Counts: 4186, 4257 and 4300 names.
- For each new name, the 600 bytes of code around its last occurrence were read (2.1.330, or 2.1.329 for
  names removed again in 2.1.330). The context file is
  `scratchpad/cc/tengu-new-context.md` in the session that wrote this doc.
- Two kinds of names are mixed together:
  - **Telemetry events** are descriptive (`tengu_ship_local_start`). They name the feature directly.
  - **Feature gates** are codenames (`tengu_<adjective>_<noun>`), read through `b("name", default)` or
    `Pe("name", {safe})`. A `bot_protected_` prefix marks a gate whose value the server protects. A
    codename says nothing about what it gates; only the code around it does.
- **What is inferred:** the meaning of each entry below comes from the surrounding code, not from any
  Anthropic documentation. Function names in the bundle are mangled. Treat "gates X" as "the code that
  reads this flag does X". Names that only appear inside a list of other flags are listed as unknown.

| Release | New names | Removed names |
|---|---|---|
| 2.1.329 (vs 2.1.328) | 102 | not diffed |
| 2.1.330 (vs 2.1.329) | 71 | 28 |

## Features with telemetry events (2.1.330)

### Bypass-to-auto-mode switch (an experiment)

Events: `tengu_bypass_auto_switch_eligible`, `_held_start`, `_skipped`, `tengu_bypass_switch_back_shown`,
`_reason`, `_resolved`. Config gate: `tengu_glittery_puppy`.

- Users running in `bypassPermissions` mode are enrolled in an experiment with two arms, `control` and
  `switch`. In the `switch` arm, the session is moved to `auto` permission mode.
- The config schema has `switchAgainAfterDays` (0 to 30, default 7), and a `rerunOffer` with `blocks`
  (default 5) and `cooldownDays` (default 14).
- A user who switches back sees a dialog. Its choices are `next_mode`, `plan`, `setup`, `bypass_now`,
  `bypass_always` and `stay`, and the outcomes recorded are `applied`, `unchanged`, `refused` and `declined`.
- It only applies on Pro and Max plans (anything else is skipped with reason `plan`), and is skipped when
  MCP servers are still waiting for an answer. In the VS Code panel a "pause" (`panelPauseDays`) holds it off.

### Ship and watch (local)

Events: `tengu_ship_local_start`, `_look`, `_end`, `_merge_refused`.

- A session can start a "ship" with kind `watch`. The start event records the reason, the effort level,
  and whether the work was committed, pushed and opened (as a pull request).
- While the watch is on, each turn wake counts a "look", noting whether `HEAD` moved since the last one.
- The watch ends with a reason (for example `left_behind`), the look count and the duration. A refused merge
  is logged with its kind and reason.
- The same code holds a table of forge CLIs other than `gh`: `glab`, `gitlab`, `hub`, `tea`, `fj`, `berg`,
  `bkt`, `bitbottle`, `bb` and `az`, so shipping is not GitHub-only.

### Ultrareview starts a remote session

Event: `tengu_review_remote_ship_ask`. In pull-request mode, launching ultrareview can now start a remote
session itself (`ship_ask_started_a_session`), and returns that session's id and URL.

### Teleport refuses to switch branches under the sandbox

Event: `tengu_teleport_sandboxed_checkout_refused`. Gate: `bot_protected_tengu_peppy_locket`.
Teleporting a cloud session into a folder where Claude Code's sandbox may be on no longer checks out the
session's branch. It tells the user to stop running commands and run `git fetch` and the checkout in their
own terminal.

### Compaction headroom at turn end

Event: `tengu_turn_end_compaction_point`. At the end of a turn, measures how close the context is to the
compaction point and reports `over_point`, `within_1_pct`, `within_2_pct` or `within_5_pct`.

### WebFetch

- `tengu_web_fetch_again`: a fetch of a URL the conversation already fetched, recording whether the prompt
  was the same.
- `tengu_web_fetch_link_swap`: logged with the `tengu_web_fetch_read_on` and `_long_page` events.
- Gate `tengu_hazy_elephant` adds a note to a fetched result. A result served from storage now says it is
  "a stored copy of the page, retrieved from the site on <date> at <time> UTC; the live page may have
  changed since then".

### Skills served by MCP servers

Event: `tengu_mcp_skills_funnel`. Gates: `tengu_wiggly_crystal` (off by default), `tengu_encapsulated_sphinx`.

- MCP servers can serve skills (`io.modelcontextprotocol/skills`). The funnel event counts each step,
  first fetch versus refetch, and the skill count.
- Off for remote sessions and the `local-agent` entry point. Behind a gateway or proxy it needs the second
  gate. Team and Enterprise organizations can turn it off with `disableDirectMcpSkills`.

### Other events

- `tengu_uploads_restore_need`: counts how many upload paths a command refers to that need restoring.
- `tengu_plugin_function_hooks_press_timing`: timing of a button press in a plugin's function hooks
  (press, settle, draw, and the wait for an answer).

## Feature gates whose code is readable (2.1.330)

| Gate | Default | What the code does |
|---|---|---|
| `tengu_gentle_sky` | off | Enables `/access`, "View the verification programs your account is in" (claude.ai accounts). |
| `tengu_tingly_wall` | server | Worktree code reads the live session registry to see which other sessions use a worktree. Relevant to `claude-code-worktrees.md`. |
| `tengu_typed_hummingbird` | server | A guard for commands that target a root, system or own folder: outcomes `would_refuse`, `refused`, `allowed_direct_command`. |
| `tengu_fuzzy_pond` | off | In auto mode, a write through a symbolic link is refused, with the real path to use instead. |
| `bot_protected_tengu_sharded_acorn` | server | Bash commands with `<` or `>` are checked again against deny rules. Off switch `CLAUDE_CODE_DISABLE_REDIRECT_DENY_RECHECK`. |
| `tengu_cozy_babbage`, `tengu_goofy_moonbeam` (and `tengu_quiet_badger`) | on / off | Bash edit diffs: show a diff for files a Bash command changed, in auto and bypass modes. Settings key `bashEditDiffEnabled`, env `CLAUDE_CODE_BASH_EDIT_DIFF`. |
| `tengu_gleaming_spindle`, `tengu_tender_feather` | off | Resuming background agents after the user pressed Stop, with a message telling the agent a stop line no longer holds. |
| `tengu_fizzy_panda` | off | Forked skills run in the background. |
| `tengu_fuzzy_quilt` | 0 | A character cap that abbreviates a background agent's output. |
| `tengu_humming_tiger` | {} | Limits for reading a transcript: rows (2,000 to 40,000, default 20,000) and size (128 to 640 MiB, default 384). |
| `tengu_mellow_thimble` | server | A scratch git index used for snapshots, with a 30 s timeout and no LFS objects moved. |
| `tengu_crispy_crayon`, `tengu_mossy_lantern` | server | Shell snapshot reuse, and the environment variables filtered out of a snapshot (`PATH`, `HOME`, `BASH_ENV`, ...). |
| `tengu_sorted_summit` | on | Resume an MCP session (protocol `sep2663`) for servers that are not stdio and have no custom headers. |
| `tengu_bright_clover` | server | REPL tool under the auto-mode "arbiter": the final call must carry the whole report. |
| `tengu_copper_sundial`, `tengu_nifty_teapot` | server | Lists of read-only GitHub MCP tools (`get_file_contents`, `list_releases`, workflow logs, ...) treated as reads. |
| `tengu_splendid_locket`, `tengu_warm_twilight` | off / off | The Projects tool asks before writing or deleting a project doc: `off`, `after_outside_text` or `every_call`, and again on a repeat. |
| `tengu_virtual_tulip` | off | The notice shown when a project doc changed between reads. |
| `tengu_starry_treehouse`, `tengu_moonlit_island` | server | Events that arrive after a turn ended start a new turn, with a system note saying so. |
| `tengu_lucky_lemur` | off | `SendMessage` targets may be given as an id in brackets; delivery to a chat the user allowed this session to message. |
| `tengu_proud_cosmos` | server | A `<!-- cc-start:1 <commit> -->` marker recording the commit a piece of work started from. |
| `tengu_polymorphic_spring` | server | Carried writes in a remote turn handoff (stage files under a `hearth/<uuid>` root). |
| `tengu_stateless_lagoon` | off | Weights Anthropic and user-settings skills higher in the skill listing. |
| `bot_protected_tengu_snuggly_magpie` | server | Pinning of resolved working-directory paths, including agent worktree rule folders. |
| `bot_protected_tengu_hazy_petal` | server | Path classifier that treats a session scratchpad and the Windows temp folders as temporary. |
| `tengu_cuddly_swing` | on | Windows-only process handling for ripgrep. |
| `tengu_declarative_hippo` | on | Focus handling in the terminal UI. |
| `bot_protected_tengu_toasty_pillow` | off | An HTML tag allowlist with an HMAC (sanitizing HTML). |

**Codenames with no readable purpose** (only defined, or only inside a list of other flags):
`ancient_backus`, `binary_reef`, `peppy_starfish`, `compiled_spindle` (with `twinkling_grove`, near the
environment attachment after a model change), `foamy_riddle`, `fuzzy_crayon`, `gleaming_spring`,
`humming_moth`, `keen_goose`, `linked_shore`, `polished_kite`, `shimmying_grove` (VS Code panel event
list), `sorted_waterfall`, `sunny_boot`, `thorough_heron`, `ticklish_moon`, `vivid_tarjan`.

## New in 2.1.329

Telemetry events:

- **Artifact fetch with provenance** (`tengu_artifact_content_host_fetch`; gate `tengu_cobalt_plinth_whin`):
  fetching an artifact's content records `fetched`, `redirect` or `http_error`. A public artifact from
  outside the organization that no person approved is not fetched.
- **Cowork shell check** (`tengu_cowork_shell_check`): a server classifier reviews shell commands in Cowork
  and the result is logged with the permission mode and whether it was flagged.
- **Remote tool verdict hold** (`tengu_remote_tool_verdict_hold`): a tool call that deletes or moves files
  waits for the server classifier's verdict.
- **Projects save review** (`tengu_projects_save_judged`, `tengu_projects_tool_asked`): writes and deletes of
  project docs go through classifier review in auto mode.
- **Scheduled tasks from another sign-in** (`tengu_scheduled_task_other_sign_in`): scheduled tasks not shown
  to be made under this session's organization are not run, and stay in `scheduled_tasks.json`.
- **Skill not found** (`tengu_skill_tool_not_found_*`, seven events): why an unknown skill name failed (bare
  name, account prefix, plugin loaded, self named, other colon name, listed, load note).
- **First-week onboarding** (`tengu_fw_missed_late`; gates `tengu_sharded_magpie` for check-ins and
  `tengu_cheeky_tiger` for tasks): an experiment with control and treatment arms.
- **App-managed task list** (gate `tengu_clever_pelicanu`): "The app marks these items in progress and checks
  them off by itself", so the model does not update their status.
- `tengu_mcp_tools_list_failure_retry` (on): MCP `tools/list` is retried after a failure.
- `tengu_mcp_m365_read_retyped_likely`: detects when a Microsoft 365 file read was probably retyped by the model.
- `tengu_tool_search_match`: which tool a tool search matched.

The remaining 2.1.329 names are codenames inside lists, with no readable purpose.

## Removed in 2.1.330

`bubbly_fountain`, `deep_shore`, `fluttering_sutherland`, `giggly_oasis`, `glowing_tulip`, `humble_lantern`,
`inherited_raven`, `jaunty_hare`, `magical_whisper`, `mutable_knuth`, `pebble_harbor`, `placid_gosling`,
`russet_abacus`, `sequential_acorn`, `snazzy_octopus`, `sparkling_hanrahan`, `steady_scroll`, `tender_mitten`,
`tidy_acorn`, `tidy_crab`, `tidy_frost`, `tranquil_starfish`, `valiant_finch`, `vectorized_aho`,
`velvet_gannet`, `zesty_beacon`, `zippy_goose`, `zippy_sparrow` (all `tengu_` prefixed). `magical_whisper` and
`zesty_beacon` were added in 2.1.329 and removed one release later.

## Not done

- No diff before 2.1.328. The 2.1.318 catalog (memory `reference_cc_internals_2_1_318`) pointed at raw dumps
  in `/tmp` that no longer exist.
- Team features: `TeamCreate`/`TeamDelete`, team memory (`tengu_team_mem_*`) and team onboarding
  (`tengu_team_onboarding_*`) predate 2.1.328 and are not in this diff. Their code is not read yet.
- Server-side defaults: a gate's default in the code is what applies without a server value. The value a
  given account receives is not visible here.
