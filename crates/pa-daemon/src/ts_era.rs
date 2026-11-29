use std::path::Path;

pub(crate) fn sweep_ts_era_leftovers(agent_dir: &Path) -> usize {
    let mut removed = 0;
    for target in [
        agent_dir.join("prime-inference-models-cache.json"),
        agent_dir.join("agent-traces-outbox.json"),
        agent_dir.join("worker-snapshot-cache"),
    ] {
        let gone = match std::fs::remove_file(&target) {
            Ok(()) => true,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => false,
            Err(_) => std::fs::remove_dir_all(&target).is_ok(),
        };
        removed += usize::from(gone);
    }
    removed
}
