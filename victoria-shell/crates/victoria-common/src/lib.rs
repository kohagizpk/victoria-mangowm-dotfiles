//! Shared contracts of the Victoria shell: persisted configuration (v2 with v1
//! reading), the NDJSON IPC protocol v1, transactional file writes and the pure
//! layout/damage arithmetic used by the bar.

pub mod atomic;
pub mod config;
pub mod ipc;
pub mod layout;
pub mod paths;
