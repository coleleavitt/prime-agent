//! `prime-agent rules` (pa-rules), composed behind the `rules` feature: the
//! command lives in `pa_rules::cli`; this wiring supplies the working
//! directory, the agent dir and the process's stdout/stderr.

/// Run the command and return its exit code.
pub(crate) fn run(args: &[String]) -> i32 {
    // The built-in rules of the checks other features publish.
    crate::features::install_feature_registries();
    let cwd = std::env::current_dir().unwrap_or_else(|_| std::path::PathBuf::from("."));
    pa_rules::cli::run(
        args,
        &cwd,
        &crate::config::get_agent_dir(),
        &mut std::io::stdout().lock(),
        &mut std::io::stderr().lock(),
    )
}
