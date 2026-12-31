//! 共享一次编译和启动；每个用例仍使用独立的临时 Hub、数据库和回环端口。

#[path = "../common/mod.rs"]
mod common;

const DRIVERS: mesh_server::DriverSet = mesh_server::DriverSet::MockOnly;

mod archive_and_blobs;
mod collab;
mod git_view;
mod handoff_retention_signals;
mod hub_recovery;
mod model_prefs;
mod protocol_mismatch;
mod relay_duplex_large;
mod relay_network;
mod relay_security;
mod session_lifecycle;
mod storage_compact;
mod team_delegation;
mod workspace_sync_and_files;
