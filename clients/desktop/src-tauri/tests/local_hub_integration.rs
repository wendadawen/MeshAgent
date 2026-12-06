//! 同机 Hub 真实集成测试：陈旧发现文件恢复、拉起真实 `mesh-server`、首次配对、建连 RPC、幂等启动与经协议停止。

use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use mesh_connector::{HubConnector, HubPool};
use mesh_desktop::local_hub::{LocalHub, LocalHubOptions};
use mesh_protocol::{Command, Reply};
use mesh_transport::MeshTransport;

const STOP_WAIT: Duration = Duration::from_secs(10);
const POLL_STEP: Duration = Duration::from_millis(50);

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
    let workspace_bin = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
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
async fn local_hub_starts_pairs_first_link_and_stops_by_command() -> Result<(), String> {
    let data_dir = temp_data_dir()?;
    // 1. 预置指向已关闭端口的陈旧 server.json，状态应为未运行，启动能自动恢复。
    std::fs::write(
        data_dir.join("server.json"),
        r#"{"ws_url":"ws://127.0.0.1:1/ws","listen_addr":"127.0.0.1:1"}"#,
    )
    .map_err(|err| err.to_string())?;
    let local_hub = LocalHub::with_options(LocalHubOptions {
        data_dir: Some(data_dir.clone()),
        bind_addr: Some("127.0.0.1:0".into()),
        server_bin: Some(find_server_binary()?),
    });
    assert!(!local_hub.status().await.running);

    // 2. 启动真实 mesh-server：全新 Hub 还没有任何 Link，应提供首次配对码；再次启动幂等。
    local_hub.start().await?;
    let status = local_hub.status().await;
    assert!(status.running);
    let code = status.pairing_code.ok_or("全新 Hub 应提供首次配对码")?;
    local_hub.start().await?;

    // 3. 与其它 Link 一样用配对码换取凭证，配对后首次配对码即作废。
    let pool = HubPool::new(Arc::new(MeshTransport::client()));
    let hub = pool
        .pair(&code, "集成测试")
        .await
        .map_err(|err| err.to_string())?;
    assert!(hub.token.is_some());
    assert!(local_hub.status().await.pairing_code.is_none());

    pool.connect(hub.clone())
        .await
        .map_err(|err| err.to_string())?;
    let link = pool
        .send_command(&hub.hub_id, Command::CurrentLink)
        .await
        .map_err(|err| err.to_string())?;
    assert!(matches!(link, Reply::Link(info) if info.name == "集成测试"));

    // 4. 管理员 Link 经协议停止 Hub，进程退出并清理发现文件。
    let stopped = pool
        .send_command(&hub.hub_id, Command::StopHub)
        .await
        .map_err(|err| err.to_string())?;
    assert!(matches!(stopped, Reply::Ok));
    let deadline = tokio::time::Instant::now() + STOP_WAIT;
    while local_hub.status().await.running {
        if tokio::time::Instant::now() >= deadline {
            return Err("停止指令发出后 Hub 仍在运行".into());
        }
        tokio::time::sleep(POLL_STEP).await;
    }
    let _ = pool.disconnect(&hub.hub_id).await;
    assert!(!data_dir.join("server.json").exists());

    let _ = std::fs::remove_dir_all(&data_dir);
    Ok(())
}
