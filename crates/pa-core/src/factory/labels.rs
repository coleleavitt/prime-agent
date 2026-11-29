//! Spawn labels: the sibling names a factory run's children carry.
//!
//! The supervisor requires unique sibling names (capped at 64 characters),
//! and one state's settled children stay registered for the run's life, so
//! every admission — re-entry, foreach fan-out, retry — needs a fresh,
//! readable, bounded label. The validator shares [`suffixed_spawn_form`] to
//! reject configured names that would collide with another state's
//! suffixed labels at write time.

use std::fmt::Write as _;

use sha2::{Digest, Sha256};

/// The host's cap on one spawn name; a configured inline subagent name is
/// bounded by it at write time.
pub const SUBAGENT_NAME_MAX_LENGTH: usize = 64;

/// The first `len` hex characters of the full text's SHA-256.
fn digest_prefix(text: &str, len: usize) -> String {
    let digest = Sha256::digest(text.as_bytes());
    let mut hex = String::with_capacity(digest.len() * 2);
    for byte in digest {
        let _ = write!(hex, "{byte:02x}");
    }
    hex.truncate(len);
    hex
}

/// The first `count` characters (code points, like a Python slice).
fn char_prefix(text: &str, count: usize) -> &str {
    match text.char_indices().nth(count) {
        Some((offset, _)) => &text[..offset],
        None => text,
    }
}

/// The generated sibling name for one spawned instance:
/// `sw-<state token>-<run prefix>[-i<instance>][-a<attempt>]`. A state id
/// longer than 20 characters is truncated and disambiguated with a 64-bit
/// digest of the full id, so two states sharing a prefix never collide and
/// the longest label stays under the host's cap.
#[must_use]
pub fn child_name(run_id: &str, state_id: &str, instance_index: i64, attempt: u32) -> String {
    let token = if state_id.chars().count() <= 20 {
        state_id.to_string()
    } else {
        format!(
            "{}-{}",
            char_prefix(state_id, 20),
            digest_prefix(state_id, 16)
        )
    };
    let mut parts = vec!["sw".to_string(), token, char_prefix(run_id, 6).to_string()];
    if instance_index >= 0 {
        parts.push(format!("i{instance_index}"));
    }
    if attempt > 1 {
        parts.push(format!("a{attempt}"));
    }
    parts.join("-")
}

/// The sibling label for one spawned instance: the state's configured
/// inline subagent name prefixed with the run's slug (`<run6>-name`, the
/// same slug the generated label carries), else the generated
/// [`child_name`]. Sibling names are per-parent-session and a parent
/// session outlives its runs, so a verbatim configured name would collide
/// with a prior run's still-registered children (upstream #3462's M1);
/// agents message the child by the label the run reports. Later instances
/// add `-i<n>`, retries `-a<n>`; a label that would exceed the cap shrinks
/// its prefixed base to a digest-suffixed token of it, so distinct names
/// stay distinct and every admission fits.
#[must_use]
pub fn spawn_label(
    configured: Option<&str>,
    run_id: &str,
    state_id: &str,
    instance_index: i64,
    attempt: u32,
) -> String {
    let Some(configured) = configured else {
        return child_name(run_id, state_id, instance_index, attempt);
    };
    let base = format!("{}-{configured}", char_prefix(run_id, 6));
    let base = base.as_str();
    let mut suffix = String::new();
    if instance_index > 0 {
        let _ = write!(suffix, "-i{instance_index}");
    }
    if attempt > 1 {
        let _ = write!(suffix, "-a{attempt}");
    }
    let base_len = base.chars().count();
    let suffix_len = suffix.chars().count();
    if base_len + suffix_len > SUBAGENT_NAME_MAX_LENGTH {
        let digest = digest_prefix(base, 16);
        let room = SUBAGENT_NAME_MAX_LENGTH.saturating_sub(suffix_len + digest.len() + 1);
        return format!("{}-{digest}{suffix}", char_prefix(base, room));
    }
    format!("{base}{suffix}")
}

/// Whether `candidate` is a spawn label `base` can produce: `base-i<n>`
/// (n >= 1) and `base-a<n>` (n >= 2) segments, in any combination. The
/// never-generated `-i0` and `-a1` do not count.
#[must_use]
pub fn suffixed_spawn_form(base: &str, candidate: &str) -> bool {
    let Some(remainder) = candidate
        .strip_prefix(base)
        .and_then(|rest| rest.strip_prefix('-'))
    else {
        return false;
    };
    for part in remainder.split('-') {
        let mut chars = part.chars();
        let Some(kind) = chars.next() else {
            return false;
        };
        let digits = chars.as_str();
        if digits.is_empty()
            || !(kind == 'i' || kind == 'a')
            || !digits.bytes().all(|byte| byte.is_ascii_digit())
        {
            return false;
        }
        // Digit runs compare by value; a run too long for u128 is huge.
        let value = digits.parse::<u128>().unwrap_or(u128::MAX);
        if (kind == 'i' && value < 1) || (kind == 'a' && value < 2) {
            return false;
        }
    }
    true
}
