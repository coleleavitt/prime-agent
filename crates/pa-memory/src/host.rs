//! Host requests for `rlm.memory.*` over the memory database: seven thin
//! wrappers over [`MemoryDb`]'s tree operations, one tree per request's
//! `scope`. The Python side exposes each as a function; the kernel sends
//! `memory.<op>` and the handler returns the op's payload. A `MemoryError`
//! comes back as `{"error": <message>, "code": <stable>}` for the kernel to
//! raise as `ValueError`; an infrastructure failure stays an error
//! (`RuntimeError`). The JSON shapes match `pa_core::memory::host`.

use std::sync::Arc;

use pa_core::kernel::shared::{HostRequestHandlers, HostRequestPayload, host_handler};
use pa_core::memory::{MEMORY_HOST_REQUESTS, MemoryError, MemoryPath};
use serde_json::{Value, json};

use crate::MemoryDb;
use crate::tree::{TreeEntry, TreeHit, TreeScope};

const DEFAULT_SEARCH_LIMIT: usize = 100;
const MAX_SEARCH_LIMIT: usize = 500;

/// Register the `memory.*` handlers against `db`. `project` is the session's
/// project slug (its auto-memory directory's name), when the session has
/// project memory; without it a `"project"` scope is refused.
pub fn register_host_handlers(
    handlers: &mut HostRequestHandlers,
    db: Arc<MemoryDb>,
    project: Option<String>,
) {
    let project = Arc::new(project);
    for &name in MEMORY_HOST_REQUESTS {
        let db = db.clone();
        let project = project.clone();
        handlers.register(
            name,
            host_handler(move |payload| {
                let db = db.clone();
                let project = project.clone();
                async move {
                    tokio::task::spawn_blocking(move || {
                        dispatch(name, &db, project.as_deref(), &payload)
                    })
                    .await?
                }
            }),
        );
    }
}

/// One operation on the tree a request's scope names.
type Operation = fn(&MemoryDb, &TreeScope, &Value) -> Result<Value, MemoryError>;

fn operation(request: &str) -> Option<Operation> {
    match request {
        "memory.read" => Some(read),
        "memory.write" => Some(write),
        "memory.append" => Some(append),
        "memory.str_replace" => Some(str_replace),
        "memory.delete" => Some(delete),
        "memory.list" => Some(list),
        "memory.search" => Some(search),
        _ => None,
    }
}

fn dispatch(
    request: &str,
    db: &MemoryDb,
    project: Option<&str>,
    payload: &HostRequestPayload,
) -> anyhow::Result<Value> {
    let Some(operation) = operation(request) else {
        return Err(anyhow::anyhow!(
            "memory host request: unknown operation `{request}`"
        ));
    };
    let outcome =
        scope_of(&payload.data, project).and_then(|scope| operation(db, &scope, &payload.data));
    match outcome {
        Ok(value) => Ok(value),
        Err(error) => Ok(json!({
            "error": error.to_string(),
            "code": error.code(),
        })),
    }
}

/// The tree a request's `scope` names. Absent or null is `"personal"`; a
/// `"project"` request without a project, and any other scope, is refused.
fn scope_of(data: &Value, project: Option<&str>) -> Result<TreeScope, MemoryError> {
    let scope = match data.get("scope") {
        None | Some(Value::Null) => "personal",
        Some(Value::String(name)) => name.as_str(),
        Some(other) => {
            return Err(MemoryError::InvalidScope {
                reason: format!("scope must be a string, got {other}"),
            });
        }
    };
    match scope {
        "personal" => Ok(TreeScope::Personal),
        "project" => project
            .map(|slug| TreeScope::Project(slug.to_string()))
            .ok_or_else(|| MemoryError::InvalidScope {
                reason: "this session has no project memory".to_string(),
            }),
        other => Err(MemoryError::InvalidScope {
            reason: format!("`{other}` is not a scope; use \"personal\" or \"project\""),
        }),
    }
}

fn read(db: &MemoryDb, scope: &TreeScope, data: &Value) -> Result<Value, MemoryError> {
    let path = memory_path(data)?;
    let content = db.tree_read(scope, &path)?;
    Ok(json!({ "content": content }))
}

fn write(db: &MemoryDb, scope: &TreeScope, data: &Value) -> Result<Value, MemoryError> {
    let path = memory_path(data)?;
    let content = content_field(data)?;
    db.tree_write(scope, &path, content)?;
    Ok(json!({ "bytes": content.len() }))
}

fn append(db: &MemoryDb, scope: &TreeScope, data: &Value) -> Result<Value, MemoryError> {
    let path = memory_path(data)?;
    let content = content_field(data)?;
    db.tree_append(scope, &path, content)?;
    Ok(json!({ "bytes": content.len() }))
}

fn str_replace(db: &MemoryDb, scope: &TreeScope, data: &Value) -> Result<Value, MemoryError> {
    let path = memory_path(data)?;
    let old = string_field(data, "old")?;
    let new = string_field(data, "new")?;
    db.tree_str_replace(scope, &path, old, new)?;
    Ok(json!({ "replaced": true }))
}

fn delete(db: &MemoryDb, scope: &TreeScope, data: &Value) -> Result<Value, MemoryError> {
    let path = memory_path(data)?;
    db.tree_delete(scope, &path)?;
    Ok(json!({ "deleted": true }))
}

fn list(db: &MemoryDb, scope: &TreeScope, data: &Value) -> Result<Value, MemoryError> {
    let prefix = match data.get("prefix").and_then(Value::as_str) {
        Some(prefix) if !prefix.is_empty() => Some(MemoryPath::parse(prefix)?),
        _ => None,
    };
    let entries = db.tree_list(scope, prefix.as_ref())?;
    Ok(json!({ "entries": entries.iter().map(list_entry_json).collect::<Vec<_>>() }))
}

fn search(db: &MemoryDb, scope: &TreeScope, data: &Value) -> Result<Value, MemoryError> {
    let query = string_field(data, "query")?;
    let limit = data
        .get("limit")
        .and_then(Value::as_u64)
        .map_or(DEFAULT_SEARCH_LIMIT, |value| {
            value.min(MAX_SEARCH_LIMIT as u64) as usize
        });
    let hits = db.tree_search(scope, query, limit)?;
    Ok(json!({ "hits": hits.iter().map(search_hit_json).collect::<Vec<_>>() }))
}

fn memory_path(data: &Value) -> Result<MemoryPath, MemoryError> {
    let raw = string_field(data, "path")?;
    Ok(MemoryPath::parse(raw)?)
}

fn string_field<'a>(data: &'a Value, key: &str) -> Result<&'a str, MemoryError> {
    data.get(key)
        .and_then(Value::as_str)
        .ok_or_else(|| MemoryError::Io(std::io::Error::other(format!("missing `{key}` string"))))
}

fn content_field(data: &Value) -> Result<&str, MemoryError> {
    data.get("content")
        .and_then(Value::as_str)
        .ok_or_else(|| MemoryError::Io(std::io::Error::other("missing `content` string")))
}

fn list_entry_json(entry: &TreeEntry) -> Value {
    let mut map = json!({
        "path": entry.path,
        "size": entry.size,
    });
    if let Some(modified) = entry.modified_unix {
        map["modified_unix"] = json!(modified);
    }
    map
}

fn search_hit_json(hit: &TreeHit) -> Value {
    json!({
        "path": hit.path,
        "line_number": hit.line_number,
        "line": hit.line,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn db() -> (tempfile::TempDir, MemoryDb) {
        let dir = tempfile::tempdir().unwrap();
        let db = MemoryDb::open_at(&dir.path().join("memory.db")).unwrap();
        (dir, db)
    }

    fn payload(data: Value) -> HostRequestPayload {
        HostRequestPayload { data }
    }

    #[test]
    fn write_then_read_through_the_json_surface() {
        let (_dir, db) = db();
        let reply = write(
            &db,
            &TreeScope::Personal,
            &json!({"path": "hello.md", "content": "hi"}),
        )
        .unwrap();
        assert_eq!(reply["bytes"], json!(2));
        let reply = read(&db, &TreeScope::Personal, &json!({"path": "hello.md"})).unwrap();
        assert_eq!(reply["content"], json!("hi"));
    }

    #[test]
    fn invalid_path_surfaces_the_stable_code() {
        let (_dir, db) = db();
        let outcome = dispatch(
            "memory.write",
            &db,
            None,
            &payload(json!({"path": "../escape", "content": "x"})),
        )
        .unwrap();
        assert_eq!(outcome["code"], json!("invalid_path"));
    }

    #[test]
    fn unknown_op_is_an_infra_error() {
        let (_dir, db) = db();
        let outcome = dispatch("memory.unknown", &db, None, &payload(json!({})));
        assert!(outcome.is_err());
    }

    #[test]
    fn missing_entry_surfaces_not_found_as_a_reply() {
        let (_dir, db) = db();
        let outcome = dispatch(
            "memory.read",
            &db,
            None,
            &payload(json!({"path": "absent.md"})),
        )
        .unwrap();
        assert_eq!(outcome["code"], json!("not_found"));
    }

    #[test]
    fn list_returns_entries_with_sizes() {
        let (_dir, db) = db();
        db.tree_write(
            &TreeScope::Personal,
            &MemoryPath::parse("one.md").unwrap(),
            "hello",
        )
        .unwrap();
        let reply = list(&db, &TreeScope::Personal, &json!({})).unwrap();
        let entries = reply["entries"].as_array().unwrap();
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0]["path"], json!("one.md"));
        assert_eq!(entries[0]["size"], json!(5));
    }

    #[test]
    fn search_returns_line_hits() {
        let (_dir, db) = db();
        db.tree_write(
            &TreeScope::Personal,
            &MemoryPath::parse("t.md").unwrap(),
            "line a\nline b\nline a\n",
        )
        .unwrap();
        let reply = search(&db, &TreeScope::Personal, &json!({"query": "line a"})).unwrap();
        let hits = reply["hits"].as_array().unwrap();
        assert_eq!(hits.len(), 2);
    }

    #[test]
    fn a_missing_scope_is_personal_and_project_is_its_own_tree() {
        let (_dir, db) = db();
        dispatch(
            "memory.write",
            &db,
            Some("-p"),
            &payload(json!({"path": "n.md", "content": "personal"})),
        )
        .unwrap();
        dispatch(
            "memory.write",
            &db,
            Some("-p"),
            &payload(json!({"path": "n.md", "content": "project", "scope": "project"})),
        )
        .unwrap();
        let personal = dispatch(
            "memory.read",
            &db,
            Some("-p"),
            &payload(json!({"path": "n.md"})),
        )
        .unwrap();
        assert_eq!(personal["content"], json!("personal"));
        let project = dispatch(
            "memory.read",
            &db,
            Some("-p"),
            &payload(json!({"path": "n.md", "scope": "project"})),
        )
        .unwrap();
        assert_eq!(project["content"], json!("project"));
    }

    #[test]
    fn project_without_a_project_is_invalid_scope() {
        let (_dir, db) = db();
        let outcome = dispatch(
            "memory.list",
            &db,
            None,
            &payload(json!({"scope": "project"})),
        )
        .unwrap();
        assert_eq!(outcome["code"], json!("invalid_scope"));
        let outcome = dispatch(
            "memory.list",
            &db,
            Some("-p"),
            &payload(json!({"scope": "team"})),
        )
        .unwrap();
        assert_eq!(outcome["code"], json!("invalid_scope"));
    }

    #[test]
    fn every_request_name_is_registered() {
        let (_dir, db) = db();
        let mut handlers = HostRequestHandlers::new();
        register_host_handlers(&mut handlers, Arc::new(db), Some("-p".to_string()));
        for name in MEMORY_HOST_REQUESTS {
            assert!(handlers.get(name).is_some(), "{name}");
        }
    }
}
