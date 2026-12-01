//! `prime-agent webhook`: a token-gated local HTTP trigger that starts a
//! headless session per request. `POST /hook/<token>` with
//! `{"prompt": ..., "cwd": ..., "model": ...?, "teammate": ...?}` spawns
//! `prime-agent -p <prompt>` (this binary; as the named teammate, else the
//! `--teammate` default — the primary teammate) and answers with the run's
//! stdout as JSON - so scripts, cron jobs and CI can drive sessions the
//! way a person's `prime-agent -p` does. Binds 127.0.0.1 only by default;
//! the token lives in `<agent dir>/webhook-token` (created 0600 on first
//! start) unless `--token` carries one.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::Semaphore;

/// The token file inside the agent directory.
pub const WEBHOOK_TOKEN_FILE: &str = "webhook-token";
/// The default port (localhost).
pub const DEFAULT_PORT: u16 = 7901;
/// Requests are capped hard: headers and body.
const MAX_HEAD_BYTES: usize = 16 * 1024;
const MAX_BODY_BYTES: usize = 256 * 1024;

/// The command's exit code: the server runs until killed or errored.
pub(crate) fn run(args: &[String], agent_dir: &Path) -> i32 {
    let args = &args[1..];
    let mut port = DEFAULT_PORT;
    let mut bind = "127.0.0.1".to_string();
    let mut token_arg: Option<String> = None;
    let mut max_parallel = 2usize;
    let mut timeout_secs = 600u64;
    let mut teammate: Option<String> = None;
    let mut index = 0;
    while index < args.len() {
        match args[index].as_str() {
            "--port" => match args.get(index + 1).and_then(|v| v.parse().ok()) {
                Some(value) => {
                    port = value;
                    index += 2;
                }
                None => return usage("--port needs a number"),
            },
            "--bind" => match args.get(index + 1) {
                Some(value) => {
                    bind.clone_from(value);
                    index += 2;
                }
                None => return usage("--bind needs a host"),
            },
            "--token" => match args.get(index + 1) {
                Some(value) => {
                    token_arg = Some(value.clone());
                    index += 2;
                }
                None => return usage("--token needs text"),
            },
            "--max-parallel" => match args.get(index + 1).and_then(|v| v.parse().ok()) {
                Some(value) if value > 0 => {
                    max_parallel = value;
                    index += 2;
                }
                _ => return usage("--max-parallel needs a positive number"),
            },
            "--teammate" => match args.get(index + 1) {
                Some(value) => {
                    teammate = Some(value.clone());
                    index += 2;
                }
                None => return usage("--teammate needs a teammate name"),
            },
            "--timeout" => match args.get(index + 1).and_then(|v| v.parse().ok()) {
                Some(value) if value > 0 => {
                    timeout_secs = value;
                    index += 2;
                }
                _ => return usage("--timeout needs a positive number of seconds"),
            },
            "help" | "--help" | "-h" => {
                print_help();
                return 0;
            }
            other => return usage(&format!("unknown argument {other:?}")),
        }
    }
    let token = match token_arg.map_or_else(|| load_or_create_token(agent_dir), Ok) {
        Ok(token) => token,
        Err(error) => {
            eprintln!("could not read the webhook token: {error}");
            return 1;
        }
    };
    let runtime = match tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
    {
        Ok(runtime) => runtime,
        Err(error) => {
            eprintln!("could not start the runtime: {error}");
            return 1;
        }
    };
    let address = format!("{bind}:{port}");
    let state = Arc::new(ServerState {
        token,
        permits: Semaphore::new(max_parallel),
        timeout: Duration::from_secs(timeout_secs),
        teammate,
    });
    let outcome = runtime.block_on(serve(&address, state));
    match outcome {
        Ok(()) => 0,
        Err(error) => {
            eprintln!("webhook server: {error}");
            1
        }
    }
}

struct ServerState {
    token: String,
    permits: Semaphore,
    timeout: Duration,
    /// The teammate a request without its own `teammate` runs as.
    teammate: Option<String>,
}

/// One parsed HTTP request.
#[derive(Debug, Default, PartialEq)]
struct Request {
    method: String,
    path: String,
    body: Vec<u8>,
}

/// Read one request from the stream: request line, headers, then the
/// Content-Length body. Returns `None` when the peer closes first.
async fn read_request(stream: &mut TcpStream) -> std::io::Result<Option<Request>> {
    let mut buffer = Vec::with_capacity(1024);
    let mut chunk = [0u8; 1024];
    let head_end = loop {
        if let Some(position) = find_head_end(&buffer) {
            break position;
        }
        if buffer.len() > MAX_HEAD_BYTES {
            return Ok(None);
        }
        let read = stream.read(&mut chunk).await?;
        if read == 0 {
            return Ok(None);
        }
        buffer.extend_from_slice(&chunk[..read]);
    };
    let head = String::from_utf8_lossy(&buffer[..head_end]).to_string();
    let mut lines = head.split("\r\n");
    let request_line = lines.next().unwrap_or_default().to_string();
    let mut parts = request_line.split_whitespace();
    let method = parts.next().unwrap_or_default().to_string();
    let path = parts.next().unwrap_or_default().to_string();
    let content_length = lines
        .filter_map(|line| line.split_once(':'))
        .find(|(name, _)| name.trim().eq_ignore_ascii_case("content-length"))
        .and_then(|(_, value)| value.trim().parse().ok())
        .unwrap_or(0);
    if content_length > MAX_BODY_BYTES {
        return Ok(None);
    }
    let mut body = buffer[head_end + 4..].to_vec();
    while body.len() < content_length {
        let read = stream.read(&mut chunk).await?;
        if read == 0 {
            break;
        }
        body.extend_from_slice(&chunk[..read]);
    }
    body.truncate(content_length);
    Ok(Some(Request { method, path, body }))
}

/// The blank line between head and body (`\r\n\r\n`), if it arrived.
fn find_head_end(buffer: &[u8]) -> Option<usize> {
    buffer.windows(4).position(|window| window == b"\r\n\r\n")
}

async fn serve(address: &str, state: Arc<ServerState>) -> anyhow::Result<()> {
    let listener = TcpListener::bind(address).await?;
    println!("webhook listening on http://{address}/hook/<token> (ctrl+c to stop)");
    loop {
        let (mut stream, _) = listener.accept().await?;
        let state = Arc::clone(&state);
        tokio::spawn(async move {
            if let Ok(Some(request)) = read_request(&mut stream).await {
                let response = handle(&request, &state).await;
                let _ = stream.write_all(&response).await;
                let _ = stream.shutdown().await;
            }
        });
    }
}

/// The response for one request, as HTTP bytes.
async fn handle(request: &Request, state: &ServerState) -> Vec<u8> {
    if request.path == "/healthz" {
        return respond(200, r#"{"ok":true}"#);
    }
    let Some(token) = request.path.strip_prefix("/hook/") else {
        return respond(404, r#"{"error":"not found"}"#);
    };
    if token != state.token {
        return respond(401, r#"{"error":"bad token"}"#);
    }
    if request.method != "POST" {
        return respond(405, r#"{"error":"POST only"}"#);
    }
    let Ok(body) = serde_json::from_slice::<serde_json::Value>(&request.body) else {
        return respond(400, r#"{"error":"body must be JSON"}"#);
    };
    let Some(prompt) = body.get("prompt").and_then(|v| v.as_str()) else {
        return respond(400, r#"{"error":"prompt is required"}"#);
    };
    if prompt.trim().is_empty() {
        return respond(400, r#"{"error":"prompt must not be empty"}"#);
    }
    let cwd = body
        .get("cwd")
        .and_then(|v| v.as_str())
        .filter(|cwd| !cwd.trim().is_empty())
        .map(PathBuf::from);
    let model = body
        .get("model")
        .and_then(|v| v.as_str())
        .filter(|model| !model.trim().is_empty());
    let teammate = body
        .get("teammate")
        .and_then(|v| v.as_str())
        .filter(|name| !name.trim().is_empty())
        .or(state.teammate.as_deref());
    let Ok(permit) = state.permits.acquire().await else {
        return respond(500, r#"{"error":"server shutting down"}"#);
    };
    let run = run_headless(prompt, cwd.as_deref(), model, teammate);
    let Ok(outcome) = tokio::time::timeout(state.timeout, run).await else {
        drop(permit);
        return respond(
            504,
            &format!(
                r#"{{"error":"run exceeded {} seconds"}}"#,
                state.timeout.as_secs()
            ),
        );
    };
    drop(permit);
    match outcome {
        Ok((exit, stdout, stderr)) => {
            let payload = serde_json::json!({
                "ok": exit == 0,
                "exit": exit,
                "output": stdout,
                "stderr": stderr,
            });
            respond(200, &payload.to_string())
        }
        Err(error) => respond(
            500,
            &serde_json::json!({ "error": error.to_string() }).to_string(),
        ),
    }
}

/// Spawn this binary as a headless run and collect its output. The child
/// is killed when the future is dropped, so the caller's timeout ends the
/// run instead of orphaning it.
async fn run_headless(
    prompt: &str,
    cwd: Option<&Path>,
    model: Option<&str>,
    teammate: Option<&str>,
) -> anyhow::Result<(i32, String, String)> {
    let exe = std::env::current_exe()?;
    let mut command = tokio::process::Command::new(exe);
    command.arg("-p").arg(prompt).kill_on_drop(true);
    if let Some(model) = model {
        command.arg("--model").arg(model);
    }
    if let Some(teammate) = teammate {
        command.arg("--agent").arg(teammate);
    }
    if let Some(cwd) = cwd {
        command.current_dir(cwd);
    }
    let output = command.output().await?;
    Ok((
        output.status.code().unwrap_or(-1),
        String::from_utf8_lossy(&output.stdout).trim().to_string(),
        String::from_utf8_lossy(&output.stderr).trim().to_string(),
    ))
}

/// One HTTP response with a JSON body.
fn respond(status: u16, body: &str) -> Vec<u8> {
    let reason = match status {
        200 => "OK",
        400 => "Bad Request",
        401 => "Unauthorized",
        404 => "Not Found",
        405 => "Method Not Allowed",
        504 => "Gateway Timeout",
        _ => "Internal Server Error",
    };
    format!(
        "HTTP/1.1 {status} {reason}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    )
    .into_bytes()
}

/// The token from `<agent dir>/webhook-token`, created when missing.
fn load_or_create_token(agent_dir: &Path) -> std::io::Result<String> {
    let path = agent_dir.join(WEBHOOK_TOKEN_FILE);
    if path.exists() {
        let token = std::fs::read_to_string(&path)?;
        let token = token.trim();
        if token.is_empty() {
            return Err(std::io::Error::other(format!(
                "{} is empty",
                path.display()
            )));
        }
        return Ok(token.to_string());
    }
    let token = uuid::Uuid::new_v4().simple().to_string();
    std::fs::create_dir_all(agent_dir)?;
    std::fs::write(&path, format!("{token}\n"))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        let _ = std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600));
    }
    println!("webhook token written to {}", path.display());
    Ok(token)
}

fn usage(message: &str) -> i32 {
    eprintln!(
        "{message}
"
    );
    print_help();
    2
}

fn print_help() {
    println!(
        "usage: prime-agent webhook [--port N] [--bind HOST] [--token TEXT]
                              [--max-parallel N] [--timeout SECS]
                              [--teammate NAME]

A local HTTP trigger for headless sessions:

  curl -X POST http://127.0.0.1:{DEFAULT_PORT}/hook/<token> \
       -H 'Content-Type: application/json' \
       -d '{{\"prompt\": \"summarize the repo\", \"cwd\": \"/path\", \"model\": \"...\"}}'

The token comes from <agent dir>/webhook-token (created 0600 on first
start) or --token. Each request runs `prime-agent -p` as this binary and
answers with the run's stdout as JSON. A request's \"teammate\" runs it as
that teammate; --teammate sets the default (a primary teammate such as one
made with `teammates create lead --template chief-of-staff`). Binds 127.0.0.1 only unless
--bind changes it; a non-local bind is the operator's trust decision."
    );
}
