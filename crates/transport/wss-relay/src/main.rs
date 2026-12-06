//! MeshAgent WSS 盲转中继可执行入口。

use std::env;
use tokio::net::TcpListener;
use tracing::info;
use tracing_subscriber::EnvFilter;

use mesh_wss_relay::{RelayConfig, serve};

#[tokio::main]
async fn main() {
    let filter = EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("info"));
    tracing_subscriber::fmt().with_env_filter(filter).init();

    let addr = env::var("RELAY_ADDR").unwrap_or_else(|_| "0.0.0.0:39780".to_string());
    let token = env::var("RELAY_TOKEN").ok();

    let listener = match TcpListener::bind(&addr).await {
        Ok(l) => l,
        Err(err) => {
            eprintln!("绑定监听地址 {addr} 失败: {err}");
            std::process::exit(1);
        }
    };

    info!(addr = %addr, auth = token.is_some(), "MeshAgent WSS 中继已启动");
    if let Err(err) = serve(listener, RelayConfig { token }).await {
        eprintln!("中继服务异常退出: {err}");
        std::process::exit(1);
    }
}
