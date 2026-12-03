#![expect(
    clippy::large_futures,
    clippy::too_many_lines,
    clippy::cast_possible_truncation,
    clippy::cast_possible_wrap,
    clippy::cast_sign_loss,
    clippy::cast_precision_loss,
    reason = "large_futures: stack futures on hot paths by design. too_many_lines: style gate only (the harness fns are intentionally linear). Casts: 64-bit targets; narrowing sits at bounded OS/protocol boundaries"
)]

//! pa-cli: the `prime-agent` binary. The argument surface, command routing,
//! help output, and validation are faithful ports of the TypeScript product.

// Internal ported modules are crate-private: the only public API is the
// runtime boundary below (see crates/pa-cli/README.md).
pub(crate) mod args;
pub(crate) mod args_cc;
pub(crate) mod cli_command_telemetry;
pub(crate) mod client_settings;
pub(crate) mod client_traces;
pub(crate) mod client_update;
pub(crate) mod codex_subscription_login;
pub(crate) mod command_registry;
pub(crate) mod config;
pub(crate) mod config_command;
pub(crate) mod daemon_client;
pub(crate) mod daemon_command;
pub(crate) mod daemon_discovery;
pub(crate) mod daemon_mode;
pub(crate) mod daemon_session_list;
pub(crate) mod definitions_cli;
#[cfg(feature = "dream")]
pub(crate) mod dream_command;
pub(crate) mod factory_command;
pub(crate) mod file_processor;
pub(crate) mod global_flags;
pub(crate) mod hook_command;
pub(crate) mod inbox_command;
pub(crate) mod incident;
pub(crate) mod initial_message;
pub(crate) mod installer_update;
pub(crate) mod interactive_mode;
#[cfg(feature = "learning")]
pub(crate) mod learning_command;
pub(crate) mod list_models;
pub(crate) mod mcp_command;
pub(crate) mod mcp_login;
pub(crate) mod mcp_project;
pub(crate) mod mode;
pub(crate) mod named_sessions;
pub(crate) mod package_command;
pub(crate) mod prime_inference_login;
pub(crate) mod prompt_command;
pub(crate) mod proposals_command;
pub(crate) mod provider_login;
pub(crate) mod prune_command;
#[cfg(feature = "session-db")]
pub(crate) mod session_db_command;
pub(crate) mod public_command;
pub(crate) mod recipe_command;
pub(crate) mod resume_selector;
pub(crate) mod routines_command;
#[cfg(feature = "rules")]
pub(crate) mod rules_command;
pub(crate) mod self_update;
pub(crate) mod session_export;
pub(crate) mod sessions_table_format;
pub(crate) mod skills_command;
pub(crate) mod subscription_login;
pub(crate) mod tailscale;
pub(crate) mod teammates_command;
pub(crate) mod telemetry_notice;
pub(crate) mod traces_login;
pub(crate) mod user_rules_command;
pub(crate) mod webhook_command;
pub(crate) mod workspace_trust_gate;
pub(crate) mod worktree_launch;

/// The runtime boundary: everything a mode-runner crate implements to plug
/// into the `prime-agent` binary, plus the entry point that drives it.
pub use mode::{AppMode, MissingSubsystem, RunOptions, Runtime, UnavailableRuntime};
pub mod broken_pipe;
pub mod features;
pub(crate) mod piped_stdin;
pub mod print_runtime;
pub mod update_flow;
pub mod util_time;
/// Daemon wiring for the interactive runtime: spawn/probe the supervisor on a
/// socket, and map `--daemon-socket`.
pub use interactive_mode::{
    ensure_daemon_running,
    ensure_daemon_running_with,
    resolve_socket_path,
};
pub use print_runtime::PrintRuntime;

/// Entry point shared by the binary and the integration tests. Returns the
/// process exit code.
pub fn main_with_runtime(args: &[String], runtime: &dyn mode::Runtime) -> i32 {
    match main_impl(args, runtime) {
        Ok(code) => code,
        Err(error) => {
            eprintln!("Error: {error}");
            1
        }
    }
}

/// The sidecar's sandbox: the `sandbox` setting resolved for its working
/// directory exactly as a session there resolves it (global choice, project
/// tightening), prepared with that directory as the workspace and the temp
/// directory as scratch. On but unenforceable here refuses every command. A
/// sidecar started inside a confined process also inherits that confinement.
fn bash_host_sandbox() -> pa_bash::JobSandbox {
    let Ok(cwd) = std::env::current_dir() else {
        return pa_bash::JobSandbox::Unconfined;
    };
    let settings = pa_core::settings::SettingsManager::create(&cwd, crate::config::get_agent_dir());
    let Some(sandbox) = pa_core::os_sandbox::SessionSandbox::resolve(&settings, None, &cwd) else {
        return pa_bash::JobSandbox::Unconfined;
    };
    let scratch = vec![pa_core::os_sandbox::temp_dir_for(
        std::env::var("TMPDIR").ok().as_deref(),
    )];
    match sandbox.prepare(&cwd, scratch) {
        Ok(prepared) => pa_bash::JobSandbox::Confined(std::sync::Arc::new(prepared)),
        Err(error) => pa_bash::JobSandbox::Unavailable(error.to_string()),
    }
}

fn main_impl(args: &[String], runtime: &dyn mode::Runtime) -> Result<i32, String> {
    use std::io::IsTerminal;

    // Telemetry reports the version `--version` prints: the beta channel
    // restamps only the packaged manifest, never the compiled-in version.
    pa_telemetry::set_version(crate::config::version());
    pa_daemon::protocol::configure_app_version(crate::config::version())
        .map_err(|error| error.to_string())?;

    let offline_mode = args.iter().any(|arg| arg == "--offline")
        || crate::config::is_truthy_env_flag(
            std::env::var(crate::config::ENV_OFFLINE).ok().as_deref(),
        );
    if offline_mode {
        pa_types::env::set_var(crate::config::ENV_OFFLINE, "1");
    }

    if let Some(exit) = internal_entry(args) {
        return exit;
    }

    // Public command routing: help requests, removed commands, management
    // commands, and the model/session rewrites.
    let public_command = public_command::handle_public_command(args);
    if public_command.handled {
        return Ok(public_command.exit_code.unwrap_or(0));
    }
    let args = public_command.args;

    if args.first().map(String::as_str) == Some("config") {
        crate::config::require_agent_dir()?;
        return Ok(crate::config_command::run());
    }

    if args.first().map(String::as_str) == Some("skills") {
        crate::config::require_agent_dir()?;
        let cwd = std::env::current_dir().unwrap_or_else(|_| std::path::PathBuf::from("."));
        return Ok(crate::skills_command::run(
            &args,
            &crate::config::get_agent_dir(),
            &cwd,
        ));
    }

    if args.first().map(String::as_str) == Some("recipe") {
        let cwd = std::env::current_dir().unwrap_or_else(|_| std::path::PathBuf::from("."));
        return Ok(crate::recipe_command::run(&args, &cwd));
    }

    if args.first().map(String::as_str) == Some("teammates") {
        crate::config::require_agent_dir()?;
        let cwd = std::env::current_dir().unwrap_or_else(|_| std::path::PathBuf::from("."));
        return Ok(crate::teammates_command::run(
            &args,
            &crate::config::get_agent_dir(),
            &cwd,
        ));
    }

    if args.first().map(String::as_str) == Some("user-rules") {
        crate::config::require_agent_dir()?;
        return Ok(crate::user_rules_command::run(
            &args,
            &crate::config::get_agent_dir(),
        ));
    }

    if args.first().map(String::as_str) == Some("inbox") {
        crate::config::require_agent_dir()?;
        return Ok(crate::inbox_command::run(
            &args,
            &crate::config::get_agent_dir(),
        ));
    }

    if args.first().map(String::as_str) == Some("routines") {
        crate::config::require_agent_dir()?;
        let cwd = std::env::current_dir().unwrap_or_else(|_| std::path::PathBuf::from("."));
        return Ok(crate::routines_command::run(
            &args,
            &crate::config::get_agent_dir(),
            &cwd,
        ));
    }

    #[cfg(feature = "learning")]
    if args.first().map(String::as_str) == Some("learning")
        && args.get(1).is_some_and(|sub| {
            pa_learning::issues::command::ISSUE_SUBCOMMANDS.contains(&sub.as_str())
        })
    {
        crate::config::require_agent_dir()?;
        let cwd = std::env::current_dir().unwrap_or_else(|_| std::path::PathBuf::from("."));
        return Ok(crate::learning_command::run_issues(
            &args[1..],
            &crate::config::get_agent_dir(),
            &cwd,
        ));
    }

    if args.first().map(String::as_str) == Some("proposals") {
        crate::config::require_agent_dir()?;
        return Ok(crate::proposals_command::run(
            &args,
            &crate::config::get_agent_dir(),
        ));
    }

    if args.first().map(String::as_str) == Some("webhook") {
        crate::config::require_agent_dir()?;
        return Ok(crate::webhook_command::run(
            &args,
            &crate::config::get_agent_dir(),
        ));
    }

    let parsed = args::parse_args(&args);
    for diagnostic in &parsed.diagnostics {
        let label = if diagnostic.is_error {
            "Error"
        } else {
            "Warning"
        };
        eprintln!("{label}: {}", diagnostic.message);
    }
    if parsed.diagnostics.iter().any(|d| d.is_error) {
        return Ok(1);
    }

    let app_mode = mode::AppMode::resolve(&parsed, std::io::stdin().is_terminal());
    // The TUI owns the terminal: structured logs go to stderr only outside it.
    if app_mode != mode::AppMode::Interactive {
        pa_ai::utils::log::install_stderr_log_sink();
    }

    // Enable Windows VT processing before raw ANSI mode writes.
    pa_types::platform::console_init();

    if app_mode != mode::AppMode::Interactive {
        require_no_interactive_flag(&parsed, public_command.attach_agent.is_some())?;
    }

    if parsed.version {
        println!("{}", crate::config::version());
        return Ok(0);
    }
    if parsed.help {
        println!("{}", command_registry::format_top_level_help());
        return Ok(0);
    }

    crate::config::require_agent_dir()?;

    if parsed.export.is_some() {
        // The TS product only reaches the export subsystem through the `session
        // export <file> [output]` rewrite (a standalone `--export` exits above).
        return session_export::run(&parsed, &crate::config::get_agent_dir());
    }

    if matches!(
        parsed.mode,
        Some(args::Mode::Rpc | args::Mode::Daemon | args::Mode::Acp)
    ) && !parsed.file_args.is_empty()
    {
        return Err("@file arguments are not supported in RPC, daemon, or ACP mode".to_string());
    }

    // Daemon worker processes start with the worker role env var set: route
    // straight into the worker runtime. The binary entry keeps the worker
    // handshake env only for the supervisor-spawned `worker` subcommand (it
    // strips an inherited one from every other invocation), so the routing
    // reads that subcommand alone.
    let is_worker_process =
        std::env::var(pa_daemon::worker::WORKER_ROLE_ENV).unwrap_or_default() == "1";
    if is_worker_process && args.first().map(String::as_str) == Some("worker") {
        return run_worker_mode();
    }

    // The resident guest daemon of a cloud session (TS `isCloudDaemonProcess`,
    // gated inside daemon mode the same way): one hidden internal mode,
    // started only by the uploaded bridge inside a sandbox — the role env
    // plus daemon-mode argv, before any supervisor starts. The bridge
    // provisions every coordinate through the guest env; this process
    // never touches a credential env of its own.
    let is_cloud_guest_process =
        std::env::var(pa_daemon::cloud_guest::GUEST_ROLE_ENV).unwrap_or_default() == "1";
    if is_cloud_guest_process && args.windows(2).any(|pair| pair == ["--mode", "daemon"]) {
        return run_cloud_guest_daemon_mode();
    }

    if parsed.fork.is_some() {
        refuse_with_session_flags(&parsed, "--fork", &["--fork"], "")?;
    }

    let cwd = match &parsed.cwd {
        Some(cwd) => enter_cwd(cwd)?,
        None => std::env::current_dir().map_err(|e| e.to_string())?,
    };

    if crate::config::is_truthy_env_flag(
        std::env::var(crate::config::ENV_STARTUP_BENCHMARK)
            .ok()
            .as_deref(),
    ) && app_mode != mode::AppMode::Interactive
    {
        return Err("PI_STARTUP_BENCHMARK only supports interactive mode".to_string());
    }

    let agent_dir = crate::config::get_agent_dir();
    // Claude Code's session-wide flags become the launch layer every session
    // of this run reads (in-process or in a daemon worker, which receives it
    // with this client's launch env).
    let mut parsed = parsed;
    publish_launch_layer(&mut parsed, &cwd)?;
    // `-w, --worktree [name]`: the session runs in a managed worktree, made
    // (or reused) before anything else reads the directory.
    let (cwd, launched_worktree) = if parsed.worktree {
        refuse_with_session_flags(
            &parsed,
            "--worktree",
            &["--no-session"],
            " (a resumed session keeps its own directory)",
        )?;
        let worktree = worktree_launch::enter(&cwd, &agent_dir, parsed.worktree_name.as_deref())?;
        (worktree.path.clone(), Some(worktree))
    } else {
        (cwd, None)
    };
    if let Some(exit) = apply_session_flags(&mut parsed, &cwd, &agent_dir)? {
        return Ok(exit);
    }
    // Workspace trust: project configuration that can run code or change
    // the prompt loads only in a trusted workspace. The interactive client
    // asks once; headless modes print what they skipped; daemon workers
    // read the recorded decision. `model list` starts no session.
    if parsed.list_models.is_none() {
        workspace_trust_gate::gate_launch(&cwd, &agent_dir, app_mode, parsed.trust_workspace)?;
    }
    // Telemetry opt-in resolution: env override, then settings; the
    // runtime config only carries the disabled case.
    let telemetry_disabled = crate::mode::telemetry_disabled(
        &pa_core::settings::SettingsManager::create(&cwd, &agent_dir),
    );
    let session_dir = configured_session_dir(parsed.session_dir.as_deref(), &cwd, &agent_dir);

    let Some(prompt) = initial_prompt(&parsed, app_mode, &cwd, &agent_dir) else {
        return Ok(1);
    };
    let options = mode::RunOptions {
        app_mode,
        config: mode::runtime_config_from_args(
            &parsed,
            cwd,
            agent_dir,
            session_dir.clone(),
            app_mode,
            telemetry_disabled,
        ),
        session: mode::SessionOptions {
            continue_recent: parsed.continue_,
            resume_bare: parsed.resume_bare,
            resume: parsed.resume.clone(),
            from_pr: parsed.from_pr.clone(),
            fork: parsed.fork.clone(),
            no_session: parsed.no_session,
            session_dir,
            // A worktree launch pins its directory like `--cwd` does.
            cwd_from_flag: parsed.cwd.is_some() || launched_worktree.is_some(),
            session_id: parsed.cc.session_id.clone().filter(|_| parsed.no_session),
        },
        messages: prompt.messages,
        initial_message: prompt.message,
        initial_images: prompt.images,
        file_args: parsed.file_args.clone(),
        daemon_socket: parsed.daemon_socket.clone(),
        daemon_port: parsed.daemon_port,
        daemon_bind_host: parsed.daemon_bind_host.clone(),
        list_models: parsed.list_models,
        verbose: parsed.verbose,
        offline: parsed.offline,
        agents_view_requested: public_command.explicit_agents_view,
        attach_agent: public_command.attach_agent,
        worktree: launched_worktree,
        cc: parsed.cc.clone(),
    };

    match runtime.run(&options) {
        Ok(exit_code) => Ok(exit_code),
        Err(missing) => Err(missing.error_message()),
    }
}

/// The first prompt: the CLI messages, with piped stdin and the `@file`
/// arguments' text joined into the initial message.
struct InitialPrompt {
    messages: Vec<String>,
    message: Option<String>,
    images: Vec<pa_agent::types::ImageContent>,
}

/// Read the first prompt's inputs; `None` (the reason printed) when an
/// `@file` argument cannot be read.
fn initial_prompt(
    parsed: &args::Args,
    app_mode: AppMode,
    cwd: &std::path::Path,
    agent_dir: &std::path::Path,
) -> Option<InitialPrompt> {
    let mut messages = parsed.messages.clone();
    // Startup branches read piped stdin for every mode but the stdio-protocol ones
    // (rpc/acp/daemon keep stdin); the idle window keeps a silent pipe from hanging.
    let stdin_content = if matches!(app_mode, AppMode::Rpc | AppMode::Acp | AppMode::Daemon) {
        None
    } else {
        piped_stdin::read_piped_stdin(piped_stdin::resolve_stdin_idle_timeout_ms(
            std::env::var(piped_stdin::STDIN_IDLE_TIMEOUT_MS_ENV)
                .ok()
                .as_deref(),
        ))
    };
    // `@file` arguments expand into text and image attachments for the initial
    // prompt; the file blocks ride every mode's first message.
    let (file_text, images) = if parsed.file_args.is_empty() {
        (None, Vec::new())
    } else {
        let auto_resize =
            pa_core::settings::SettingsManager::create(cwd, agent_dir).get_image_auto_resize();
        match file_processor::process_file_arguments(&parsed.file_args, cwd, auto_resize) {
            Ok(processed) => (
                Some(processed.text).filter(|text| !text.is_empty()),
                processed.images,
            ),
            Err(error) => {
                eprintln!("{}", error.message);
                return None;
            }
        }
    };
    let message = initial_message::build_initial_message(
        &mut messages,
        file_text.as_deref(),
        stdin_content.as_deref(),
    )
    .initial_message;
    Some(InitialPrompt {
        messages,
        message,
        images,
    })
}

/// The hidden single-flag entries that never reach command routing; `None`
/// for every other invocation.
fn internal_entry(args: &[String]) -> Option<Result<i32, String>> {
    let [flag] = args else {
        return None;
    };
    match flag.as_str() {
        // Install-time kernel preparation: the installer invokes `--prime-agent-bootstrap`
        // after extracting a release, so the venv is ready before the first session.
        "--prime-agent-bootstrap" => {
            Some(crate::config::require_agent_dir().and_then(|()| run_runtime_bootstrap()))
        }
        // A kernel runtime outside a Prime Agent host runs its
        // bash() commands through this sidecar over stdin/stdout, under the OS
        // sandbox a session in the same directory would get.
        "--prime-agent-bash-host" => Some(Ok(pa_bash::serve_stdio(bash_host_sandbox()))),
        _ => None,
    }
}

/// Refuse the flags that need an interactive terminal outside one.
fn require_no_interactive_flag(parsed: &args::Args, attach: bool) -> Result<(), String> {
    if attach {
        return Err("attach requires an interactive terminal".to_string());
    }
    if parsed.resume_bare {
        return Err(
            "--resume without a session selector requires an interactive terminal".to_string(),
        );
    }
    if parsed.from_pr.is_some() {
        return Err("--from-pr requires an interactive terminal".to_string());
    }
    Ok(())
}

/// Refuse `flag`, which picks the session itself, combined with another
/// session-choosing flag (all but `except`); `why` ends the message.
fn refuse_with_session_flags(
    parsed: &args::Args,
    flag: &str,
    except: &[&str],
    why: &str,
) -> Result<(), String> {
    let given: Vec<&str> = [
        ("--continue", parsed.continue_),
        ("--resume", parsed.has_resume()),
        ("--from-pr", parsed.from_pr.is_some()),
        ("--fork", parsed.fork.is_some()),
        ("--no-session", parsed.no_session),
    ]
    .into_iter()
    .filter(|(name, given)| *given && !except.contains(name))
    .map(|(name, _)| name)
    .collect();
    if given.is_empty() {
        return Ok(());
    }
    Err(format!(
        "{flag} cannot be combined with {}{why}",
        given.join(", ")
    ))
}

/// `--cwd`: change into the directory, with the TS product's error text.
fn enter_cwd(cwd: &str) -> Result<std::path::PathBuf, String> {
    let cwd = crate::config::expand_tilde_path(cwd);
    let from = std::env::current_dir().map_err(|e| e.to_string())?;
    if let Err(error) = std::env::set_current_dir(&cwd) {
        return Err(format!(
            "Cannot use cwd {}: {}",
            cwd.display(),
            node_style_error(
                &error,
                "chdir",
                &from.display().to_string(),
                &cwd.display().to_string()
            )
        ));
    }
    std::env::current_dir().map_err(|e| e.to_string())
}

/// The session directory the `--session-dir` flag, the env override or the
/// cwd-scoped settings (in that order) configure.
fn configured_session_dir(
    flag: Option<&str>,
    cwd: &std::path::Path,
    agent_dir: &std::path::Path,
) -> Option<std::path::PathBuf> {
    flag.map(crate::config::expand_tilde_path)
        .or_else(crate::config::get_session_dir_env_override)
        // sessionDir resolution: the cwd-scoped settings manager is
        // consulted after the flag and env overrides, before the default.
        .or_else(|| pa_core::settings::SettingsManager::create(cwd, agent_dir).get_session_dir())
}

/// The named-session flags (upstream #1294) and `--session-id`: the listing
/// and the delete exit before any session starts (`Some` exit code);
/// `--name` and `--session-id` become the resume of their session.
fn apply_session_flags(
    parsed: &mut args::Args,
    cwd: &std::path::Path,
    agent_dir: &std::path::Path,
) -> Result<Option<i32>, String> {
    let named_session_dir = || {
        configured_session_dir(parsed.session_dir.as_deref(), cwd, agent_dir)
            .unwrap_or_else(|| agent_dir.join("sessions"))
    };
    if parsed.list_sessions {
        println!(
            "{}",
            named_sessions::format_sessions_here(
                &named_session_dir(),
                cwd,
                crate::daemon_session_list::now_ms()
            )
        );
        cli_command_telemetry::report(
            cwd,
            cli_command_telemetry::CliCommand::ListSessions,
            true,
            true,
        );
        return Ok(Some(0));
    }
    if let Some(selector) = &parsed.delete_session {
        let socket_path =
            crate::config::resolve_daemon_socket_path(parsed.daemon_socket.as_deref());
        let deleted =
            named_sessions::run_delete_session(selector, &named_session_dir(), cwd, &socket_path);
        cli_command_telemetry::report(
            cwd,
            cli_command_telemetry::CliCommand::DeleteSession,
            matches!(deleted, Ok(0)),
            true,
        );
        return deleted.map(Some);
    }
    let mut resume = None;
    if let Some(name) = &parsed.name {
        refuse_with_session_flags(parsed, "--name", &[], "")?;
        let opened =
            match named_sessions::open_or_create_named_session(&named_session_dir(), cwd, name) {
                Ok(opened) => opened,
                Err(error) => {
                    cli_command_telemetry::report(
                        cwd,
                        cli_command_telemetry::CliCommand::Name { created: false },
                        false,
                        true,
                    );
                    return Err(error);
                }
            };
        // The launch continues into the session: the report never holds it.
        cli_command_telemetry::report(
            cwd,
            cli_command_telemetry::CliCommand::Name {
                created: opened.created,
            },
            true,
            false,
        );
        resume = Some(opened.path.to_string_lossy().to_string());
    }
    // `--session-id <uuid>`: a persisted session is created up front under
    // that id and opened like `--resume` (`--no-session` keeps it in memory).
    if let Some(id) = &parsed.cc.session_id {
        if parsed.continue_
            || parsed.has_resume()
            || resume.is_some()
            || parsed.fork.is_some()
            || parsed.name.is_some()
        {
            return Err(
                "--session-id cannot be combined with --continue, --resume, --fork or --name"
                    .to_string(),
            );
        }
        if !parsed.no_session {
            let path = create_session_with_id(&named_session_dir(), cwd, id)?;
            resume = Some(path.to_string_lossy().to_string());
        }
    }
    if resume.is_some() {
        parsed.resume = resume;
    }
    Ok(None)
}

/// Publish the launch layer the parsed Claude Code flags make (an empty one
/// clears any inherited copy) and apply `--bare`'s local parts: no
/// instruction-file discovery and no auto memory (hooks, LSP and plugins
/// read the layer themselves).
fn publish_launch_layer(parsed: &mut args::Args, cwd: &std::path::Path) -> Result<(), String> {
    let launch = args_cc::launch_settings(&parsed.cc, cwd)?;
    if launch.bare {
        parsed.no_context_files = true;
        // Travels to daemon workers with the launch env.
        pa_types::env::set_var("PRIME_AGENT_DISABLE_AUTO_MEMORY", "1");
    }
    launch.publish();
    Ok(())
}

/// Create a persisted session named by `id` (Claude Code's `--session-id`)
/// and return its file; an id already in use is refused.
fn create_session_with_id(
    session_dir: &std::path::Path,
    cwd: &std::path::Path,
    id: &str,
) -> Result<std::path::PathBuf, String> {
    let taken = pa_daemon::session_store::list_sessions(session_dir)
        .iter()
        .any(|info| info.id == id)
        || session_dir
            .join(pa_daemon::session_store::session_file_name(id))
            .exists();
    if taken {
        return Err(format!("Session ID {id} is already in use."));
    }
    let mut manager = pa_core::session::manager::SessionManager::persisted(cwd, session_dir);
    let path = manager
        .new_session(&pa_core::session::manager::NewSessionOptions {
            id: Some(id.to_string()),
            ..Default::default()
        })
        .ok_or_else(|| format!("Cannot create session {id}"))?;
    manager
        .flush_now()
        .map_err(|error| format!("Cannot create session {id}: {error}"))?;
    Ok(path)
}

/// The hidden flag a Python process outside a kernel uses to reach the host
/// (`rlm.harness` and `rlm.factory` without a serving kernel): one request
/// on stdin, the handler's reply on stdout.
pub const HARNESS_REQUEST_FLAG: &str = "--prime-agent-harness-request";

/// The reply to one [`HARNESS_REQUEST_FLAG`] request: the session-free
/// host requests (`harness.*`, `factory.spec`, `factory.library`) answer
/// exactly as their kernel handlers do.
fn hostless_reply(request: &serde_json::Value) -> anyhow::Result<serde_json::Value> {
    match request.get("type").and_then(serde_json::Value::as_str) {
        Some("factory.spec") => pa_core::factory::spec_ops::run_spec_op(request),
        Some("factory.library") => pa_core::factory::library::handle_request(request),
        _ => Ok(pa_core::refinement::store::handle_request(request)),
    }
}

/// Serve one [`HARNESS_REQUEST_FLAG`] request. Returns the exit code: 0
/// with the reply printed, 1 when the request fails (the reason on
/// stderr), 2 when stdin is not one JSON request.
#[must_use]
pub fn run_harness_request() -> i32 {
    use std::io::{Read as _, Write as _};
    let mut input = String::new();
    if let Err(error) = std::io::stdin().read_to_string(&mut input) {
        eprintln!("Error: {error}");
        return 2;
    }
    let request: serde_json::Value = match serde_json::from_str(&input) {
        Ok(request) => request,
        Err(error) => {
            eprintln!("Error: host request is not JSON: {error}");
            return 2;
        }
    };
    // This one-shot never runs `install_enabled_features`: a plain Python
    // process's harness state must come from the same store as the worker's.
    features::install_harness_documents();
    let reply = match hostless_reply(&request) {
        Ok(reply) => reply,
        Err(error) => {
            eprintln!("Error: {error:#}");
            return 1;
        }
    };
    let mut stdout = std::io::stdout().lock();
    match writeln!(stdout, "{reply}").and_then(|()| stdout.flush()) {
        Ok(()) => 0,
        Err(error) => {
            eprintln!("Error: {error}");
            1
        }
    }
}

/// Prepare the kernel runtime at install time: resolve or bootstrap the kernel
/// Python and print its path. Failures print the error and exit 1.
fn run_runtime_bootstrap() -> Result<i32, String> {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(|error| error.to_string())?;
    match runtime.block_on(pa_core::kernel::ensure_kernel_python(
        pa_core::kernel::EnsureKernelPythonOptions::default(),
    )) {
        Ok(python) => {
            println!("kernel python: {}", python.display());
            Ok(0)
        }
        Err(error) => Err(format!("{error:#}")),
    }
}

/// Run the resident guest daemon of a cloud session (TS
/// `runCloudDaemonMode`): serve the cloud protocol over a VM-local
/// transport until release stops the daemon.
fn run_cloud_guest_daemon_mode() -> Result<i32, String> {
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .map_err(|error| error.to_string())?;
    match runtime.block_on(pa_daemon::cloud_guest::run_guest_daemon()) {
        Ok(()) => Ok(0),
        Err(error) => Err(format!("{error:#}")),
    }
}

/// Run the daemon session-worker runtime (the process the supervisor spawns
/// for each live session).
fn run_worker_mode() -> Result<i32, String> {
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .map_err(|error| error.to_string())?;
    match runtime.block_on(pa_daemon::worker::run_worker()) {
        Ok(()) => Ok(0),
        Err(error) => Err(format!("{error:#}")),
    }
}

/// Format an io error the way Node.js prints it for the same syscall, so the
/// `Error: Cannot use cwd <dir>: <message>` text matches the TS product.
fn node_style_error(error: &std::io::Error, syscall: &str, from: &str, to: &str) -> String {
    match error.kind() {
        std::io::ErrorKind::NotFound => {
            format!("ENOENT: no such file or directory, {syscall} '{from}' -> '{to}'")
        }
        std::io::ErrorKind::NotADirectory => {
            format!("ENOTDIR: not a directory, {syscall} '{from}' -> '{to}'")
        }
        std::io::ErrorKind::PermissionDenied => {
            format!("EACCES: permission denied, {syscall} '{from}' -> '{to}'")
        }
        _ => error.to_string(),
    }
}
