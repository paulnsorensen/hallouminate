//! Returns freed memory to the operating system on macOS and Windows.
//!
//! The system allocators keep freed memory for later use, so a busy daemon can
//! hold much more memory than it needs. On Linux the `hallouminate` binary uses
//! jemalloc, which returns freed memory without a call from the daemon.

use std::io;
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
            if let Err(error) = released.unwrap_or_else(|panic| Err(io::Error::other(panic))) {
                tracing::warn!(
                    target: "hallouminate::daemon",
                    %error,
                    "cannot return freed memory; the daemon will not try again",
                );
                break;
            }
        }
    });
}

#[cfg(target_os = "macos")]
fn return_freed_memory() -> io::Result<()> {
    unsafe extern "C" {
        fn malloc_zone_pressure_relief(zone: *mut libc::c_void, goal: libc::size_t)
        -> libc::size_t;
    }
    // SAFETY: a null zone selects every zone, and goal 0 asks for as much memory
    // as possible. The call changes only memory that no one uses.
    unsafe { malloc_zone_pressure_relief(std::ptr::null_mut(), 0) };
    Ok(())
}

#[cfg(windows)]
fn return_freed_memory() -> io::Result<()> {
    use windows_sys::Win32::System::Memory::{HeapOptimizeResources, HeapSetInformation};
    use windows_sys::Win32::System::SystemServices::{
        HEAP_OPTIMIZE_RESOURCES_CURRENT_VERSION, HEAP_OPTIMIZE_RESOURCES_INFORMATION,
    };

    let options = HEAP_OPTIMIZE_RESOURCES_INFORMATION {
        Version: HEAP_OPTIMIZE_RESOURCES_CURRENT_VERSION,
        Flags: 0,
    };
    // SAFETY: a null handle selects every heap of the process, and `options` is
    // valid for the given size during the call.
    let succeeded = unsafe {
        HeapSetInformation(
            std::ptr::null_mut(),
            HeapOptimizeResources,
            std::ptr::from_ref(&options).cast(),
            size_of_val(&options),
        )
    };
    if succeeded == 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_system_accepts_the_request_to_return_freed_memory() {
        return_freed_memory().expect("return freed memory");
    }
}
