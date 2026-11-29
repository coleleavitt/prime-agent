//! `prime-agent factory`: the machine library commands.
//!
//! Every subcommand — list included — is one `cli_dispatch` payload
//! through `pa_core::factory::library`, the same library the kernel's
//! `rlm.factory` functions are clients of: the strict MACHINE.md parser
//! gates what lists, and the write-time validator gates what persists (an
//! invalid spec never persists; the exact error sentences reach this
//! command's output verbatim). Where the library's two levels are is the
//! kernel's knowledge — the bundled seeds ship as wheel package data inside
//! the installed runtime, the personal library lives under the agent dir —
//! so the kernel Python names the directories (`machine_library_dirs`) and
//! the CLI never re-implements that resolution either.

use std::path::PathBuf;
use std::process::{Command, Stdio};

use pa_core::factory::library::{Fs, LibraryDirs, cli_dispatch};
use pa_core::factory::pyvalue::PyValue;
use serde_json::{Value, json};

/// One machine as the kernel lists it (`cli_dispatch`'s `list` op).
#[derive(Debug, Clone, PartialEq, serde::Deserialize)]
struct MachineListing {
    name: String,
    description: String,
    #[serde(default)]
    version: String,
    #[serde(default)]
    author: String,
    /// The library level: `repo` (the bundled library) or `user`.
    source: String,
    path: String,
}

/// The runner executed by the kernel Python: the library levels, in
/// resolution order, as `[[source, dir], ...]` on stdout.
const LIBRARY_DIRS_RUNNER: &str = concat!(
    "import json\n",
    "from rlm.factory import machine_library_dirs\n",
    "print(json.dumps([[source, str(path)] for source, path in machine_library_dirs()]))\n",
);

/// The parsed `prime-agent factory` invocation.
#[derive(Debug, PartialEq, Eq)]
enum FactoryCommand {
    List {
        json: bool,
    },
    Import {
        path: String,
        json: bool,
    },
    Export {
        name: String,
        out: String,
        json: bool,
    },
}

/// Parse the subcommand and its flags; `Err` carries a usage hint.
fn parse_factory_command(args: &[String]) -> Result<FactoryCommand, String> {
    let children: Vec<&str> = crate::command_registry::get_child_command_specs(&["factory"])
        .into_iter()
        .map(|spec| spec.path[spec.path.len() - 1])
        .collect();
    let Some(subcommand) = args.first() else {
        return Err(String::new());
    };
    if !children.contains(&subcommand.as_str()) {
        let suggestion = crate::command_registry::find_command_suggestion(subcommand, &children);
        return Err(format!(
            "Unknown factory command: {subcommand}{}",
            suggestion.map_or_else(String::new, |s| format!(" (did you mean \"{s}\"?)"))
        ));
    }
    let mut json = false;
    let mut operands: Vec<String> = Vec::new();
    let mut out: Option<String> = None;
    let mut rest = args[1..].iter();
    while let Some(arg) = rest.next() {
        match arg.as_str() {
            "--json" => json = true,
            "--out" => {
                let Some(value) = rest.next() else {
                    return Err("--out requires a file path".to_string());
                };
                out = Some(value.clone());
            }
            other if other.starts_with('-') => {
                return Err(format!("unknown option {other:?}"));
            }
            other => operands.push(other.to_string()),
        }
    }
    match subcommand.as_str() {
        "list" => {
            if !operands.is_empty() {
                return Err("Usage: prime-agent factory list [--json]".to_string());
            }
            Ok(FactoryCommand::List { json })
        }
        "import" => {
            if operands.len() != 1 {
                return Err("Usage: prime-agent factory import <path> [--json]".to_string());
            }
            Ok(FactoryCommand::Import {
                path: operands.remove(0),
                json,
            })
        }
        "export" => {
            if operands.len() != 1 {
                return Err(
                    "Usage: prime-agent factory export <name> --out <path> [--json]".to_string(),
                );
            }
            let Some(out) = out else {
                return Err(
                    "Usage: prime-agent factory export <name> --out <path> [--json]".to_string(),
                );
            };
            Ok(FactoryCommand::Export {
                name: operands.remove(0),
                out,
                json,
            })
        }
        _ => Err(String::new()),
    }
}

/// Run the `factory` command; returns the process exit code.
pub fn run_factory_command(args: &[String]) -> i32 {
    let command = match parse_factory_command(args) {
        Ok(command) => command,
        Err(empty_hint) if empty_hint.is_empty() => {
            eprintln!("Missing factory command.");
            eprintln!("Run \"prime-agent help factory\" for usage.");
            return 1;
        }
        Err(error) => {
            eprintln!("Error: {error}");
            eprintln!("Run `prime-agent help factory` for usage.");
            return 1;
        }
    };
    match command {
        FactoryCommand::List { json } => run_list(json),
        FactoryCommand::Import { path, json } => run_import(&path, json),
        FactoryCommand::Export { name, out, json } => run_export(&name, &out, json),
    }
}

/// The `list` payload: the op alone — the kernel names every library
/// directory.
fn list_payload() -> Value {
    json!({"op": "list"})
}

/// The `import` payload: the machine file the user pointed at.
fn import_payload(path: &std::path::Path) -> Value {
    json!({
        "op": "import",
        "path": path.display().to_string(),
    })
}

/// The `export` payload: the name and the out target the user chose.
fn export_payload(name: &str, out: &std::path::Path) -> Value {
    json!({
        "op": "export",
        "name": name,
        "out": out.display().to_string(),
    })
}

/// `factory list`: library contents with descriptions.
fn run_list(json: bool) -> i32 {
    let payload = list_payload();
    match dispatch(&payload) {
        Ok(result) => render_list(&result, json),
        Err(error) => {
            eprintln!("Error: {error}");
            1
        }
    }
}

/// Render one `list` dispatch result: errors verbatim, warnings as
/// warnings, machines as rows (or the whole payload for `--json`).
fn render_list(result: &Value, json: bool) -> i32 {
    if let Some(code) = print_dispatch_errors(result) {
        return code;
    }
    if json {
        println!(
            "{}",
            serde_json::to_string_pretty(result).unwrap_or_default()
        );
        return 0;
    }
    let machines: Vec<MachineListing> = result
        .get("machines")
        .cloned()
        .map(|value| serde_json::from_value(value).unwrap_or_default())
        .unwrap_or_default();
    for warning in result
        .get("warnings")
        .and_then(Value::as_array)
        .map(|warnings| {
            warnings
                .iter()
                .filter_map(Value::as_str)
                .collect::<Vec<_>>()
        })
        .unwrap_or_default()
    {
        eprintln!("Warning: {warning}");
    }
    if machines.is_empty() {
        println!("No machines in the library.");
        return 0;
    }
    let name_width = machines
        .iter()
        .map(|machine| machine.name.chars().count())
        .max()
        .unwrap_or(0);
    for machine in &machines {
        println!("{}", listing_row(machine, name_width));
    }
    0
}

fn pad_end(text: &str, width: usize) -> String {
    let length = text.chars().count();
    if length >= width {
        return text.to_string();
    }
    let mut padded = String::from(text);
    padded.extend(std::iter::repeat_n(' ', width - length));
    padded
}

/// Format one listing row.
#[must_use]
fn listing_row(machine: &MachineListing, name_width: usize) -> String {
    format!(
        "{}  {}  {}",
        pad_end(&machine.name, name_width),
        machine.source.as_str(),
        machine.description
    )
}

/// Resolve the kernel Python (bootstrapping the venv on first use), the
/// same interpreter the factory gate lives in.
fn resolve_kernel_python() -> Result<PathBuf, String> {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(|error| format!("failed to start the CLI runtime: {error}"))?;
    runtime
        .block_on(pa_core::kernel::ensure_kernel_python(
            pa_core::kernel::EnsureKernelPythonOptions::default(),
        ))
        .map_err(|error| format!("kernel python unavailable: {error:#}"))
}

/// The library levels the kernel Python names (`machine_library_dirs`).
fn library_dirs_via_kernel(python: &std::path::Path) -> Result<LibraryDirs, String> {
    let mut child = Command::new(python);
    child
        .args(["-P", "-s", "-c", LIBRARY_DIRS_RUNNER])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .env_clear()
        .envs(pa_core::kernel::python_process_environment());
    // Hidden window on Windows, matching the kernel probes.
    pa_core::platform::process::set_no_window(&mut child);
    let output = child
        .output()
        .map_err(|error| format!("failed to run the kernel python: {error}"))?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        let mut lines: Vec<&str> = stderr.lines().rev().take(3).collect();
        lines.reverse();
        return Err(format!(
            "the kernel python failed (exit {}): {}",
            output.status,
            lines.join(" | ")
        ));
    }
    let stdout = String::from_utf8_lossy(&output.stdout);
    parse_library_dirs(stdout.trim_end_matches(['\n', '\r']))
}

/// `[[source, dir], ...]` from the runner.
fn parse_library_dirs(text: &str) -> Result<LibraryDirs, String> {
    let levels: Vec<(String, PathBuf)> = serde_json::from_str(text)
        .map_err(|error| format!("unreadable kernel library dirs: {error}"))?;
    Ok(LibraryDirs(levels))
}

/// One `cli_dispatch` payload against the library levels `dirs`.
fn dispatch_in(dirs: &LibraryDirs, payload: &Value) -> Result<Value, String> {
    cli_dispatch(&Fs::here(), &PyValue::from_json(payload), dirs).map_err(|error| error.message())
}

/// One `cli_dispatch` payload against the kernel's library levels.
fn dispatch(payload: &Value) -> Result<Value, String> {
    let python = resolve_kernel_python()?;
    dispatch_in(&library_dirs_via_kernel(&python)?, payload)
}

/// `factory import <path>`: validate through the kernel gate and persist.
fn run_import(path: &str, json: bool) -> i32 {
    let source = crate::config::expand_tilde_path(path);
    if !source.is_file() {
        eprintln!("Error: machine file not found: {}", source.display());
        return 1;
    }
    let payload = import_payload(&source);
    match dispatch(&payload) {
        Ok(result) => print_dispatch_result(&result, json, "imported"),
        Err(error) => {
            eprintln!("Error: {error}");
            1
        }
    }
}

/// `factory export <name> --out <path>`: serialize a machine to MACHINE.md.
fn run_export(name: &str, out: &str, json: bool) -> i32 {
    let payload = export_payload(name, &crate::config::expand_tilde_path(out));
    match dispatch(&payload) {
        Ok(result) => print_dispatch_result(&result, json, "exported"),
        Err(error) => {
            eprintln!("Error: {error}");
            1
        }
    }
}

/// The failed dispatch's error sentences (the validator's exact text,
/// unwrapped from the JSON envelope — printing the `Value` would show the
/// JSON quoting around every sentence).
fn dispatch_error_sentences(result: &Value) -> Vec<&str> {
    result
        .get("errors")
        .and_then(Value::as_array)
        .map(|errors| errors.iter().filter_map(Value::as_str).collect())
        .unwrap_or_default()
}

/// Print a failed dispatch's errors verbatim (the validator's exact
/// sentences); `Some(exit code)` when the result is not an ok-payload.
fn print_dispatch_errors(result: &Value) -> Option<i32> {
    if result.get("ok").and_then(Value::as_bool).unwrap_or(false) {
        return None;
    }
    for error in dispatch_error_sentences(result) {
        eprintln!("Error: {error}");
    }
    Some(1)
}

/// Print one dispatch result: errors verbatim (the validator's exact
/// sentences), or the ok-payload as text or JSON. `verb` is the done-word
/// of the subcommand that ran ("imported" or "exported").
fn print_dispatch_result(result: &Value, json: bool, verb: &str) -> i32 {
    if let Some(code) = print_dispatch_errors(result) {
        return code;
    }
    if json {
        println!(
            "{}",
            serde_json::to_string_pretty(result).unwrap_or_default()
        );
        return 0;
    }
    let name = result
        .get("name")
        .and_then(Value::as_str)
        .unwrap_or_default();
    let path = result
        .get("path")
        .and_then(Value::as_str)
        .unwrap_or_default();
    let source = result.get("source").and_then(Value::as_str);
    if verb == "exported" {
        match source {
            Some(source) => println!("Exported {name} to {path} (from {source})."),
            None => println!("Exported {name} to {path}."),
        }
    } else {
        println!("Imported {name} into {path}.");
    }
    0
}
