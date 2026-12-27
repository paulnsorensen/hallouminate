use std::time::{Duration, Instant};

use crate::oplog_client::{DaemonProcess, write_daemon_config};

/// glibc reserves address space for each extra heap in blocks of this size,
/// aligned to the same size.
const HEAP_ALIGNMENT: u64 = 64 << 20;

/// With 32 worker threads, at least 4 CPUs and no `MALLOC_ARENA_MAX`, glibc
/// gives this daemon more than 30 heaps. jemalloc can align a few of its own
/// regions to the same size.
const MAX_ALIGNED_REGIONS: usize = 8;

/// The jemalloc thread that returns the freed memory of an idle daemon.
const BACKGROUND_THREAD: &str = "jemalloc_bg_thd";

const THREAD_START_BUDGET: Duration = Duration::from_secs(10);

fn has_thread(pid: u32, name: &str) -> bool {
    for task in std::fs::read_dir(format!("/proc/{pid}/task")).expect("read threads") {
        let comm = task.expect("thread entry").path().join("comm");
        // A thread can end before this read.
        let comm = std::fs::read_to_string(comm).unwrap_or_default();
        if comm.trim_end() == name {
            return true;
        }
    }
    false
}

#[tokio::test]
async fn daemon_uses_jemalloc_with_its_background_thread() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let xdg = write_daemon_config(tmp.path(), "");
    let state_home = tmp.path().join("state-home");
    let threads = [("TOKIO_WORKER_THREADS", "32")];
    let daemon = DaemonProcess::start_with_env(tmp.path(), &xdg, &state_home, &threads).await;

    // The thread sets its name after it starts.
    let deadline = Instant::now() + THREAD_START_BUDGET;
    while !has_thread(daemon.pid(), BACKGROUND_THREAD) {
        assert!(
            Instant::now() < deadline,
            "the daemon has no {BACKGROUND_THREAD} thread"
        );
        tokio::time::sleep(Duration::from_millis(50)).await;
    }

    let maps =
        std::fs::read_to_string(format!("/proc/{}/maps", daemon.pid())).expect("read memory map");
    let mut regions = 0;
    for line in maps.lines() {
        let fields: Vec<&str> = line.split_whitespace().collect();
        // A file or a named region has a sixth field.
        let [range, "rw-p", _offset, _device, _inode] = fields.as_slice() else {
            continue;
        };
        let (start, _end) = range.split_once('-').expect("address range");
        let start = u64::from_str_radix(start, 16).expect("start address");
        if start % HEAP_ALIGNMENT == 0 {
            regions += 1;
        }
    }
    assert!(
        regions <= MAX_ALIGNED_REGIONS,
        "the daemon has {regions} regions that look like glibc heaps"
    );
}
