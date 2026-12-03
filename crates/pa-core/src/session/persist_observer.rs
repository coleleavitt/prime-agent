//! The session-persist observer seam: one process-wide callback told the
//! path of a session file after every durable write to it (an append or a
//! wholesale rewrite), so a derived store (the session database) can follow
//! the file without the writers knowing it exists.
//!
//! Nothing is installed in the native product. The callback must return
//! quickly and never block on I/O: it runs on the writer's thread.

use std::path::Path;
use std::sync::OnceLock;

type Observer = Box<dyn Fn(&Path) + Send + Sync>;

static OBSERVER: OnceLock<Observer> = OnceLock::new();

/// Installs the process's observer, once; a later call is ignored and returns `false`.
pub fn install(observer: Box<dyn Fn(&Path) + Send + Sync>) -> bool {
    OBSERVER.set(observer).is_ok()
}

/// Reports that `session_file` was written.
pub fn notify(session_file: &Path) {
    if let Some(observer) = OBSERVER.get() {
        observer(session_file);
    }
}
