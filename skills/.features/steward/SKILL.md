---
name: steward
description: Watch the current branch's open pull request in this session and handle CI failures, conflicts, and review comments until it is merged or closed. It does not review the code first. Invoked by /steward [<pr#>|<pr url>|stop|terms] [+bot ...].
disable-model-invocation: true
---

# /steward

Any text after the command is the user's arguments, passed verbatim. The
`ship` module (the bundled `ship` skill) does the work.

## A wake-up (`--tend <pr>`)

When the arguments are `--tend <pr>` (a wake-up the last pass set, or the
background look), take one pass and follow what it returns:

```python
print(await ship.tend(<pr>))
```

## Starting or stopping a watch

```python
prepared = await ship.prepare("<the user's arguments, as typed>")
prepared
```

- `action == "stop"` or `"terms"`: show `prepared` to the user and end.
- `action == "refused"` or `"put_up"`: there is no open pull request of yours
  to watch here. Tell the user (`prepared.get("message")`; for `put_up`, that
  `/ship` puts one up) and end.
- `action == "watch"`:

```python
started = await ship.start(prepared, reviews=False)
print(started.get("terms") or started.get("message"))
```

Show the terms to the user verbatim. When the watch started, follow
`started["prompt"]`: it is the first pass, its rules and how to end it with
`await ship.wait(pr, delay_seconds, reason, noop=...)`. Start no code review.

Never merge the pull request. Reach GitHub and git only through `bash()` with
the listed commands; Python run directly in the kernel is not checked during
unattended passes, so never use it for GitHub or git.
