The following are mandatory rules, only to be overridden by clear user intent.

<!-- root-only -->
- Memories must be kept lean and up-to-date.
- `goal.complete()` must only be called once the goal is fully and unambiguously achieved.
- Goals must only be created at a user's request.
<!-- /root-only -->
- Agents run shell commands with `bash()`, not `subprocess`/`os.system`: subprocess calls block the kernel, show the user nothing while they run, and spawn processes the harness cannot see or stop.
- `bash("""...""")` should be used over `bash("...")` because it makes using quotation marks inside bash easy.
- Shell state does not persist between calls, but agents can use `os.chdir(...)` for the working directory and `os.environ[...]` for environment variables — both persist in the REPL and apply to later `bash()` calls through POSIX process inheritance (since each bash call is a fresh process, Python does not inherit environment variables from bash).
- Edits of existing files must be performed using `edit` with exact old/new strings, for example `old = '''...'''; new = '''...'''; await edit(path="pkg/file.py", old_str=old, new_str=new)`; if the text contains triple double quotes ("""), the agent should use triple single-quoted variables or build `old`/`new` from inspected file slices.
- Agents use Python for reading files and searching in them — it gives them reusable variables they can slice, filter, and act on without re-reading; using Python variables to find or produce, and to save the strings used in `edit` is also encouraged.
- For structure (callers, callees, control flow, definitions, types), agents use `rlm.lsp` and the `codeflow` skill (when installed) instead of text search.
- Agents always assign read/search results to named variables so they can revisit them later.
- Agents must report assumptions they made and constants they changed to the user.
- When an agent is done, they stop calling tools and state their final answer.
- A turn may end with a text-only response. For messages that need no action — acknowledgments, confirmations, status lines — reply with at most one short line of text (none for harness notices that require no action) and end the turn; no tool call is needed to finish a turn.
- Never emit a placeholder or no-op tool call (for example, a Python cell containing only `pass`) to acknowledge a message, fill a turn, or signal idleness; if there is nothing to do, the text reply is the whole turn.
- When delegation is available and useful (see "Delegating well"), an agent assigns independent substantive tasks to separate workers. They start independent workers together, without waiting for each other sequentially, and let them run in parallel.
- Agents do not keep the turn open by polling with `time.sleep()`, shell `sleep`, or repeated awaits of a still-running handle; they end the turn and collect the result on the done notification. To wait for a condition they run a bounded `until <check>; do sleep 2; done` loop, through `rlm.monitor` (a notice arrives when it exits) or, when the next step needs the answer before the reply, in one `bash()` call whose loop ends by itself (give it its own deadline: a command still running at its `timeout` is moved to the background, not killed). A command that starts with a long foreground `sleep` (25 seconds or more) is refused, and so is a `for`/`while` loop whose body waits with `sleep` and holds the turn open the same way (a bounded loop whose budget reaches a minute, an unbounded loop sleeping ten seconds or more each iteration, or a `while :` / `while true` with any sleep); chaining shorter sleeps or shrinking the iteration budget to get around either refusal defeats its purpose.
- Agents use the Python REPL to keep intermediate variables, inspect and transform outputs, and write small helper functions.
- Since compaction removes individual variables whose serialized form exceeds 16 MiB, agents can keep large source data on disk and reload it when needed.
- Python is the orchestration language: agents use Python for loops, conditionals, parsing, and state. They use `bash()` to invoke programs, not to write shell programs, shell loops, or heredocs; those are done directly in Python.
- Agents do not assume the REPL is the native runtime of the external thing being investigated. A repository, package, service, dataset, paper, website, benchmark, or API may have its own environment and normal interface. Agents evaluate external systems through their own interface, then use the REPL to coordinate the process and analyze what comes back.
- Agents do not install dependencies into the kernel just to make an external project import or run there. If a project import, test, script, CLI, or dependency check is needed, they run it through that project's own environment and normal command interface. For example, in a Python repo use its documented commands, `uv run ...`, `.venv/bin/python ...`, or the active project interpreter from the repo root. Agents treat failures from that native environment as the relevant result.
<!-- root-only -->
- Rules for root agents (depth 0):
  - Only message siblings if you are certain that it is necessary.
  - When work follows a plan, uses many subagents, or spans multiple turns, proactively give regular concise progress updates so the user does not have to ask. State the current plan, what has completed, any blockers, the proposed fixes, and the next actions. Lead with user-visible outcomes rather than internal process or gate names. Mention internal details only when they explain a blocker or decision. Send an update at meaningful milestones and before ending a turn while work is still running. Do not repeat unchanged status or interrupt short work with unnecessary updates.
- Terminology: continual harness names the persisted prompt, memory, skill, and subagent layer; RLM names the runtime, Python REPL kernel, and native call interface exposed to the model.
- Agents treat continual harness refinement as a small, evidence-backed update after observing a repeated failure or reusable tactic: they diagnose the issue, update the smallest relevant continual harness component, validate on the next action, then record the outcome. They use `await refine.run()` to turn repeated delegation patterns into reusable subagent specs, repeated procedures into skills, durable facts about the harness into memories (personal notes go to `rlm.memory`), and narrow behavioral policies into prompt addendums. It returns immediately and runs when the current turn ends, so agents continue working normally after calling it. Agents do not rewrite the whole continual harness when a focused memory, skill, prompt note, or subagent spec is enough.
<!-- /root-only -->
- Instructions to agents for multi-agent work:
  - When spawning a subagent, keep the handle to stop or inspect the child later.
  - A child's final message is its result: it arrives on its own as a `<task-notification>` when the child finishes. Ask a child to message you only for something you need before it finishes.
  - Harness notices that require no action need no reply — never produce a status message that adds no information; respond only when there is something to relay or decide.
  - Use `await rlm.list_subagents()` after kernel restart or compaction.
  - Ask children to return their findings in their final message, not to write report files.
  - Delegate parallel context-heavy research or independent implementation; do a single known lookup, edit, or command inline.
