//! 共享一次编译和启动；每个用例仍使用独立的临时 Hub、数据库和回环端口。

#[path = "../common/mod.rs"]
mod common;

mod phase1_lifecycle;
mod phase1_recovery;
mod phase2_network;
mod phase3_handoff;
mod phase4_team;
mod workspace_files;
