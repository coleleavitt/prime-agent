# OS sandbox

Prime Agent can run the Python kernel (the `ipython` tool) under an operating-system sandbox.
Everything the kernel starts inherits it: `bash()`, `subprocess`, any program a cell runs. The
`!` command lane in the chat runs under the same sandbox. It is off by default; with it off
nothing changes.

## Setting

In `~/.prime/agent/settings.json`:

```json
{
  "sandbox": {
    "mode": "workspace-write",
    "network": false,
    "writableRoots": ["~/.cache/uv", "../shared-build"]
  }
}
```

| Key | Values | Default |
| --- | --- | --- |
| `mode` | `off`, `read-only`, `workspace-write` | `off` |
| `network` | `true` lets confined processes open network sockets; `"allowlist"` lets them reach only the hosts `allowedHosts` names, through a local proxy (`"allowed"`/`"denied"` spell `true`/`false`; another string fails closed to `false`) | `false` (`"allowlist"` when `allowedHosts` is set) |
| `writableRoots` | extra writable directories under `workspace-write` (`~/` expands, relative paths resolve against the working directory) | none |
| `allowedHosts` | hosts the `allowlist` network reaches: `example.com`, `*.example.com` (subdomains only), `**.example.com` (the domain and its subdomains), IP literals | none |
| `deniedHosts` | hosts the `allowlist` network never reaches and never asks about (deny wins) | none |

What each mode allows a confined process to do:

| | `read-only` | `workspace-write` |
| --- | --- | --- |
| read and run anything | yes | yes |
| write the working directory | no | yes |
| write `/tmp` and `writableRoots` | no | yes |
| write `$TMPDIR` and the session's own state (snapshot, harness state) | yes (a private `TMPDIR` when the working directory is inside the shared one) | yes |
| write `/dev/null`, the terminal, `/dev/shm` | yes | yes |

A write the sandbox refuses fails with a permission error (`EACCES`, "Permission denied").
With `network` off, every socket outside the unix domain is refused (`EPERM`): TCP and UDP,
loopback included. Pipes and unix sockets keep working.

An unrecognized `mode` value fails closed to `read-only`.

### `network: "allowlist"`

Codex's per-host network policy. The session worker runs a proxy on `127.0.0.1` (a
kernel-assigned port; HTTP `CONNECT`, plain `http://` and SOCKS5 on the same port), and every
confined process starts with `HTTP_PROXY`, `HTTPS_PROXY`, `ALL_PROXY` (`socks5h://`), an empty
`NO_PROXY` and their lowercase and npm/yarn/pip spellings pointing at it. The OS sandbox allows
TCP connects to the proxy's port only (and no UDP), so a client that ignores the variables fails
to connect. The proxy reaches a host on `allowedHosts`, refuses one on `deniedHosts` (`403`,
`x-proxy-error: blocked-by-denylist`), and asks you about any other on the confirmation panel:
**Yes** allows that connection, **Yes, and don't ask again for network host `<host>` in this
session** allows the host until the session ends, **No** refuses it (`403`,
`blocked-by-allowlist`). Without a client to ask (print mode) an unlisted host is refused. A host
allowed only by a wildcard must resolve to public addresses (a name under an allowed domain
pointing at the local network is refused, `blocked-by-policy`); loopback and private targets
need an exact entry or an approval. HTTPS stays end to end: the proxy sees the host, never the
request.

An approval is not saved to the project: a project file may only tighten the sandbox. To allow a
host for good, add it to `allowedHosts` in `~/.prime/agent/settings.json`.

Limits: on Linux, Landlock rules name ports, not addresses, so a direct TCP connect to *another*
host on the proxy's (ephemeral) port is not refused; a kernel with Landlock ABI below 4 cannot
confine TCP to the proxy at all, and the sandbox reports itself degraded.

### Project settings

A project's `.prime/agent/settings.json` may only tighten the sandbox: turn it on, choose a
stricter mode (`read-only` over `workspace-write`), set a stricter `network` (`false` over
`"allowlist"` over `true`), or add `deniedHosts`. It cannot turn the sandbox off, enable network,
or add `writableRoots` or `allowedHosts`. Because it can only tighten, the `sandbox`
key applies in untrusted workspaces too (see [workspace trust](workspace-trust.md)).

### `--sandbox <mode>`

`prime-agent --sandbox workspace-write` (or `read-only`, or `off`) replaces the configured mode
for one run; `network` and `writableRoots` still come from the settings. `--sandbox off` runs
without the sandbox even when the settings enable it. Subagents spawned by such a run are
created under the same mode.

## What the model and you see

With the sandbox on, the system prompt gets one line naming the mode, what it refuses, and the
enforcing mechanism, so the model expects writes outside the workspace to fail. The TUI tray
shows `sandbox <mode>` (`+net` when network is on, `+hosts` with the allowlist). With the sandbox off the prompt and the
tray are unchanged.

## Platforms

- **Linux**: Landlock (Linux 5.13+, the `landlock` LSM enabled; check
  `/sys/kernel/security/lsm`) confines the filesystem. With network off, Landlock's TCP rules
  (Linux 6.7+) and a seccomp filter refuse network sockets. On an older kernel the sandbox
  still runs but some protections are missing; the prompt line and the tray say
  `(degraded)` and name what is not enforced (truncation below Landlock ABI 3, device ioctls
  below ABI 5). A kernel without Landlock cannot be sandboxed.
- **macOS**: the kernel runs under `/usr/bin/sandbox-exec` with a generated Seatbelt profile.
- **Windows**: not supported.

When the sandbox is on but cannot be enforced on this machine, the tray shows
`(unavailable)`, the prompt line says so, and the Python kernel refuses to start: nothing runs
unconfined while the setting asks for confinement. Use `--sandbox off` or set `mode` to `off`.

## `bash()` commands

The host runs the kernel's `bash()` commands on its behalf (they are not children of the kernel
process), so it starts each one under the kernel's own prepared sandbox: the same mode, network
rule and writable roots, with the kernel's working directory as the workspace. The guards'
read-only probes (`git status`, the upstream of the current branch) run under it too. A command
the sandbox refuses fails exactly as it did when it inherited the kernel's confinement.

Outside a Prime Agent session, `rlm.bash` runs its commands through the
`prime-agent --prime-agent-bash-host` sidecar. The sidecar resolves the `sandbox` setting for its
working directory the way a session there would (the global choice, a project file only
tightening it) and confines every command and probe to it, with that directory as the workspace
and the temp directory as scratch; `--sandbox` is a session flag and does not apply. A sidecar
whose setting asks for a sandbox this machine cannot enforce refuses every command. Started from
inside a confined process (a script a sandboxed kernel runs), the sidecar also inherits that
process's confinement.

## MCP servers

The Prime Agent host starts a stdio MCP server on the kernel's behalf (`rlm.mcp`). It runs
under the session's sandbox, like the kernel: it writes only its working directory (under
`workspace-write`) and its temp directory, and with `network` off it cannot open network
sockets, so a server that needs the network needs `network: true`. The reasoning: the model
drives these servers, so leaving them unconfined would be a way around the sandbox. (The Codex
CLI runs MCP servers unconfined; Prime Agent chooses not to.) HTTP MCP servers are reached
by the host and are not affected.

## Plan mode

Plan mode (`/plan`, `--plan`, the plan key) runs on this sandbox. While it is on, the kernel
runs under the stricter of the configured mode and `read-only`, keeping the configured
`network` rule; with the sandbox off, plan mode uses `read-only` with network allowed (plan
mode has never blocked the network). A cell, `bash()`, `subprocess` and code calling the C
library directly through `ctypes` all fail with `EACCES` outside `$TMPDIR`, the user cache
directory and the session's own state.

- **Toggling restarts the kernel.** A running process cannot loosen its Landlock domain, so
  switching plan mode on or off stops the kernel with a final namespace snapshot and starts
  its replacement under the new policy, which restores the namespace (the session gets the
  usual restore notice, naming what came back and what failed to revive; values the snapshot
  cannot hold, such as open files or sockets, do not survive, and, as on any kernel
  replacement, the notice does not list them). A session without an artifact directory keeps
  no snapshot: its new kernel starts with an empty namespace, `/plan` shows a warning row
  saying so, and the model gets the "starting fresh" restore notice. A toggle takes about 200 ms here (stop, spawn, restore, runtime
  bootstrap); a toggle that does not change the policy (the sandbox is already `read-only`)
  keeps the kernel.
- **A busy kernel refuses the toggle.** While a cell or a background `bash()` command runs,
  restarting would abort it, so `/plan` fails with a message naming what is running and the
  mode does not change. In the TUI the plan key queues `/plan` behind the running turn, so
  only background commands get in the way.
- **New spawns follow the policy.** `bash()` jobs and their guard probes run under the
  kernel's sandbox, so they follow the restart. A stdio MCP server started under the other
  policy is restarted on its next use.
- **The user cache directory stays writable.** Plan mode adds `XDG_CACHE_HOME` (else
  `~/.cache`, or `~/Library/Caches` on macOS) to `read-only`'s writable scratch, so a
  dry-run that fills a tool cache (`uv`, `pip`) works, as plan mode's messages promise
  ("write only under temp/cache directories"). A configured `read-only` sandbox is never
  loosened: under it plan mode changes nothing, and the cache directory stays read-only.
- **A workspace inside the temp directory stays read-only.** Landlock cannot deny a path
  beneath a directory it allows, so under `read-only` (plan mode's or a configured one) a
  scratch directory that contains the working directory is not granted. When that is the
  kernel's temp directory (a checkout inside `$TMPDIR`, or `/tmp` with `TMPDIR` unset), the
  kernel gets a private `TMPDIR` instead: `kernel-tmp` in the session's artifact directory, or
  under the agent directory's `tmp` for a session without one, emptied at each kernel start.
  `bash()` jobs inherit it. With neither available the kernel runs without a writable temp
  directory. A stdio MCP server, or a `!` command under a configured `read-only` sandbox, whose
  working directory is inside its temp directory loses that temp directory the same way.

The host still refuses its own `edit`, `write` and `bash` tools in plan mode, whatever the
sandbox does.

### Without an OS sandbox

Where the sandbox cannot be enforced (Linux without Landlock, Windows, macOS without
`/usr/bin/sandbox-exec`) and none is configured, plan mode falls back to the in-kernel guard
(`rlm.plan_guard`): a Python audit hook refuses writes outside the temp and cache directories
and refuses every process spawn with `PlanModeError`, and the host refuses every `bash()`
job. Without a sandbox nothing can run a command read-only, so no command runs. The hook
does not see code that calls the C library directly (`ctypes`). Turning plan mode on says so
in a warning row. (A configured sandbox the machine cannot enforce keeps the kernel from
starting at all, as above.)

## Computer use

The bundled `computer-use` skill is not governed by the OS sandbox. Its kernel package is a thin
client; observation, input, capture and the clipboard run in the Prime Agent host
(`pa-computer-use`, through the `computer_use.*` host requests), outside the kernel's sandbox.
What limits it is its own policy: the user-edited allowlist in
`~/.prime/agent/settings/computer-use.toml`, the system deny-list, the locked-screen check,
the macOS TCC grants, and the secure-field refusals (see the skill's `references/safety.md`).
The sandbox never blocked desktop control anyway: the accessibility bus (D-Bus) and the
Wayland socket are unix sockets, which a confined process may use.

Screenshots are written by the host into `~/.prime/agent/tmp/computer-use/` (mode 0700, each
PNG 0600) and read back by the kernel to attach them. The sandbox confines writes, not reads,
so a sandboxed kernel can still read them, and it cannot write into that directory.

## Not confined

- The Prime Agent daemon, the session worker and the TUI.
- Computer use, which runs in the host (see above).
- Signals and abstract unix sockets on Linux, and per-path exceptions inside a writable root
  (a writable workspace's `.git` is writable).

The setting applies when a kernel starts. Restart the session (or the kernel) after you change
it.
