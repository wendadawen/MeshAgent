//! 同机 Hub 真实集成测试：打开/探活不自动启动、复用外部服务不误停、陈旧发现文件恢复、
//! 显式拉起真实 `mesh-server`、首次配对、建连 RPC、幂等启动与经协议停止。

use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::Duration;
use tokio::process::Command as ProcessCommand;
use tokio::time::timeout;

use mesh_connector::{ConnectionProfile, ConnectionState, HubPool};
use mesh_desktop_core::local_hub::{LocalHub, LocalHubOptions};
use mesh_protocol::{Command, Reply};

const START_WAIT: Duration = Duration::from_secs(10);
const STOP_WAIT: Duration = Duration::from_secs(10);
const POLL_STEP: Duration = Duration::from_millis(50);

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
    let root = tempfile::tempdir().map_err(|err| err.to_string())?;
    let server_bin = find_server_binary()?;

    // 1. 数据目录尚未创建时，仅构造 LocalHub 并查询状态，绝不自动启动 Hub 或创建目录。
    let missing_dir = root.path().join("missing-home");
    let cold_hub = LocalHub::with_options(LocalHubOptions {
        data_dir: Some(missing_dir.clone()),
        bind_addr: Some("127.0.0.1:0".into()),
        server_bin: Some(server_bin.clone()),
        ..Default::default()
    });
    for _ in 0..2 {
        let status = cold_hub.status().await;
        assert!(status.supported);
        assert!(!status.running);
        assert!(status.pairing_code.is_none());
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
        ..Default::default()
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
    let root = tempfile::tempdir().map_err(|err| err.to_string())?;
    let mut cmd = ProcessCommand::new(find_server_binary()?);
    cmd.env("MESHAGENT_HOME", root.path());
    verify_external_hub(cmd, root.path()).await
}

async fn verify_external_hub(mut cmd: ProcessCommand, dir: &Path) -> Result<(), String> {
    let mut external = cmd
        .args(["--bind", "127.0.0.1:0"])
        .kill_on_drop(true)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .map_err(|err| format!("无法拉起测试用外部 Hub: {err}"))?;

    // 显式指定不存在的 server_bin 时严禁回退按裸文件名误认外部进程（V50-463 / V50-920）。
    let strict_observer = LocalHub::with_options(LocalHubOptions {
        data_dir: Some(dir.to_path_buf()),
        bind_addr: Some("127.0.0.1:0".into()),
        server_bin: Some(dir.join("must-not-spawn-mesh-server")),
        ..Default::default()
    });
    let observer = LocalHub::with_options(LocalHubOptions {
        data_dir: Some(dir.to_path_buf()),
        bind_addr: Some("127.0.0.1:0".into()),
        server_bin: None,
        ..Default::default()
    });

    let mut poll = tokio::time::interval(POLL_STEP);
    let deadline = tokio::time::Instant::now() + START_WAIT;
    while !observer.status().await.running {
        if tokio::time::Instant::now() >= deadline {
            return Err("测试用外部 Hub 未在预期时间内就绪".into());
        }
        poll.tick().await;
    }
    assert!(!strict_observer.status().await.running);
    assert!(observer.status().await.pairing_code.is_some());
    let pid_before = read_discovery_pid(dir)?;
    assert_eq!(Some(pid_before), external.id().map(u64::from));

    // start() 应直接复用已就绪外部 Hub，不重复拉起；stop_managed() 绝不能停掉外部服务。
    observer.start().await?;
    assert_eq!(read_discovery_pid(dir)?, pid_before);

    observer.stop_managed();
    assert!(observer.status().await.running);
    assert_eq!(read_discovery_pid(dir)?, pid_before);

    timeout(STOP_WAIT, external.kill())
        .await
        .map_err(|_| "回收外部 Hub 超时")?
        .map_err(|err| err.to_string())?;
    Ok(())
}

#[tokio::test]
async fn local_hub_starts_pairs_first_link_and_stops_by_command() -> Result<(), String> {
    let data_dir = tempfile::tempdir().map_err(|err| err.to_string())?;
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
        ..Default::default()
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
    let links = pool
        .send_command(&hub.hub_id, Command::ListLinks)
        .await
        .map_err(|err| err.to_string())?;
    assert!(matches!(
        links,
        Reply::Links { links: items } if items.iter().any(|l| l.name == "集成测试")
    ));
    let state = pool.state(&hub.hub_id).await;
    assert!(matches!(
        state,
        Some(ConnectionState::Connected { link: Some(info), .. }) if info.name == "集成测试"
    ));

    // 4. 已配对 Link 经协议停止 Hub，进程退出并清理发现文件；复查状态不会自动重启。
    let stopped = pool
        .send_command(&hub.hub_id, Command::StopHub)
        .await
        .map_err(|err| err.to_string())?;
    assert!(matches!(stopped, Reply::Ok));
    let mut poll = tokio::time::interval(POLL_STEP);
    let deadline = tokio::time::Instant::now() + STOP_WAIT;
    while local_hub.status().await.running || data_dir.path().join("server.json").exists() {
        if tokio::time::Instant::now() >= deadline {
            return Err("停止指令发出后 Hub 仍在运行".into());
        }
        poll.tick().await;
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

#[cfg(unix)]
mod signals {
    use super::*;
    use std::os::unix::fs::symlink;
    use tokio::io::AsyncReadExt;

    type TestResult = Result<(), Box<dyn std::error::Error>>;
    type SignalWatcher = tokio::task::JoinHandle<std::io::Result<String>>;

    // 通过公开启动接口托管脚本。用具名管道 `alive` 将测试监听套接字与子进程生命周期绑定，
    // 防止提前释放临时端口被并行测试复用，同时在子进程退出时立即释放端口。
    async fn managed_shell(
        dir: &Path,
        trap: &str,
    ) -> Result<(LocalHub, SignalWatcher), Box<dyn std::error::Error>> {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
        let addr = listener.local_addr()?;
        let alive = dir.join("alive");
        let mk = ProcessCommand::new("mkfifo").arg(&alive).status().await?;
        if !mk.success() {
            return Err("创建 alive 管道失败".into());
        }
        let alive_for_watch = alive.clone();
        let watcher = tokio::spawn(async move {
            let _keep = listener;
            // 沿同一条管道接收 TERM 回执和退出 EOF，信号处理期间无需再创建文件。
            let mut rd = tokio::fs::File::open(&alive_for_watch).await?;
            let mut reply = String::new();
            rd.read_to_string(&mut reply).await?;
            Ok(reply)
        });
        let script = dir.join("mesh-server");
        std::fs::write(
            script.with_extension("sh"),
            format!(
                r#"cd "$MESHAGENT_HOME" || exit 1
mkfifo hold || exit 1
exec 3<>hold
exec 4>alive
trap '{trap}' TERM
printf '{{"ws_url":"ws://{addr}/ws","listen_addr":"{addr}","pid":%s}}' "$$" >server.json
read -r line <&3
"#
            ),
        )?;
        symlink(
            concat!(
                env!("CARGO_MANIFEST_DIR"),
                "/../../../tests/fixtures/run-script.sh"
            ),
            &script,
        )?;
        let hub = LocalHub::with_options(LocalHubOptions {
            data_dir: Some(dir.to_owned()),
            server_bin: Some(script),
            graceful_stop_timeout: Some(Duration::from_millis(200)),
            ..Default::default()
        });
        let started = timeout(START_WAIT, hub.start()).await;
        if !matches!(started, Ok(Ok(()))) {
            hub.stop_managed();
            let _ = std::fs::OpenOptions::new()
                .read(true)
                .write(true)
                .open(&alive);
            let _ = timeout(Duration::from_secs(1), watcher).await;
            started??;
            unreachable!();
        }
        started??;
        Ok((hub, watcher))
    }

    #[tokio::test]
    async fn stop_managed_sends_sigterm_before_sigkill() -> TestResult {
        let dir = tempfile::tempdir()?;
        let (hub, watcher) = managed_shell(dir.path(), "printf term >&4; exit 0").await?;
        timeout(
            STOP_WAIT,
            tokio::task::spawn_blocking(move || hub.stop_managed()),
        )
        .await??;
        assert_eq!(timeout(STOP_WAIT, watcher).await???, "term");
        Ok(())
    }

    #[tokio::test]
    async fn terminate_child_escalates_to_sigkill_after_timeout() -> TestResult {
        let dir = tempfile::tempdir()?;
        let (hub, watcher) = managed_shell(dir.path(), "").await?;
        let _cleanup = ManagedHubGuard(&hub);
        // 进程忽略 TERM 且阻塞在自身持有的管道上，只有强杀并确认退出后才能报告成功。
        assert!(timeout(STOP_WAIT, hub.stop_embedded_for_update()).await??);
        assert!(timeout(STOP_WAIT, watcher).await???.is_empty());
        assert!(!timeout(STOP_WAIT, hub.stop_embedded_for_update()).await??);
        Ok(())
    }

    #[tokio::test]
    async fn stop_embedded_for_update_stops_only_matching_reused_executable() -> TestResult {
        let dir = tempfile::tempdir()?;
        let marker = dir.path().join("reused-term.flag");
        // macOS 上 /bin/sh 为指向 /bin/bash 的硬链/包装，内核 lsof ftxt 报告 /bin/bash。
        let shell = if cfg!(target_os = "macos") {
            PathBuf::from("/bin/bash")
        } else {
            PathBuf::from("/bin/sh")
        };
        let mut child = ProcessCommand::new(&shell)
            .args([
                "-c",
                r#"trap 'printf term > "$1"; exit 0' TERM; printf ready; read -r line"#,
                "_",
            ])
            .arg(&marker)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .kill_on_drop(true)
            .spawn()?;
        let _stdin = child.stdin.take().ok_or("缺少子进程标准输入")?;
        let mut stdout = child.stdout.take().ok_or("缺少子进程标准输出")?;
        let mut ready = [0; 5];
        timeout(START_WAIT, stdout.read_exact(&mut ready)).await??;
        assert_eq!(&ready, b"ready");
        let discovery = serde_json::json!({
            "ws_url": "ws://127.0.0.1:1/ws", "listen_addr": "127.0.0.1:1",
            "pid": child.id().ok_or("缺少进程号")?,
        });
        std::fs::write(
            dir.path().join("server.json"),
            serde_json::to_vec(&discovery)?,
        )?;
        let observer = |bin| {
            LocalHub::with_options(LocalHubOptions {
                data_dir: Some(dir.path().to_owned()),
                server_bin: Some(bin),
                ..Default::default()
            })
        };
        let other = dir.path().join("other-mesh-server");
        std::fs::write(&other, b"other")?;
        assert!(!timeout(STOP_WAIT, observer(other).stop_embedded_for_update()).await??);
        assert!(child.try_wait()?.is_none() && !marker.exists());

        let hub = observer(shell);
        let (stopped, status) = timeout(STOP_WAIT, async {
            tokio::join!(hub.stop_embedded_for_update(), child.wait())
        })
        .await?;
        assert!(stopped? && status?.success());
        assert_eq!(std::fs::read_to_string(marker)?, "term");
        Ok(())
    }
}

#[cfg(unix)]
#[tokio::test]
async fn interrupted_idle_switch_resumes_only_the_embedded_hub()
-> Result<(), Box<dyn std::error::Error>> {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let dir = tempfile::tempdir()?;
    let hub = LocalHub::with_options(LocalHubOptions {
        data_dir: Some(dir.path().to_owned()),
        bind_addr: Some("127.0.0.1:0".into()),
        server_bin: Some(find_server_binary()?),
        ..Default::default()
    });
    let _cleanup = ManagedHubGuard(&hub);
    hub.start().await?;
    let pid = read_discovery_pid(dir.path())?;
    let socket = dir.path().join(mesh_protocol::idle_stop_socket(pid as u32));
    timeout(START_WAIT, async {
        while !tokio::fs::try_exists(&socket).await? {
            tokio::task::yield_now().await;
        }
        std::io::Result::Ok(())
    })
    .await??;
    let mut channel = tokio::net::UnixStream::connect(socket).await?;
    channel.write_u32(pid as u32).await?;
    assert_eq!(timeout(STOP_WAIT, channel.read_u8()).await??, 1);
    let resume = dir.path().join(mesh_protocol::HUB_RESUME_FILE);
    assert!(resume.exists());
    hub.resume_interrupted_switch().await?;
    assert_ne!(read_discovery_pid(dir.path())?, pid);
    timeout(START_WAIT, async {
        while tokio::fs::try_exists(&resume).await? {
            tokio::task::yield_now().await;
        }
        std::io::Result::Ok(())
    })
    .await??;
    assert!(!resume.exists());
    Ok(())
}
