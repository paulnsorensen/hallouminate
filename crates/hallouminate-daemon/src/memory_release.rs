//! Returns freed memory to the operating system on macOS.
//!
//! The macOS allocator keeps freed memory for later use, so an idle daemon can
//! hold much more memory than it needs. On Linux the `hallouminate` binary uses
//! jemalloc, which returns freed memory without a call from the daemon.

use std::time::Duration;

use tokio_util::sync::CancellationToken;

const RELEASE_INTERVAL: Duration = Duration::from_secs(30);

/// Starts a task that regularly returns freed memory until `shutdown` is
/// cancelled.
pub(crate) fn spawn_memory_release(shutdown: CancellationToken) {
    tokio::spawn(async move {
        while shutdown
            .run_until_cancelled(tokio::time::sleep(RELEASE_INTERVAL))
            .await
            .is_some()
        {
            // The call can wait for the locks of the allocator.
            let released = tokio::task::spawn_blocking(return_freed_memory).await;
            // Only a runtime that shuts down does not run the call.
            if released.is_err() {
                break;
            }
        }
    });
}

fn return_freed_memory() {
    unsafe extern "C" {
        fn malloc_zone_pressure_relief(zone: *mut libc::c_void, goal: libc::size_t)
        -> libc::size_t;
    }
    // SAFETY: a null zone selects every zone, and goal 0 asks for as much memory
    // as possible. The call changes only memory that no one uses.
    unsafe { malloc_zone_pressure_relief(std::ptr::null_mut(), 0) };
}
