//! Compartments: a session's context-manager state
//! (`session-artifacts/<id>/context/state.json`), its folded older history.
//! The most detailed tier of each compartment is the record's content, so
//! another session can search what this one folded away.

use std::path::Path;

use super::harness::session_project;
use crate::record::{MemoryRecord, Owner, Source};

/// The records of a session's compartment state (`body` is its document's
/// text; `path` is the context state file the document stands for).
pub(crate) fn records(
    agent_dir: &Path,
    path: &Path,
    session_id: &str,
    origin: &str,
    body: &str,
) -> Vec<MemoryRecord> {
    let Some(compartments) = compartments_of(body) else {
        return Vec::new();
    };
    let (project, slug) = session_project(agent_dir, session_id);
    compartment_records(
        &compartments,
        path,
        session_id,
        origin,
        project.as_deref(),
        slug,
    )
}

/// The `compartments` array of a state document; `None` when it has none.
fn compartments_of(body: &str) -> Option<Vec<serde_json::Value>> {
    let state: serde_json::Value = serde_json::from_str(body).ok()?;
    let compartments = state.get("compartments")?.as_array()?.clone();
    (!compartments.is_empty()).then_some(compartments)
}

fn compartment_records(
    compartments: &[serde_json::Value],
    path: &Path,
    session_id: &str,
    origin: &str,
    project: Option<&str>,
    slug: Option<String>,
) -> Vec<MemoryRecord> {
    compartments
        .iter()
        .filter_map(|compartment| {
            let tag = |name: &str| compartment.get(name).and_then(serde_json::Value::as_u64);
            let (start, end) = (tag("startTag")?, tag("endTag")?);
            let tiers = compartment.get("tiers")?.as_array()?;
            let content = tiers
                .iter()
                .filter_map(serde_json::Value::as_str)
                .map(str::trim)
                .find(|text| !text.is_empty())?
                .to_string();
            Some(MemoryRecord {
                key: format!("fold:{session_id}:{start}-{end}"),
                source: Source::Compartment,
                owner: Owner::Mirror,
                origin: origin.to_string(),
                memory_id: None,
                session_id: Some(session_id.to_string()),
                project: project.map(str::to_string),
                slug: slug.clone(),
                title: compartment
                    .get("title")
                    .and_then(serde_json::Value::as_str)
                    .unwrap_or("folded history")
                    .to_string(),
                content,
                path: path.display().to_string(),
                category: Some("compartment".to_string()),
                // The publish time, not the file's: a context state is
                // rewritten every request.
                updated_at: compartment
                    .get("createdMs")
                    .and_then(serde_json::Value::as_u64)
                    .map(pa_ledger::iso_from_millis)
                    .unwrap_or_default(),
                declared_superseded_by: None,
            })
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_most_detailed_tier_is_the_content() {
        let compartments: Vec<serde_json::Value> = serde_json::from_str(
            r#"[{"startKey": "u:1", "startTag": 3, "endTag": 30, "title": "Traced the lease",
                 "importance": 70, "tiers": ["", "  I traced the lease.  ", "", ""]}]"#,
        )
        .unwrap();
        let records = compartment_records(
            &compartments,
            Path::new("/state.json"),
            "s1",
            "origin",
            Some("git:abc"),
            Some("-work".to_string()),
        );
        assert_eq!(records.len(), 1);
        assert_eq!(records[0].key, "fold:s1:3-30");
        assert_eq!(records[0].source, Source::Compartment);
        assert_eq!(records[0].content, "I traced the lease.");
        assert_eq!(records[0].title, "Traced the lease");
        assert_eq!(records[0].project.as_deref(), Some("git:abc"));
        assert_eq!(records[0].category.as_deref(), Some("compartment"));
    }
}
