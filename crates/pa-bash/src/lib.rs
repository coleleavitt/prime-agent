//! The kernel `bash()` command checker and job runner.
//!
//! The model calls `rlm.bash(...)` in its Python kernel; the kernel is a thin
//! client of this crate, reached through the host (kernel host requests) or,
//! outside a host, through the `prime-agent --prime-agent-bash-host` sidecar.
//! The crate owns the refusal guards (destructive git, recursive chmod/chown,
//! force-push, secret echo, pipe-to-shell, sudo), their pipeline, and the
//! runner that executes checked commands: process containment, the
//! completion fence, the bounded output buffer, progress events, and the
//! orphan-process journal.

pub mod cc_hook;
mod context;
mod edit_diff;
pub mod forge;
mod guards;
mod model;
mod pipeline;
mod platform;
mod probe;
mod run;
mod runner;
mod sandbox;
mod script;
pub mod search;
mod service;
mod shell;
mod sidecar;
mod syntax;
#[cfg(test)]
mod test_support;
mod verdict;

pub use context::{GuardContext, is_truthy_env_value};
pub use edit_diff::{ChangeStatus, EditDiff, FileChange, PriorContent, PriorFile};
pub use pipeline::{Allowances, check, check_guard};
pub use run::RunCancel;
pub use runner::{ActivityError, JobTable, SpawnError, SpawnRequest};
pub use sandbox::JobSandbox;
pub use script::Script;
pub use service::{REQUEST_TYPES, handle, handle_cancellable};
pub use shell::{ShellError, child_env, resolve_shell};
pub use sidecar::serve_stdio;
pub use verdict::{GuardKind, Refusal};
