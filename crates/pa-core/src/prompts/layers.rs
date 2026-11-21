//! Static system-prompt layers assembled into the cache-stable prefix. Layers must never
//! contain session-specific values (the cache-safety guard test pins the boundary).
//!
//! A layer file may mark root-only text: the lines between a [`ROOT_ONLY_START`] line and a
//! [`ROOT_ONLY_END`] line reach root sessions only. A child agent (`depth > 0`) reads the
//! layer without them, plus the [`CHILD_LAYER`]. The marker lines themselves reach no prompt,
//! so a root session's prompt is the layer text without its marker lines.

pub const CORE_LAYER: &str = include_str!("layers/core.md");
pub const USAGE_LAYER: &str = include_str!("layers/usage.md");
pub const OPINIONATED_LAYER: &str = include_str!("layers/opinionated.md");
/// The layer only child agents read: how a subagent works and reports.
pub const CHILD_LAYER: &str = include_str!("layers/child.md");

/// The line that opens a root-only region of a layer file.
pub const ROOT_ONLY_START: &str = "<!-- root-only -->";
/// The line that closes a root-only region.
pub const ROOT_ONLY_END: &str = "<!-- /root-only -->";

/// Who reads a layer: the root session, or a child agent.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LayerAudience {
    Root,
    Child,
}

/// `layer` as `audience` reads it: the marker lines dropped, and for a child the root-only
/// regions too. The result is trimmed like every layer segment.
#[must_use]
pub fn layer_for(layer: &str, audience: LayerAudience) -> String {
    let mut kept: Vec<&str> = Vec::new();
    let mut root_only = false;
    for line in layer.lines() {
        match line.trim_end() {
            ROOT_ONLY_START => root_only = true,
            ROOT_ONLY_END => root_only = false,
            _ if root_only && audience == LayerAudience::Child => {}
            _ => kept.push(line),
        }
    }
    kept.join("\n").trim().to_string()
}

/// Source file of one layer (breakdown provenance).
#[must_use]
pub fn layer_source(name: &str) -> Option<&'static str> {
    match name {
        "core" => Some("prompts/layers/core.md"),
        "usage" => Some("prompts/layers/usage.md"),
        "child" => Some("prompts/layers/child.md"),
        "opinionated" => Some("prompts/layers/opinionated.md"),
        "model-prompts" => Some("prompts/layers/model_prompts.toml"),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn root_only_regions_reach_the_root_without_their_markers() {
        let layer = "a\n<!-- root-only -->\nb\nc\n<!-- /root-only -->\nd\n";
        assert_eq!(
            [
                layer_for(layer, LayerAudience::Root),
                layer_for(layer, LayerAudience::Child)
            ],
            ["a\nb\nc\nd".to_string(), "a\nd".to_string()]
        );
    }

    /// Every region a layer opens is closed, and none nests: an unclosed
    /// marker would drop the rest of the layer from every child prompt.
    #[test]
    fn the_layers_root_only_markers_are_balanced() {
        for (name, layer) in [
            ("core", CORE_LAYER),
            ("usage", USAGE_LAYER),
            ("child", CHILD_LAYER),
            ("opinionated", OPINIONATED_LAYER),
        ] {
            let mut open = false;
            for line in layer.lines().map(str::trim_end) {
                if line == ROOT_ONLY_START {
                    assert!(!open, "{name}: nested root-only region");
                    open = true;
                } else if line == ROOT_ONLY_END {
                    assert!(open, "{name}: root-only end without a start");
                    open = false;
                }
            }
            assert!(!open, "{name}: unclosed root-only region");
        }
    }
}
