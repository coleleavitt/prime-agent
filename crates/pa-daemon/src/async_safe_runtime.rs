//! A tokio runtime whose teardown never panics from an async context.

use std::ops::Deref;

/// A multi-thread tokio runtime that drops on a dedicated OS thread.
///
/// [`AgentSessionEngine`](crate::agent_engine::AgentSessionEngine) drops its private runtime
/// during worker teardown — often from inside an async context, where dropping a runtime
/// panics. The wrapper keeps the inner runtime usable via `Deref` but moves the drop onto
/// a fresh OS thread.
pub(crate) struct AsyncSafeRuntime {
    runtime: Option<tokio::runtime::Runtime>,
}

impl AsyncSafeRuntime {
    /// Build the engine's multi-thread runtime.
    pub(crate) fn new_multi_thread() -> anyhow::Result<Self> {
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .enable_all()
            .build()?;
        Ok(Self {
            runtime: Some(runtime),
        })
    }
}

impl Deref for AsyncSafeRuntime {
    type Target = tokio::runtime::Runtime;

    fn deref(&self) -> &Self::Target {
        self.runtime.as_ref().expect("engine runtime present")
    }
}

impl Drop for AsyncSafeRuntime {
    fn drop(&mut self) {
        if let Some(runtime) = self.runtime.take() {
            // Dropping a runtime blocks until its workers drain; that is illegal on an
            // async thread, so the shutdown rides a fresh OS thread.
            std::thread::Builder::new()
                .name("engine-runtime-drop".to_string())
                .spawn(move || drop(runtime))
                .ok();
        }
    }
}
