use crate::common::oplog_support::toml_path;
use crate::oplog_client::DaemonProcess;

/// glibc reserves address space for each extra heap in blocks of this size,
/// aligned to the same size.
const HEAP_ALIGNMENT: u64 = 64 << 20;

/// With 32 worker threads, glibc gives this daemon more than 30 heaps.
/// jemalloc can align a few of its own regions to the same size.
const MAX_ALIGNED_REGIONS: usize = 8;

#[tokio::test]
async fn daemon_does_not_create_a_glibc_heap_for_each_thread() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let xdg = tmp.path().join("xdg");
    std::fs::create_dir_all(xdg.join("hallouminate")).expect("mkdir config dir");
    std::fs::write(
        xdg.join("hallouminate/config.toml"),
        format!(
            "[storage]\nground_dir = {}\n\n[embeddings]\nenabled = false\n",
            toml_path(&tmp.path().join("ground"))
        ),
    )
    .expect("write baseline config");
    let state_home = tmp.path().join("state-home");
    let threads = [("TOKIO_WORKER_THREADS", "32")];
    let daemon = DaemonProcess::start_with_env(tmp.path(), &xdg, &state_home, &threads).await;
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
