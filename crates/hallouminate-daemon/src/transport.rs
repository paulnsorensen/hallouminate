//! Platform-specific local byte streams for the daemon protocol.

use std::io;
use std::path::Path;

#[cfg(unix)]
pub use tokio::net::{UnixListener as LocalListener, UnixStream as LocalStream};

#[cfg(windows)]
mod windows;
#[cfg(all(windows, test))]
pub(crate) use windows::pipe_name;
#[cfg(windows)]
pub use windows::{LocalListener, LocalStream, is_pipe_busy};

/// Connects a client to the daemon at `endpoint`.
#[cfg(windows)]
pub(crate) async fn connect(endpoint: &Path) -> io::Result<LocalStream> {
    LocalStream::connect(endpoint).await
}

/// Connects a client to the daemon at `endpoint`.
///
/// The kernel completes a connect to a live listener at once, even when the
/// daemon is busy. On macOS, a connect that meets a closing listener can stay
/// pending forever, so a connect that takes long counts as refused.
#[cfg(unix)]
pub(crate) async fn connect(endpoint: &Path) -> io::Result<LocalStream> {
    refuse_if_pending(LocalStream::connect(endpoint)).await
}

#[cfg(unix)]
async fn refuse_if_pending<T>(connect: impl Future<Output = io::Result<T>>) -> io::Result<T> {
    const LIMIT: std::time::Duration = std::time::Duration::from_secs(2);
    let Ok(result) = tokio::time::timeout(LIMIT, connect).await else {
        return Err(io::Error::new(
            io::ErrorKind::ConnectionRefused,
            "the daemon closed its socket during the connect",
        ));
    };
    result
}

#[cfg(all(unix, test))]
mod tests {
    use super::*;

    #[tokio::test(start_paused = true)]
    async fn a_connect_that_never_completes_is_refused() {
        let error = refuse_if_pending(std::future::pending::<io::Result<()>>())
            .await
            .expect_err("a pending connect must end");
        assert_eq!(error.kind(), io::ErrorKind::ConnectionRefused);
    }
}
