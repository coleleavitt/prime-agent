//! Other agent products' sessions (capability `external_sessions`): the
//! `list_external_sessions` listing and the `import_external_session`
//! conversion, both served from the sources the composition root installed
//! (`pa_core::session::external_sessions`). Both run on the blocking pool:
//! a listing reads transcript files, an import writes a session file.

use pa_core::session::external_sessions::{
    self,
    ExternalScope,
    ExternalSessionRow,
    ImportedSession,
};

use super::{DaemonCommand, DaemonResponse, Supervisor, Value, json, paths};
use crate::protocol::{response_failure, response_success};

/// One listing row on the wire.
pub(crate) fn external_session_row(row: &ExternalSessionRow) -> Value {
    let mut value = json!({
        "source": row.source,
        "sourceLabel": row.source_label,
        // The id the agents view keys the row by; the source's own id rides
        // `externalId`.
        "id": format!("{}:{}", row.source, row.id),
        "externalId": row.id,
        "path": row.path.to_string_lossy(),
        "cwd": row.cwd,
        "created": row.created,
        "modified": row.modified,
        "messageCount": row.message_count,
    });
    let object = value.as_object_mut().expect("row object");
    if let Some(title) = &row.title {
        object.insert("name".to_string(), json!(title));
    }
    if let Some(prompt) = &row.first_prompt {
        object.insert("firstMessage".to_string(), json!(prompt));
    }
    if let Some(branch) = &row.git_branch {
        object.insert("gitBranch".to_string(), json!(branch));
    }
    value
}

fn imported_reply(imported: &ImportedSession) -> Value {
    json!({
        "sessionPath": imported.path.to_string_lossy(),
        "sessionId": imported.session_id,
        "cwd": imported.cwd,
        "reused": imported.reused,
    })
}

impl Supervisor {
    pub(super) async fn handle_list_external_sessions(
        &self,
        command: &DaemonCommand,
        command_id: &str,
        type_name: &str,
    ) -> DaemonResponse {
        let DaemonCommand::ListExternalSessions { cwd, all, .. } = command else {
            return response_failure(Some(command_id), type_name, "malformed command", None);
        };
        let scope = if all.unwrap_or(false) {
            ExternalScope::All
        } else {
            match cwd {
                Some(cwd) => match paths::expand_tilde(cwd) {
                    Ok(cwd) => ExternalScope::Directory(cwd),
                    Err(error) => {
                        return response_failure(
                            Some(command_id),
                            type_name,
                            &error.to_string(),
                            None,
                        );
                    }
                },
                None => {
                    return response_failure(
                        Some(command_id),
                        type_name,
                        "list_external_sessions needs a cwd or all",
                        None,
                    );
                }
            }
        };
        let listed = tokio::task::spawn_blocking(move || external_sessions::list_all(&scope)).await;
        match listed {
            Ok(rows) => {
                let sessions: Vec<Value> = rows.iter().map(external_session_row).collect();
                response_success(
                    Some(command_id),
                    type_name,
                    Some(json!({ "sessions": sessions })),
                )
            }
            Err(error) => response_failure(
                Some(command_id),
                type_name,
                &format!("the external-session scan failed: {error}"),
                None,
            ),
        }
    }

    pub(super) async fn handle_import_external_session(
        &self,
        command: &DaemonCommand,
        command_id: &str,
        type_name: &str,
    ) -> DaemonResponse {
        let DaemonCommand::ImportExternalSession {
            source,
            external_id,
            session_dir,
            ..
        } = command
        else {
            return response_failure(Some(command_id), type_name, "malformed command", None);
        };
        let dir = match session_dir.as_deref() {
            Some(dir) => paths::expand_tilde(dir),
            None => paths::sessions_dir(&self.options.agent_dir),
        };
        let dir = match dir {
            Ok(dir) => dir,
            Err(error) => {
                return response_failure(Some(command_id), type_name, &error.to_string(), None);
            }
        };
        let (source, external_id) = (source.clone(), external_id.clone());
        let imported = tokio::task::spawn_blocking(move || {
            external_sessions::import(&source, &external_id, &dir)
        })
        .await;
        match imported {
            Ok(Ok(imported)) => {
                response_success(Some(command_id), type_name, Some(imported_reply(&imported)))
            }
            Ok(Err(error)) => response_failure(Some(command_id), type_name, &error, None),
            Err(error) => response_failure(
                Some(command_id),
                type_name,
                &format!("the import failed: {error}"),
                None,
            ),
        }
    }
}
