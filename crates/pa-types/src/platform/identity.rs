//! Filesystem identity of a daemon socket endpoint: a ticket or stale-file check must prove the
//! file at a socket path is the same object it was when recorded (dev + ino survive path rewrites
//! and pid reuse). `None` where the platform keeps no file (Windows named pipes).

use std::path::Path;

use crate::daemon::SocketIdentity;

/// Stat the endpoint's filesystem identity (dev + ino); Unix sockets only
/// (named pipes have no file to stat).
#[cfg(unix)]
#[must_use]
pub fn socket_identity(path: &Path) -> Option<SocketIdentity> {
    use std::os::unix::fs::MetadataExt;
    let metadata = std::fs::symlink_metadata(path).ok()?;
    Some(SocketIdentity {
        dev: metadata.dev(),
        ino: metadata.ino(),
    })
}

#[cfg(not(unix))]
#[must_use]
pub fn socket_identity(_path: &Path) -> Option<SocketIdentity> {
    None
}
