//! Headless e2e for the opt-in inline render mode (`docs/tui-inline-mode.md`): with
//! `terminal.inlineMode` on, the headless capture models the terminal as the scrollback the
//! surface committed plus the live region below it, so a duplicated or lost commit shows in the
//! frames.
#![cfg(unix)]
#![warn(clippy::allow_attributes_without_reason)]

mod support;

use std::sync::Arc;

use anyhow::Result;
use pa_tui::interactive::{HeadlessPlan, HeadlessStep, InteractiveOptions, SessionSelection};
use serde_json::json;
use support::{
    MockSupervisor,
    Request,
    attach_response,
    options,
    run_headless,
    serve_connection,
    session_stats_response,
    write_json,
};

/// The client settings of an inline run: every getter at its default, `inlineMode` on.
struct InlineSettings;

impl pa_tui::client_settings::ClientSettings for InlineSettings {
    fn inline_mode(&self) -> bool {
        true
    }
    fn compaction_threshold_percent(&self) -> f64 {
        95.0
    }
    fn set_compaction_threshold_percent(&self, _percent: f64) -> Result<()> {
        Ok(())
    }

    fn theme(&self) -> Option<String> {
        None
    }
    fn image_model(&self) -> Option<String> {
        None
    }
    fn default_service_tier(&self) -> String {
        "default".to_string()
    }
    fn set_default_service_tier(&self, _tier: &str) -> Result<()> {
        Ok(())
    }
    fn set_theme(&self, _theme: &str) -> Result<()> {
        Ok(())
    }
    fn show_images(&self) -> bool {
        true
    }
    fn set_show_images(&self, _enabled: bool) -> Result<()> {
        Ok(())
    }
    fn clear_on_shrink(&self) -> bool {
        false
    }
    fn set_clear_on_shrink(&self, _enabled: bool) -> Result<()> {
        Ok(())
    }
    fn show_terminal_progress(&self) -> bool {
        false
    }
    fn set_show_terminal_progress(&self, _enabled: bool) -> Result<()> {
        Ok(())
    }
    fn image_auto_resize(&self) -> bool {
        true
    }
    fn set_image_auto_resize(&self, _enabled: bool) -> Result<()> {
        Ok(())
    }
    fn block_images(&self) -> bool {
        false
    }
    fn set_block_images(&self, _blocked: bool) -> Result<()> {
        Ok(())
    }
    fn enable_skill_commands(&self) -> bool {
        true
    }
    fn set_enable_skill_commands(&self, _enabled: bool) -> Result<()> {
        Ok(())
    }
    fn enable_builtin_skills(&self) -> bool {
        true
    }
    fn set_enable_builtin_skills(&self, _enabled: bool) -> Result<()> {
        Ok(())
    }
    fn show_hardware_cursor(&self) -> bool {
        false
    }
    fn set_show_hardware_cursor(&self, _enabled: bool) -> Result<()> {
        Ok(())
    }
    fn editor_padding_x(&self) -> u64 {
        0
    }
    fn set_editor_padding_x(&self, _padding: u64) -> Result<()> {
        Ok(())
    }
    fn autocomplete_max_visible(&self) -> u64 {
        5
    }
    fn set_autocomplete_max_visible(&self, _max_visible: u64) -> Result<()> {
        Ok(())
    }
    fn quiet_startup(&self) -> bool {
        false
    }
    fn set_quiet_startup(&self, _quiet: bool) -> Result<()> {
        Ok(())
    }
    fn idle_eviction_minutes(&self) -> String {
        "90".to_string()
    }
    fn set_idle_eviction_minutes(&self, _value: &str) -> Result<()> {
        Ok(())
    }
    fn mermaid_rendering_mode(&self) -> String {
        "streaming".to_string()
    }
    fn set_mermaid_rendering_mode(&self, _mode: &str) -> Result<()> {
        Ok(())
    }
    fn tree_filter_mode(&self) -> String {
        "user-only".to_string()
    }
    fn set_tree_filter_mode(&self, _mode: &str) -> Result<()> {
        Ok(())
    }
    fn chat_detail(&self) -> String {
        "overview".to_string()
    }
    fn set_chat_detail(&self, _detail: &str) -> Result<()> {
        Ok(())
    }
    fn factory_enabled(&self) -> bool {
        false
    }
    fn set_factory_enabled(&self, _enabled: bool) -> Result<()> {
        Ok(())
    }
    fn warnings_anthropic_extra_usage(&self) -> bool {
        true
    }
    fn set_warnings_anthropic_extra_usage(&self, _enabled: bool) -> Result<()> {
        Ok(())
    }
    fn update_channel(&self) -> Option<String> {
        None
    }
    fn set_update_channel(&self, _channel: &str) -> Result<()> {
        Ok(())
    }
    fn telemetry_status(&self) -> String {
        String::new()
    }
    fn set_telemetry_enabled(&self, _enabled: bool) -> Result<String> {
        Ok(String::new())
    }
    fn effective_update_channel(&self, version: &str) -> String {
        if version.contains("-beta") {
            "nightly".to_string()
        } else {
            "stable".to_string()
        }
    }
}

impl MockSupervisor {
    /// Serve one connection: the attach carries a settled two-turn exchange.
    fn serve_history(self) {
        let (stream, _) = self.listener.accept().expect("accept");
        serve_connection(stream, &[], |writer, Request { id, kind, .. }| {
            match kind {
                "attach" => {
                    let mut response = attach_response(id, "inline probe");
                    response["data"]["snapshot"]["state"]["model"] = json!("faux-1");
                    let mut messages = vec![
                        json!({ "role": "user", "content": "first question", "timestamp": 1 }),
                        json!({ "role": "assistant", "content": "first answer", "provider": "scripted", "model": "faux-1", "timestamp": 2 }),
                    ];
                    // Filler turns push the transcript past one screen: the fullscreen window
                    // could not show the first exchange, the scrollback keeps it.
                    for turn in 0..EXTRA_TURNS {
                        messages.push(json!({ "role": "user", "content": format!("filler {turn}"), "timestamp": 10 + 2 * turn }));
                        messages.push(json!({ "role": "assistant", "content": format!("filler reply {turn}"), "provider": "scripted", "model": "faux-1", "timestamp": 11 + 2 * turn }));
                    }
                    messages.push(
                        json!({ "role": "user", "content": "second question", "timestamp": 100 }),
                    );
                    messages.push(json!({ "role": "assistant", "content": "second answer", "provider": "scripted", "model": "faux-1", "timestamp": 101 }));
                    response["data"]["snapshot"]["messages"] = json!(messages);
                    write_json(writer, &response);
                }
                "get_session_stats" => write_json(writer, &session_stats_response(id)),
                _ => return false,
            }
            true
        });
    }
}

/// Filler exchanges between the first and the last: together they outgrow the 20-row screen.
const EXTRA_TURNS: usize = 8;

fn occurrences(frame: &str, needle: &str) -> usize {
    frame.lines().filter(|line| line.contains(needle)).count()
}

/// A resumed session's history reaches the scrollback once at attach, in order; the redraws
/// that follow (typing into the editor, the idle ticks) never commit it again, and the live
/// region below keeps the editor.
#[test]
fn resumed_history_is_committed_once_and_typing_never_recommits_it() {
    let outcome = run_headless(
        HeadlessPlan {
            steps: vec![
                HeadlessStep::WaitRender {
                    needle: "second answer".to_string(),
                    timeout_ms: 10_000,
                },
                HeadlessStep::Type("draft one".to_string()),
                HeadlessStep::WaitRender {
                    needle: "draft one".to_string(),
                    timeout_ms: 10_000,
                },
                HeadlessStep::Type(" more".to_string()),
                HeadlessStep::WaitRender {
                    needle: "draft one more".to_string(),
                    timeout_ms: 10_000,
                },
            ],
            width: 80,
            height: 20,
        },
        |socket| InteractiveOptions {
            session: SessionSelection::Attach("s1".to_string()),
            client_settings: Some(Arc::new(InlineSettings)),
            ..options(socket)
        },
        |socket| {
            let supervisor = MockSupervisor::bind(socket);
            move || supervisor.serve_history()
        },
    );
    let last = outcome.frames.last().expect("frames were captured");
    for needle in [
        "first question",
        "first answer",
        "second question",
        "second answer",
    ] {
        assert_eq!(
            occurrences(last, needle),
            1,
            "{needle:?} is in the scrollback exactly once:\n{last}"
        );
    }
    let order: Vec<usize> = [
        "first question",
        "first answer",
        "second question",
        "second answer",
    ]
    .iter()
    .map(|needle| last.find(needle).expect("present"))
    .collect();
    assert!(
        order.windows(2).all(|pair| pair[0] < pair[1]),
        "transcript order:\n{last}"
    );
    assert!(
        last.contains("draft one more"),
        "the editor stays live:\n{last}"
    );
    assert!(
        last.lines().count() > 20,
        "the scrollback holds more than one screen (the fullscreen window would not):\n{last}"
    );
    for turn in 0..EXTRA_TURNS {
        assert_eq!(
            occurrences(last, &format!("filler reply {turn}")),
            1,
            "{last}"
        );
    }
    // No frame ever holds a duplicate: the scrollback model only grows by new entries.
    for frame in &outcome.frames {
        assert!(
            occurrences(frame, "first question") <= 1,
            "a frame duplicated the history:\n{frame}"
        );
    }
}
