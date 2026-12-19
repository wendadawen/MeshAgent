//! 共享一次编译和启动；每个用例仍使用独立的临时 Hub、数据库和回环端口。

#[path = "../common/hub_common.rs"]
mod common;

const DRIVERS: mesh_server::DriverSet = mesh_server::DriverSet::MockOnly;

mod agent_handoff;
mod archive_and_blobs;
mod collab;
mod git_view;
mod hub_recovery;
mod model_prefs;
mod relay_network;
mod session_lifecycle;
#[cfg(unix)]
mod task_retention;
mod team_delegation;
mod workspace_and_sync;
mod workspace_files;
