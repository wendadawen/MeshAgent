//! 共享一次编译和启动；每个用例仍使用独立的临时 Hub、数据库和回环端口。

#[path = "../common/hub_common.rs"]
mod common;

const DRIVERS: mesh_server::DriverSet = mesh_server::DriverSet::MockOnly;

mod collab;
mod core_regressions;
mod core_regressions_r3;
mod git_view;
mod model_prefs;
mod phase1_lifecycle;
mod phase1_recovery;
mod phase2_network;
mod phase3_handoff;
mod phase4_team;
#[cfg(unix)]
mod task_retention;
mod workspace_files;
