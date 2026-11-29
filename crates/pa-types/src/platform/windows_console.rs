//! Enable VT processing before the TUI's raw ANSI mode writes, restoring
//! only the bit this module added on exit. Redirected stdout is untouched.
//! Rust std provides console-aware Unicode I/O;
//! changing console-wide codepages is unnecessary and affects other users
//! of the attached console. Pipes retain their ordinary byte I/O.
//! The FFI uses pinned Win32 constants without a windows-sys dependency.

/// The original output mode, used to restore only the VT bit we added.
#[cfg(windows)]
#[derive(Clone, Copy)]
struct OriginalConsole {
    output_mode: u32,
}

#[cfg(windows)]
static ORIGINAL: std::sync::OnceLock<OriginalConsole> = std::sync::OnceLock::new();

/// The kernel32 console surface, as a hand-declared extern wall (repo
/// policy: pinned constants and externs, no windows-sys dependency -
/// same policy as the named-pipe transport and the process wall).
#[cfg(windows)]
mod winapi {
    #![expect(
        non_snake_case,
        reason = "the Win32 header names stay verbatim: the pinned-constants wall mirrors them"
    )]

    use std::ffi::c_void;

    /// `winbase.h` `STD_OUTPUT_HANDLE`: the console output handle.
    const STD_OUTPUT_HANDLE: i32 = -11;
    /// `wincon.h` `ENABLE_VIRTUAL_TERMINAL_PROCESSING`: the console's VT
    /// parsing bit (0x4).
    const ENABLE_VIRTUAL_TERMINAL_PROCESSING: u32 = 0x0004;

    type Handle = *mut c_void;

    unsafe extern "system" {
        fn GetStdHandle(which: i32) -> Handle;
        fn GetConsoleMode(handle: Handle, mode: *mut u32) -> i32;
        fn SetConsoleMode(handle: Handle, mode: u32) -> i32;
    }

    /// The process's console output handle, null when none.
    pub(crate) fn stdout_handle() -> Handle {
        unsafe { GetStdHandle(STD_OUTPUT_HANDLE) }
    }

    /// The output handle's console mode; `None` when the handle is not a
    /// console (a redirect/pipe) - the console gate.
    pub(crate) fn output_mode(handle: Handle) -> Option<u32> {
        let mut mode = 0;
        let ok = unsafe { GetConsoleMode(handle, std::ptr::from_mut(&mut mode)) };
        (ok != 0).then_some(mode)
    }

    pub(crate) fn set_output_mode(handle: Handle, mode: u32) -> bool {
        unsafe { SetConsoleMode(handle, mode) != 0 }
    }

    pub(crate) const fn enable_vt() -> u32 {
        ENABLE_VIRTUAL_TERMINAL_PROCESSING
    }
}

/// Enable VT on attached stdout without changing console codepages.
/// Idempotent; a no-op for redirected stdout and non-Windows hosts.
pub fn init() {
    #[cfg(windows)]
    {
        let handle = winapi::stdout_handle();
        let Some(original_mode) = winapi::output_mode(handle) else {
            return;
        };
        let _ = ORIGINAL.set(OriginalConsole {
            output_mode: original_mode,
        });
        let _ = winapi::set_output_mode(handle, original_mode | winapi::enable_vt());
    }
}

/// Restore only the VT bit added by [`init`], preserving other mode bits.
/// Best-effort; a no-op when no console was prepared.
pub fn restore() {
    #[cfg(windows)]
    {
        let Some(original) = ORIGINAL.get() else {
            return;
        };
        let handle = winapi::stdout_handle();
        let Some(current) = winapi::output_mode(handle) else {
            return;
        };
        if current & winapi::enable_vt() != 0 && original.output_mode & winapi::enable_vt() == 0 {
            // Only the VT bit [`init`] added comes off: raw mode (an
            // input-handle state) and any other bit the exit funnel's own
            // restores own stay untouched.
            let _ = winapi::set_output_mode(handle, current & !winapi::enable_vt());
        }
    }
}
