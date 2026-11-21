//! Ship and watch through a real daemon session: `prime-agent --mode daemon`
//! (pa-ship installed), a scripted provider whose turns run kernel cells, a
//! real Python kernel, and a fake `gh` on PATH. A typed turn starts a watch
//! and arms its check-in; the next turn's pass reads the pull request
//! through `bash()` (`gh pr view` answers MERGED) and the watch ends with
//! `merged`; a second watch's pending check-in is cancelled by an abort
//! and that watch ends at once with `wakeup_cancelled`. The `ship_*` events
//! reach the local telemetry mirror (`<agent dir>/telemetry.jsonl`).
#![cfg(all(unix, feature = "ship"))]

use std::io::{BufRead, BufReader, Write};
use std::os::unix::fs::PermissionsExt;
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

use pa_types::platform::test_isolation::TestState;
use serde_json::{Value, json};

/// The kernel Python with prime-agent-runtime installed (the sandbox
/// HOME's venv, bootstrapped by this checkout's binary). Skipped, with a
/// note, without one.
fn kernel_python() -> Option<PathBuf> {
    pa_types::platform::test_isolation::test_kernel_python("PA_CORE_KERNEL_PYTHON")
}

const BINDING: &str = r#"{"pr": 12, "repo": "octo/widgets", "host": "github.com", "login": "octocat", "head": "feature", "base": "main", "remote": "origin", "baseRemote": "origin"}"#;

/// A cell that starts the watch from the typed turn and arms its check-in
/// ten minutes out (it never fires during the test), then writes what
/// `ship.start` said to `marker`.
fn start_cell(marker: &str) -> String {
    format!(
        "import json\n\
         from rlm import host_request\n\
         from rlm.schedule import schedule_wakeup\n\
         started = await host_request('ship.start', {{'binding': json.loads('{BINDING}'), 'reviews': False, 'effortLevel': None, 'putUp': {{}}}})\n\
         if started.get('started'):\n    await schedule_wakeup(600, started['wakePrompt'], 'checks run')\n\
         open('{marker}', 'w').write(json.dumps({{'started': started.get('started'), 'reason': started.get('reason')}}))\n"
    )
}

/// The pass `ship.tend` takes: `gh pr view` and the checked-out branch
/// through `bash()`, then `ship.pass`; its reply goes to `pass.json`.
const PASS_CELL: &str = "import json\n\
     from rlm import host_request\n\
     from rlm.bash import bash\n\
     view = json.loads((await bash('gh pr view 12 --json state,headRefOid')).output)\n\
     branch = (await bash('git branch --show-current')).output.strip()\n\
     reply = await host_request('ship.pass', {'pr': 12, 'state': view['state'], 'headSha': view['headRefOid'], 'branch': branch})\n\
     open('pass.json', 'w').write(json.dumps(reply))\n";

fn cell_turn(id: &str, code: &str) -> Value {
    json!({"content": [
        {"type": "toolCall", "name": "python_repl", "id": id, "arguments": {"code": code}}
    ]})
}

fn text_turn(text: &str) -> Value {
    json!({"content": [{"type": "text", "text": text}]})
}

fn faux_script(dir: &Path) -> PathBuf {
    let path = dir.join("faux-script.json");
    let responses = vec![
        cell_turn("toolu_start01", &start_cell("started.json")),
        text_turn("Watching pull request #12."),
        cell_turn("toolu_pass01", PASS_CELL),
        text_turn("It is merged."),
        cell_turn("toolu_start02", &start_cell("restarted.json")),
        text_turn("Watching pull request #12 again."),
    ];
    std::fs::write(
        &path,
        json!({"engine": "faux", "responses": responses}).to_string(),
    )
    .expect("write faux script");
    path
}

/// `git` for the fixture checkout: no user or system config, UTC.
fn git(cwd: &Path, args: &[&str]) {
    let output = Command::new("git")
        .current_dir(cwd)
        .args(args)
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("TZ", "UTC")
        .env("GIT_AUTHOR_NAME", "Prime Agent Test")
        .env("GIT_AUTHOR_EMAIL", "test@example.invalid")
        .env("GIT_COMMITTER_NAME", "Prime Agent Test")
        .env("GIT_COMMITTER_EMAIL", "test@example.invalid")
        .output()
        .expect("git runs");
    assert!(
        output.status.success(),
        "git {args:?}: {}",
        String::from_utf8_lossy(&output.stderr)
    );
}

/// A checkout on `feature`, the pull request's head branch.
fn checkout(cwd: &Path) {
    std::fs::create_dir_all(cwd).expect("project dir");
    git(cwd, &["init", "-q", "-b", "main"]);
    std::fs::write(cwd.join("README.md"), "widgets\n").expect("readme");
    git(cwd, &["add", "README.md"]);
    git(cwd, &["commit", "-q", "-m", "start"]);
    git(cwd, &["checkout", "-q", "-b", "feature"]);
}

/// A fake `gh` whose `pr view` says the pull request is merged. Run once
/// with a bounded ETXTBSY retry (a sibling test's fork can hold the fresh
/// script's write handle), so the kernel's `bash()` never meets it.
fn fake_gh(bin: &Path) {
    std::fs::create_dir_all(bin).expect("bin dir");
    let gh = bin.join("gh");
    std::fs::write(
        &gh,
        "#!/bin/sh\n\
         [ \"$1\" = --warm ] && exit 0\n\
         if [ \"$1 $2\" = \"pr view\" ]; then\n  printf '%s\\n' '{\"state\":\"MERGED\",\"headRefOid\":\"0123456789abcdef0123456789abcdef01234567\"}'\n  exit 0\nfi\n\
         echo \"fake gh: $*\" >&2\nexit 1\n",
    )
    .expect("write fake gh");
    std::fs::set_permissions(&gh, std::fs::Permissions::from_mode(0o755)).expect("chmod");
    for attempt in 0.. {
        match Command::new(&gh).arg("--warm").status() {
            Ok(status) => {
                assert!(status.success());
                return;
            }
            Err(error) if error.raw_os_error() == Some(libc::ETXTBSY) && attempt < 100 => {
                std::thread::sleep(Duration::from_millis(10));
            }
            Err(error) => panic!("the fake gh runs: {error}"),
        }
    }
}

struct Supervisor {
    child: Child,
}

impl Drop for Supervisor {
    fn drop(&mut self) {
        pa_core::platform::process_tree::kill_child_tree(&mut self.child);
        let _ = self.child.wait();
    }
}

#[expect(
    clippy::zombie_processes,
    reason = "the returned guard's Drop kills and reaps the child; a readiness-timeout panic exits the test process, which reaps it"
)]
fn spawn_supervisor(socket: &Path, agent_dir: &Path, path_var: &str, python: &Path) -> Supervisor {
    let mut command = Command::new(env!("CARGO_BIN_EXE_prime-agent"));
    TestState::for_agent_dir(agent_dir).apply(&mut command);
    command
        .args(["--mode", "daemon", "--daemon-socket"])
        .arg(socket)
        .env("PRIME_AGENT_CODING_AGENT_DIR", agent_dir)
        .env("PATH", path_var)
        .env("PRIME_AGENT_KERNEL_PYTHON", python)
        // The local mirror records what would leave the machine; a debug
        // build has no analytics endpoint.
        .env("PRIME_AGENT_TELEMETRY", "1")
        .env_remove("PI_OFFLINE")
        .env_remove("DO_NOT_TRACK")
        .env_remove("PRIME_AGENT_DISABLE_SHIP")
        .env_remove("PRIME_AGENT_DISABLE_CRON")
        .env_remove("PRIME_API_KEY")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    for var in [
        pa_daemon::worker::WORKER_ROLE_ENV,
        pa_daemon::worker::WORKER_TOKEN_ENV,
        pa_daemon::worker::WORKER_ACTIVE_SESSION_ID_ENV,
        pa_daemon::worker::WORKER_RECOVERY_JOURNAL_ENV,
        pa_daemon::worker::WORKER_SUPERVISOR_SOCKET_ENV,
        pa_daemon::worker::WORKER_SOCKET_ENV,
        pa_daemon::worker::WORKER_INSTANCE_ID_ENV,
        pa_daemon::worker::WORKER_SCRIPT_ENV,
    ] {
        command.env_remove(var);
    }
    command.env(
        pa_daemon::worker::WORKER_SUPERVISOR_LOST_EXIT_MS_ENV,
        "15000",
    );
    let child = command.spawn().expect("spawn prime-agent --mode daemon");
    let deadline = Instant::now() + Duration::from_secs(15);
    while Instant::now() < deadline {
        if socket.exists() {
            return Supervisor { child };
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    panic!("daemon socket never appeared");
}

struct Client {
    reader: BufReader<UnixStream>,
    writer: UnixStream,
}

impl Client {
    fn connect(socket: &Path) -> Client {
        let stream = UnixStream::connect(socket).expect("connect");
        let writer = stream.try_clone().expect("clone");
        let mut client = Client {
            reader: BufReader::new(stream),
            writer,
        };
        let hello = client.read_line(Duration::from_mins(1)).expect("hello");
        assert_eq!(hello["type"], "daemon_hello");
        client
    }

    /// The next line, or `None` when none came within `wait`.
    fn read_line(&mut self, wait: Duration) -> Option<Value> {
        let deadline = Instant::now() + wait;
        self.reader
            .get_mut()
            .set_read_timeout(Some(Duration::from_millis(100)))
            .expect("timeout");
        let mut line = String::new();
        loop {
            match self.reader.read_line(&mut line) {
                Ok(0) => panic!("the daemon closed the connection"),
                Ok(_) if line.trim().is_empty() => line.clear(),
                Ok(_) => return Some(serde_json::from_str(line.trim()).expect("parse line")),
                Err(_) if Instant::now() >= deadline => return None,
                Err(_) => {}
            }
        }
    }

    fn send(&mut self, id: &str, command: &Value) -> Value {
        let mut line = json!({
            "type": "command",
            "id": id,
            "protocol": { "name": "prime-agent.daemon", "version": 7 },
            "command": command,
        })
        .to_string();
        line.push('\n');
        self.writer.write_all(line.as_bytes()).expect("send");
        let deadline = Instant::now() + Duration::from_mins(2);
        loop {
            assert!(Instant::now() < deadline, "no response for {id}");
            let Some(line) = self.read_line(Duration::from_secs(1)) else {
                continue;
            };
            if line.get("id").and_then(Value::as_str) == Some(id) {
                return line;
            }
        }
    }
}

fn read_json(path: &Path) -> Value {
    let text = std::fs::read_to_string(path)
        .unwrap_or_else(|error| panic!("{} was not written: {error}", path.display()));
    serde_json::from_str(&text).expect("marker json")
}

/// The `ship_*` events in the telemetry mirror, once it holds `ended`
/// `ship_ended` events (the client delivers every ten seconds).
fn ship_events(agent_dir: &Path, ended: usize) -> Vec<(String, Value)> {
    let mirror = agent_dir.join("telemetry.jsonl");
    let deadline = Instant::now() + Duration::from_mins(1);
    loop {
        let events: Vec<(String, Value)> = std::fs::read_to_string(&mirror)
            .unwrap_or_default()
            .lines()
            .filter_map(|line| serde_json::from_str::<Value>(line).ok())
            .filter_map(|event| {
                let name = event["name"].as_str()?.to_string();
                name.starts_with("ship_")
                    .then(|| (name, event["properties"].clone()))
            })
            .collect();
        if events
            .iter()
            .filter(|(name, _)| name == "ship_ended")
            .count()
            >= ended
        {
            return events;
        }
        assert!(
            Instant::now() < deadline,
            "the mirror never held {ended} ship_ended events: {events:#?}"
        );
        std::thread::sleep(Duration::from_millis(200));
    }
}

/// The properties a test pins: the event's own fields, not the base
/// properties every event carries.
fn pinned(events: &[(String, Value)]) -> Vec<(String, Value)> {
    events
        .iter()
        .map(|(name, properties)| {
            let keep: &[&str] = match name.as_str() {
                "ship_started" => &["kind", "reason"],
                "ship_look" => &["cause", "result", "count"],
                "ship_ended" => &["reason", "count"],
                _ => &[],
            };
            let fields: serde_json::Map<String, Value> = keep
                .iter()
                .map(|key| ((*key).to_string(), properties[*key].clone()))
                .collect();
            (name.clone(), Value::Object(fields))
        })
        .collect()
}

#[test]
fn a_daemon_session_starts_a_watch_takes_a_pass_and_records_why_it_ended() {
    let Some(python) = kernel_python() else {
        return;
    };
    let dir = tempfile::tempdir_in(Path::new("/tmp").canonicalize().expect("canonical /tmp"))
        .expect("fixture dir");
    let root = dir.path();
    let agent_dir = root.join("agent");
    let session_dir = agent_dir.join("sessions");
    let cwd = root.join("project");
    std::fs::create_dir_all(&session_dir).expect("session dir");
    checkout(&cwd);
    let bin = root.join("bin");
    fake_gh(&bin);
    let path_var = format!("{}:/usr/local/bin:/usr/bin:/bin", bin.display());
    let script = faux_script(root);
    let socket = root.join("ship.sock");
    let _supervisor = spawn_supervisor(&socket, &agent_dir, &path_var, &python);
    let mut client = Client::connect(&socket);
    let created = client.send(
        "c1",
        &json!({
            "type": "create",
            "config": {
                "cwd": cwd.to_string_lossy(),
                "sessionDir": session_dir.to_string_lossy(),
                "script": script.to_string_lossy(),
            },
        }),
    );
    assert_eq!(created["success"], true, "create failed: {created}");
    let session_id = created["data"]["id"]
        .as_str()
        .or_else(|| created["data"]["sessionId"].as_str())
        .expect("session id")
        .to_string();
    let attached = client.send(
        "a1",
        &json!({ "type": "attach", "activeSessionId": session_id }),
    );
    assert_eq!(attached["success"], true, "attach failed: {attached}");
    let prompt = |client: &mut Client, id: &str, message: &str| {
        let sent = client.send(
            id,
            // Answered once the turn has settled, so the next prompt
            // reaches an idle session (a typed line, not a queued one).
            &json!({ "type": "prompt_and_wait", "activeSessionId": session_id, "message": message }),
        );
        assert_eq!(sent["success"], true, "prompt {id} failed: {sent}");
    };

    // The typed line starts the watch; its check-in is armed, so the run's
    // end leaves the watch on.
    prompt(&mut client, "p1", "/steward 12");
    assert_eq!(
        read_json(&cwd.join("started.json")),
        json!({"started": true, "reason": null})
    );

    // A pass: gh (the fake) says merged, so the watch ends.
    prompt(&mut client, "p2", "take a pass");
    let pass = read_json(&cwd.join("pass.json"));
    assert_eq!(
        (pass["active"].clone(), pass["reason"].clone()),
        (json!(false), json!("merged")),
        "{pass}"
    );

    // A new watch whose pending check-in an abort cancels ends at once.
    prompt(&mut client, "p3", "/steward 12");
    assert_eq!(
        read_json(&cwd.join("restarted.json"))["started"],
        json!(true)
    );
    let aborted = client.send(
        "x1",
        &json!({ "type": "abort", "activeSessionId": session_id }),
    );
    assert_eq!(aborted["success"], true, "abort failed: {aborted}");

    assert_eq!(
        pinned(&ship_events(&agent_dir, 2)),
        vec![
            (
                "ship_started".to_string(),
                json!({"kind": "watch", "reason": null})
            ),
            (
                "ship_look".to_string(),
                json!({"cause": "typed_line", "result": "ended", "count": 2})
            ),
            (
                "ship_ended".to_string(),
                json!({"reason": "merged", "count": 2})
            ),
            (
                "ship_started".to_string(),
                json!({"kind": "watch", "reason": null})
            ),
            (
                "ship_ended".to_string(),
                json!({"reason": "wakeup_cancelled", "count": 1})
            ),
        ]
    );
}
