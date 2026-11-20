//! Real enforcement on this machine's kernel: confined `/bin/sh` children
//! try to write, and to connect, and the kernel refuses. Skips (with a
//! message) where Landlock is unavailable, so other kernels' CI stays green.
#![cfg(target_os = "linux")]

use std::io::Read as _;
use std::net::TcpListener;
use std::path::{Path, PathBuf};

use pa_os_sandbox::{
    Confinement,
    NetworkAccess,
    PreparedSandbox,
    SandboxError,
    SandboxPaths,
    SandboxPolicy,
};

struct Layout {
    _dir: tempfile::TempDir,
    workspace: PathBuf,
    scratch: PathBuf,
    extra: PathBuf,
    outside: PathBuf,
}

fn layout() -> Layout {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().canonicalize().unwrap();
    let make = |name: &str| {
        let path = root.join(name);
        std::fs::create_dir(&path).unwrap();
        path
    };
    Layout {
        workspace: make("workspace"),
        scratch: make("scratch"),
        extra: make("extra"),
        outside: make("outside"),
        _dir: dir,
    }
}

/// The prepared sandbox, or `None` (after saying why) without Landlock.
fn prepare(
    layout: &Layout,
    confinement: Confinement,
    network: NetworkAccess,
) -> Option<PreparedSandbox> {
    let policy = SandboxPolicy {
        confinement,
        network,
        writable_roots: vec![layout.extra.clone()],
    };
    let paths = SandboxPaths {
        workspace: layout.workspace.clone(),
        scratch: vec![layout.scratch.clone()],
    };
    match pa_os_sandbox::prepare(&policy, &paths) {
        Ok(prepared) => Some(prepared),
        Err(SandboxError::Unsupported { reason }) => {
            eprintln!("skipping Landlock enforcement test: {reason}");
            None
        }
        Err(error) => panic!("sandbox setup failed: {error}"),
    }
}

/// Run `script` under `sh -c` in the sandbox: (exit code, stdout+stderr).
fn sh(prepared: &PreparedSandbox, cwd: &Path, script: &str) -> (Option<i32>, String) {
    let output = prepared
        .command("/bin/sh")
        .args(["-c", script])
        .current_dir(cwd)
        .output()
        .expect("spawn the confined shell");
    let mut text = String::from_utf8_lossy(&output.stdout).into_owned();
    text.push_str(&String::from_utf8_lossy(&output.stderr));
    (output.status.code(), text)
}

/// `printf` into `dir/name`: whether the write landed, and the shell's
/// message when it did not.
fn write_into(prepared: &PreparedSandbox, cwd: &Path, dir: &Path, name: &str) -> (bool, bool) {
    let target = dir.join(name);
    let (code, output) = sh(
        prepared,
        cwd,
        &format!("printf ok > '{}'", target.display()),
    );
    let refused = code != Some(0) && output.contains("Permission denied");
    (target.exists(), refused)
}

#[test]
fn workspace_write_allows_the_workspace_and_refuses_everything_else_with_eacces() {
    let layout = layout();
    let Some(prepared) = prepare(&layout, Confinement::WorkspaceWrite, NetworkAccess::Allowed)
    else {
        return;
    };
    let cwd = &layout.workspace;
    let results = [
        write_into(&prepared, cwd, &layout.workspace, "inside.txt"),
        write_into(&prepared, cwd, &layout.scratch, "scratch.txt"),
        write_into(&prepared, cwd, &layout.extra, "extra.txt"),
        write_into(&prepared, cwd, &layout.outside, "outside.txt"),
    ];
    // (landed, refused with EACCES's "Permission denied")
    assert_eq!(
        results,
        [(true, false), (true, false), (true, false), (false, true)]
    );
    // Reading outside the writable roots still works.
    std::fs::write(layout.outside.join("readable.txt"), "visible").unwrap();
    let (code, output) = sh(
        &prepared,
        cwd,
        &format!("cat '{}'", layout.outside.join("readable.txt").display()),
    );
    assert_eq!((code, output.as_str()), (Some(0), "visible"));
}

#[test]
fn read_only_refuses_writes_to_the_workspace_and_extra_roots() {
    let layout = layout();
    let Some(prepared) = prepare(&layout, Confinement::ReadOnly, NetworkAccess::Allowed) else {
        return;
    };
    let cwd = &layout.workspace;
    let results = [
        write_into(&prepared, cwd, &layout.workspace, "inside.txt"),
        write_into(&prepared, cwd, &layout.extra, "extra.txt"),
        write_into(&prepared, cwd, &layout.outside, "outside.txt"),
        // The confined process's own scratch stays writable in every mode.
        write_into(&prepared, cwd, &layout.scratch, "scratch.txt"),
    ];
    assert_eq!(
        results,
        [(false, true), (false, true), (false, true), (true, false)]
    );
    // Deleting and renaming are writes too.
    std::fs::write(layout.workspace.join("keep.txt"), "kept").unwrap();
    let (code, _) = sh(&prepared, cwd, "rm -f keep.txt || exit 3; exit 0");
    assert_eq!(
        (code, layout.workspace.join("keep.txt").exists()),
        (Some(3), true)
    );
}

/// Connect to `port` on loopback from the sandbox (bash's `/dev/tcp` or
/// `/dev/udp`).
fn connect(
    prepared: &PreparedSandbox,
    cwd: &Path,
    protocol: &str,
    port: u16,
) -> (Option<i32>, String) {
    let output = prepared
        .command("/bin/bash")
        .args([
            "-c",
            &format!("exec 3<>/dev/{protocol}/127.0.0.1/{port} && printf hi >&3"),
        ])
        .current_dir(cwd)
        .output()
        .expect("spawn the confined bash");
    (
        output.status.code(),
        String::from_utf8_lossy(&output.stderr).into_owned(),
    )
}

#[test]
fn network_off_refuses_a_tcp_connect_to_a_local_listener() {
    if !Path::new("/bin/bash").exists() {
        eprintln!("skipping: /bin/bash not found");
        return;
    }
    let layout = layout();
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    let Some(denied) = prepare(&layout, Confinement::WorkspaceWrite, NetworkAccess::Denied) else {
        return;
    };
    for protocol in ["tcp", "udp"] {
        let (code, stderr) = connect(&denied, &layout.workspace, protocol, port);
        assert_eq!(
            (code, stderr.contains("Operation not permitted")),
            (Some(1), true),
            "{protocol}: {stderr}"
        );
    }
    // The control: the same connect with network allowed reaches the listener.
    let allowed = prepare(&layout, Confinement::WorkspaceWrite, NetworkAccess::Allowed).unwrap();
    let (code, stderr) = connect(&allowed, &layout.workspace, "tcp", port);
    assert_eq!(code, Some(0), "{stderr}");
    let (mut stream, _) = listener.accept().unwrap();
    let mut received = String::new();
    stream.read_to_string(&mut received).unwrap();
    assert_eq!(received, "hi");
}

#[test]
fn network_off_keeps_unix_sockets_and_pipes_working() {
    let layout = layout();
    let Some(prepared) = prepare(&layout, Confinement::WorkspaceWrite, NetworkAccess::Denied)
    else {
        return;
    };
    // A pipeline and a here-document both need pipes; `printf` to /dev/null
    // needs the device allowlist.
    let (code, output) = sh(
        &prepared,
        &layout.workspace,
        "printf 'a\\nb\\n' | wc -l > /dev/null && cat <<EOF\npiped\nEOF",
    );
    assert_eq!((code, output.as_str()), (Some(0), "piped\n"));
}

#[test]
fn the_restriction_is_inherited_by_grandchildren() {
    let layout = layout();
    let Some(prepared) = prepare(&layout, Confinement::WorkspaceWrite, NetworkAccess::Allowed)
    else {
        return;
    };
    let target = layout.outside.join("grandchild.txt");
    let (code, output) = sh(
        &prepared,
        &layout.workspace,
        &format!("/bin/sh -c \"printf x > '{}'\"", target.display()),
    );
    assert_eq!(
        (code, output.contains("Permission denied"), target.exists()),
        (Some(1), true, false),
        "{output}"
    );
}

/// Through the proxy: a confined command sees the proxy variables even
/// after its caller cleared the environment, reaches an allowed host only
/// by tunnelling through the proxy, and cannot connect anywhere directly
/// (TCP to another port, UDP).
#[test]
fn the_proxy_mode_reaches_hosts_only_through_the_proxy() {
    use pa_os_sandbox::proxy::{HostPolicy, NetProxy};
    if !Path::new("/bin/bash").exists() {
        eprintln!("skipping: /bin/bash not found");
        return;
    }
    if pa_os_sandbox::assess(&SandboxPolicy {
        confinement: Confinement::WorkspaceWrite,
        network: NetworkAccess::Proxy { port: 1 },
        writable_roots: Vec::new(),
    })
    .is_ok_and(|assessment| assessment.is_degraded())
    {
        eprintln!("skipping: this kernel cannot confine TCP to the proxy port");
        return;
    }
    let layout = layout();
    // The target: a one-shot server that answers `pong` to whatever comes.
    let target = TcpListener::bind("127.0.0.1:0").unwrap();
    let target_port = target.local_addr().unwrap().port();
    let (policy, errors) = HostPolicy::from_lists(&["127.0.0.1".to_string()], &[]);
    assert!(errors.is_empty());
    let proxy = NetProxy::start(policy, None).unwrap();
    let Some(prepared) = prepare(
        &layout,
        Confinement::WorkspaceWrite,
        NetworkAccess::Proxy { port: proxy.port() },
    ) else {
        return;
    };
    let server = std::thread::spawn(move || {
        use std::io::Write as _;
        let (mut stream, _) = target.accept().unwrap();
        let mut request = [0u8; 4];
        stream.read_exact(&mut request).unwrap();
        stream.write_all(b"pong").unwrap();
        request
    });

    let output = prepared
        .command("/bin/sh")
        .args([
            "-c",
            "printf '%s|%s|%s' \"$HTTPS_PROXY\" \"$ALL_PROXY\" \"${NO_PROXY-unset}\"",
        ])
        .env_clear()
        .env("PATH", "/usr/bin:/bin")
        .output()
        .unwrap();
    let port = proxy.port();
    assert_eq!(
        String::from_utf8_lossy(&output.stdout),
        format!("http://127.0.0.1:{port}|socks5h://127.0.0.1:{port}|")
    );

    // A CONNECT tunnel through the proxy from inside the sandbox.
    let tunnel = format!(
        "exec 3<>/dev/tcp/127.0.0.1/{port} && \
         printf 'CONNECT 127.0.0.1:{target_port} HTTP/1.1\\r\\n\\r\\n' >&3 && \
         IFS= read -r status <&3 && read -r blank <&3 && printf ping >&3 && \
         head -c 4 <&3 && printf ' %s' \"$status\""
    );
    let output = prepared
        .command("/bin/bash")
        .args(["-c", &tunnel])
        .current_dir(&layout.workspace)
        .output()
        .unwrap();
    assert_eq!(
        String::from_utf8_lossy(&output.stdout).trim_end_matches('\r'),
        "pong HTTP/1.1 200 Connection Established",
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(&server.join().unwrap(), b"ping");

    // Direct connections are refused: TCP to another port, and UDP.
    let other = TcpListener::bind("127.0.0.1:0").unwrap();
    let other_port = other.local_addr().unwrap().port();
    for (protocol, port, refusal) in [
        ("tcp", other_port, "Permission denied"),
        ("udp", other_port, "Operation not permitted"),
    ] {
        let (code, stderr) = connect(&prepared, &layout.workspace, protocol, port);
        assert_eq!(
            (code, stderr.contains(refusal)),
            (Some(1), true),
            "{protocol}: {stderr}"
        );
    }
}
