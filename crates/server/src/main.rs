//! `mesh-server` 可执行入口：解析参数、启动后台服务并响应 Ctrl-C 优雅退出。

use std::path::PathBuf;

use mesh_server::{ServerConfig, start_server};
use tracing_subscriber::EnvFilter;

#[tokio::main]
async fn main() {
    tracing_subscriber::fmt()
        .with_env_filter(
            EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("info")),
        )
        .init();

    let mut bind_addr = "127.0.0.1:39771".to_owned();
    let mut data_dir = default_data_dir();
    let mut node_name = default_node_name();
    let mut enable_mock_provider = false;

    let mut args = std::env::args().skip(1);
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--bind" => {
                if let Some(value) = args.next() {
                    bind_addr = value;
                }
            }
            "--data-dir" => {
                if let Some(value) = args.next() {
                    data_dir = PathBuf::from(value);
                }
            }
            "--name" => {
                if let Some(value) = args.next() {
                    node_name = value;
                }
            }
            "--enable-mock" => {
                enable_mock_provider = true;
            }
            _ => {}
        }
    }

    let config = ServerConfig {
        bind_addr,
        data_dir,
        node_name,
        enable_mock_provider,
    };

    match start_server(config).await {
        Ok(handle) => {
            tracing::info!(
                ws_url = %handle.ws_url,
                node_id = %handle.info.node_id,
                "MeshAgent 后台服务已启动"
            );
            wait_shutdown_signal().await;
            tracing::info!("收到退出信号，正在优雅关闭后台服务");
            handle.shutdown();
        }
        Err(err) => {
            tracing::error!("MeshAgent 后台服务启动失败: {err}");
            std::process::exit(1);
        }
    }
}

/// 获取默认本机数据目录（`$MESHAGENT_HOME` 或 `~/.meshagent`）。
fn default_data_dir() -> PathBuf {
    if let Ok(home) = std::env::var("MESHAGENT_HOME")
        && !home.trim().is_empty()
    {
        return PathBuf::from(home);
    }
    if let Ok(home) = std::env::var("HOME") {
        return PathBuf::from(home).join(".meshagent");
    }
    PathBuf::from(".meshagent")
}

/// 获取默认主机显示名。
fn default_node_name() -> String {
    std::env::var("HOSTNAME")
        .or_else(|_| std::env::var("COMPUTERNAME"))
        .unwrap_or_else(|_| "MeshAgent Host".to_owned())
}

/// 同时监听 `SIGINT`（Ctrl-C）与 Unix `SIGTERM`（桌面端停止按钮），保证优雅退场与清理发现文件。
async fn wait_shutdown_signal() {
    #[cfg(unix)]
    {
        use tokio::signal::unix::{SignalKind, signal};
        if let Ok(mut sigterm) = signal(SignalKind::terminate()) {
            tokio::select! {
                _ = tokio::signal::ctrl_c() => {}
                _ = sigterm.recv() => {}
            }
            return;
        }
    }
    let _ = tokio::signal::ctrl_c().await;
}
