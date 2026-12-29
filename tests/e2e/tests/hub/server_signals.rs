//! 真实 `mesh-server` 二进制信号生命周期 E2E：`SIGTERM` 优雅退出清理发现文件、
//! 以及 `SIGKILL` 硬崩溃残余状态下紧接重启恢复数据库、发现文件与中断会话。

#![cfg(unix)]

use std::path::Path;
use std::process::Stdio;
use std::sync::Arc;

use mesh_connector::HubPool;
use mesh_protocol::{Command, Event, Reply, SessionStatus};
use mesh_server::gateway::auth::FIRST_PAIRING_FILE;
use mesh_transport::MeshDialer;
use tokio::io::{AsyncBufReadExt, BufReader};
use tokio::process::{Child, Command as TokioCommand};
use tokio::time::{Duration, Instant, timeout};

use crate::common::{
    EVENT_TIMEOUT, collect_own_turn, connect, create_session, ensure_finished_ok,
    find_or_build_server_bin, is_user, next_relevant, send_text, session_events, temp_dir,
    wait_turn_started,
};

struct ChildGuard(Option<Child>);

impl ChildGuard {
    fn id(&self) -> Result<u32, String> {
        self.0
            .as_ref()
            .and_then(Child::id)
            .ok_or_else(|| "mesh-server 缺少进程 ID".to_owned())
    }

    async fn wait(&mut self) -> Result<std::process::ExitStatus, String> {
        let mut child = self.0.take().ok_or("mesh-server 已退出")?;
        timeout(Duration::from_secs(15), child.wait())
            .await
            .map_err(|_| "等待 mesh-server 退出超时".to_owned())?
            .map_err(|e| format!("等待 mesh-server 退出失败: {e}"))
    }

    async fn kill_and_wait(&mut self) -> Result<std::process::ExitStatus, String> {
        let mut child = self.0.take().ok_or("mesh-server 已退出")?;
        child
            .kill()
            .await
            .map_err(|e| format!("发送 SIGKILL 失败: {e}"))?;
        timeout(Duration::from_secs(10), child.wait())
            .await
            .map_err(|_| "等待 SIGKILL 进程回收超时".to_owned())?
            .map_err(|e| format!("等待 SIGKILL 进程回收失败: {e}"))
    }
}

impl Drop for ChildGuard {
    fn drop(&mut self) {
        if let Some(mut child) = self.0.take() {
            let _ = child.start_kill();
        }
    }
}

fn send_sigterm(pid: u32) -> Result<(), String> {
    let status = std::process::Command::new("kill")
        .args(["-TERM", &pid.to_string()])
        .status()
        .map_err(|e| format!("执行 kill -TERM 失败: {e}"))?;
    if status.success() {
        Ok(())
    } else {
        Err(format!("kill -TERM {pid} 失败: {status}"))
    }
}

async fn spawn_server_bin(
    bin: &Path,
    data_dir: &Path,
) -> Result<(ChildGuard, String, String), String> {
    let mut cmd = TokioCommand::new(bin);
    cmd.args([
        "--bind",
        "127.0.0.1:0",
        "--data-dir",
        &data_dir.to_string_lossy(),
        "--name",
        "e2e-bin",
        "--enable-mock",
    ])
    .stdout(Stdio::null())
    .stderr(Stdio::piped())
    .kill_on_drop(true);
    let mut child = cmd
        .spawn()
        .map_err(|e| format!("拉起 mesh-server 失败: {e}"))?;
    let stderr = child.stderr.take().ok_or("缺少 stderr 管道")?;
    let mut lines = BufReader::new(stderr).lines();
    timeout(Duration::from_secs(10), async {
        while let Some(line) = lines
            .next_line()
            .await
            .map_err(|e| format!("读取启动日志失败: {e}"))?
        {
            if line.contains("MeshAgent 后台服务已启动") {
                return Ok::<(), String>(());
            }
        }
        Err("mesh-server 在输出启动完成日志前提前退出".to_owned())
    })
    .await
    .map_err(|_| "等待 mesh-server 启动日志超时".to_owned())??;
    // 持续排空 stderr，避免子进程日志写满管道阻塞。
    tokio::spawn(async move { while let Ok(Some(_)) = lines.next_line().await {} });

    let server_json_path = data_dir.join("server.json");
    let raw = std::fs::read_to_string(&server_json_path)
        .map_err(|e| format!("读取发现文件 server.json 失败: {e}"))?;
    let info: serde_json::Value =
        serde_json::from_str(&raw).map_err(|e| format!("解析 server.json 失败: {e}"))?;
    let ws_url = info
        .get("ws_url")
        .and_then(serde_json::Value::as_str)
        .ok_or("server.json 缺少 ws_url")?
        .to_owned();
    let pub_key = info
        .get("pub_key")
        .and_then(serde_json::Value::as_str)
        .ok_or("server.json 缺少 pub_key")?
        .to_owned();
    Ok((ChildGuard(Some(child)), ws_url, pub_key))
}

#[tokio::test]
async fn real_server_binary_sigterm_graceful_and_sigkill_restart_recovery() -> Result<(), String> {
    let bin = find_or_build_server_bin()?;
    let data = temp_dir()?;
    let work = temp_dir()?;
    let discovery_path = data.path().join("server.json");

    // 1. 首次拉起真实 mesh-server，完成配对、首轮对话与活跃 [slow] 回合，然后发 SIGTERM 优雅退出。
    let (mut proc1, ws1, pk1) = spawn_server_bin(&bin, data.path()).await?;
    let code = std::fs::read_to_string(data.path().join(FIRST_PAIRING_FILE))
        .map_err(|e| format!("读取首次配对码失败: {e}"))?;
    let token = HubPool::new(Arc::new(MeshDialer))
        .pair(&code, "e2e-bin-link")
        .await
        .map_err(|e| format!("首次配对失败: {e}"))?
        .token
        .ok_or("配对未返回凭证")?;

    let (pool1, mut events1) = connect(&ws1, &pk1, Some(&token), "bin-1").await?;
    let session_id = create_session(&pool1, "bin-1", work.path()).await?;
    send_text(&pool1, "bin-1", &session_id, "sigterm-history", false).await?;
    let turn1 = collect_own_turn(&mut events1, &session_id, "sigterm-history", EVENT_TIMEOUT)
        .await
        .map_err(|e| format!("阶段1 sigterm-history 超时: {e}"))?;
    ensure_finished_ok(&turn1, &session_id)?;
    send_text(&pool1, "bin-1", &session_id, "[slow]", false).await?;
    wait_turn_started(&mut events1, &session_id, "[slow]", EVENT_TIMEOUT)
        .await
        .map_err(|e| format!("阶段1 [slow] 启动超时: {e}"))?;
    let _ = pool1.disconnect("bin-1").await;

    send_sigterm(proc1.id()?)?;
    let status1 = proc1.wait().await?;
    assert!(
        status1.success(),
        "SIGTERM 应优雅退出并返回 0，实际: {status1}"
    );
    assert!(!discovery_path.exists(), "SIGTERM 退出后应清理 server.json");

    // 2. SIGTERM 后紧接重启：验证独占锁已释放、历史完整、活跃会话恢复为空闲，再制造 SIGKILL 崩溃。
    let (mut proc2, ws2, pk2) = spawn_server_bin(&bin, data.path()).await?;
    let (pool2, mut events2) = connect(&ws2, &pk2, Some(&token), "bin-2").await?;
    let (sess2, hist2) = session_events(&pool2, "bin-2", &session_id).await?;
    assert_eq!(
        sess2.status,
        SessionStatus::Idle,
        "SIGTERM 重启后会话应回到空闲态"
    );
    assert!(
        hist2.iter().any(
            |e| matches!(&e.event, Event::UserMessage { text, .. } if text == "sigterm-history")
        ),
        "SIGTERM 重启后历史消息应完整保留"
    );
    send_text(&pool2, "bin-2", &session_id, "[slow]", false).await?;
    // 统一在单个消费循环内等待 TurnStarted、UserMessage 与唯一一条 TextDelta，
    // 避免 wait_turn_started 在乱序到达时提前吞掉 TextDelta 引发超时竞态。
    let slow_deadline = Instant::now() + EVENT_TIMEOUT;
    let (mut saw_start, mut saw_user, mut saw_delta) = (false, false, false);
    let mut seen = Vec::new();
    while !saw_start || !saw_user || !saw_delta {
        let env = next_relevant(&mut events2, slow_deadline, &session_id)
            .await
            .map_err(|e| {
                format!(
                    "阶段2 [slow] 超时(start={saw_start}, user={saw_user}, delta={saw_delta}, seen={seen:?}): {e}"
                )
            })?;
        seen.push(format!("{:?}", env.event));
        if matches!(env.event, Event::TurnStarted { .. }) {
            saw_start = true;
        }
        if is_user(&env, &session_id, "[slow]") {
            saw_user = true;
        }
        if matches!(&env.event, Event::TextDelta { text } if text.contains("[slow]")) {
            saw_delta = true;
        }
    }
    let _ = pool2.disconnect("bin-2").await;

    let status2 = proc2.kill_and_wait().await?;
    assert!(!status2.success(), "SIGKILL 应非正常退出");
    assert!(discovery_path.exists(), "SIGKILL 后应残留陈旧 server.json");

    // 3. SIGKILL 残余状态下紧接重启：应覆写陈旧 server.json、恢复 SQLite 与中断会话，并可继续正常对话。
    let (mut proc3, ws3, pk3) = spawn_server_bin(&bin, data.path()).await?;
    let pid3 = proc3.id()?;
    let raw3 = std::fs::read_to_string(&discovery_path).map_err(|e| e.to_string())?;
    let info3: serde_json::Value = serde_json::from_str(&raw3).map_err(|e| e.to_string())?;
    assert_eq!(
        info3.get("pid").and_then(serde_json::Value::as_u64),
        Some(u64::from(pid3))
    );

    let (pool3, mut events3) = connect(&ws3, &pk3, Some(&token), "bin-3").await?;
    let (sess3, hist3) = session_events(&pool3, "bin-3", &session_id).await?;
    assert_eq!(
        sess3.status,
        SessionStatus::Idle,
        "SIGKILL 重启后中断会话应自动恢复为空闲"
    );
    assert!(
        hist3.iter().any(
            |e| matches!(&e.event, Event::UserMessage { text, .. } if text == "sigterm-history")
        ),
        "SIGKILL 重启后既有历史不得丢失"
    );
    // MockDriver 的 `text.contains("[slow]")` 会命中崩溃续聊注入的上一轮 `[slow]` 上下文并进入慢回合；
    // 先核验续聊提示确实携带中断现场与最新消息，再打断后发送新消息验证会话可正常收尾。
    send_text(&pool3, "bin-3", &session_id, "after-sigkill", false).await?;
    let recovery_deadline = Instant::now() + EVENT_TIMEOUT;
    let (mut saw_user3, mut saw_recovery_delta) = (false, false);
    while !saw_user3 || !saw_recovery_delta {
        let env = next_relevant(&mut events3, recovery_deadline, &session_id)
            .await
            .map_err(|e| format!("阶段3 after-sigkill 续聊超时: {e}"))?;
        if is_user(&env, &session_id, "after-sigkill") {
            saw_user3 = true;
        }
        if matches!(
            &env.event,
            Event::TextDelta { text }
                if text.contains("[用户未完成请求]")
                    && text.contains("[slow]")
                    && text.contains("after-sigkill")
        ) {
            saw_recovery_delta = true;
        }
    }
    pool3
        .send_command(
            "bin-3",
            Command::InterruptSession {
                session_id: session_id.clone(),
            },
        )
        .await
        .map_err(|e| format!("打断续聊慢回合失败: {e}"))?;
    let (_, interrupted) =
        crate::common::wait_turn_finished(&mut events3, &session_id, EVENT_TIMEOUT).await?;
    assert!(interrupted, "打断崩溃续聊回合后应标记 interrupted=true");

    send_text(&pool3, "bin-3", &session_id, "post-recovery-ok", false).await?;
    let turn3 = collect_own_turn(&mut events3, &session_id, "post-recovery-ok", EVENT_TIMEOUT)
        .await
        .map_err(|e| format!("阶段3 post-recovery-ok 超时: {e}"))?;
    ensure_finished_ok(&turn3, &session_id)?;
    let links = pool3
        .send_command("bin-3", Command::ListLinks)
        .await
        .map_err(|e| e.to_string())?;
    assert!(matches!(links, Reply::Links { ref links } if links.len() == 1));
    let _ = pool3.disconnect("bin-3").await;

    send_sigterm(pid3)?;
    let status3 = proc3.wait().await?;
    assert!(status3.success(), "最终 SIGTERM 应返回 0，实际: {status3}");
    assert!(!discovery_path.exists(), "最终退出后应清理 server.json");
    Ok(())
}
