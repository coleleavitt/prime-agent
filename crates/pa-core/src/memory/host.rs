//! Host requests for `rlm.memory.*`: seven thin wrappers over the
//! [`LocalStore`]. The Python side exposes each as a function; the kernel
//! sends `memory.<op>` and the handler returns the op's payload. A
//! `MemoryError` comes back as `{"error": <message>, "code": <stable>}`
//! for the kernel to raise as `ValueError`; an I/O panic stays an
//! infrastructure error (`RuntimeError`). Each request names its tree with
//! an optional `scope`: `"personal"` (the default) is the personal tree,
//! `"project"` the session's auto-memory directory when it has one.

use std::path::PathBuf;
use std::sync::Arc;

use serde_json::{Value, json};

use super::local::ListEntry;
use super::{LocalStore, MemoryError, MemoryPath, SearchHit};
use crate::kernel::shared::{HostRequestHandlers, HostRequestPayload, host_handler};

/// Every host-request name this module answers. Kept in a list so the
/// prompt-guards test sees them without enumerating one by one.
pub const MEMORY_HOST_REQUESTS: &[&str] = &[
    "memory.read",
    "memory.write",
    "memory.append",
    "memory.str_replace",
    "memory.delete",
    "memory.list",
    "memory.search",
];

const DEFAULT_SEARCH_LIMIT: usize = 100;
const MAX_SEARCH_LIMIT: usize = 500;

/// The stores one session's requests address: the personal tree, and the
/// project's auto-memory directory when the session has one.
struct MemoryStores {
    personal: LocalStore,
    project: Option<LocalStore>,
}

impl MemoryStores {
    fn new(personal_root: PathBuf, project_root: Option<PathBuf>) -> Self {
        Self {
            personal: LocalStore::new(personal_root),
            project: project_root.map(LocalStore::new),
        }
    }

    /// The store the request's `scope` names. An absent or null scope is
    /// `"personal"`; a project request without a project root, and any
    /// other scope, are refused as `invalid_scope`.
    fn resolve(&self, data: &Value) -> Result<&LocalStore, MemoryError> {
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
            "personal" => Ok(&self.personal),
            "project" => self
                .project
                .as_ref()
                .ok_or_else(|| MemoryError::InvalidScope {
                    reason: "this session has no project memory".to_string(),
                }),
            other => Err(MemoryError::InvalidScope {
                reason: format!("`{other}` is not a scope; use \"personal\" or \"project\""),
            }),
        }
    }
}

/// Register the `memory.*` handlers: the personal tree at `personal_root`,
/// and the project scope at `project_root` when the session has one.
pub fn register_host_handlers(
    handlers: &mut HostRequestHandlers,
    personal_root: PathBuf,
    project_root: Option<PathBuf>,
) {
    let stores = Arc::new(MemoryStores::new(personal_root, project_root));
    for &name in MEMORY_HOST_REQUESTS {
        let stores = stores.clone();
        handlers.register(
            name,
            host_handler(move |payload| {
                let stores = stores.clone();
                async move {
                    tokio::task::spawn_blocking(move || dispatch(name, &stores, &payload)).await?
                }
            }),
        );
    }
}

/// One operation on the store a request's scope names.
type Operation = fn(&LocalStore, &Value) -> Result<Value, MemoryError>;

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
    stores: &MemoryStores,
    payload: &HostRequestPayload,
) -> anyhow::Result<Value> {
    let Some(operation) = operation(request) else {
        return Err(anyhow::anyhow!(
            "memory host request: unknown operation `{request}`"
        ));
    };
    let outcome = stores
        .resolve(&payload.data)
        .and_then(|store| operation(store, &payload.data));
    match outcome {
        Ok(value) => Ok(value),
        Err(error) => Ok(json!({
            "error": error.to_string(),
            "code": error.code(),
        })),
    }
}

fn read(store: &LocalStore, data: &Value) -> Result<Value, MemoryError> {
    let path = memory_path(data)?;
    let content = store.read(&path)?;
    Ok(json!({ "content": content }))
}

fn write(store: &LocalStore, data: &Value) -> Result<Value, MemoryError> {
    let path = memory_path(data)?;
    let content = content_field(data)?;
    store.write(&path, content)?;
    Ok(json!({ "bytes": content.len() }))
}

fn append(store: &LocalStore, data: &Value) -> Result<Value, MemoryError> {
    let path = memory_path(data)?;
    let content = content_field(data)?;
    store.append(&path, content)?;
    Ok(json!({ "bytes": content.len() }))
}

fn str_replace(store: &LocalStore, data: &Value) -> Result<Value, MemoryError> {
    let path = memory_path(data)?;
    let old = string_field(data, "old")?;
    let new = string_field(data, "new")?;
    store.str_replace(&path, old, new)?;
    Ok(json!({ "replaced": true }))
}

fn delete(store: &LocalStore, data: &Value) -> Result<Value, MemoryError> {
    let path = memory_path(data)?;
    store.delete(&path)?;
    Ok(json!({ "deleted": true }))
}

fn list(store: &LocalStore, data: &Value) -> Result<Value, MemoryError> {
    let prefix = match data.get("prefix").and_then(Value::as_str) {
        Some(prefix) if !prefix.is_empty() => Some(MemoryPath::parse(prefix)?),
        _ => None,
    };
    let entries = store.list(prefix.as_ref())?;
    Ok(json!({ "entries": entries.iter().map(list_entry_json).collect::<Vec<_>>() }))
}

fn search(store: &LocalStore, data: &Value) -> Result<Value, MemoryError> {
    let query = string_field(data, "query")?;
    let limit = data
        .get("limit")
        .and_then(Value::as_u64)
        .map_or(DEFAULT_SEARCH_LIMIT, |value| {
            value.min(MAX_SEARCH_LIMIT as u64) as usize
        });
    let hits = store.search(query, limit)?;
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

fn list_entry_json(entry: &ListEntry) -> Value {
    let mut map = json!({
        "path": entry.path,
        "size": entry.size,
    });
    if let Some(modified) = entry.modified_unix {
        map["modified_unix"] = json!(modified);
    }
    map
}

fn search_hit_json(hit: &SearchHit) -> Value {
    json!({
        "path": hit.path,
        "line_number": hit.line_number,
        "line": hit.line,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn env() -> (tempfile::TempDir, LocalStore) {
        let dir = tempfile::tempdir().unwrap();
        let store = LocalStore::new(dir.path().to_path_buf());
        (dir, store)
    }

    /// Stores over two fresh directories: the personal tree and the project
    /// scope (`project` is `None` when the session has no project memory).
    fn stores(project: bool) -> (tempfile::TempDir, MemoryStores) {
        let dir = tempfile::tempdir().unwrap();
        let personal = dir.path().join("personal");
        let project_root = project.then(|| dir.path().join("project"));
        (dir, MemoryStores::new(personal, project_root))
    }

    fn payload(data: Value) -> HostRequestPayload {
        HostRequestPayload { data }
    }

    #[test]
    fn write_then_read_through_the_json_surface() {
        let (_root, store) = env();
        let reply = write(&store, &json!({"path": "hello.md", "content": "hi"})).unwrap();
        assert_eq!(reply["bytes"], json!(2));
        let reply = read(&store, &json!({"path": "hello.md"})).unwrap();
        assert_eq!(reply["content"], json!("hi"));
    }

    #[test]
    fn invalid_path_surfaces_the_stable_code() {
        let (_root, stores) = stores(false);
        let outcome = dispatch(
            "memory.write",
            &stores,
            &payload(json!({"path": "../escape", "content": "x"})),
        )
        .unwrap();
        assert_eq!(outcome["code"], json!("invalid_path"));
    }

    #[test]
    fn unknown_op_is_an_infra_error() {
        let (_root, stores) = stores(false);
        let outcome = dispatch("memory.unknown", &stores, &payload(json!({})));
        assert!(outcome.is_err());
    }

    #[test]
    fn list_returns_entries_with_sizes() {
        let (_root, store) = env();
        store
            .write(&MemoryPath::parse("one.md").unwrap(), "hello")
            .unwrap();
        let reply = list(&store, &json!({})).unwrap();
        let entries = reply["entries"].as_array().unwrap();
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0]["path"], json!("one.md"));
        assert_eq!(entries[0]["size"], json!(5));
    }

    #[test]
    fn search_returns_line_hits() {
        let (_root, store) = env();
        store
            .write(
                &MemoryPath::parse("t.md").unwrap(),
                "line a\nline b\nline a\n",
            )
            .unwrap();
        let reply = search(&store, &json!({"query": "line a"})).unwrap();
        let hits = reply["hits"].as_array().unwrap();
        assert_eq!(hits.len(), 2);
    }

    #[test]
    fn a_missing_scope_is_the_personal_tree() {
        let (_root, stores) = stores(true);
        dispatch(
            "memory.write",
            &stores,
            &payload(json!({"path": "p.md", "content": "personal"})),
        )
        .unwrap();
        assert!(stores.personal.root().join("p.md").is_file());
        let explicit = dispatch(
            "memory.read",
            &stores,
            &payload(json!({"path": "p.md", "scope": "personal"})),
        )
        .unwrap();
        assert_eq!(explicit["content"], json!("personal"));
    }

    #[test]
    fn a_project_scope_writes_the_project_root_only() {
        let (_root, stores) = stores(true);
        let reply = dispatch(
            "memory.write",
            &stores,
            &payload(json!({"path": "MEMORY.md", "content": "- index\n", "scope": "project"})),
        )
        .unwrap();
        assert_eq!(reply["bytes"], json!(8));
        let project = stores.project.as_ref().unwrap();
        assert_eq!(
            std::fs::read_to_string(project.root().join("MEMORY.md")).unwrap(),
            "- index\n"
        );
        assert!(!stores.personal.root().join("MEMORY.md").exists());
    }

    #[test]
    fn a_project_request_without_a_project_root_is_invalid_scope() {
        let (_root, stores) = stores(false);
        let outcome = dispatch(
            "memory.list",
            &stores,
            &payload(json!({"scope": "project"})),
        )
        .unwrap();
        assert_eq!(outcome["code"], json!("invalid_scope"));
    }

    #[test]
    fn an_unknown_scope_string_is_invalid_scope() {
        let (_root, stores) = stores(true);
        for data in [json!({"scope": "team"}), json!({"scope": 3})] {
            let outcome = dispatch("memory.read", &stores, &payload(data)).unwrap();
            assert_eq!(outcome["code"], json!("invalid_scope"));
        }
    }

    #[test]
    fn missing_entry_surfaces_not_found_as_a_reply() {
        let (_root, stores) = stores(false);
        let outcome = dispatch(
            "memory.read",
            &stores,
            &payload(json!({"path": "absent.md"})),
        )
        .unwrap();
        assert_eq!(outcome["code"], json!("not_found"));
    }

    #[test]
    fn every_request_name_is_registered() {
        let dir = tempfile::tempdir().unwrap();
        let mut handlers = HostRequestHandlers::new();
        register_host_handlers(&mut handlers, dir.path().join("personal"), None);
        for name in MEMORY_HOST_REQUESTS {
            assert!(handlers.get(name).is_some(), "{name}");
        }
    }
}
