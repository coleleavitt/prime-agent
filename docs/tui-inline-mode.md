# TUI inline (scrollback) mode

Status: opt-in. The fullscreen alternate-screen surface stays the default and is unchanged when the
switch is off.

## Switch

- Setting: `terminal.inlineMode: true` in `settings.json` (pa-core `TerminalSettings::inline_mode`,
  read through `ClientSettings::inline_mode`, default `false`).
- Environment override: `PRIME_AGENT_TUI_INLINE=1` turns it on, `=0` turns it off, whatever the
  setting says (`pa_tui::inline_mode::resolve`).

The switch is read when a session surface starts (`interactive/run.rs` `startup_view`); a running
surface keeps its mode.

## Model

The fullscreen surface owns the alternate screen and draws a transcript window it scrolls itself
(`view/frame.rs`: top bar, window, dock). The inline surface follows Codex (`insert_history.rs`,
`tui.rs`) and Claude Code instead: it stays on the primary screen, writes every finished transcript
entry once into the terminal's normal scrollback, and redraws only a live region below it.

- **Commit** (`view/inline.rs`, `InlineCommit`): the committed entries are always a prefix of
  `AgentView::chat`, so the scrollback reads in transcript order and an entry is never written twice.
  The prefix grows past an entry once it is final (`commit_end`): a non-streaming assistant message,
  a tool card that is no longer queued or running, a finished bash card, and any other row. The last
  entry is held while a turn, compaction or retry runs (the retry collapse pops it, a failure
  decorates it) and while it is a status row (a back-to-back status rewrites the last row in place).
  In brief mode the running turn is held whole, because a brief message collapses the turn's earlier
  assistant text. Committed rows are rendered with the same `render_entry` code, spacing and theme as
  the fullscreen transcript, at the terminal width, with images as their text fallback (as the exit
  flush does). The splash leads the first commit.
- **Live region** (`render_inline_live`): the uncommitted entries (the streaming reply, running tool
  cards), the transcript tail (pending bash cards, working/retry/compaction loader), action toasts as
  rows, and the dock, or the picker, selector or panel that replaces it (`compose_dock`, shared with
  the fullscreen compose). There is no top bar. The region is cropped from the top to the terminal
  height, so a reply taller than the screen shows its tail until it is final and committed whole.
- **Paint** (`inline_mode.rs`, `InlinePainter`): one synchronized-output write per frame. The cursor
  goes back to the top of the live region (relative `CSI A`), erases below (`CSI J`), writes the newly
  committed rows (each ends `\r\n`, so they scroll into scrollback naturally) and then the live rows.
  When nothing was committed and the region kept its height, only changed rows are rewritten. The
  region never exceeds the screen, so the relative move always reaches its top. Rows are encoded with
  exact SGR resets (`ansi::line_to_ansi_exact`); OSC 8 links pass through, OSC 133 prompt markers are
  kept in committed rows and stripped from live rows.

## Replacement, resume and replay

- **Attach / resume**: the snapshot's entries are committed once, by the first paints after the
  attach. Nothing is cleared on a fresh terminal, so the shell's history above stays.
- **Transcript replacement** (`clear_chat`: reconnect resync, tree navigation, fork, reload) after
  rows were committed: the next batch clears the screen and scrollback (`CSI H CSI 2J CSI 3J`, what
  Codex does for `/clear` and resize replay) and re-commits the new transcript, so it is never
  duplicated under the old one.
- **Splices** (`splice_chat`, `pop_chat_entry`): the commit boundary follows the same entries. Older
  history prepended above the committed boundary is not written (scrollback cannot insert above);
  the inline surface draws no fullscreen window, so the history window never pages older chunks in
  on its own (`visible_entries` is empty).
- **Resize and detail changes**: the committed rows were laid out for one width, height and detail
  level. A change replays: clear screen and scrollback, re-commit everything. A replay (and a first
  commit) writes at most the last `REPLAY_MAX_ROWS` (2000) rows. A resize before anything was
  committed clears only the visible screen.
- **Session switch**: a later inline surface in the same process (a session reopened through the
  agents view) clears the scrollback the previous one wrote before committing its own transcript.

## Overlays and other surfaces

- The transcript overlay and onboarding need the whole screen: while one is open the inline surface
  enters the alternate screen and draws it with the fullscreen compose (`app::draw_fullscreen`).
  Closing it leaves the alternate screen; the terminal restores the cursor saved on entry, so the
  live region is repainted in place.
- The agents view and the config selector are separate surfaces with their own alternate-screen
  mount. A handoff erases the live region; a session surface mounted on an alternate screen the
  agents view handed over leaves it first.
- Pickers, selectors and info panels (`/model`, `/effort`, `/mcp`, `/settings`, `/tree`, confirm,
  ask-question, the info panel) render in the live region's dock exactly as in the fullscreen dock.
- Suspend (Ctrl+Z) and the external editor erase the live region; the next paint starts a fresh
  region at the cursor. Resume never clears the primary screen.
- Exit commits every remaining entry (finished or not) in place of the live region, then hands the
  terminal back; the exit flush (`PRIME_AGENT_TUI_EXIT_FLUSH`) does not run, the transcript is
  already in the scrollback.

## Not available inline

- Mouse tracking is off: wheel scrolling, click-to-expand cards, hover, in-app drag selection and
  link clicks are fullscreen-only. The terminal's own scrollback and selection replace them.
- The transcript window keys (page up/down, top, follow) do nothing visible; the follow hint and the
  `/search` window highlight are fullscreen-only. The transcript overlay still opens.
- The top bar is not drawn.
- Rows already in the scrollback are frozen: a later in-place change to a committed entry (a card's
  persistent background shell finishing, a click toggle) is not reflected until the next replay
  (resize, Ctrl+O). A long-running unfinished entry (for example a queued tool card) holds every
  entry below it in the live region, Codex's active-cell rule.
- Inline images render as their text fallback.
- A force-quit or panic leaves the last live region on screen (there is no frame to reprint).

## Tests

- `view/inline_tests.rs`: commit boundary rules, commit-once across redraws, streaming hold-back,
  resize/detail replay, transcript replacement, splice bookkeeping, the exit's forced commit, live
  region cropping.
- `inline_mode.rs` tests: the painter's byte stream (append, row diff, replay clear, erase) and the
  switch resolution.
- `tests/inline_mode_headless.rs`: the headless capture models the terminal as committed scrollback
  plus the live region; a resumed multi-screen history is committed once, in order, and typing never
  re-commits it.
