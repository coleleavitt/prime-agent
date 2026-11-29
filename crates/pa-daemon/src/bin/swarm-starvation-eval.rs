//! Swarm starvation eval driver: the real-token harness run.
//!
//! Port of `packages/coding-agent/scripts/swarm-starvation-eval.ts` (#2353).
//! Drives a real daemon orchestrator session (children spawn through the
//! product `rlm.spawn` surface and reply over the agent-message path) across
//! crew sizes x message sizes x arrival patterns, then scores each trial
//! against the pre-registered defense lines in [`pa_core::swarm_eval`].
//!
//! This harness spends real model tokens; the
//! deterministic pieces (defense lines, prompts, verification, reporting,
//! argument parsing) live in `pa_core::swarm_eval`.
//!
//! Usage:
//!
//! ```text
//! swarm-starvation-eval --model provider/id [--sizes 2,5,10,20,40] \
//!   [--msg-size short|long] [--pattern spread|burst] [--trials N] \
//!   [--gap-seconds S] [--timeout-minutes M|inf] [--out DIR] [--seed N] \
//!   [--socket PATH]
//! ```
//!
//! The daemon must already be running (its default socket is used unless
//! `--socket` overrides it); each trial creates its own session under a
//! temporary cwd/session dir, so no user session state is touched.

use std::fs;
use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use pa_core::swarm_eval::transcript::snapshot_from_transcript;
use pa_core::swarm_eval::{
    DefenseVerdict,
    EvalArgsError,
    MessagingStatsSnapshot,
    SwarmEvalConfig,
    SwarmEvalTrialResult,
    build_orchestrator_prompt,
    parse_answer_line,
    render_markdown_report,
    seeded_secrets,
    trial_deadline,
    trial_result_from_snapshot,
};
use pa_types::platform::transport::{BlockingTransportStream, connect_blocking};
use serde_json::{Value, json};

/// A blocking JSONL client for one daemon socket.
struct Client {
    reader: BufReader<Box<dyn BlockingTransportStream>>,
    writer: Box<dyn BlockingTransportStream>,
    request_id: u64,
}

impl Client {
    fn connect(socket: &Path) -> Result<Self, String> {
        let stream = connect_blocking(socket).map_err(|error| {
            format!(
                "failed to connect to the Prime Agent daemon at {}: {error}; start it with \
                 `prime-agent --mode daemon`",
                socket.display()
            )
        })?;
        let writer = stream
            .try_clone_box()
            .map_err(|error| format!("failed to clone the daemon socket: {error}"))?;
        let mut client = Self {
            reader: BufReader::new(stream),
            writer,
            request_id: 0,
        };
        // The daemon greets every client before it accepts commands.
        let hello = client.read_line(Duration::from_secs(15))?;
        if hello.get("type").and_then(Value::as_str) != Some("daemon_hello") {
            return Err(format!("unexpected daemon greeting: {hello}"));
        }
        Ok(client)
    }

    fn read_line(&mut self, timeout: Duration) -> Result<Value, String> {
        let deadline = Instant::now() + timeout;
        let mut line = String::new();
        loop {
            self.reader
                .get_ref()
                .set_read_timeout(Duration::from_millis(100))
                .map_err(|error| format!("failed to set the read timeout: {error}"))?;
            match self.reader.read_line(&mut line) {
                Ok(0) => return Err("the daemon closed the connection".to_string()),
                // A large frame can straddle the 100ms read windows: the
                // buffer resets only after a complete line is consumed, so
                // a read timeout keeps the partial bytes instead of
                // discarding them and failing the frame's parse.
                Ok(_) if line.trim().is_empty() => line.clear(),
                Ok(_) => {
                    return serde_json::from_str(line.trim())
                        .map_err(|error| format!("invalid daemon line: {error}"));
                }
                // Only the poll timeout (WouldBlock on Unix, TimedOut on
                // Windows) means "no line yet". Any other read error — a
                // reset or broken socket, invalid UTF-8 — is persistent,
                // so retrying would busy-loop the rest of the command
                // budget instead of failing the trial fast.
                Err(error)
                    if error.kind() == std::io::ErrorKind::WouldBlock
                        || error.kind() == std::io::ErrorKind::TimedOut =>
                {
                    if Instant::now() >= deadline {
                        return Err(format!("timed out reading from the daemon: {error}"));
                    }
                }
                Err(error) => return Err(format!("daemon socket error: {error}")),
            }
        }
    }

    fn command(&mut self, command: &Value, timeout: Duration) -> Result<Value, String> {
        self.request_id += 1;
        let id = format!("swarm-eval-{}", self.request_id);
        let envelope = json!({
            "type": "command",
            "id": id,
            "protocol": { "name": "prime-agent.daemon", "version": 7 },
            "command": command,
        });
        let mut line =
            serde_json::to_string(&envelope).map_err(|error| format!("serialize: {error}"))?;
        line.push('\n');
        self.writer
            .write_all(line.as_bytes())
            .map_err(|error| format!("failed to send command: {error}"))?;
        self.writer
            .flush()
            .map_err(|error| format!("failed to flush command: {error}"))?;
        // One fixed budget for the whole command: the daemon broadcasts
        // unsolicited frames (heartbeats_changed and friends) to attached
        // clients, and a full-timeout retry per frame would let a steady
        // broadcast stream delay the response — and the trial cleanup
        // behind it — indefinitely. Each read gets only what remains.
        let deadline = Instant::now() + timeout;
        loop {
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                return Err("timed out waiting for the command response".to_string());
            }
            let response = self.read_line(remaining)?;
            if response.get("id").and_then(Value::as_str) == Some(id.as_str()) {
                return Ok(response);
            }
        }
    }
}

fn main() {
    let argv: Vec<String> = std::env::args().skip(1).collect();
    let (socket, argv) = match socket_from_args(&argv) {
        Ok((socket, argv)) => (socket, argv),
        Err(message) => {
            eprintln!("{message}");
            std::process::exit(1);
        }
    };
    let config = match pa_core::swarm_eval::parse_eval_args(&argv) {
        Ok(config) => config,
        Err(EvalArgsError::Help) => {
            println!("See the header of swarm-starvation-eval.rs for usage.");
            return;
        }
        Err(EvalArgsError::Message(message)) => {
            eprintln!("{message}");
            std::process::exit(1);
        }
    };
    match run(&socket, &config) {
        Ok(()) => {}
        Err(message) => {
            eprintln!("{message}");
            std::process::exit(1);
        }
    }
}

/// The `--socket` flag overrides the daemon socket; it is extracted before
/// the shared parser because it addresses the driver itself, not the eval.
/// A trailing `--socket` without a value is an incomplete option, not an
/// omitted one: silently connecting to the default socket would spend real
/// tokens against the wrong daemon.
fn socket_from_args(argv: &[String]) -> Result<(PathBuf, Vec<String>), String> {
    let (socket, given, rest) = extract_flag(argv, "--socket");
    match (socket, given) {
        (Some(socket), _) => Ok((PathBuf::from(socket), rest)),
        (None, false) => Ok((pa_daemon::platform::default_daemon_socket_path(), rest)),
        (None, true) => Err("Missing value for --socket".to_string()),
    }
}

/// Pull one `--flag <value>` pair out of argv, leaving the rest. Returns
/// the value (absent when the flag is missing entirely or trails without
/// one) and whether the flag was present at all, so an incomplete option
/// can be told apart from an omitted one.
fn extract_flag(argv: &[String], flag: &str) -> (Option<String>, bool, Vec<String>) {
    let mut value = None;
    let mut given = false;
    let mut rest = Vec::new();
    let mut index = 0;
    while index < argv.len() {
        if argv[index] == flag {
            given = true;
            value = argv.get(index + 1).cloned();
            index += 2;
        } else {
            rest.push(argv[index].clone());
            index += 1;
        }
    }
    (value, given, rest)
}

/// The per-run tag: the process id plus the start time. It keeps two
/// harness processes launched in the same millisecond apart in every
/// per-run identity — the scratch root and the daemon session names,
/// which embed the same tag so a create is never refused over another
/// run's name.
fn run_tag() -> String {
    format!(
        "{}-{}",
        std::process::id(),
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_millis()
    )
}

/// Removes a scratch directory when the owner goes, on every return path.
struct RemoveDirOnDrop(PathBuf);

impl Drop for RemoveDirOnDrop {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

/// The per-run scratch root, uniquified by [`run_tag`].
fn runs_root_path(tag: &str) -> PathBuf {
    std::env::temp_dir().join(format!("swarm-eval-{tag}"))
}

/// The daemon session name for one trial. The embedded run tag keeps the
/// name unique across harness processes: a leftover live session from a
/// crashed run (or a concurrent eval on the same daemon) no longer
/// refuses the create — a refusal that used to skip the orphan reconcile
/// and leave the blocking session spending tokens — and the orphan
/// reconcile can address an otherwise-unidentifiable orphan by name.
fn session_name(run_tag: &str, size: usize, trial: usize) -> String {
    format!("swarm-eval-{run_tag}-{size}-{trial}")
}

fn run(socket: &Path, config: &SwarmEvalConfig) -> Result<(), String> {
    let mut client = Client::connect(socket)?;
    let tag = run_tag();
    let runs_root = runs_root_path(&tag);
    fs::create_dir_all(&runs_root).map_err(|error| format!("create runs root: {error}"))?;
    // Each trial removes its own root; the run's scratch root goes with the run.
    let _runs_root = RemoveDirOnDrop(runs_root.clone());

    let mut results: Vec<SwarmEvalTrialResult> = Vec::new();
    for &size in &config.sizes {
        for trial in 1..=config.trials {
            println!(
                "running crew size {size} trial {trial}/{} on {}",
                config.trials, config.model
            );
            let started = Instant::now();
            match run_trial(&mut client, socket, config, size, trial, &runs_root, &tag) {
                Ok(result) => results.push(result),
                Err(message) => {
                    eprintln!("trial failed: {message}");
                    // An errored trial stays in the sweep as its own row:
                    // zeroed counters, a failed task, and the error as the
                    // instant-fail reason. The report can then never cover a
                    // subset of the planned trials, and a never-completed
                    // crew size cannot hide behind the rows that did.
                    results.push(trial_result_from_snapshot(
                        config,
                        size,
                        trial,
                        &MessagingStatsSnapshot::default(),
                        false,
                        Some(format!("trial error: {message}")),
                        started.elapsed().as_secs_f64(),
                    ));
                }
            }
        }
    }
    if results.is_empty() {
        return Err("no trials completed".to_string());
    }

    let markdown = render_markdown_report(&results, config);
    let out_dir = PathBuf::from(&config.out_dir);
    fs::create_dir_all(&out_dir)
        .map_err(|error| format!("create {}: {error}", out_dir.display()))?;
    fs::write(out_dir.join("report.md"), &markdown)
        .map_err(|error| format!("write report.md: {error}"))?;
    let json_report = json!({ "config": config, "results": results });
    fs::write(
        out_dir.join("report.json"),
        serde_json::to_string_pretty(&json_report)
            .map_err(|error| format!("serialize report: {error}"))?,
    )
    .map_err(|error| format!("write report.json: {error}"))?;
    println!("{markdown}");
    println!("reports written to {}", out_dir.display());
    Ok(())
}

fn run_trial(
    client: &mut Client,
    socket: &Path,
    config: &SwarmEvalConfig,
    size: usize,
    trial: usize,
    runs_root: &Path,
    run_tag: &str,
) -> Result<SwarmEvalTrialResult, String> {
    let started = Instant::now();
    let (provider, model_id) = config
        .model
        .split_once('/')
        .ok_or_else(|| format!("model must be provider/id, got {}", config.model))?;
    let trial_root = runs_root.join(format!("size-{size}-trial-{trial}"));
    let sessions_dir = trial_root.join("sessions");
    fs::create_dir_all(&sessions_dir).map_err(|error| format!("create trial dir: {error}"))?;

    // The derived trial seed is `seed + 31 * size + trial` (i64). The
    // argument parser rejects a sweep that cannot represent it, but a
    // hand-built config still reaches here: the checked arithmetic fails
    // this trial cleanly instead of panicking (or silently wrapping the
    // seed in release builds).
    let size_seed = i64::try_from(size)
        .map_err(|_| format!("crew size {size} is too large to derive a trial seed"))?;
    let trial_seed = i64::try_from(trial)
        .map_err(|_| format!("trial {trial} is too large to derive a trial seed"))?;
    let seed = 31_i64
        .checked_mul(size_seed)
        .and_then(|offset| config.seed.checked_add(offset))
        .and_then(|seed| seed.checked_add(trial_seed))
        .ok_or_else(|| {
            format!(
                "seed {} with size {size} and trial {trial} overflows the derived trial seed",
                config.seed
            )
        })?;
    let secrets = seeded_secrets(seed, size);
    let prompt = build_orchestrator_prompt(config, size, &secrets);

    // The create's result classes decide the cleanup: a successful create
    // hands the session id to the shared cleanup below; a refused create
    // (the daemon answered) is authoritative — nothing was created; a
    // lost create response (timeout or transport reset) is ambiguous —
    // the daemon may already have created the trial's session, and with
    // no id returned it would outlive the run as a live orphan.
    let name = session_name(run_tag, size, trial);
    let create_result = client.command(
        &json!({
            "type": "create",
            "name": name,
            "config": {
                "cwd": trial_root.to_string_lossy(),
                "sessionDir": sessions_dir.to_string_lossy(),
                "provider": provider,
                "model": model_id,
            },
        }),
        Duration::from_mins(2),
    );
    let created = match create_result {
        Ok(response) if response.get("success").and_then(Value::as_bool) == Some(true) => {
            response.get("data").cloned().unwrap_or(Value::Null)
        }
        Ok(response) => {
            let _ = fs::remove_dir_all(&trial_root);
            return Err(format!("command failed: {response}"));
        }
        Err(error) => {
            // Reconcile the trial's own sessions dir over a fresh
            // connection and kill whatever the daemon reports there
            // before reporting the failure.
            let reconcile = reconcile_orphaned_create(client, socket, &sessions_dir, &name);
            let _ = fs::remove_dir_all(&trial_root);
            return Err(format!(
                "create failed: {error}; {}",
                reconcile_outcome(reconcile)
            ));
        }
    };
    let session_id = created
        .get("activeSessionId")
        .or_else(|| created.get("id"))
        .and_then(Value::as_str);
    let Some(session_id) = session_id else {
        // A create that answered success but carried no id can still have
        // left a live session: the daemon named the resident, and without
        // an id there is nothing to drive or kill directly. The reconcile
        // (row pass plus the name-addressed kill) is the only cleanup
        // that can reach it before the trial dir goes.
        let reconcile = reconcile_orphaned_create(client, socket, &sessions_dir, &name);
        let _ = fs::remove_dir_all(&trial_root);
        return Err(format!(
            "create returned no session id: {created}; {}",
            reconcile_outcome(reconcile)
        ));
    };
    let session_id = session_id.to_string();

    let outcome = drive_trial(
        client,
        config,
        size,
        trial,
        &session_id,
        &secrets,
        &prompt,
        started,
    );
    // The TS harness disposes the orchestrator in a `finally` block on every
    // path; this is the port's equivalent: the session is killed and the
    // trial directory removed whether the trial scored or errored, so a
    // failed prompt, poll, or stats request can never leave a live
    // orchestrator issuing real model requests after the trial ends.
    let cleanup = kill_session(client, socket, &session_id).map(|_| ());
    let _ = fs::remove_dir_all(&trial_root);
    match (outcome, cleanup) {
        (outcome, Ok(())) => outcome,
        // A scored trial whose session could not be confirmed killed is
        // not a completed trial: the row keeps its measurements but fails
        // with the cleanup failure, mirroring how the instant-fail fold
        // treats a rate-limit error.
        (Ok(mut result), Err(cleanup_error)) => {
            result.instant_fail = Some(format!("cleanup failed: {cleanup_error}"));
            result.verdict = DefenseVerdict::Fail;
            Ok(result)
        }
        (Err(message), Err(cleanup_error)) => Err(format!("{message}; {cleanup_error}")),
    }
}

/// After an ambiguous `create` (the response was lost to a timeout or a
/// transport reset), the daemon may still have created the trial's session
/// under the trial's own sessions dir — with no id ever returned, it would
/// outlive the run. The reconcile lists that dir over a fresh connection
/// and kills every session the daemon reports under it. Matching by the
/// trial's unique sessions dir keeps a concurrent harness process's or a
/// user's live session out of the kill set.
///
/// The list's path filter cannot see every orphan, though: a resident whose
/// `get_state` fails is summarized as a recovering row with neither a
/// `sessionFile` nor an `activeSessionId` (and a create still in flight
/// may not have written its session file at all), so the row filter would
/// skip the exact live session this pass exists to kill. The daemon
/// resolves a kill by the resident's name label too, and the trial's
/// session name embeds this run's process-unique tag, so a kill addressed
/// to the name reaches the orphan — and only this run's orphan. An
/// envelope saying the session is unknown means the create never landed
/// (or the path pass already killed it): settled, not an error.
///
/// The list pass is best-effort: a list that never answers (or answers
/// without a sessions field) is recorded, not fatal — the name-addressed
/// kill still runs, because the name is the only address an unlistable
/// orphan answers on. The fresh connection the passes prefer is
/// best-effort the same way: a reconnect that fails is recorded and the
/// passes fall back to the client in hand, which on the no-id path just
/// completed the create round trip. Only a name kill that cannot reach
/// the daemon fails the reconcile, carrying the reconnect and list
/// pass's errors along when there are any.
fn reconcile_orphaned_create(
    client: &mut Client,
    socket: &Path,
    sessions_dir: &Path,
    session_name: &str,
) -> Result<usize, String> {
    // The fresh connection heals the sweep's shared client when the
    // create's failure left its stream dead — every later pass needs a
    // live one. A reconnect that fails is recorded, not fatal: the
    // client in hand may still carry the passes (the no-id path's
    // create round trip just completed over it), and returning here
    // would abandon it and skip the name kill below, stranding the
    // orphan it exists to kill.
    let reconnect_error = match Client::connect(socket) {
        Ok(fresh) => {
            *client = fresh;
            None
        }
        Err(connect_error) => Some(format!("reconnect failed: {connect_error}")),
    };

    // The row pass is best-effort: a list that never answers (or one
    // without a sessions field) must not skip the name kill below — the
    // name is the only address an unlistable orphan still answers on.
    // The same holds for a kill the row pass loses mid-flight: the
    // daemon is tried by name, and only a name kill that cannot reach
    // the daemon fails the reconcile.
    let mut killed = 0;
    let mut row_pass_error = None;
    match kill_listed_orphans(client, socket, sessions_dir) {
        Ok(row_kills) => killed += row_kills,
        Err(error) => row_pass_error = Some(error),
    }
    // The name-addressed kill of last resort: it reaches the orphan the
    // row pass above cannot see (see the doc comment), and it runs even
    // when that pass could not list the dir — or the fresh connection
    // never came up. Only a success envelope counts as a kill — an
    // unknown-session answer means there was nothing left to kill.
    match kill_session(client, socket, session_name) {
        Ok(response) if response.get("success").and_then(Value::as_bool) == Some(true) => {
            killed += 1;
        }
        Ok(_) => {}
        Err(name_error) => {
            let mut failure = Vec::new();
            if let Some(reconnect_error) = reconnect_error {
                failure.push(reconnect_error);
            }
            if let Some(row_pass_error) = row_pass_error {
                failure.push(row_pass_error);
            }
            failure.push(format!("the name-addressed kill failed: {name_error}"));
            return Err(failure.join("; "));
        }
    }
    Ok(killed)
}

/// The reconcile's row pass: list the trial's own sessions dir and kill
/// every daemon-reported row whose session file lives under it (the path
/// filter's concurrent-session guard, described on
/// [`reconcile_orphaned_create`]). The caller treats a failure here as
/// best-effort: the name-addressed kill still runs.
fn kill_listed_orphans(
    client: &mut Client,
    socket: &Path,
    sessions_dir: &Path,
) -> Result<usize, String> {
    let listed = client
        .command(
            &json!({
                "type": "list",
                "all": true,
                "sessionDir": sessions_dir.to_string_lossy(),
            }),
            Duration::from_secs(30),
        )
        .map_err(|error| format!("the trial sessions list failed: {error}"))?;
    let rows = listed
        .get("data")
        .and_then(|data| data.get("sessions"))
        .and_then(Value::as_array)
        .ok_or_else(|| "the trial sessions list returned no sessions field".to_string())?;
    let mut killed = 0;
    for row in rows {
        // `list { all: true, sessionDir }` also appends the daemon's other
        // live residents (unmatched by the listed dir) and their passive
        // children; only rows whose session file lives under the trial's
        // own sessions dir are ours to kill — a concurrent eval's or a
        // user's session on the same daemon must survive the reconcile.
        let under_trial_dir = row
            .get("sessionFile")
            .and_then(Value::as_str)
            .is_some_and(|session_file| Path::new(session_file).starts_with(sessions_dir));
        if !under_trial_dir {
            continue;
        }
        let Some(orphan_id) = row.get("activeSessionId").and_then(Value::as_str) else {
            continue;
        };
        kill_session(client, socket, orphan_id)?;
        killed += 1;
    }
    Ok(killed)
}

/// The reconcile's verdict for the trial's error string: how many
/// orphaned sessions died, or the transport-level failure that left
/// their fate unknown.
fn reconcile_outcome(reconcile: Result<usize, String>) -> String {
    match reconcile {
        Ok(0) => "reconcile found no orphaned session".to_string(),
        Ok(count) => format!("reconcile killed {count} orphaned session(s)"),
        Err(reconcile_error) => format!("reconcile failed: {reconcile_error}"),
    }
}

/// The cleanup kill. Unlike a scored command, a transport failure here
/// leaves the session's fate unknown — the daemon can be alive with the
/// orchestrator still mid-turn — so the kill is retried once over a fresh
/// connection before the failure propagates into the trial. A response
/// envelope (even `success: false`, e.g. an unknown session) is the
/// daemon's authoritative answer and settles the cleanup.
fn kill_session(client: &mut Client, socket: &Path, session_id: &str) -> Result<Value, String> {
    let command = json!({ "type": "kill", "activeSessionId": session_id });
    let response = match client.command(&command, Duration::from_secs(30)) {
        Ok(response) => response,
        Err(first_error) => {
            let mut retry = Client::connect(socket)
                .map_err(|connect_error| format!("{first_error}; reconnect: {connect_error}"))?;
            let retry_result = retry.command(&command, Duration::from_secs(30));
            // The fresh connection heals the shared client for the sweep's
            // later trials.
            *client = retry;
            retry_result.map_err(|retry_error| {
                format!("cleanup kill failed on both connections ({first_error}; {retry_error})")
            })?
        }
    };
    Ok(response)
}

/// The post-create trial body: prompt, poll, verify, and score. Cleanup is
/// owned by [`run_trial`], which kills the session on every outcome.
#[expect(
    clippy::too_many_arguments,
    reason = "lint exception, kept narrow (AGENTS.md lint discipline): the body needs the trial's whole addressable state — client, config, sweep coordinates, session id, secrets, prompt, and start — and a context struct would only reshuffle the same seven values between call sites"
)]
fn drive_trial(
    client: &mut Client,
    config: &SwarmEvalConfig,
    size: usize,
    trial: usize,
    session_id: &str,
    secrets: &[u32],
    prompt: &str,
    started: Instant,
) -> Result<SwarmEvalTrialResult, String> {
    let _ = command_data(
        client,
        &json!({ "type": "prompt", "activeSessionId": session_id, "message": prompt }),
        Duration::from_mins(1),
    )?;

    // `--timeout-minutes inf` parses to an unbounded wait, and any
    // non-representable finite value degrades to unbounded instead of
    // panicking in `Duration::from_secs_f64`.
    let deadline = trial_deadline(config.timeout_minutes);
    let mut answer_text = None;
    loop {
        let text = command_data(
            client,
            &json!({ "type": "get_last_assistant_text", "activeSessionId": session_id }),
            Duration::from_secs(30),
        )?
        .get("text")
        .and_then(Value::as_str)
        .map(str::to_string);
        let running = running_children(client, session_id)?;
        if running == 0 && parse_answer_line(text.as_deref()).is_some() {
            answer_text = text;
            break;
        }
        if deadline.is_some_and(|at| Instant::now() >= at) {
            break;
        }
        std::thread::sleep(Duration::from_secs(2));
    }

    let messages = command_data(
        client,
        &json!({ "type": "get_messages", "activeSessionId": session_id }),
        Duration::from_mins(1),
    )?
    .get("messages")
    .and_then(Value::as_array)
    .cloned()
    .unwrap_or_default();
    let session_stats = command_data(
        client,
        &json!({
            "type": "get_session_stats",
            "activeSessionId": session_id,
            "includeMessagingStats": true,
        }),
        Duration::from_secs(30),
    )?;

    let expected: Vec<u64> = secrets.iter().map(|secret| u64::from(*secret)).collect();
    let answer = parse_answer_line(answer_text.as_deref());
    let task_success = answer.as_deref() == Some(expected.as_slice());
    let instant_fail = rate_limit_failure(&messages);

    let snapshot = trial_snapshot(&session_stats, &messages);
    Ok(trial_result_from_snapshot(
        config,
        size,
        trial,
        &snapshot,
        task_success,
        instant_fail,
        started.elapsed().as_secs_f64(),
    ))
}

/// The trial's messaging snapshot: the session's live counters (upstream
/// #2352, `get_session_stats` with `includeMessagingStats`) when the daemon
/// serves them, else the transcript-derived fallback over the
/// context-usage estimate.
fn trial_snapshot(session_stats: &Value, messages: &[Value]) -> MessagingStatsSnapshot {
    if let Some(live) = session_stats
        .get("messagingStats")
        .and_then(|stats| serde_json::from_value(stats.clone()).ok())
    {
        return live;
    }
    let context_tokens = session_stats
        .get("contextUsage")
        .and_then(|usage| usage.get("tokens"))
        .and_then(Value::as_u64);
    snapshot_from_transcript(messages, context_tokens)
}

fn command_data(client: &mut Client, command: &Value, timeout: Duration) -> Result<Value, String> {
    let response = client.command(command, timeout)?;
    if response.get("success").and_then(Value::as_bool) != Some(true) {
        return Err(format!("command failed: {response}"));
    }
    Ok(response.get("data").cloned().unwrap_or(Value::Null))
}

fn running_children(client: &mut Client, session_id: &str) -> Result<usize, String> {
    let data = command_data(
        client,
        &json!({ "type": "get_rlm_children", "activeSessionId": session_id }),
        Duration::from_secs(30),
    )?;
    Ok(data
        .get("children")
        .and_then(Value::as_array)
        .map(|rows| {
            rows.iter()
                .filter(|row| row.get("status").and_then(Value::as_str) == Some("running"))
                .count()
        })
        .unwrap_or_default())
}

/// A rate-limit model error during the trial is an instant failure.
fn rate_limit_failure(messages: &[Value]) -> Option<String> {
    messages.iter().find_map(|message| {
        let stop_reason_error = message.get("stopReason").and_then(Value::as_str) == Some("error");
        let error = message
            .get("errorMessage")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_ascii_lowercase();
        let rate_limited = error.contains("429")
            || error.contains("rate limit")
            || error.contains("too many requests");
        (stop_reason_error && rate_limited).then(|| "rate-limit error during trial".to_string())
    })
}
