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

#[cfg(test)]
mod tests {
    #[test]
    fn rules_is_a_public_command_with_its_help() {
        assert!(crate::command_registry::public_command_names().contains(&"rules"));
    }

    /// The guards' checks load as built-in rules that pass their own
    /// self-tests, beside pa-bash's guards.
    #[cfg(feature = "guards")]
    #[test]
    fn the_guards_checks_are_built_in_rules_that_pass_their_self_tests() {
        crate::features::install_feature_registries();
        let dir = tempfile::tempdir().expect("tempdir");
        let mut out = Vec::new();
        let mut err = Vec::new();
        let code = pa_rules::cli::run(
            &["list".to_string(), "--json".to_string()],
            dir.path(),
            &dir.path().join("agent"),
            &mut out,
            &mut err,
        );
        assert_eq!(code, 0);
        let listed: serde_json::Value = serde_json::from_slice(&out).expect("json");
        assert_eq!(listed["errors"], serde_json::json!([]));
        let builtin: Vec<&str> = listed["rules"]
            .as_array()
            .expect("rules")
            .iter()
            .filter(|rule| rule["origin"] == "builtin")
            .filter_map(|rule| rule["id"].as_str())
            .collect();
        for id in [
            "pa-guards-text-search",
            "pa-guards-slop",
            "pa-guards-scaffold",
            "pa-bash-grep",
            "pa-bash-sed",
            "pa-bash-sleep",
        ] {
            assert!(builtin.contains(&id), "{id} missing from {builtin:?}");
        }
    }
}
