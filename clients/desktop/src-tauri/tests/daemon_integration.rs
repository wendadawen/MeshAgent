//! 桌面壳守护进程真实集成测试：验证陈旧发现文件恢复、拉起真实 `mesh-server`、探活、建连 RPC、复用与优雅停止。

use std::path::PathBuf;
use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};

use mesh_connector::{HostConfig, HostConnector, HostPool};
use mesh_desktop::daemon::{DaemonOptions, LocalDaemonManager};
use mesh_protocol::{Command, Reply};
use mesh_transport::LanTransport;

fn find_server_binary() -> Result<PathBuf, String> {
    let name = if cfg!(windows) {
        "mesh-server.exe"
    } else {
        "mesh-server"
    };
    if let Some(root) = std::env::var_os("CARGO_TARGET_DIR") {
        let candidate = PathBuf::from(root).join("debug").join(name);
        if candidate.is_file() {
            return Ok(candidate);
        }
    }
    if let Ok(exe) = std::env::current_exe()
        && let Some(deps_dir) = exe.parent()
    {
        for dir in [deps_dir, deps_dir.parent().unwrap_or(deps_dir)] {
            let candidate = dir.join(name);
            if candidate.is_file() {
                return Ok(candidate);
            }
        }
    }
    let manifest = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    let workspace_bin = manifest
        .join("../../../target/debug")
        .join(name);
    if workspace_bin.is_file() {
        return Ok(workspace_bin);
    }
    Err("未找到已编译的 mesh-server，请先运行 `cargo build -p mesh-server`".into())
}

fn temp_data_dir() -> Result<PathBuf, String> {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_err(|err| err.to_string())?
        .as_nanos();
    let dir = std::env::temp_dir().join(format!("mesh-desktop-int-{}-{nanos}", std::process::id()));
    std::fs::create_dir_all(&dir).map_err(|err| err.to_string())?;
    Ok(dir)
}

#[tokio::test]
async fn desktop_daemon_recovers_stale_metadata_connects_and_stops_cleanly() -> Result<(), String> {
    let server_bin = find_server_binary()?;
    let data_dir = temp_data_dir()?;

    // 1. 预置陈旧 server.json（指向已关闭端口），验证状态探测为未运行且启动能自动恢复。
    std::fs::write(
        data_dir.join("server.json"),
        r#"{"ws_url":"ws://127.0.0.1:1/ws","listen_addr":"127.0.0.1:1","node_id":"stale","node_name":"stale","pid":999999}"#,
    )
    .map_err(|err| err.to_string())?;

    let manager = LocalDaemonManager::with_options(DaemonOptions {
        data_dir: Some(data_dir.clone()),
        bind_addr: Some("127.0.0.1:0".into()),
        server_bin: Some(server_bin),
    });
    assert!(!manager.status().await.running);

    // 2. 启动真实 mesh-server（内部会做裸 TCP 探活），验证服务不掉线并产出有效目标与令牌。
    let first = manager.start().await?;
    assert_eq!(first.host_id, "local");
    assert!(first.token.as_deref().is_some_and(|t| !t.is_empty()));
    assert!(manager.status().await.running);

    // 3. 再次调用 start 应幂等复用同一进程与端口，不重复拉起。
    let second = manager.start().await?;
    assert_eq!(first.lan_urls, second.lan_urls);

    // 4. 使用桌面壳同一套 HostPool 真实握手并执行 Ping / ServerInfo RPC。
    let pool = HostPool::new(Arc::new(LanTransport::new()));
    pool.connect(HostConfig {
        host_id: first.host_id.clone(),
        name: first.name.clone(),
        lan_urls: first.lan_urls.clone(),
        relay_url: first.relay_url.clone(),
        token: first.token.clone(),
    })
    .await
    .map_err(|err| err.to_string())?;

    let pong = pool
        .send_command(&first.host_id, Command::Ping)
        .await
        .map_err(|err| err.to_string())?;
    assert!(matches!(pong, Reply::Pong { .. }));

    let info = pool
        .send_command(&first.host_id, Command::ServerInfo)
        .await
        .map_err(|err| err.to_string())?;
    assert!(matches!(info, Reply::ServerInfo(_)));

    let _ = pool.disconnect(&first.host_id).await;

    // 5. 停止后台并确认进程退出、发现文件已清理、状态回到未运行。
    manager.stop().await?;
    assert!(!manager.status().await.running);
    assert!(!data_dir.join("server.json").exists());

    let _ = std::fs::remove_dir_all(&data_dir);
    Ok(())
}
