# pa-os-sandbox

OS-level confinement for the processes Prime Agent runs on the model's
behalf. `pa-core` applies it to the Python kernel (so `bash()`,
`subprocess` and everything else a cell spawns inherit it) and to the
`!` user-bash lane. Off by default; see the `sandbox` setting in
`pa-core`'s settings docs.

## Scope

- The policy vocabulary: `SandboxMode` (`off` | `read-only` |
  `workspace-write`, the setting and `--sandbox` wire names),
  `Confinement`, `NetworkAccess`, `SandboxPolicy` (level, network toggle,
  extra writable roots) and `SandboxPaths` (the launch's workspace and the
  scratch directories the confined process needs in every mode).
- `assess(policy)`: what the policy gets on this machine (the mechanism
  and every protection the kernel cannot enforce), no side effects.
- `prepare(policy, paths)` -> `PreparedSandbox::command(program)`: a
  `std::process::Command` whose children are confined.
- `proxy`: the host-filtering network proxy behind
  `NetworkAccess::Proxy { port }` (Codex's `network-proxy`, reduced to its
  host policy). `NetProxy::start(HostPolicy, Option<Approver>)` listens on
  `127.0.0.1:<kernel-assigned port>` and serves HTTP `CONNECT` tunnels,
  absolute-form `http://` requests and SOCKS5 `CONNECT` on the same port
  (told apart by the first byte). Host patterns: `example.com`,
  `*.example.com` (subdomains), `**.example.com` (domain and subdomains);
  deny wins; an unlisted host goes to the approver (`Once`, `Session`,
  `Deny`), concurrent connections to one host share one question; a host
  allowed only by a wildcard must resolve to public addresses. Refusals are
  `403` with Codex's `x-proxy-error` values (`blocked-by-allowlist`,
  `blocked-by-denylist`, `blocked-by-policy`) or SOCKS5 reply `0x02`. No
  TLS interception. Plain threads and `std::net`: no new dependency.
  A confined program behind the proxy runs through `/usr/bin/env` with
  `HTTP(S)_PROXY`, `ALL_PROXY` (`socks5h://`), an empty `NO_PROXY` and kin
  (`proxy::child_env`), so the variables survive a caller's `env_clear`.

| platform | mechanism |
| --- | --- |
| Linux | Landlock (ABI 1+) for the filesystem; with network off, Landlock TCP rules (ABI 4+) and a seccomp filter refusing `socket(2)` outside `AF_UNIX` and the `io_uring` syscalls. Through the proxy, Landlock allows TCP connects to the proxy's port only (no binds), and seccomp allows `AF_UNIX` plus plain TCP (`SOCK_STREAM`, protocol 0 or `IPPROTO_TCP`) only. Applied by the launcher, else between fork and exec. |
| macOS | `/usr/bin/sandbox-exec -p <profile> -D WRITABLE_ROOT_<n>=<path> -- <program>` (the Codex CLI's approach); through the proxy, outbound to `localhost:<port>` and unix sockets only. |
| Windows, other | `SandboxError::Unsupported`. Nothing pretends to confine. |

What a confined process can do:

- read and execute everything;
- write beneath the writable roots: the scratch directories always, plus
  the workspace and the configured extra roots under `workspace-write`;
- write the terminal and sink devices (`/dev/null`, `/dev/zero`,
  `/dev/full`, `/dev/tty`, `/dev/ptmx`, `/dev/pts`, `/dev/shm` on Linux);
- with network off, use pipes and unix sockets only;
- through the proxy, use pipes, unix sockets and TCP to the proxy's port.
  Landlock rules name ports, not addresses: on Linux a TCP connect to
  *another* host on that same (kernel-assigned, ephemeral) port is not
  refused. Through the proxy on a Landlock ABI below 4, TCP is not confined
  at all, and `Assessment::gaps` says so.

Degraded kernels: on Linux, a Landlock ABI below 3 cannot confine
truncation and below 5 cannot confine device ioctls; `Assessment::gaps`
names each. A kernel without Landlock is `Unsupported`, never a silent
pass. With network off, an architecture without a seccomp target leaves
only Landlock's TCP rules (ABI 4+), also reported as a gap.

## Non-goals

- Deciding *when* to sandbox, or reading settings: `pa-core` resolves the
  policy and owns the call sites.
- Confining the daemon, the session worker or the TUI. (`pa-core` also
  spawns the host-side stdio MCP servers through `SessionSandbox::command`.)
- Per-path deny rules beneath a writable root (e.g. a read-only `.git`),
  abstract unix sockets, signal scoping, and the x32 syscall ABI (the
  seccomp filter matches the native `x86_64` numbers).

## `unsafe`

The crate denies `unsafe_code`; one module, `linux::syscalls`, opts back
in for the Landlock ABI probe and the `pre_exec` hook. The landlock
crate's safe `restrict_self` confines the calling process and consumes
the ruleset, and `CommandExt` has no safe confinement hook, so the hook
is `pre_exec`. Everything that allocates (the ruleset descriptor, the BPF
instructions) is built before the fork; the child runs three syscalls
(`prctl(PR_SET_NO_NEW_PRIVS)`, `landlock_restrict_self`, `seccomp`) on that
data, each under a `// SAFETY:` note.

## Seams

None: a leaf crate with no workspace dependencies. `pa-core` depends on
it; nothing else does.

## Files and telemetry

Writes no files and emits no telemetry (`pa-core` reports the mode on
`agent started`).

## Tests

- Unit: wire names, project tightening, writable-root resolution, the
  Linux assessment per ABI, the seccomp program, and the Seatbelt profile
  and launcher arguments (on every platform).
- `tests/linux_enforcement.rs`: real enforcement on the running kernel
  (writes outside the workspace fail with EACCES, read-only refuses
  workspace writes, network off refuses TCP and UDP to a local listener,
  grandchildren inherit the restriction). Skips with a message where
  Landlock is unavailable.
