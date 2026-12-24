use std::time::Duration;

/// How long the process waits at exit for blocking work, such as a file read
/// that never returns. It must stay below the time that a new daemon waits for
/// the store lock (2 s), because the lock can live as long as this process.
const BLOCKING_WORK_EXIT_LIMIT: Duration = Duration::from_secs(1);

fn main() -> anyhow::Result<()> {
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()?;
    let result = runtime.block_on(hallouminate::run());
    // A plain drop waits for blocking work without a limit.
    runtime.shutdown_timeout(BLOCKING_WORK_EXIT_LIMIT);
    result
}
