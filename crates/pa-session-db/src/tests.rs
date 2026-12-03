use std::io::Write as _;

use crate::{SessionDb, SyncKind, Verdict};

const HEADER: &str = r#"{"type":"session","version":3,"id":"sess-1","timestamp":"2026-01-01T00:00:00Z","cwd":"/w","git":{"branch":"main"}}"#;
const USER: &str = r#"{"type":"message","id":"a1","parentId":null,"timestamp":"2026-01-01T00:00:01Z","message":{"role":"user","content":"find the zebra_crossing bug"}}"#;
const ASSISTANT: &str = r#"{"type":"message","id":"a2","parentId":"a1","timestamp":"2026-01-01T00:00:02Z","message":{"role":"assistant","content":[{"type":"text","text":"the zebra is fixed"}]}}"#;

fn append(path: &std::path::Path, text: &str) {
    let mut file = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(path)
        .unwrap();
    file.write_all(text.as_bytes()).unwrap();
}

fn setup() -> (tempfile::TempDir, SessionDb, std::path::PathBuf) {
    let dir = tempfile::tempdir().unwrap();
    let db = SessionDb::open_at(&dir.path().join("sessions.db")).unwrap();
    let path = dir.path().join("s.jsonl");
    (dir, db, path)
}

#[test]
fn backfill_then_append_then_rewrite() {
    let (_dir, db, path) = setup();
    append(&path, &format!("{HEADER}\n{USER}\n"));
    let first = db.sync_file(&path).unwrap();
    assert_eq!((first.kind, first.entries_added), (SyncKind::Appended, 2));
    assert_eq!(db.sync_file(&path).unwrap().kind, SyncKind::Unchanged);

    append(&path, &format!("{ASSISTANT}\n"));
    let second = db.sync_file(&path).unwrap();
    assert_eq!((second.kind, second.entries_added), (SyncKind::Appended, 1));
    assert_eq!(db.verify_file(&path).unwrap(), Verdict::Identical);
    assert_eq!(db.status().unwrap().entries, 3);

    let hits = db.search("zebra", 10).unwrap();
    assert_eq!(hits.len(), 1);
    assert_eq!(hits[0].role.as_deref(), Some("assistant"));
    assert_eq!(hits[0].session_id.as_deref(), Some("sess-1"));
    assert_eq!(db.search("zebra_crossing", 10).unwrap().len(), 1);
    assert_eq!(db.find_session_path("sess").unwrap(), Some(path.clone()));

    // A rewrite in place (compaction, prune) is re-read from the start.
    std::fs::write(&path, format!("{HEADER}\n{ASSISTANT}\n")).unwrap();
    let third = db.sync_file(&path).unwrap();
    assert_eq!((third.kind, third.entries_added), (SyncKind::Reindexed, 2));
    assert_eq!(db.verify_file(&path).unwrap(), Verdict::Identical);
    assert!(db.search("crossing", 10).unwrap().is_empty());
}

#[test]
fn partial_last_line_waits_for_its_newline() {
    let (_dir, db, path) = setup();
    append(&path, &format!("{HEADER}\n{}", &USER[..40]));
    assert_eq!(db.sync_file(&path).unwrap().entries_added, 1);
    append(&path, &format!("{}\n", &USER[40..]));
    let outcome = db.sync_file(&path).unwrap();
    assert_eq!(outcome.entries_added, 1);
    assert_eq!(db.verify_file(&path).unwrap(), Verdict::Identical);
    assert_eq!(db.status().unwrap().entries, 2);
}

#[test]
fn odd_lines_round_trip() {
    let (_dir, db, path) = setup();
    append(&path, &format!("{HEADER}\n\nnot json\n{USER}"));
    db.sync_file(&path).unwrap();
    assert_eq!(db.verify_file(&path).unwrap(), Verdict::Identical);
}

#[test]
fn backfill_forgets_deleted_files() {
    let (dir, db, path) = setup();
    append(&path, &format!("{HEADER}\n{USER}\n"));
    let report = db.backfill(dir.path(), |_, _| {}).unwrap();
    assert_eq!((report.files, report.appended), (1, 1));
    std::fs::remove_file(&path).unwrap();
    let report = db.backfill(dir.path(), |_, _| {}).unwrap();
    assert_eq!(report.removed, 1);
    assert_eq!(db.status().unwrap().entries, 0);
    assert_eq!(db.status().unwrap().searchable_entries, 0);
}

#[test]
fn invalid_fts_syntax_falls_back_to_a_phrase() {
    let (_dir, db, path) = setup();
    append(&path, &format!("{HEADER}\n{USER}\n"));
    db.sync_file(&path).unwrap();
    assert_eq!(db.search("zebra_crossing AND (", 5).unwrap().len(), 0);
    assert_eq!(db.search("\"zebra_crossing\"", 5).unwrap().len(), 1);
}
