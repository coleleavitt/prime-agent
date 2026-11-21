---
name: ship
description: Commit and push your work and open a pull request if the branch has none, review it in this session, fix the real problems, then watch the pull request (CI failures, conflicts, and review comments) until it is merged or closed. You are told never to merge the pull request. Invoked by /ship [low|medium|high|xhigh|max] [<pr#>|<pr url>|stop|terms] [+bot ...].
disable-model-invocation: true
---

# /ship

Any text after the command is the user's arguments, passed verbatim. Run the
steps in order; stop and tell the user when a step says so.

## 1. Read the branch

```python
prepared = await ship.prepare("<the user's arguments, as typed>")
prepared
```

- `action == "stop"` or `"terms"`: show `prepared` to the user and end.
- `action == "refused"`: tell the user `prepared["message"]` and end.
- `action == "put_up"`: go to step 2.
- `action == "watch"`: go to step 3.

## 2. Put the pull request up (only with no open pull request)

Write a commit message, a pull-request title and a body (`## Summary`,
`## Test plan`) from this conversation, then:

```python
outcome = await ship.put_up(commit_message, title, body)
outcome
```

When `opened` is false, tell the user `outcome["message"]` and end.
Otherwise read the branch again: `prepared = await ship.prepare("<arguments>")`
(it is now `action == "watch"`).

## 3. Start the watch

```python
started = await ship.start(prepared, reviews=True, put_up_outcome=outcome)  # None when step 2 did not run
print(started.get("terms") or started.get("message"))
```

Show the terms to the user verbatim. When `started["started"]` is false, the
watch did not start: still do the review (step 4), then tell the user why the
watch did not start and end.

## 4. Review

Review the pull request at the user's level (default `medium`) and fix the
real findings in the working tree:

```python
review = await code_review.review(f"{prepared.get('effort') or 'medium'} --fix {prepared['binding']['pr']}")
review
```

Commit and push the fixes with the listed commands (see the pass's rules).

## 5. The first pass

Follow `started["prompt"]`: it is the first pass, its rules and how to end it.
End the pass with `await ship.wait(pr, delay_seconds, reason, noop=...)`.

## What the watch is

- It runs unattended for up to 7 days: each pass is woken by the wake-up the
  last pass set (`/steward --tend <pr>`) or by the background look when the
  pull request changes. On those turns `bash()` runs only plain lines, `gh`
  and `git` only in the listed forms, no other code host's CLI, and no edits
  of workflows, agent settings, git hooks or secrets. A line the user types
  lifts these limits for that turn.
- Never merge the pull request, by any means. Merging is the user's.
- Python run directly in the kernel (subprocess, os.system, urllib) can reach
  gh, git and the network without the bash() checks during unattended
  passes. Never use it for GitHub or git; the user has been told this hole
  exists.

## API (module `ship`)

- `await ship.prepare(args="")`: parse the arguments, read the branch's pull
  request (`action`: `stop`, `terms`, `put_up`, `watch`, `refused`).
- `await ship.put_up(commit_message, title, body)`: commit, push, open the
  pull request (never on a public repository; never pushes the default
  branch).
- `await ship.start(prepared, *, reviews, put_up_outcome=None)`: start the
  watch (host request `ship.start`); only a line the user typed starts one.
- `await ship.tend(pr)`: one pass (host request `ship.pass`): returns the
  pass's instructions, or what to tell the user when the watch ended.
- `await ship.wait(pr, delay_seconds, reason, *, noop=False)`: end a pass by
  arming its wake-up.
- `await ship.stop()`: end the watch (host request `ship.stop`).
- `await ship.status()`: the watch (host request `ship.status`).
