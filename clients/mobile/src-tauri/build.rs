//! Tauri 构建期脚手架入口：同步注入根 `Cargo.toml` 的 `MESHAGENT_BUILD_VERSION`。

include!("../../../crates/build_version.rs");

fn main() {
    emit_workspace_version("../../../Cargo.toml", "../../../crates/build_version.rs");
    tauri_build::build();
}
