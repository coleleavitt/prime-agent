//! `prime-agent session export <file> [output]`: the HTML export of a saved
//! session file (the export itself is pa-core's `export_from_file`).

use crate::args::Args;

/// Run the export and print the TS output: the written path on success
/// (`Exported to: ...`), the error message on failure.
pub fn run(parsed: &Args, agent_dir: &std::path::Path) -> Result<i32, String> {
    let Some(input) = parsed.export.as_deref() else {
        return Err("--export requires a value".to_string());
    };
    let output = parsed.messages.first().map(String::as_str);
    match pa_core::export_html::export_from_file(std::path::Path::new(input), output, agent_dir) {
        Ok(path) => {
            println!("Exported to: {path}");
            Ok(0)
        }
        Err(error) => Err(error.to_string()),
    }
}
