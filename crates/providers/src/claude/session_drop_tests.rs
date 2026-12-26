//! `ClaudeSession::drop` 生命周期与跨线程析构回收测试。

use std::os::unix::fs::PermissionsExt;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use mesh_protocol::{ExternalMcpServer, PermissionMode};
use uuid::Uuid;

use super::ClaudeSession;
use crate::claude::probe::ClaudeInitCache;
use crate::claude::quota::ClaudeQuotaCache;
use crate::traits::{DriverSession, SessionLaunchSpec};

#[tokio::test]
async fn dropping_claude_session_terminates_child_releases_state_and_removes_mcp_temp_file() {
    let dir = std::env::temp_dir().join(format!("mesh-claude-drop-{}", Uuid::new_v4()));
    std::fs::create_dir_all(&dir).expect("create dir");
    let bin = dir.join("fake-claude");
    let args_log = dir.join("args.log");
    let script = format!(
        r#"#!/bin/sh
if [ "$1" = "--warmup" ]; then exit 0; fi
printf '%s\n' "$@" > "{}"
IFS= read -r line
id=${{line#*\"request_id\":\"}}
id=${{id%%\"*}}
printf '{{"type":"control_response","response":{{"subtype":"success","request_id":"%s"}}}}\n' "$id"
while IFS= read -r _; do :; done
"#,
        args_log.display()
    );
    std::fs::write(&bin, script).expect("write script");
    std::fs::set_permissions(&bin, std::fs::Permissions::from_mode(0o755)).expect("chmod");
    assert!(
        std::process::Command::new(&bin)
            .arg("--warmup")
            .status()
            .expect("warmup")
            .success()
    );

    let spec = SessionLaunchSpec {
        cwd: dir.clone(),
        model: "sonnet".into(),
        effort: None,
        fast: false,
        thinking: false,
        context_tier: None,
        permission: PermissionMode::Auto,
        external_id: None,
        mcp_servers: vec![ExternalMcpServer {
            name: "secret_srv".into(),
            command: "/bin/true".into(),
            args: vec![],
            env: vec![("API_TOKEN".into(), "super-secret-value".into())],
        }],
        auto_compact: None,
        system_prompt: None,
    };
    let (session, mut rx) = ClaudeSession::open(
        bin,
        spec,
        Arc::new(ClaudeQuotaCache::default()),
        Arc::new(ClaudeInitCache::default()),
    )
    .expect("open session");
    session.warm_up().await.expect("warm up");

    let pid = session.process_status().await.pid.expect("child pid");
    let mcp_path = std::fs::read_to_string(&args_log)
        .expect("read args")
        .lines()
        .find_map(|line| line.strip_prefix("--mcp-config="))
        .map(PathBuf::from)
        .expect("应传递 --mcp-config= 路径");
    assert!(mcp_path.is_file(), "运行期 MCP 临时密钥文件应存在");

    let weak_state = Arc::downgrade(&session.state);
    // 直接 drop 会话（不调用 stop()），验证零进程、State 与密钥文件泄漏。
    drop(session);

    // 等待事件通道彻底关闭（仅当全部 Arc<ClaudeState> 与 pump_claude 释放后发生）。
    tokio::time::timeout(Duration::from_secs(3), async {
        while rx.recv().await.is_some() {}
    })
    .await
    .expect("drop 后 ClaudeState 与后台泵必须在有界时间内彻底退出");

    assert!(
        weak_state.upgrade().is_none(),
        "ClaudeState 不得残留强引用环"
    );
    assert!(
        !mcp_path.exists(),
        "含 MCP 密钥的 PrivateTempFile 必须已删除"
    );
    let alive = std::process::Command::new("kill")
        .args(["-0", &pid.to_string()])
        .stderr(std::process::Stdio::null())
        .status()
        .is_ok_and(|s| s.success());
    assert!(!alive, "drop 后常驻子进程 PID {pid} 必须已终止");
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn dropping_claude_session_on_plain_os_thread_kills_child_without_runtime() {
    let dir = std::env::temp_dir().join(format!("mesh-claude-os-drop-{}", Uuid::new_v4()));
    std::fs::create_dir_all(&dir).expect("create dir");
    let bin = dir.join("fake-claude");
    let script = r#"#!/bin/sh
if [ "$1" = "--warmup" ]; then exit 0; fi
IFS= read -r line
id=${line#*\"request_id\":\"}
id=${id%%\"*}
printf '{"type":"control_response","response":{"subtype":"success","request_id":"%s"}}\n' "$id"
while IFS= read -r _; do :; done
"#;
    std::fs::write(&bin, script).expect("write script");
    std::fs::set_permissions(&bin, std::fs::Permissions::from_mode(0o755)).expect("chmod");
    // 预热脚本可执行页，避免高并发测试下首次 exec 触发控制握手超时。
    assert!(
        std::process::Command::new(&bin)
            .arg("--warmup")
            .status()
            .expect("warmup")
            .success()
    );

    let spec = SessionLaunchSpec {
        cwd: dir.clone(),
        model: "sonnet".into(),
        effort: None,
        fast: false,
        thinking: false,
        context_tier: None,
        permission: PermissionMode::Auto,
        external_id: None,
        mcp_servers: Vec::new(),
        auto_compact: None,
        system_prompt: None,
    };
    let (session, _rx) = ClaudeSession::open(
        bin,
        spec,
        Arc::new(ClaudeQuotaCache::default()),
        Arc::new(ClaudeInitCache::default()),
    )
    .expect("open session");
    session.warm_up().await.expect("warm up");
    let pid = session.process_status().await.pid.expect("child pid");

    // V50-062：无 Tokio runtime 的普通 OS 线程 Drop 也必须立即终止子进程。
    std::thread::spawn(move || drop(session))
        .join()
        .expect("os thread drop");

    tokio::time::timeout(Duration::from_secs(2), async {
        loop {
            if mesh_execution::process_identity(pid).await.is_none() {
                break;
            }
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("OS 线程 Drop 后子进程 PID 必须已终止");
    let _ = std::fs::remove_dir_all(&dir);
}
