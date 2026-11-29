//! Rename-onto-destination with a bounded Windows retry.
//!
//! Windows raises transient EPERM/EACCES/EBUSY when the rename destination
//! is held open (antivirus, search indexer); Unix never retries.

use std::path::Path;
use std::time::Duration;
use std::{fs, io, thread};

/// Total attempts before a transient rename failure surfaces.
const WIN32_RENAME_ATTEMPTS: u32 = 5;

/// Destination-busy failure classes that deserve a retry.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum RenameFailure {
    /// The access-denied family: std decodes it to `PermissionDenied`
    /// (libuv surfaces the same codes as EPERM/EACCES).
    AccessDenied,
    /// The destination is held with sharing restrictions: libuv EBUSY.
    Busy,
    /// Any other failure: surface immediately.
    Fatal,
}

/// Whether a failed rename deserves another attempt on the given platform;
/// `None` means the error surfaces. Attempts are 1-based.
pub(crate) fn retry_delay_ms(
    platform_windows: bool,
    failure: RenameFailure,
    attempt: u32,
) -> Option<u64> {
    if !platform_windows || failure == RenameFailure::Fatal || attempt >= WIN32_RENAME_ATTEMPTS {
        return None;
    }
    Some(10 * u64::from(attempt))
}

/// Classify a rename failure by its decoded kind and raw OS error code
/// (TS `renameOntoSync` decodes on every platform): classification runs
/// everywhere; `retry_delay_ms` gates retries to win32, so Unix EPERM/EACCES
/// still surface immediately there.
fn classify_kind(kind: io::ErrorKind, raw_os_error: Option<i32>) -> RenameFailure {
    // ERROR_SHARING_VIOLATION / ERROR_LOCK_VIOLATION (libuv EBUSY) stay
    // raw in std; the rest decodes to PermissionDenied.
    if matches!(raw_os_error, Some(32 | 33)) {
        return RenameFailure::Busy;
    }
    if kind == io::ErrorKind::PermissionDenied {
        return RenameFailure::AccessDenied;
    }
    RenameFailure::Fatal
}

fn classify(error: &io::Error) -> RenameFailure {
    classify_kind(error.kind(), error.raw_os_error())
}

/// Rename `from` onto `to`, replacing an existing destination.
///
/// On Windows, retries destination-busy failures (EPERM/EACCES/EBUSY) up to
/// [`WIN32_RENAME_ATTEMPTS`] total attempts; every other failure - and every
/// failure on Unix - surfaces immediately.
///
/// # Errors
///
/// Returns the underlying `std::fs::rename` error (the final retry's error on Windows).
pub fn rename_onto(from: &Path, to: &Path) -> io::Result<()> {
    let platform_windows = cfg!(windows);
    let mut attempt = 1;
    loop {
        match fs::rename(from, to) {
            Ok(()) => return Ok(()),
            Err(error) => match retry_delay_ms(platform_windows, classify(&error), attempt) {
                Some(delay) => {
                    thread::sleep(Duration::from_millis(delay));
                    attempt += 1;
                }
                None => return Err(error),
            },
        }
    }
}
