//! Image-marker handling for the input editor: pasted images appear as
//! `[image #N]` markers while the bytes are held in a registry keyed by
//! N. The markers present in the submitted text decide which images are
//! attached — deleting a marker drops its image; restoring it (undo,
//! history) brings it back while the bytes stay in the registry.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::LazyLock;

use fancy_regex::Regex;

static IMAGE_MARKER_REGEX: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"\[image #(\d+)\]").expect("valid marker regex"));

/// The marker text inserted into the editor for pasted image `id`.
pub fn format_image_marker(id: u64) -> String {
    format!("[image #{id}]")
}

/// Marker ids that appear in `text`, in order of appearance.
pub fn image_marker_ids(text: &str) -> Vec<u64> {
    IMAGE_MARKER_REGEX
        .captures_iter(text)
        .filter_map(|captures| {
            let captures = captures.ok()?;
            captures
                .get(1)?
                .as_str()
                .parse::<u64>()
                .ok()
                .filter(|id| *id < (1u64 << 53))
        })
        .collect()
}

/// Images from `pending` whose marker still appears in `text`, in paste
/// order (the map's insertion order). Each image is returned at most once
/// even if its marker is duplicated in the text.
pub fn collect_marked_images<'a, T>(
    pending: &'a BTreeMap<u64, T>,
    text: &str,
) -> Vec<(u64, &'a T)> {
    if pending.is_empty() {
        return Vec::new();
    }
    let present: BTreeSet<u64> = image_marker_ids(text).into_iter().collect();
    pending
        .iter()
        .filter(|(id, _)| present.contains(id))
        .map(|(id, image)| (*id, image))
        .collect()
}

/// The text without its image markers (the image-routing fallback's
/// send-text-only choice: the outgoing turn carries neither the marker
/// text nor the image bytes — submit collects images from the markers).
/// A marker and one flanking space go together, so a mid-sentence marker
/// leaves no gap.
pub fn strip_image_markers(text: &str) -> String {
    let mut stripped = text.to_string();
    for id in image_marker_ids(text) {
        let marker = format_image_marker(id);
        stripped = stripped
            .replace(&format!(" {marker} "), " ")
            .replace(&format!(" {marker}"), "")
            .replace(&format!("{marker} "), "")
            .replace(&marker, "");
    }
    stripped.trim().to_string()
}

/// Evict oldest entries (insertion order) from `images` until the total of
/// `size_of` is within `max_bytes`. Ids in `keep` are never evicted, so an
/// image whose marker is still live retains its bytes even if that holds
/// the total above the cap.
pub fn evict_images_to_budget<T>(
    images: &mut BTreeMap<u64, T>,
    size_of: impl Fn(&T) -> usize,
    max_bytes: usize,
    keep: &BTreeSet<u64>,
) {
    let mut total: usize = images.values().map(&size_of).sum();
    for key in images.keys().copied().collect::<Vec<_>>() {
        if total <= max_bytes {
            break;
        }
        if keep.contains(&key) {
            continue;
        }
        if let Some(value) = images.get(&key) {
            total = total.saturating_sub(size_of(value));
        }
        images.remove(&key);
    }
}
