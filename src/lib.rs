//! Root library for Virthub.
//!
//! This crate exists only so the integration tests in `tests/` are compiled
//! and run by `cargo test --workspace`. All real functionality lives in the
//! workspace member crates (`src/...`); this lib is intentionally empty.

// Re-export the main workspace crates for convenience of integration tests.
pub use index;
pub use klnk_core;
pub use klnk_net;
pub use librmashim;
pub use master;
pub use precision;
pub use store;
pub use virthub_config;
pub use virthub_connector_lmcache;
pub use virthub_connector_sglang;
pub use virthub_connector_vllm;
