//! A state snapshot the kernel cannot settle (a user thread holds the GIL) must not make
//! the next user cell report "the previous interrupted cell kept running": the host-internal
//! request is abandoned and the kernel, with its namespace, is kept. Skipped without a kernel
//! interpreter.
#![cfg(unix)]

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::time::Duration;

use pa_core::kernel::bootstrap::build_rlm_bootstrap_code;
use pa_core::kernel::manager::{KernelStartOptions, ReplKernelManager};
use pa_core::kernel::shared::{
    ExecuteOptions,
    ExecuteStatus,
    HostRequestHandlers,
    KernelManagerOptions,
    KernelSnapshotConfig,
};
use pa_core::kernel::state_snapshot::{manifest_path_in, snapshot_path_in};

fn kernel_python() -> Option<PathBuf> {
    pa_types::platform::test_isolation::test_kernel_python("PA_CORE_KERNEL_PYTHON")
}

fn test_options(snapshot_dir: &Path) -> Option<KernelManagerOptions> {
    let python = kernel_python()?;
    Some(KernelManagerOptions {
        sandbox: None,
        environment: pa_core::kernel::shared::KernelEnvironment::Inherit,
        plan_guard: None,
        python: Some(python),
        cwd: Some(std::env::temp_dir()),
        env: HashMap::new(),
        session_id: Some("internal-busy-test".to_string()),
        host_handlers: HostRequestHandlers::new(),
        python_skills: Vec::new(),
        snapshot: Some(KernelSnapshotConfig {
            path: snapshot_path_in(snapshot_dir),
            manifest_path: manifest_path_in(snapshot_dir),
            max_bytes: None,
            max_variable_bytes: None,
            debounce_ms: None,
        }),
        bootstrap_code: Some(build_rlm_bootstrap_code(&[])),
        stderr_log_path: None,
        on_background_work_settled: None,
        bash_edit_diff: None,
    })
}

async fn execute(
    manager: &ReplKernelManager,
    code: &str,
) -> pa_core::kernel::shared::ExecuteResult {
    manager
        .execute(code, ExecuteOptions::default())
        .await
        .expect("execute must not fail")
}

#[tokio::test]
async fn a_force_aborted_snapshot_does_not_make_the_next_cell_busy_after_interrupt() {
    let dir = tempfile::TempDir::new().expect("temp dir");
    let Some(options) = test_options(dir.path()) else {
        return;
    };
    let manager = ReplKernelManager::new(options);
    manager
        .start(KernelStartOptions::default())
        .await
        .expect("kernel must start");
    // A background thread inside one C-level `sum` holds the GIL for roughly half a minute,
    // longer than the snapshot's own five-second window and the busy-reuse wait.
    let started = execute(
        &manager,
        "survivor = 7\nimport threading, time\nthreading.Thread(target=lambda: (time.sleep(1), sum(range(3 * 10**9))), daemon=True).start()",
    )
    .await;
    assert_eq!(started.status, ExecuteStatus::Ok, "{:?}", started.stderr);

    tokio::time::sleep(Duration::from_millis(1500)).await; // the thread starts hogging (it sleeps first)
    // The capture runs out of its window and is force-aborted host-side while the kernel
    // is still stuck inside it.
    let t0 = std::time::Instant::now();
    let snap =
        tokio::time::timeout(Duration::from_secs(60), manager.prune_oversized_variables()).await;
    eprintln!(
        "snapshot after {:?}: {:?}",
        t0.elapsed(),
        snap.as_ref().map(Option::is_some)
    );
    let t1 = std::time::Instant::now();

    let next = tokio::time::timeout(
        Duration::from_secs(120),
        manager.execute("print(survivor)", ExecuteOptions::default()),
    )
    .await
    .expect("the next cell must settle once the thread lets go")
    .expect("the next cell must not fail as busy-after-interrupt");
    eprintln!("next cell after {:?}: {:?}", t1.elapsed(), next.status);
    assert_eq!(next.status, ExecuteStatus::Ok, "{:?}", next.stderr);
    assert!(
        next.stdout.contains('7'),
        "namespace kept: {:?}",
        next.stdout
    );
    manager.kill();
}
