//! `mesh-desktop-core` 可执行入口：由 Electron 主进程作为纯 Rust Sidecar 启动。

#[tokio::main]
async fn main() {
    let config = mesh_desktop_core::config_from_env();
    mesh_desktop_core::run_stdio_server(config).await;
}
