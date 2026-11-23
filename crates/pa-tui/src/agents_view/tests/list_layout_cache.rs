//! The list layout cache (sections, status rows, column widths, row-to-display
//! ranges): a render reuses it until the roster rebuilds or the width or the
//! ranked mode changes, and a reused layout paints exactly what a fresh view
//! over the same roster paints.

use super::*;

fn summary_with_status(id: &str, line: Option<&str>) -> serde_json::Value {
    let mut summary = parent_summary(id);
    if let Some(line) = line {
        summary["featureStatus"] =
            serde_json::json!({ "ravo": { "line": line, "status": { "phase": "running" } } });
    }
    summary
}

fn roster(statuses: &[(&str, &str, Option<&str>)]) -> Vec<serde_json::Value> {
    statuses
        .iter()
        .map(|(id, status, line)| roster_entry(id, status, &summary_with_status(id, *line)))
        .collect()
}

fn frame(mode: &mut AgentsViewMode, width: usize, height: usize) -> Vec<String> {
    let (lines, _) = mode.render_frame(width, height);
    lines.iter().map(flat).collect()
}

/// Moving the selection reuses the layout; a width change or a ranked query
/// rebuilds it.
#[test]
fn renders_reuse_the_layout_until_width_or_ranking_changes() {
    let mut mode = fresh_mode(roster(&[
        ("a1", "running", Some("ravo: checking")),
        ("b2", "idle", None),
        ("c3", "idle", None),
    ]));
    frame(&mut mode, 100, 20);
    let first = mode
        .list_layout_identity()
        .expect("the render cached a layout");
    mode.move_selection(1);
    frame(&mut mode, 100, 20);
    assert_eq!(
        mode.list_layout_identity(),
        Some(first),
        "a selection move reuses the layout"
    );

    frame(&mut mode, 80, 20);
    let narrow = mode.list_layout_identity().expect("layout");
    assert_ne!(narrow, first, "a width change rebuilds the layout");

    mode.query = "b2".to_string();
    frame(&mut mode, 80, 20);
    assert_ne!(
        mode.list_layout_identity(),
        Some(narrow),
        "a ranked query rebuilds the layout"
    );
}

/// A roster rebuild that keeps the row count but changes a row's status
/// line drops the cached layout: the frame equals a fresh view's.
#[test]
fn a_same_length_roster_rebuild_invalidates_the_layout() {
    let mut mode = fresh_mode(roster(&[("a1", "idle", None), ("b2", "idle", None)]));
    let before = frame(&mut mode, 100, 20);
    mode.roster = roster(&[
        ("a1", "idle", Some("ravo: new line")),
        ("b2", "running", None),
    ]);
    mode.rebuild_rows();
    assert_eq!(
        mode.list_layout_identity(),
        None,
        "the rebuild dropped the layout"
    );
    let after = frame(&mut mode, 100, 20);
    assert_ne!(after, before);
    assert!(
        after.iter().any(|line| line.contains("ravo: new line")),
        "{after:#?}"
    );
    let mut fresh = fresh_mode(mode.roster.clone());
    fresh.selected = mode.selected;
    assert_eq!(after, frame(&mut fresh, 100, 20));
}

/// At every height, down to one row, and at every selection, the cached
/// layout clips and maps clicks exactly as a view rendering for the first
/// time does.
#[test]
fn a_reused_layout_paints_and_clicks_like_a_fresh_view_at_every_height() {
    let entries = roster(&[
        ("a1", "running", Some("ravo: one")),
        ("b2", "running", None),
        ("c3", "idle", Some("ravo: three")),
        ("d4", "idle", None),
        ("e5", "idle", None),
    ]);
    let mut cached = fresh_mode(entries.clone());
    for height in 1..=12 {
        for selected in 0..cached.rows.len() {
            cached.selected = selected;
            let painted = frame(&mut cached, 90, height);
            let mut fresh = fresh_mode(entries.clone());
            fresh.selected = selected;
            assert_eq!(
                painted,
                frame(&mut fresh, 90, height),
                "height {height}, selected {selected}"
            );
            assert_eq!(
                cached.click_rows, fresh.click_rows,
                "height {height}, selected {selected}"
            );
        }
    }
}
