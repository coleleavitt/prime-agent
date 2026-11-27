//! Host requests for `rlm.memory.*`: seven thin wrappers over [`MemoryDb`]'s
//! tree operations. The Python side exposes each as a function; the kernel
//! sends `memory.<op>` and the handler returns the op's payload. A
//! `MemoryError` comes back as `{"error": <message>, "code": <stable>}` for
//! the kernel to raise as `ValueError`; an infrastructure failure stays an
//! error (`RuntimeError`). The JSON shapes match `pa_core::memory::host`.

use std::sync::Arc;

use pa_core::kernel::shared::{HostRequestHandlers, HostRequestPayload, host_handler};
use pa_core::memory::{MEMORY_HOST_REQUESTS, MemoryError, MemoryPath};
use serde_json::{Value, json};

use crate::MemoryDb;
use crate::tree::{TreeEntry, TreeHit};

const DEFAULT_SEARCH_LIMIT: usize = 100;
const MAX_SEARCH_LIMIT: usize = 500;

/// Register the `memory.*` handlers against `db`.
pub fn register_host_handlers(handlers: &mut HostRequestHandlers, db: Arc<MemoryDb>) {
    for &name in MEMORY_HOST_REQUESTS {
        let db = db.clone();
        handlers.register(
            name,
            host_handler(move |payload| {
                let db = db.clone();
                async move {
                    tokio::task::spawn_blocking(move || dispatch(name, &db, &payload)).await?
                }
            }),
        );
    }
}

fn dispatch(request: &str, db: &MemoryDb, payload: &HostRequestPayload) -> anyhow::Result<Value> {
    let outcome = match request {
        "memory.read" => read(db, &payload.data),
        "memory.write" => write(db, &payload.data),
        "memory.append" => append(db, &payload.data),
        "memory.str_replace" => str_replace(db, &payload.data),
        "memory.delete" => delete(db, &payload.data),
        "memory.list" => list(db, &payload.data),
        "memory.search" => search(db, &payload.data),
        other => {
            return Err(anyhow::anyhow!(
                "memory host request: unknown operation `{other}`"
            ));
        }
    };
    match outcome {
        Ok(value) => Ok(value),
        Err(error) => Ok(json!({
            "error": error.to_string(),
            "code": error.code(),
        })),
    }
}

fn read(db: &MemoryDb, data: &Value) -> Result<Value, MemoryError> {
    let path = memory_path(data)?;
    let content = db.tree_read(&path)?;
    Ok(json!({ "content": content }))
}

fn write(db: &MemoryDb, data: &Value) -> Result<Value, MemoryError> {
    let path = memory_path(data)?;
    let content = content_field(data)?;
    db.tree_write(&path, content)?;
    Ok(json!({ "bytes": content.len() }))
}

fn append(db: &MemoryDb, data: &Value) -> Result<Value, MemoryError> {
    let path = memory_path(data)?;
    let content = content_field(data)?;
    db.tree_append(&path, content)?;
    Ok(json!({ "bytes": content.len() }))
}

fn str_replace(db: &MemoryDb, data: &Value) -> Result<Value, MemoryError> {
    let path = memory_path(data)?;
    let old = string_field(data, "old")?;
    let new = string_field(data, "new")?;
    db.tree_str_replace(&path, old, new)?;
    Ok(json!({ "replaced": true }))
}

fn delete(db: &MemoryDb, data: &Value) -> Result<Value, MemoryError> {
    let path = memory_path(data)?;
    db.tree_delete(&path)?;
    Ok(json!({ "deleted": true }))
}

fn list(db: &MemoryDb, data: &Value) -> Result<Value, MemoryError> {
    let prefix = match data.get("prefix").and_then(Value::as_str) {
        Some(prefix) if !prefix.is_empty() => Some(MemoryPath::parse(prefix)?),
        _ => None,
    };
    let entries = db.tree_list(prefix.as_ref())?;
    Ok(json!({ "entries": entries.iter().map(list_entry_json).collect::<Vec<_>>() }))
}

fn search(db: &MemoryDb, data: &Value) -> Result<Value, MemoryError> {
    let query = string_field(data, "query")?;
    let limit = data
        .get("limit")
        .and_then(Value::as_u64)
        .map_or(DEFAULT_SEARCH_LIMIT, |value| {
            value.min(MAX_SEARCH_LIMIT as u64) as usize
        });
    let hits = db.tree_search(query, limit)?;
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

    #[test]
    fn write_then_read_through_the_json_surface() {
        let (_dir, db) = db();
        let reply = write(&db, &json!({"path": "hello.md", "content": "hi"})).unwrap();
        assert_eq!(reply["bytes"], json!(2));
        let reply = read(&db, &json!({"path": "hello.md"})).unwrap();
        assert_eq!(reply["content"], json!("hi"));
    }

    #[test]
    fn invalid_path_surfaces_the_stable_code() {
        let (_dir, db) = db();
        let outcome = dispatch(
            "memory.write",
            &db,
            &HostRequestPayload {
                data: json!({"path": "../escape", "content": "x"}),
            },
        )
        .unwrap();
        assert_eq!(outcome["code"], json!("invalid_path"));
    }

    #[test]
    fn unknown_op_is_an_infra_error() {
        let (_dir, db) = db();
        let outcome = dispatch(
            "memory.unknown",
            &db,
            &HostRequestPayload { data: json!({}) },
        );
        assert!(outcome.is_err());
    }

    #[test]
    fn missing_entry_surfaces_not_found_as_a_reply() {
        let (_dir, db) = db();
        let outcome = dispatch(
            "memory.read",
            &db,
            &HostRequestPayload {
                data: json!({"path": "absent.md"}),
            },
        )
        .unwrap();
        assert_eq!(outcome["code"], json!("not_found"));
    }

    #[test]
    fn list_returns_entries_with_sizes() {
        let (_dir, db) = db();
        db.tree_write(&MemoryPath::parse("one.md").unwrap(), "hello")
            .unwrap();
        let reply = list(&db, &json!({})).unwrap();
        let entries = reply["entries"].as_array().unwrap();
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0]["path"], json!("one.md"));
        assert_eq!(entries[0]["size"], json!(5));
    }

    #[test]
    fn search_returns_line_hits() {
        let (_dir, db) = db();
        db.tree_write(
            &MemoryPath::parse("t.md").unwrap(),
            "line a\nline b\nline a\n",
        )
        .unwrap();
        let reply = search(&db, &json!({"query": "line a"})).unwrap();
        let hits = reply["hits"].as_array().unwrap();
        assert_eq!(hits.len(), 2);
    }

    #[test]
    fn every_request_name_is_registered() {
        let (_dir, db) = db();
        let mut handlers = HostRequestHandlers::new();
        register_host_handlers(&mut handlers, Arc::new(db));
        for name in MEMORY_HOST_REQUESTS {
            assert!(handlers.get(name).is_some(), "{name}");
        }
    }
}
