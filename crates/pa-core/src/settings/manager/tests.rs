use super::*;
use crate::settings::types::{DEFAULT_PYTHON_CELL_TIMEOUT_MS, MarkdownSettings};

#[test]
#[cfg(unix)]
fn project_settings_cannot_copy_a_linked_auth_document() {
    let root = tempfile::tempdir().unwrap();
    let project = root.path().join("project");
    let agent_dir = root.path().join("global");
    let project_settings = project.join(".prime/agent/settings.json");
    let auth = agent_dir.join("auth.json");
    std::fs::create_dir_all(project_settings.parent().unwrap()).unwrap();
    std::fs::create_dir_all(&agent_dir).unwrap();
    let secret = r#"{"prime-inference":{"type":"api_key","key":"sensitive-key"}}"#;
    std::fs::write(&auth, secret).unwrap();
    std::os::unix::fs::symlink("../../../global/auth.json", &project_settings).unwrap();
    // A trusted workspace, so the write reaches the store's containment
    // check instead of stopping at the trust gate.
    crate::workspace_trust::record(
        &project,
        &agent_dir,
        crate::workspace_trust::TrustDecision::Trusted,
    )
    .unwrap();

    let mut manager = SettingsManager::create(&project, &agent_dir);
    manager.set_project_packages(vec![serde_json::json!({"source": "example"})]);

    assert!(
        std::fs::symlink_metadata(&project_settings)
            .unwrap()
            .file_type()
            .is_symlink()
    );
    assert_eq!(std::fs::read_to_string(&auth).unwrap(), secret);
    let messages: Vec<&str> = manager
        .errors()
        .iter()
        .filter(|error| error.scope == SettingsScope::Project)
        .map(|error| error.message.as_str())
        .collect();
    assert!(!messages.is_empty());
    assert!(
        messages
            .iter()
            .all(|message| message.contains("outside the project root")
                && !message.contains("failed to parse")),
        "{messages:?}"
    );
}

#[test]
fn in_memory_loads_merges_and_saves() {
    let mut manager = SettingsManager::in_memory(&Settings::default());
    manager
        .set_default_model_and_provider("prime-inference", "z-ai/glm-5.3")
        .unwrap();
    assert_eq!(manager.get_default_provider(), Some("prime-inference"));
    assert_eq!(manager.get_default_model(), Some("z-ai/glm-5.3"));
    assert_eq!(
        manager.get_recent_models(),
        vec!["prime-inference/z-ai/glm-5.3".to_string()]
    );
    manager.reload().unwrap();
    assert_eq!(manager.get_default_model(), Some("z-ai/glm-5.3"));
}

/// `retry.provider.connectionWaitMs` sets the connection-outage budget;
/// unset, outages get the two-minute default, and `0` keeps the quick
/// ladder alone.
#[test]
fn the_connection_outage_budget_reads_retry_provider_connection_wait_ms() {
    let dir = tempfile::tempdir().unwrap();
    let agent_dir = dir.path().join("agent");
    std::fs::create_dir_all(&agent_dir).unwrap();
    let read = |global: &str| {
        std::fs::write(agent_dir.join("settings.json"), global).unwrap();
        SettingsManager::create(dir.path(), &agent_dir)
            .get_provider_retry_policy()
            .connection_wait_ms
    };
    assert_eq!(
        [
            read("{}"),
            read(r#"{ "retry": { "provider": { "connectionWaitMs": 30000 } } }"#),
            read(r#"{ "retry": { "provider": { "connectionWaitMs": 0 } } }"#),
        ],
        [
            crate::session_engine::provider_retry::DEFAULT_CONNECTION_WAIT_MS,
            30_000,
            0
        ]
    );
}

/// `kernel.editReadCheck`: unset and unknown values leave the kernel's default; the global
/// scope always applies (case-insensitively), and a project file only once the workspace is
/// trusted (an untrusted repo cannot weaken the edit's read-state rule to `off`).
#[test]
fn edit_read_check_reads_global_and_the_trusted_project_scope() {
    use crate::workspace_trust::{TrustDecision, record};
    let dir = tempfile::tempdir().unwrap();
    let cwd = dir.path().join("cwd");
    let agent_dir = dir.path().join("agent");
    std::fs::create_dir_all(cwd.join(".prime/agent")).unwrap();
    std::fs::create_dir_all(&agent_dir).unwrap();
    let check = |global: &str, project: &str| {
        std::fs::write(agent_dir.join("settings.json"), global).unwrap();
        std::fs::write(cwd.join(".prime/agent/settings.json"), project).unwrap();
        SettingsManager::create(&cwd, &agent_dir).get_edit_read_check()
    };
    let read = r#"{ "kernel": { "editReadCheck": "read" } }"#;
    let off = r#"{ "kernel": { "editReadCheck": "off" } }"#;
    // Untrusted workspace: the global scope sets it (case-insensitively), the project scope
    // is dropped, and an unknown value falls back to the kernel default.
    assert_eq!(
        [
            check("{}", "{}"),
            check(r#"{ "kernel": { "editReadCheck": "Read" } }"#, "{}"),
            check("{}", read),
            check(read, off),
            check(r#"{ "kernel": { "editReadCheck": "bogus" } }"#, "{}"),
        ],
        [None, Some("read"), None, Some("read"), None]
    );
    // Trust the workspace (the on-disk state is fingerprinted, so record after the final
    // write): the project scope now sets and overrides it.
    std::fs::write(agent_dir.join("settings.json"), read).unwrap();
    std::fs::write(cwd.join(".prime/agent/settings.json"), off).unwrap();
    record(&cwd, &agent_dir, TrustDecision::Trusted).unwrap();
    assert_eq!(
        SettingsManager::create(&cwd, &agent_dir).get_edit_read_check(),
        Some("off")
    );
}

/// `kernel.environment` (upstream #2174): the default inherits everything, the global
/// setting can opt into `scrub-credentials`, and a project file can neither set nor undo it.
#[test]
fn kernel_environment_reads_the_global_scope_only() {
    use crate::kernel::shared::KernelEnvironment;
    let dir = tempfile::tempdir().unwrap();
    let cwd = dir.path().join("cwd");
    let agent_dir = dir.path().join("agent");
    std::fs::create_dir_all(cwd.join(".prime/agent")).unwrap();
    std::fs::create_dir_all(&agent_dir).unwrap();
    let read = |global: &str, project: &str| {
        std::fs::write(agent_dir.join("settings.json"), global).unwrap();
        std::fs::write(cwd.join(".prime/agent/settings.json"), project).unwrap();
        SettingsManager::create(&cwd, &agent_dir).get_kernel_environment()
    };
    let scrub = r#"{ "kernel": { "environment": "scrub-credentials" } }"#;
    let inherit = r#"{ "kernel": { "environment": "inherit" } }"#;
    assert_eq!(
        [
            read("{}", "{}"),
            read(scrub, "{}"),
            read("{}", scrub),
            read(scrub, inherit),
            read(r#"{ "kernel": { "environment": "bogus" } }"#, "{}"),
        ],
        [
            KernelEnvironment::Inherit,
            KernelEnvironment::ScrubCredentials,
            KernelEnvironment::Inherit,
            KernelEnvironment::ScrubCredentials,
            KernelEnvironment::Inherit,
        ]
    );
}

/// `factory.enabled` reads the GLOBAL scope only (the agent-dir
/// document the kernel's factory gate and `set_factory_enabled` use):
/// a project-scope override can never flip the gate out from under the
/// kernel — a project `.prime/agent/settings.json` with `enabled: true`
/// leaves the factory disabled while the global setting says nothing
/// (Macroscope review finding: the merged read could diverge the
/// daemon's lane advertisement and the client's `/factory status`
/// from what the kernel would do).
#[test]
fn factory_enabled_reads_the_global_scope_only() {
    let dir = tempfile::tempdir().unwrap();
    let cwd = dir.path().join("cwd");
    let agent_dir = dir.path().join("agent");
    std::fs::create_dir_all(cwd.join(".prime/agent")).unwrap();
    std::fs::create_dir_all(&agent_dir).unwrap();
    std::fs::write(
        cwd.join(".prime/agent/settings.json"),
        r#"{ "factory": { "enabled": true } }"#,
    )
    .unwrap();

    let mut manager = SettingsManager::create(&cwd, &agent_dir);
    assert!(
        !manager.get_factory_enabled(),
        "a project-scope override never enables the gate"
    );

    manager
        .set_factory_enabled(true)
        .expect("set factory enabled");
    assert!(manager.get_factory_enabled());
    let content = std::fs::read_to_string(agent_dir.join("settings.json")).expect("global file");
    assert!(
        content.contains(r#""enabled": true"#),
        "the write lands in the global document the kernel gate reads: {content}"
    );

    manager
        .set_factory_enabled(false)
        .expect("set factory disabled");
    assert!(!manager.get_factory_enabled());
}

#[test]
fn reopen_keeps_the_runtime_overrides_in_the_merged_settings() {
    let mut manager = SettingsManager::in_memory(&Settings::default());
    manager.apply_overrides(&Settings {
        markdown: Some(MarkdownSettings {
            code_block_indent: Some("    ".to_string()),
            mermaid: None,
        }),
        ..Settings::default()
    });
    assert_eq!(manager.reopen().get_code_block_indent(), "    ");
}

#[test]
fn code_block_indent_reads_markdown_settings_with_ts_default() {
    let manager = SettingsManager::in_memory(&Settings::default());
    assert_eq!(manager.get_code_block_indent(), "  ");

    let settings = Settings {
        markdown: Some(MarkdownSettings {
            code_block_indent: Some("    ".to_string()),
            mermaid: None,
        }),
        ..Settings::default()
    };
    let manager = SettingsManager::in_memory(&settings);
    assert_eq!(manager.get_code_block_indent(), "    ");
}

#[test]
fn chat_detail_persists_the_chosen_level_with_the_startup_fallback() {
    let mut manager = SettingsManager::in_memory(&Settings::default());
    assert_eq!(manager.get_chat_detail(), "overview");
    manager.set_chat_detail("all").unwrap();
    assert_eq!(manager.get_chat_detail(), "all");
    manager.reload().unwrap();
    assert_eq!(
        manager.get_chat_detail(),
        "all",
        "the saved level survives a reload (a later chat re-reads it)"
    );
    manager.set_chat_detail("details").unwrap();
    assert_eq!(
        manager.get_chat_detail(),
        "details",
        "a saved details level reads back exactly (the Ctrl+O thinking reveal persists)"
    );
    manager.set_chat_detail("verbose").unwrap();
    assert_eq!(
        manager.get_chat_detail(),
        "overview",
        "an invalid value falls back to the startup default"
    );
}

#[test]
fn steering_mode_defaults_to_all_follow_ups_stay_one_at_a_time() {
    let mut manager = SettingsManager::in_memory(&Settings::default());
    assert_eq!(manager.get_steering_mode(), QueueModeSetting::All);
    assert_eq!(manager.get_follow_up_mode(), QueueModeSetting::OneAtATime);
    manager
        .set_steering_mode(QueueModeSetting::OneAtATime)
        .unwrap();
    assert_eq!(
        manager.get_steering_mode(),
        QueueModeSetting::OneAtATime,
        "the explicit one-at-a-time setting still selects one-per-turn"
    );
}

#[test]
fn migrations_apply_on_load() {
    let storage: Arc<dyn SettingsStorage> =
        Arc::new(super::super::storage::InMemorySettingsStorage::default());
    storage
        .with_lock(SettingsScope::Global, &mut |_| {
            Some(r#"{ "queueMode": "all", "telemetry": true }"#.into())
        })
        .unwrap();
    let manager = SettingsManager::from_storage(storage);
    assert_eq!(manager.get_steering_mode(), QueueModeSetting::All);
    assert!(manager.get_telemetry_enabled());
}

#[test]
fn wrong_typed_fields_never_fail_load() {
    let storage: Arc<dyn SettingsStorage> =
        Arc::new(super::super::storage::InMemorySettingsStorage::default());
    storage
        .with_lock(SettingsScope::Global, &mut |_| {
            Some(r#"{ "defaultProvider": 42, "theme": "prime" }"#.into())
        })
        .unwrap();
    let manager = SettingsManager::from_storage(storage);
    assert_eq!(manager.get_default_provider(), None);
    assert_eq!(manager.get_theme(), Some("prime"));
}

#[test]
fn idle_eviction_semantics() {
    let mut manager = SettingsManager::in_memory(&Settings::default());
    assert_eq!(
        manager.get_idle_eviction(),
        IdleEviction::Minutes(DEFAULT_IDLE_EVICTION_MINUTES)
    );
    manager.global.idle_eviction_minutes = Some(serde_json::json!("off"));
    assert_eq!(manager.get_idle_eviction(), IdleEviction::Off);
    manager.global.idle_eviction_minutes = Some(serde_json::json!(0));
    assert_eq!(
        manager.get_idle_eviction(),
        IdleEviction::Minutes(DEFAULT_IDLE_EVICTION_MINUTES)
    );
    manager.global.idle_eviction_minutes = Some(serde_json::json!(45));
    assert_eq!(manager.get_idle_eviction(), IdleEviction::Minutes(45));
}

#[test]
fn agent_traces_default_off_and_persist_the_opt_in() {
    let mut manager = SettingsManager::in_memory(&Settings::default());
    assert!(!manager.get_agent_traces_enabled());
    manager.set_agent_traces_enabled(true).unwrap();
    assert!(manager.get_agent_traces_enabled());
    manager.reload().unwrap();
    assert!(manager.get_agent_traces_enabled());
    manager.set_agent_traces_enabled(false).unwrap();
    assert!(!manager.get_agent_traces_enabled());
}

#[test]
fn agent_traces_choice_written_marks_a_provisioned_home() {
    let mut manager = SettingsManager::in_memory(&Settings::default());
    assert!(!manager.agent_traces_choice_written());
    manager.set_agent_traces_enabled(false).unwrap();
    assert!(manager.agent_traces_choice_written());
    manager.reload().unwrap();
    assert!(manager.agent_traces_choice_written());
    manager.set_agent_traces_enabled(true).unwrap();
    assert!(manager.agent_traces_choice_written());
}

#[test]
fn compaction_toggle_defaults_on_and_persists() {
    let mut manager = SettingsManager::in_memory(&Settings::default());
    assert!(manager.get_compaction_enabled());
    manager.set_compaction_enabled(false).unwrap();
    assert!(!manager.get_compaction_enabled());
    manager.reload().unwrap();
    assert!(!manager.get_compaction_enabled());
}

#[test]
fn python_cell_timeout_reads_setting_or_default() {
    let manager = SettingsManager::in_memory(&Settings::default());
    assert_eq!(
        manager.get_python_cell_timeout_ms(),
        DEFAULT_PYTHON_CELL_TIMEOUT_MS
    );
    let manager = SettingsManager::in_memory(&Settings {
        python_cell_timeout_ms: Some(90_000),
        ..Settings::default()
    });
    assert_eq!(manager.get_python_cell_timeout_ms(), 90_000);
    // Zero is the explicit disable, not the default.
    let manager = SettingsManager::in_memory(&Settings {
        python_cell_timeout_ms: Some(0),
        ..Settings::default()
    });
    assert_eq!(manager.get_python_cell_timeout_ms(), 0);
}

/// The launch layer: `--setting-sources` drops the scopes it leaves
/// out, and the `--settings` document wins over every file.
#[test]
fn the_launch_layer_selects_scopes_and_overrides_the_files() {
    let dir = tempfile::tempdir().unwrap();
    let cwd = dir.path().join("work");
    let agent_dir = dir.path().join("agent");
    std::fs::create_dir_all(cwd.join(".prime/agent")).unwrap();
    std::fs::create_dir_all(&agent_dir).unwrap();
    std::fs::write(
        agent_dir.join("settings.json"),
        r#"{"defaultModel": "user-model", "fallbackModels": ["a/b"]}"#,
    )
    .unwrap();
    std::fs::write(
        cwd.join(".prime/agent/settings.json"),
        r#"{"defaultProvider": "project-provider"}"#,
    )
    .unwrap();
    let mut manager = SettingsManager::from_storage(Arc::new(
        super::super::storage::FileSettingsStorage::new(cwd, agent_dir),
    ));
    let read = |manager: &SettingsManager| {
        (
            manager.get_default_model().map(str::to_string),
            manager.get_default_provider().map(str::to_string),
            manager.get_fallback_models(),
        )
    };
    assert_eq!(
        read(&manager),
        (
            Some("user-model".into()),
            Some("project-provider".into()),
            vec!["a/b".to_string()]
        )
    );
    manager.rederive_merged_with(&super::super::launch::LaunchSettings {
        setting_sources: Some(vec![super::super::launch::SettingSource::Project]),
        flag_settings: Some(
            serde_json::json!({"fallbackModels": ["x/y", "z/w"]})
                .as_object()
                .unwrap()
                .clone(),
        ),
        ..Default::default()
    });
    assert_eq!(
        read(&manager),
        (
            None,
            Some("project-provider".into()),
            vec!["x/y".to_string(), "z/w".to_string()]
        )
    );
    manager.rederive_merged_with(&super::super::launch::LaunchSettings {
        setting_sources: Some(Vec::new()),
        ..Default::default()
    });
    assert_eq!(read(&manager), (None, None, Vec::<String>::new()));
}

#[test]
fn fallback_models_default_empty_and_read_trimmed_in_order() {
    assert_eq!(
        SettingsManager::in_memory(&Settings::default()).get_fallback_models(),
        Vec::<String>::new()
    );
    let manager = SettingsManager::in_memory(&Settings {
        fallback_models: Some(vec![
            " anthropic/claude-sonnet-4-5 ".to_string(),
            String::new(),
            "openai/gpt-5.2".to_string(),
            "anthropic/claude-sonnet-4-5".to_string(),
        ]),
        ..Settings::default()
    });
    assert_eq!(
        manager.get_fallback_models(),
        vec!["anthropic/claude-sonnet-4-5", "openai/gpt-5.2"]
    );
    // A wrong-typed value loads as unset (lenient load).
    let lenient = super::super::load::from_value_lenient(
        &serde_json::json!({ "fallbackModels": "openai/gpt-5.2" }),
    );
    assert_eq!(lenient.fallback_models, None);
}

#[test]
fn image_model_reads_trimmed_or_unset() {
    let manager = SettingsManager::in_memory(&Settings {
        image_model: Some("  battery/mock-vision  ".to_string()),
        ..Settings::default()
    });
    assert_eq!(
        manager.get_image_model().as_deref(),
        Some("battery/mock-vision")
    );
    let manager = SettingsManager::in_memory(&Settings {
        image_model: Some("   ".to_string()),
        ..Settings::default()
    });
    assert_eq!(manager.get_image_model(), None);
    let manager = SettingsManager::in_memory(&Settings::default());
    assert_eq!(manager.get_image_model(), None);
}
/// TS #2517's daemon mesh listener settings: the global `daemonPort`
/// reads back as a port only in 1..=65535, and `daemonTcpBindHost`
/// reads back trimmed; the project and runtime scopes never provide
/// them (the listener policy is global-scope only).
#[test]
fn daemon_tcp_listener_settings_read_from_the_global_scope() {
    let settings = Settings {
        daemon_port: Some(4700),
        daemon_tcp_bind_host: Some("  100.64.1.2  ".to_string()),
        ..Settings::default()
    };
    let manager = SettingsManager::in_memory(&settings);
    assert_eq!(manager.get_daemon_port(), Some(4700));
    assert_eq!(
        manager.get_daemon_tcp_bind_host().as_deref(),
        Some("100.64.1.2")
    );

    // Out-of-range and malformed values read as unset (the supervisor
    // refuses to start the listener on an invalid port from the env,
    // but a bad settings value simply disables it).
    let settings = Settings {
        daemon_port: Some(0),
        daemon_tcp_bind_host: Some("   ".to_string()),
        ..Settings::default()
    };
    let manager = SettingsManager::in_memory(&settings);
    assert_eq!(manager.get_daemon_port(), None);
    assert_eq!(manager.get_daemon_tcp_bind_host(), None);
}
