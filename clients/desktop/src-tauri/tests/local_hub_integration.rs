//! 同机 Hub 真实集成测试：打开/探活不自动启动、复用外部服务不误停、陈旧发现文件恢复、
//! 显式拉起真实 `mesh-server`、首次配对、建连 RPC、幂等启动与经协议停止。

use std::path::{Path, PathBuf};
use std::process::{Child, Command as ProcessCommand, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use mesh_connector::{ConnectionProfile, HubConnector, HubPool};
use mesh_desktop::local_hub::{LocalHub, LocalHubOptions};
use mesh_protocol::{Command, Reply};

const START_WAIT: Duration = Duration::from_secs(10);
const STOP_WAIT: Duration = Duration::from_secs(10);
const POLL_STEP: Duration = Duration::from_millis(50);

static DIR_SEQ: AtomicU64 = AtomicU64::new(0);

struct TempDirGuard {
    path: PathBuf,
}

impl TempDirGuard {
    fn create(tag: &str) -> Result<Self, String> {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_err(|err| err.to_string())?
            .as_nanos();
        let seq = DIR_SEQ.fetch_add(1, Ordering::Relaxed);
        let path = std::env::temp_dir().join(format!(
            "mesh-desktop-int-{tag}-{}-{nanos}-{seq}",
            std::process::id()
        ));
        std::fs::create_dir_all(&path).map_err(|err| err.to_string())?;
        Ok(Self { path })
    }

    fn path(&self) -> &Path {
        &self.path
    }
}

impl Drop for TempDirGuard {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.path);
    }
}

struct ChildGuard(Child);

impl Drop for ChildGuard {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

struct ManagedHubGuard<'a>(&'a LocalHub);

impl Drop for ManagedHubGuard<'_> {
    fn drop(&mut self) {
        self.0.stop_managed();
    }
}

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

fn read_discovery_pid(dir: &Path) -> Result<u64, String> {
    let raw = std::fs::read_to_string(dir.join("server.json")).map_err(|err| err.to_string())?;
    let val: serde_json::Value = serde_json::from_str(&raw).map_err(|err| err.to_string())?;
    val.get("pid")
        .and_then(serde_json::Value::as_u64)
        .ok_or_else(|| "server.json 缺少有效的 pid 字段".into())
}

#[tokio::test]
async fn opening_local_hub_and_querying_status_never_auto_starts_hub() -> Result<(), String> {
    let root = TempDirGuard::create("no-autostart")?;
    let server_bin = find_server_binary()?;

    // 1. 数据目录尚未创建时，仅构造 LocalHub 并查询状态，绝不自动启动 Hub 或创建目录。
    let missing_dir = root.path().join("missing-home");
    let cold_hub = LocalHub::with_options(LocalHubOptions {
        data_dir: Some(missing_dir.clone()),
        bind_addr: Some("127.0.0.1:0".into()),
        server_bin: Some(server_bin.clone()),
        launch_agents_dir: None,
    });
    for _ in 0..2 {
        let status = cold_hub.status().await;
        assert!(status.supported);
        assert!(!status.running);
        assert!(status.pairing_code.is_none());
        assert_eq!(status.auto_start_supported, Some(false));
        assert_eq!(status.auto_start_enabled, Some(false));
    }
    assert!(!missing_dir.exists());

    // 2. 存在陈旧发现文件与陈旧配对码时，查询状态不泄漏配对码、不改动磁盘、也不启动 Hub。
    let stale_dir = root.path().join("stale-home");
    std::fs::create_dir_all(&stale_dir).map_err(|err| err.to_string())?;
    let stale_server = r#"{"ws_url":"ws://127.0.0.1:1/ws","listen_addr":"127.0.0.1:1"}"#;
    std::fs::write(stale_dir.join("server.json"), stale_server).map_err(|err| err.to_string())?;
    std::fs::write(stale_dir.join("pairing.code"), "mesh://stale-code")
        .map_err(|err| err.to_string())?;

    let stale_hub = LocalHub::with_options(LocalHubOptions {
        data_dir: Some(stale_dir.clone()),
        bind_addr: Some("127.0.0.1:0".into()),
        server_bin: Some(server_bin),
        launch_agents_dir: None,
    });
    let status = stale_hub.status().await;
    assert!(status.supported);
    assert!(!status.running);
    assert!(status.pairing_code.is_none());
    assert_eq!(
        std::fs::read_to_string(stale_dir.join("server.json")).map_err(|err| err.to_string())?,
        stale_server
    );
    assert!(stale_dir.join("pairing.code").exists());
    Ok(())
}

#[tokio::test]
async fn external_running_hub_is_reused_and_never_stopped_by_stop_managed() -> Result<(), String> {
    let root = TempDirGuard::create("external-hub")?;
    let mut cmd = ProcessCommand::new(find_server_binary()?);
    cmd.env("MESHAGENT_HOME", root.path());
    verify_external_hub(cmd, root.path()).await
}

#[tokio::test]
async fn default_hub_starts_fresh_beside_v3_data() -> Result<(), String> {
    let home = TempDirGuard::create("fresh-home")?;
    let old = home.path().join(".meshagent");
    std::fs::create_dir(&old).map_err(|err| err.to_string())?;
    let old_db = old.join("mesh.db");
    std::fs::write(&old_db, b"v3-marker").map_err(|err| err.to_string())?;
    let mut cmd = ProcessCommand::new(find_server_binary()?);
    cmd.env_remove("MESHAGENT_HOME")
        .env("HOME", home.path())
        .env("USERPROFILE", home.path());
    let current = old.join("v4");
    verify_external_hub(cmd, &current).await?;
    assert!(current.join("mesh.db").is_file());
    assert_eq!(
        std::fs::read(&old_db).map_err(|err| err.to_string())?,
        b"v3-marker"
    );
    assert!(!old.join("pairing.code").exists());
    Ok(())
}

async fn verify_external_hub(mut cmd: ProcessCommand, dir: &Path) -> Result<(), String> {
    let external = ChildGuard(
        cmd.args(["--bind", "127.0.0.1:0"])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .map_err(|err| format!("无法拉起测试用外部 Hub: {err}"))?,
    );

    // 故意传入不存在的 server_bin：若桌面端试图重复拉起新进程，start() 会立刻报错。
    let observer = LocalHub::with_options(LocalHubOptions {
        data_dir: Some(dir.to_path_buf()),
        bind_addr: Some("127.0.0.1:0".into()),
        server_bin: Some(dir.join("must-not-spawn-mesh-server")),
        launch_agents_dir: None,
    });

    let deadline = tokio::time::Instant::now() + START_WAIT;
    while !observer.status().await.running {
        if tokio::time::Instant::now() >= deadline {
            return Err("测试用外部 Hub 未在预期时间内就绪".into());
        }
        tokio::time::sleep(POLL_STEP).await;
    }
    assert!(observer.status().await.pairing_code.is_some());
    let pid_before = read_discovery_pid(dir)?;
    assert_eq!(pid_before, u64::from(external.0.id()));

    // start() 应直接复用已就绪外部 Hub，不重复拉起；stop_managed() 绝不能停掉外部服务。
    observer.start().await?;
    assert_eq!(read_discovery_pid(dir)?, pid_before);

    observer.stop_managed();
    assert!(observer.status().await.running);
    assert_eq!(read_discovery_pid(dir)?, pid_before);

    drop(external);
    Ok(())
}

#[tokio::test]
async fn local_hub_starts_pairs_first_link_and_stops_by_command() -> Result<(), String> {
    let data_dir = TempDirGuard::create("lifecycle")?;
    // 1. 预置指向已关闭端口的陈旧 server.json，状态应为未运行，启动能自动恢复。
    std::fs::write(
        data_dir.path().join("server.json"),
        r#"{"ws_url":"ws://127.0.0.1:1/ws","listen_addr":"127.0.0.1:1"}"#,
    )
    .map_err(|err| err.to_string())?;
    let local_hub = LocalHub::with_options(LocalHubOptions {
        data_dir: Some(data_dir.path().to_path_buf()),
        bind_addr: Some("127.0.0.1:0".into()),
        server_bin: Some(find_server_binary()?),
        launch_agents_dir: None,
    });
    let _cleanup = ManagedHubGuard(&local_hub);
    assert!(!local_hub.status().await.running);

    // 2. 显式启动真实 mesh-server：全新 Hub 还没有任何 Link，应提供首次配对码；再次启动幂等。
    local_hub.start().await?;
    let status = local_hub.status().await;
    assert!(status.running);
    let code = status.pairing_code.ok_or("全新 Hub 应提供首次配对码")?;
    local_hub.start().await?;

    // 3. 与其它 Link 一样用配对码换取凭证，配对后首次配对码即作废。
    let pool = HubPool::default_client(ConnectionProfile::Desktop);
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

    // 4. 管理员 Link 经协议停止 Hub，进程退出并清理发现文件；复查状态不会自动重启。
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
    assert!(!data_dir.path().join("server.json").exists());

    let after_stop = local_hub.status().await;
    assert!(!after_stop.running);
    assert!(after_stop.pairing_code.is_none());

    // 5. 仅在再次显式调用 start() 后才重新启动同机 Hub。
    local_hub.start().await?;
    assert!(local_hub.status().await.running);
    local_hub.stop_managed();
    Ok(())
}
