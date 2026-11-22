//! Claude Code's `bubble` permission mode end to end against the real
//! supervisor (`docs/design-agent-fork.md` section 6): a parent worker's
//! kernel spawns an `agent="fork"` child, the fork's kernel asks the user (a
//! `goal.propose`, which asks through `features::confirm`), and the question
//! lands on the PARENT's `confirmation` status with the fork named. Answering
//! it on the parent settles the fork's waiting call: the fork reads the
//! answer's notice.
#![expect(
    clippy::too_many_lines,
    reason = "fn length is a style gate, not correctness"
)]
#![cfg(unix)]

use std::io::{BufRead, BufReader, Write};
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

use pa_types::platform::test_isolation::TestState;
use serde_json::{Value, json};

struct Daemon {
    child: Child,
}

impl Drop for Daemon {
    fn drop(&mut self) {
        pa_core::platform::process_tree::kill_child_tree(&mut self.child);
        let _ = self.child.wait();
    }
}

fn spawn_supervisor(socket: &Path, agent_dir: &Path, kernel_python: &Path) -> Daemon {
    let binary = env!("CARGO_BIN_EXE_pa-daemon");
    let log_file = std::fs::File::create(socket.with_extension("daemon.log")).expect("log file");
    let child = TestState::for_agent_dir(agent_dir)
        .apply(&mut Command::new(binary))
        .arg("supervisor")
        .arg("--socket")
        .arg(socket)
        .arg("--agent-dir")
        .arg(agent_dir)
        .env("PRIME_AGENT_KERNEL_PYTHON", kernel_python)
        .env("PRIME_AGENT_CODING_AGENT_DIR", agent_dir)
        .env_remove("RLM_DEPTH")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::from(log_file))
        // A supervisor killed at teardown must not leak its session workers.
        .env(
            pa_daemon::worker::WORKER_SUPERVISOR_LOST_EXIT_MS_ENV,
            "15000",
        )
        .spawn()
        .expect("spawn pa-daemon supervisor");
    let deadline = Instant::now() + Duration::from_secs(15);
    while UnixStream::connect(socket).is_err() {
        assert!(Instant::now() < deadline, "supervisor socket never came up");
        std::thread::sleep(Duration::from_millis(20));
    }
    Daemon { child }
}

struct Client {
    reader: BufReader<UnixStream>,
    writer: UnixStream,
    next_id: u64,
}

impl Client {
    fn connect(socket: &Path) -> Self {
        let stream = UnixStream::connect(socket).expect("connect supervisor");
        stream
            .set_read_timeout(Some(Duration::from_millis(100)))
            .expect("set timeout");
        let writer = stream.try_clone().expect("clone socket");
        let mut client = Client {
            reader: BufReader::new(stream),
            writer,
            next_id: 0,
        };
        let hello = client.read_line(Instant::now() + Duration::from_secs(30));
        assert_eq!(hello["type"], "daemon_hello");
        client
    }

    fn read_line(&mut self, deadline: Instant) -> Value {
        let mut line = String::new();
        loop {
            match self.reader.read_line(&mut line) {
                Ok(0) => panic!("supervisor closed the connection"),
                Ok(_) if line.trim().is_empty() => line.clear(),
                Ok(_) => return serde_json::from_str(line.trim()).expect("parse line"),
                Err(error) => assert!(
                    Instant::now() < deadline,
                    "timed out waiting for a supervisor line: {error}"
                ),
            }
        }
    }

    /// Send one command and wait (bounded) for its response.
    fn send(&mut self, command: &Value, budget: Duration) -> Value {
        self.next_id += 1;
        let id = format!("c{}", self.next_id);
        let envelope = json!({
            "type": "command",
            "id": id,
            "protocol": { "name": "prime-agent.daemon", "version": 7 },
            "command": command,
        });
        let mut line = serde_json::to_string(&envelope).expect("serialize command");
        line.push('\n');
        self.writer.write_all(line.as_bytes()).expect("send");
        let deadline = Instant::now() + budget;
        loop {
            let line = self.read_line(deadline);
            if line.get("id").and_then(Value::as_str) == Some(id.as_str()) {
                return line;
            }
        }
    }
}

fn write_faux_script(dir: &Path, name: &str, responses: &Value) -> PathBuf {
    let path = dir.join(format!("{name}.json"));
    std::fs::write(
        &path,
        json!({ "engine": "faux", "responses": responses }).to_string(),
    )
    .expect("write faux script");
    path
}

/// A `python_repl` cell that runs `body` and records success or the traceback.
fn recorded_cell(receipts: &Path, name: &str, body: &str) -> String {
    let ok = receipts.join(format!("{name}.json")).display().to_string();
    let error = receipts.join(format!("{name}.error")).display().to_string();
    let body = body.replace('\n', "\n    ");
    format!(
        "import json, traceback\ntry:\n    {body}\n    open({ok:?}, \"w\").write(json.dumps(result))\nexcept Exception:\n    open({error:?}, \"w\").write(traceback.format_exc())\n    raise"
    )
}

fn tool_call(code: &str) -> Value {
    json!({ "content": [
        { "type": "toolCall", "name": "python_repl", "arguments": { "code": code } },
    ] })
}

fn log_tail(socket: &Path) -> String {
    let log = std::fs::read_to_string(socket.with_extension("daemon.log")).unwrap_or_default();
    log.chars()
        .rev()
        .take(4000)
        .collect::<String>()
        .chars()
        .rev()
        .collect()
}

fn receipt_error(receipts: &Path) -> String {
    ["spawn", "propose"]
        .iter()
        .filter_map(|name| std::fs::read_to_string(receipts.join(format!("{name}.error"))).ok())
        .collect::<Vec<_>>()
        .join("\n")
}

#[test]
fn a_fork_childs_question_is_answered_on_the_parent() {
    let Some(kernel_python) =
        pa_types::platform::test_isolation::test_kernel_python("PA_E2E_KERNEL_PYTHON")
    else {
        return;
    };
    let dir = tempfile::TempDir::new().expect("temp dir");
    let socket = dir.path().join("daemon.sock");
    let agent_dir = dir.path().join("agent");
    let sessions_dir = agent_dir.join("sessions");
    let receipts = dir.path().join("receipts");
    std::fs::create_dir_all(&sessions_dir).expect("sessions dir");
    std::fs::create_dir_all(&receipts).expect("receipts dir");
    // `goal.propose` asks the user only when proposals are on.
    std::fs::write(
        agent_dir.join("settings.json"),
        json!({ "experimental": { "modelProposedGoals": true } }).to_string(),
    )
    .expect("settings");

    // The parent's turn forks; later turns only absorb notices.
    let spawn = recorded_cell(
        &receipts,
        "spawn",
        "import rlm\nhandle = await rlm.spawn(\"propose the lane goal\", name=\"forked\", agent=\"fork\")\nresult = handle.rlm_child_id",
    );
    let mut parent = vec![tool_call(&spawn), json!({ "text": "forked it" })];
    parent.extend(std::iter::repeat_n(
        json!({ "text": "parent turn done" }),
        8,
    ));
    let parent_script = write_faux_script(dir.path(), "parent", &Value::Array(parent));
    // The fork's turn proposes a goal: the user is asked through
    // `features::confirm`, which a fork routes to its parent.
    let propose = recorded_cell(
        &receipts,
        "propose",
        "from rlm import host_request\nresult = await host_request(\"goal.propose\", {\"condition\": \"ship the lane\"})",
    );
    let mut fork = vec![tool_call(&propose), json!({ "text": "proposed" })];
    fork.extend(std::iter::repeat_n(json!({ "text": "noted" }), 8));
    let fork_script = write_faux_script(dir.path(), "fork", &Value::Array(fork));

    let _daemon = spawn_supervisor(&socket, &agent_dir, &kernel_python);
    let mut client = Client::connect(&socket);
    let created = client.send(
        &json!({
            "type": "create",
            "name": "bubble-parent",
            "config": {
                "cwd": dir.path().to_string_lossy(),
                "sessionDir": sessions_dir.to_string_lossy(),
                "script": parent_script.to_string_lossy(),
                "childScript": fork_script.to_string_lossy(),
            },
        }),
        Duration::from_mins(1),
    );
    assert_eq!(created["success"], true, "create parent failed: {created}");
    let parent_id = created["data"]["activeSessionId"]
        .as_str()
        .or_else(|| created["data"]["id"].as_str())
        .expect("parent active session id")
        .to_string();
    let prompted = client.send(
        &json!({ "type": "prompt_and_wait", "activeSessionId": parent_id, "message": "fork a worker" }),
        Duration::from_mins(5),
    );
    assert_eq!(prompted["success"], true, "parent turn failed: {prompted}");

    // The fork's question appears on the parent's confirmation status.
    let deadline = Instant::now() + Duration::from_mins(3);
    let question = loop {
        let state = client.send(
            &json!({ "type": "get_state", "activeSessionId": parent_id }),
            Duration::from_secs(30),
        );
        let pending = state["data"]["featureStatus"]["confirmation"]["status"]["confirmations"]
            .as_array()
            .and_then(|pending| pending.first().cloned());
        if let Some(question) = pending {
            break question;
        }
        assert!(
            Instant::now() < deadline,
            "no question reached the parent; parent state: {state}; cell errors: {}; daemon log: {}",
            receipt_error(&receipts),
            log_tail(&socket)
        );
        std::thread::sleep(Duration::from_millis(100));
    };
    assert_eq!(
        (&question["agent"], &question["action"]),
        (&json!("forked"), &json!("Set the session goal")),
        "{question}"
    );

    // The parent's user declines it, on the parent.
    let answered = client.send(
        &json!({
            "type": "answer_feature_confirmation",
            "activeSessionId": parent_id,
            "confirmationId": question["id"],
            "allow": false,
        }),
        Duration::from_secs(30),
    );
    assert_eq!(
        answered["data"],
        json!({ "answered": true }),
        "answer failed: {answered}"
    );

    // The fork's waiting call settled with that answer: its notice reaches
    // the fork's conversation.
    let children = client.send(
        &json!({ "type": "get_rlm_children", "activeSessionId": parent_id }),
        Duration::from_secs(30),
    );
    let fork_id = children["data"]
        .to_string()
        .split("\"activeSessionId\":\"")
        .nth(1)
        .and_then(|rest| rest.split('"').next())
        .map(str::to_string)
        .unwrap_or_else(|| panic!("the fork's live id: {children}"));
    let deadline = Instant::now() + Duration::from_mins(2);
    loop {
        let messages = client.send(
            &json!({ "type": "get_messages", "activeSessionId": fork_id }),
            Duration::from_secs(30),
        );
        if messages["data"]
            .to_string()
            .contains("The user declined your proposed goal")
        {
            break;
        }
        assert!(
            Instant::now() < deadline,
            "the fork never read the parent's answer: {messages}; daemon log: {}",
            log_tail(&socket)
        );
        std::thread::sleep(Duration::from_millis(100));
    }
}
