//! The fullscreen image-fallback guard (TS `withFullscreenImageFallback`):
//! the frame-composition seam that forces image components to their
//! textual fallback while a fullscreen frame repaints. The transcript's
//! tool-result image rows are always fallback-only metadata rows in this
//! port, so the guard is the composition boundary the cache keys and frame
//! sites share — kept for the TS parity contract. The presented-artifact
//! preview (`crate::inline_image`) does not follow it: it never rides the
//! cells (the image goes over reserved blank rows after the flush), and
//! its geometry must not change between the frame and the selection
//! passes that run under the guard.

use std::cell::Cell;

thread_local! {
    /// The fullscreen compose guard (TS module-level `fullscreenFallback`).
    static FULLSCREEN_FALLBACK: Cell<bool> = const { Cell::new(false) };
}

/// Run `render` with image graphics disabled (TS `withFullscreenImageFallback`):
/// the fullscreen frame composition forces every image to its textual
/// fallback. The previous state is restored even when `render` panics.
pub fn with_fullscreen_image_fallback<T>(render: impl FnOnce() -> T) -> T {
    FULLSCREEN_FALLBACK.with(|flag| {
        let previous = flag.get();
        flag.set(true);
        let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(render));
        flag.set(previous);
        match result {
            Ok(value) => value,
            Err(payload) => std::panic::resume_unwind(payload),
        }
    })
}

/// Whether image graphics are currently suppressed by the fullscreen compose guard.
pub fn fullscreen_image_fallback_active() -> bool {
    FULLSCREEN_FALLBACK.with(Cell::get)
}
