//! `prime-agent model provider|add|remove|import|discover|split`: the
//! command-line face of [`super::store`] and [`super::discovery`] (pa-cli
//! only routes to [`run`]). Every write takes `--dry-run`; `--json` prints
//! the outcome as JSON.

use std::io::Write;
use std::path::Path;

use serde_json::{Map, Value};

use super::store::{Change, Edit, Outcome};

/// The subcommands this module owns (`model list` stays the listing).
pub const SUBCOMMANDS: &[&str] = &["provider", "add", "remove", "import", "discover", "split"];

const USAGE: &str = "\
Usage:
  prime-agent model provider <name> [--base-url URL] [--api API] [--api-key KEY]
                                    [--header NAME=VALUE]... [--name NAME] [--unset KEY]...
  prime-agent model add <provider>/<id> [--name NAME] [--context-window N] [--max-tokens N]
                                        [--reasoning] [--input text,image]
  prime-agent model remove <provider>[/<id>]
  prime-agent model import <file.json>
  prime-agent model discover <provider>
  prime-agent model split [<provider>...]
Every command takes --dry-run (report, write nothing) and --json.
--api-key takes a literal, an environment variable name, or !command (resolved per request).";

struct Flags {
    dry_run: bool,
    json: bool,
    positional: Vec<String>,
    options: Vec<(String, Option<String>)>,
}

/// Flags that take no value.
const SWITCHES: &[&str] = &["--dry-run", "--json", "--reasoning"];

fn parse(args: &[String]) -> Result<Flags, String> {
    let mut flags = Flags {
        dry_run: false,
        json: false,
        positional: Vec::new(),
        options: Vec::new(),
    };
    let mut args = args.iter();
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--dry-run" => flags.dry_run = true,
            "--json" => flags.json = true,
            flag if SWITCHES.contains(&flag) => flags.options.push((flag.to_string(), None)),
            flag if flag.starts_with("--") => {
                let (name, inline) = match flag.split_once('=') {
                    Some((name, value)) => (name.to_string(), Some(value.to_string())),
                    None => (flag.to_string(), None),
                };
                let value = match inline {
                    Some(value) => value,
                    None => args
                        .next()
                        .cloned()
                        .ok_or_else(|| format!("{name} needs a value"))?,
                };
                flags.options.push((name, Some(value)));
            }
            _ => flags.positional.push(arg.clone()),
        }
    }
    Ok(flags)
}

fn option<'a>(flags: &'a Flags, name: &str) -> Option<&'a str> {
    flags
        .options
        .iter()
        .rev()
        .find(|(flag, _)| flag == name)
        .and_then(|(_, value)| value.as_deref())
}

fn number(flags: &Flags, name: &str) -> Result<Option<u64>, String> {
    option(flags, name)
        .map(|value| {
            value
                .parse::<u64>()
                .map_err(|_| format!("{name} takes a number, not {value}"))
        })
        .transpose()
}

/// `provider/id` split at the first slash (model ids may contain slashes).
fn provider_and_id(target: &str) -> (String, Option<String>) {
    match target.split_once('/') {
        Some((provider, id)) => (provider.to_string(), Some(id.to_string())),
        None => (target.to_string(), None),
    }
}

fn provider_edit(flags: &Flags) -> Result<Edit, String> {
    let [name] = flags.positional.as_slice() else {
        return Err("model provider takes one provider name".to_string());
    };
    let mut fields = Map::new();
    for (flag, key) in [
        ("--base-url", "baseUrl"),
        ("--api", "api"),
        ("--api-key", "apiKey"),
        ("--name", "name"),
    ] {
        if let Some(value) = option(flags, flag) {
            fields.insert(key.to_string(), Value::String(value.to_string()));
        }
    }
    let headers: Map<String, Value> = flags
        .options
        .iter()
        .filter(|(flag, _)| flag == "--header")
        .filter_map(|(_, value)| value.as_deref())
        .map(|header| {
            header
                .split_once('=')
                .map(|(key, value)| (key.to_string(), Value::String(value.to_string())))
                .ok_or_else(|| format!("--header takes NAME=VALUE, not {header}"))
        })
        .collect::<Result<_, _>>()?;
    if !headers.is_empty() {
        fields.insert("headers".to_string(), Value::Object(headers));
    }
    for (flag, value) in &flags.options {
        if flag == "--unset"
            && let Some(key) = value
        {
            fields.insert(key.clone(), Value::Null);
        }
    }
    if fields.is_empty() {
        return Err("model provider needs at least one field to set".to_string());
    }
    Ok(Edit::SetProvider {
        name: name.clone(),
        fields,
    })
}

fn add_edit(flags: &Flags) -> Result<Edit, String> {
    let [target] = flags.positional.as_slice() else {
        return Err("model add takes one <provider>/<id>".to_string());
    };
    let (provider, Some(id)) = provider_and_id(target) else {
        return Err(format!("model add takes <provider>/<id>, not {target}"));
    };
    let mut model = Map::new();
    model.insert("id".to_string(), Value::String(id));
    if let Some(name) = option(flags, "--name") {
        model.insert("name".to_string(), Value::String(name.to_string()));
    }
    if let Some(window) = number(flags, "--context-window")? {
        model.insert("contextWindow".to_string(), window.into());
    }
    if let Some(max) = number(flags, "--max-tokens")? {
        model.insert("maxTokens".to_string(), max.into());
    }
    if flags.options.iter().any(|(flag, _)| flag == "--reasoning") {
        model.insert("reasoning".to_string(), Value::Bool(true));
    }
    if let Some(inputs) = option(flags, "--input") {
        model.insert(
            "input".to_string(),
            inputs
                .split(',')
                .map(|input| Value::String(input.trim().to_string()))
                .collect(),
        );
    }
    Ok(Edit::AddModel {
        provider,
        model: Value::Object(model),
    })
}

fn remove_edit(flags: &Flags) -> Result<Edit, String> {
    let [target] = flags.positional.as_slice() else {
        return Err("model remove takes one <provider>[/<id>]".to_string());
    };
    Ok(match provider_and_id(target) {
        (provider, Some(id)) => Edit::RemoveModel { provider, id },
        (name, None) => Edit::RemoveProvider { name },
    })
}

fn import_edit(flags: &Flags) -> Result<Edit, String> {
    let [file] = flags.positional.as_slice() else {
        return Err("model import takes one file".to_string());
    };
    let text = std::fs::read_to_string(file).map_err(|error| format!("{file}: {error}"))?;
    let document = serde_json::from_str(&super::custom::strip_json_comments(&text))
        .map_err(|error| format!("{file}: {error}"))?;
    Ok(Edit::Import { document })
}

fn describe(change: &Change) -> String {
    let mut parts = Vec::new();
    if change.created {
        parts.push("created".to_string());
    }
    if change.removed {
        parts.push("removed".to_string());
    }
    if !change.keys_changed.is_empty() {
        parts.push(format!("set {}", change.keys_changed.join(", ")));
    }
    for (label, ids) in [
        ("+", &change.models_added),
        ("-", &change.models_removed),
        ("~", &change.models_changed),
    ] {
        if !ids.is_empty() {
            let shown: Vec<&str> = ids.iter().take(8).map(String::as_str).collect();
            let more = if ids.len() > 8 {
                format!(" (+{} more)", ids.len() - 8)
            } else {
                String::new()
            };
            parts.push(format!(
                "{label}{} model(s): {}{more}",
                ids.len(),
                shown.join(", ")
            ));
        }
    }
    format!("{}: {}", change.provider, parts.join("; "))
}

fn print_outcome(out: &mut dyn Write, outcome: &Outcome, dry_run: bool) -> std::io::Result<()> {
    if outcome.changes.is_empty() {
        return writeln!(out, "models.json: no change");
    }
    for change in &outcome.changes {
        writeln!(out, "{}", describe(change))?;
    }
    if dry_run {
        writeln!(out, "(dry run: nothing written)")?;
    } else if let Some(backup) = &outcome.backup {
        writeln!(out, "written; previous version in {}", backup.display())?;
    } else {
        writeln!(out, "written")?;
    }
    Ok(())
}

fn print_json(out: &mut dyn Write, value: &impl serde::Serialize) -> std::io::Result<()> {
    writeln!(
        out,
        "{}",
        serde_json::to_string_pretty(value).unwrap_or_default()
    )
}

/// Run `model <subcommand> ...` against `agent_dir/models.json`; the exit
/// code.
pub fn run(args: &[String], agent_dir: &Path, out: &mut dyn Write, err: &mut dyn Write) -> i32 {
    let Some((command, rest)) = args.split_first() else {
        let _ = writeln!(err, "{USAGE}");
        return 2;
    };
    if matches!(command.as_str(), "help" | "--help" | "-h")
        || rest.iter().any(|arg| arg == "--help")
    {
        let _ = writeln!(out, "{USAGE}");
        return 0;
    }
    let flags = match parse(rest) {
        Ok(flags) => flags,
        Err(error) => {
            let _ = writeln!(err, "{error}\n\n{USAGE}");
            return 2;
        }
    };
    let models_json = agent_dir.join("models.json");
    let result: Result<(), String> = (|| {
        match command.as_str() {
            "discover" => {
                let [provider] = flags.positional.as_slice() else {
                    return Err("model discover takes one provider".to_string());
                };
                let runtime = tokio::runtime::Builder::new_current_thread()
                    .enable_all()
                    .build()
                    .map_err(|error| error.to_string())?;
                let found = runtime
                    .block_on(super::discovery::discover(
                        &models_json,
                        provider,
                        flags.dry_run,
                    ))
                    .map_err(|error| error.to_string())?;
                if flags.json {
                    print_json(out, &found).map_err(|error| error.to_string())?;
                } else {
                    let _ = writeln!(
                        out,
                        "{}: {} model(s) listed at {} (+{} new, -{} gone){}",
                        found.provider,
                        found.total,
                        found.source,
                        found.added.len(),
                        found.removed.len(),
                        if found.written {
                            ""
                        } else {
                            " (dry run: nothing written)"
                        }
                    );
                }
                return Ok(());
            }
            "split" => {
                let outcome = super::store::split(&models_json, &flags.positional, flags.dry_run)
                    .map_err(|error| error.to_string())?;
                return if flags.json {
                    print_json(out, &outcome).map_err(|error| error.to_string())
                } else {
                    print_outcome(out, &outcome, flags.dry_run).map_err(|error| error.to_string())
                };
            }
            _ => {}
        }
        let edit = match command.as_str() {
            "provider" => provider_edit(&flags)?,
            "add" => add_edit(&flags)?,
            "remove" => remove_edit(&flags)?,
            "import" => import_edit(&flags)?,
            other => return Err(format!("unknown model command: {other}\n\n{USAGE}")),
        };
        let outcome = super::store::apply(&models_json, &[edit], flags.dry_run)
            .map_err(|error| error.to_string())?;
        if flags.json {
            print_json(out, &outcome).map_err(|error| error.to_string())
        } else {
            print_outcome(out, &outcome, flags.dry_run).map_err(|error| error.to_string())
        }
    })();
    match result {
        Ok(()) => 0,
        Err(error) => {
            let _ = writeln!(err, "{error}");
            1
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn run_in(dir: &Path, args: &[&str]) -> (i32, String, String) {
        let args: Vec<String> = args.iter().map(ToString::to_string).collect();
        let (mut out, mut err) = (Vec::new(), Vec::new());
        let code = run(&args, dir, &mut out, &mut err);
        (
            code,
            String::from_utf8(out).unwrap(),
            String::from_utf8(err).unwrap(),
        )
    }

    #[test]
    fn provider_add_remove_round_trip_through_the_store() {
        let dir = tempfile::tempdir().unwrap();
        let (code, out, err) = run_in(
            dir.path(),
            &[
                "provider",
                "gw",
                "--base-url",
                "http://127.0.0.1:1/v1",
                "--api",
                "openai-completions",
                "--api-key",
                "GW_KEY",
            ],
        );
        assert_eq!(code, 0, "{err}");
        assert!(
            out.contains("gw: created; set api, apiKey, baseUrl"),
            "{out}"
        );
        let (code, out, _) = run_in(
            dir.path(),
            &[
                "add",
                "gw/vendor/model-1",
                "--context-window",
                "128000",
                "--reasoning",
                "--dry-run",
            ],
        );
        assert_eq!(code, 0);
        assert!(
            out.contains("+1 model(s): vendor/model-1") && out.contains("dry run"),
            "{out}"
        );
        run_in(
            dir.path(),
            &["add", "gw/vendor/model-1", "--context-window", "128000"],
        );
        let document: Value =
            serde_json::from_slice(&std::fs::read(dir.path().join("models.json")).unwrap())
                .unwrap();
        assert_eq!(
            document["providers"]["gw"]["models"][0]["contextWindow"],
            128_000
        );
        let (code, out, _) = run_in(dir.path(), &["remove", "gw/vendor/model-1", "--json"]);
        assert_eq!(code, 0);
        assert!(out.contains("\"modelsRemoved\""), "{out}");
    }

    #[test]
    fn bad_arguments_and_refused_edits_fail_with_a_message() {
        let dir = tempfile::tempdir().unwrap();
        assert_eq!(run_in(dir.path(), &["add", "no-slash"]).0, 1);
        assert_eq!(
            run_in(dir.path(), &["add", "gw/x"]).0,
            1,
            "no such provider"
        );
        assert_eq!(run_in(dir.path(), &["provider", "gw", "--api"]).0, 2);
        let (code, out, _) = run_in(dir.path(), &["--help"]);
        assert_eq!(code, 0);
        assert!(out.contains("model discover"));
    }
}
