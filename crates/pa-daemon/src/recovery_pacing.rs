//! Pacing for the supervisor's background recovery work: the boot
//! recovery runs on background tasks so serving never waits, but a
//! huge sessions dir must not fan out one relaunch per descriptor at
//! once — this module bounds that fan-out.

use futures::StreamExt;

/// The maximum number of descriptors the boot adoption pass works on at
/// once. An adoption is mostly a socket connect, at most one relaunch
/// spawn; a small cap keeps the pass steady without serializing it.
pub(crate) const ADOPTION_CONCURRENCY: usize = 4;

/// Run background jobs with bounded concurrency: at most `limit` tasks
/// alive at once, the next spawned only when one finishes. Returns when
/// every job has finished (a panicked job settles with its `JoinError`).
pub(crate) async fn run_bounded<F, Fut>(jobs: Vec<F>, limit: usize)
where
    F: FnOnce() -> Fut + Send + 'static,
    Fut: std::future::Future<Output = ()> + Send + 'static,
{
    let limit = limit.max(1);
    let mut jobs = jobs.into_iter().peekable();
    if jobs.peek().is_none() {
        return;
    }
    let mut in_flight = futures::stream::FuturesUnordered::new();
    loop {
        while in_flight.len() < limit && jobs.peek().is_some() {
            let job = jobs.next().expect("peeked");
            in_flight.push(tokio::spawn(async move {
                job().await;
            }));
        }
        if in_flight.next().await.is_none() {
            return;
        }
    }
}
