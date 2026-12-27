//! Single integration-test harness binary. One target relinks once per
//! domain edit instead of the 12 formerly-separate `tests/*.rs` binaries.

mod common;

mod cli_ground;
mod cli_index;
mod cross_repo_union;
mod daemon;
mod fixture_e2e;
mod ground_lexical_fallback;
#[cfg(all(target_os = "linux", target_env = "gnu"))]
mod heap;
mod lancedb_integration;
mod mcp_serve;
mod model_mismatch;
mod multi_format;
mod oplog;
mod oplog_client;
mod oplog_stages;
mod plugin_manifests;
mod provisioning;
mod real_tokenizer;
mod recovery;
mod session_device;
mod split_store_attacks;
#[cfg(unix)]
mod verification_gate;
mod worktree_provisioning_vector_reuse;
