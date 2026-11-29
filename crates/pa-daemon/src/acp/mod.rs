//! ACP stdio mode served over a daemon session; see `daemon.rs`.

mod config_options;
pub mod daemon;
mod jsonrpc;
mod mcp;
mod meta;
mod producer;
mod sessions;
mod types;
mod wire_config;
mod wire_events;

use std::path::{Path, PathBuf};

use serde_json::{Value, json};

fn internal_error(id: &Value, details: &str) -> Value {
    jsonrpc::error_response(
        id,
        jsonrpc::INTERNAL_ERROR,
        "Internal error",
        Some(&json!({ "details": details })),
    )
}

/// The failed-prompt reply: the nano-rlm #200 `kind`/`retryable` contract.
/// `kind` is `"model_transport"` for the exhausted model connection family
/// (`network_error`/`stream_drop`/`timeout` — the one class a host may
/// re-prompt on) or a context overflow (pa-ai's provider pattern table);
/// every other failure carries the #2117 classifier's category. The fine
/// #2117 category rides separately in `category`. `retryable` is true only
/// for `model_transport`: the harness auto-retry is already exhausted by
/// the time this reply exists, and a host retry is a fresh prompt, not an
/// idempotent replay — `session/prompt` persists the user row and
/// side-effecting tools may already have run, so a rate limit, an empty
/// balance, or a lost supervisor link must not be marked retryable. The
/// flag is advisory: the host's own retry policy decides.
fn turn_failure_error(id: &Value, failure: &str, details: &str) -> Value {
    let classification = pa_core::session_engine::error_classify::classify_error_message(failure);
    let context_overflow = pa_ai::utils::overflow::error_message_has_overflow(failure);
    let kind = if context_overflow {
        "context_limit"
    } else if classification.is_model_transport() {
        "model_transport"
    } else {
        classification.category
    };
    let category = if context_overflow {
        kind
    } else {
        classification.category
    };
    jsonrpc::error_response(
        id,
        jsonrpc::INTERNAL_ERROR,
        "Internal error",
        Some(&json!({
            "details": details,
            "kind": kind,
            "category": category,
            "retryable": kind == "model_transport",
        })),
    )
}

/// Two paths are the same cwd when their canonical forms match, or when they
/// are the same directory on disk (dev/inode) — the bind-mount and
/// case-normalized-FS cases a lexical comparison misses.
fn same_cwd(requested: &Path, actual: &Path) -> bool {
    let canonical = |path: &Path| -> PathBuf {
        std::fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf())
    };
    let requested = canonical(requested);
    let actual = canonical(actual);
    #[cfg(unix)]
    let same_directory = || {
        let identity = |path: &Path| -> Option<(u64, u64)> {
            use std::os::unix::fs::MetadataExt;
            let metadata = std::fs::metadata(path).ok()?;
            if metadata.dev() == 0 || metadata.ino() == 0 {
                return None;
            }
            Some((metadata.dev(), metadata.ino()))
        };
        matches!(
            (identity(&requested), identity(&actual)),
            (Some(left), Some(right)) if left == right
        )
    };
    #[cfg(not(unix))]
    let same_directory = || false;
    requested == actual || same_directory()
}
