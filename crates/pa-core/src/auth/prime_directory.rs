//! Prime CLI directory contexts: the Prime team (and, for a saved context,
//! the account) a session directory selects through `PRIME_CONTEXT` or the
//! nearest `.prime/context.json` (written by `prime switch <team> --local`
//! and `prime config use <context> --local`), resolved the way the prime
//! CLI and its SDKs resolve it.

use std::path::{Path, PathBuf};

use serde_json::Value;

use super::prime_inference::{DEFAULT_PRIME_API_BASE_URL, normalize_base_url, string_field};

/// What a directory context selects for Prime Inference.
#[derive(Clone, PartialEq, Eq)]
pub struct PrimeDirectorySelection {
    /// `None` is the personal account.
    pub team_id: Option<String>,
    /// The team's display name, when the selection carries one.
    pub name: Option<String>,
    /// The saved context the selection loads (`None` for a team-only pin
    /// and for the built-in `production`, which keep the stored login).
    pub context: Option<String>,
    /// That saved context's API key: the account the prime CLI uses in
    /// this directory, which replaces the stored login there. `None`
    /// keeps the stored key.
    pub api_key: Option<String>,
    /// Where the selection came from: the pin file, or `PRIME_CONTEXT`.
    pub source: String,
}

impl std::fmt::Debug for PrimeDirectorySelection {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PrimeDirectorySelection")
            .field("team_id", &self.team_id)
            .field("name", &self.name)
            .field("context", &self.context)
            .field("api_key", &self.api_key.as_ref().map(|_| "<redacted>"))
            .field("source", &self.source)
            .finish()
    }
}

/// A JSON object file, or the error naming the file.
fn read_object(path: &Path) -> Result<Value, String> {
    let content =
        std::fs::read_to_string(path).map_err(|error| format!("{}: {error}", path.display()))?;
    match serde_json::from_str(&content) {
        Ok(object @ Value::Object(_)) => Ok(object),
        Ok(
            Value::Null | Value::Bool(_) | Value::Number(_) | Value::String(_) | Value::Array(_),
        ) => Err(format!("{}: expected a JSON object", path.display())),
        Err(error) => Err(format!("{}: {error}", path.display())),
    }
}

/// The nearest `.prime/context.json` at or above `cwd`, as the prime CLI
/// finds it: the walk stops at `home` (whose `.prime` is the global config)
/// and skips symlinks and files another user owns.
fn find_pin(cwd: &Path, home: &Path) -> Option<PathBuf> {
    let stop = std::fs::canonicalize(home).unwrap_or_else(|_| home.to_path_buf());
    let start = std::fs::canonicalize(cwd).unwrap_or_else(|_| cwd.to_path_buf());
    start
        .ancestors()
        .take_while(|directory| *directory != stop)
        .find_map(|directory| {
            let prime = directory.join(".prime");
            let file = prime.join("context.json");
            let prime_meta = std::fs::symlink_metadata(&prime).ok()?;
            let file_meta = std::fs::symlink_metadata(&file).ok()?;
            (!prime_meta.file_type().is_symlink()
                && file_meta.file_type().is_file()
                && crate::platform::is_owned_by_current_user(&file_meta))
            .then_some(file)
        })
}

/// Refuse a pin field that is set to anything but a string or null.
fn check_string_or_null(pin: &Value, key: &str, source: &str) -> Result<(), String> {
    match pin.get(key) {
        None | Some(Value::Null | Value::String(_)) => Ok(()),
        Some(Value::Bool(_) | Value::Number(_) | Value::Array(_) | Value::Object(_)) => {
            Err(format!("{source}: {key} must be a string or null"))
        }
    }
}

/// What `PRIME_CONTEXT` (`prime_context`) or the nearest
/// `.prime/context.json` at or above `cwd` selects, or `None` when neither
/// applies. As in the prime CLI, a pin's context loads first (a saved
/// context resolves from `home/.prime/environments`, `production` is the
/// personal account on the stored login) and its `team_id` (null: the
/// personal account) overlays the context's team. A saved context that
/// targets a non-production API selects nothing, pin team included: Prime
/// Inference is production-only.
///
/// # Errors
///
/// A malformed pin, or a pin or `PRIME_CONTEXT` naming a missing, unreadable
/// or malformed saved context.
pub(crate) fn resolve_directory_selection(
    cwd: &Path,
    home: &Path,
    prime_context: Option<&str>,
) -> Result<Option<PrimeDirectorySelection>, String> {
    let explicit = prime_context
        .map(str::trim)
        .filter(|context| !context.is_empty());
    let (context, team, source) = if let Some(context) = explicit {
        (Some(context.to_string()), None, "PRIME_CONTEXT".to_string())
    } else {
        let Some(file) = find_pin(cwd, home) else {
            return Ok(None);
        };
        let source = file.display().to_string();
        let pin = read_object(&file)?;
        check_string_or_null(&pin, "team_id", &source)?;
        check_string_or_null(&pin, "team_name", &source)?;
        let context = match pin.get("context") {
            None | Some(Value::Null) => None,
            Some(Value::String(context)) => Some(context.clone()),
            Some(Value::Bool(_) | Value::Number(_) | Value::Array(_) | Value::Object(_)) => {
                return Err(format!("{source}: context must be a string or null"));
            }
        };
        // Present (null or empty: the personal account) overlays the
        // context's team; absent leaves it.
        let team = pin.get("team_id").map(|_| {
            let team_id = string_field(&pin, "team_id");
            let name = team_id
                .as_ref()
                .and_then(|_| string_field(&pin, "team_name"));
            (team_id, name)
        });
        (context, team, source)
    };
    if context.is_none() && team.is_none() {
        return Ok(None);
    }
    let mut selection = PrimeDirectorySelection {
        team_id: None,
        name: None,
        context: None,
        api_key: None,
        source,
    };
    if let Some(context) = context {
        let valid_name = !context.is_empty()
            && context
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_');
        if !valid_name {
            return Err(format!(
                "{}: invalid Prime context name {context:?}",
                selection.source
            ));
        }
        if !context.eq_ignore_ascii_case("production") {
            let environment = read_object(
                &home
                    .join(".prime")
                    .join("environments")
                    .join(format!("{context}.json")),
            )
            .map_err(|error| {
                format!(
                    "Prime context '{context}' from {}: {error}",
                    selection.source
                )
            })?;
            if normalize_base_url(string_field(&environment, "base_url").as_deref())
                != DEFAULT_PRIME_API_BASE_URL
            {
                return Ok(None);
            }
            selection.team_id = string_field(&environment, "team_id");
            selection.name = string_field(&environment, "team_name");
            selection.api_key = string_field(&environment, "api_key");
            selection.context = Some(context);
        }
    }
    if let Some((team_id, name)) = team {
        selection.team_id = team_id;
        selection.name = name;
    }
    Ok(Some(selection))
}
