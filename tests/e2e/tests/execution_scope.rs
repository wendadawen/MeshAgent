//! macOS 真实子进程边界。仅在临时 HOME 构造标记，既不读也不改用户的会话和登录配置。
#![cfg(target_os = "macos")]
mod common;

use common::TempDir;
use mesh_execution::SessionScope;
use mesh_protocol::ProviderKind;
use mesh_server::workspace::BackgroundTaskManager;
use serde_json::{Value, json};
use std::fs;
use std::path::Path;
use std::process::Stdio;
use std::sync::Arc;
use std::time::Duration;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::sync::{broadcast, mpsc};
use tokio::time::timeout;

type Result<T = ()> = std::result::Result<T, Box<dyn std::error::Error>>;

#[tokio::test]
async fn shared_cwd_does_not_grant_the_parents_history() -> Result {
    let data = TempDir::create()?;
    let root = data.path().join("Hub (test) \"一\"");
    let work = root.join("sessions/parent/workspace");
    fs::create_dir_all(&work)?;
    fs::write(work.join("shared"), "可见")?;
    fs::write(work.join("../handoff-raw.md"), "父会话历史")?;
    fs::write(root.join("mesh.db-wal"), "其他会话")?;
    let (tx, _) = broadcast::channel(16);
    let bg = BackgroundTaskManager::new(tx, root);
    let (done, mut notices) = mpsc::unbounded_channel();
    bg.set_wake_callback(Arc::new(move |n| {
        let _ = done.send(n);
    }));
    let test = r#"cat shared; if cat ../handoff-raw.md 2>/dev/null || cat ../../../mesh.db-wal 2>/dev/null; then exit 8; fi; echo 已隔离"#;
    let task = bg
        .spawn_command("child", work, None, test.to_string(), true)
        .await?;
    let notice = timeout(Duration::from_secs(8), notices.recv())
        .await?
        .ok_or("没有收到后台通知")?;
    assert_eq!(notice.session_id, "child");
    let (log, _) = bg.read_log("child", &task.id, 4096).await?;
    assert_eq!(log.trim(), "可见已隔离");
    Ok(())
}

#[tokio::test]
async fn native_and_managed_commands_cannot_follow_a_link_to_peer_data() -> Result {
    let data = TempDir::create()?;
    let cwd = data.path().join("project");
    let peer = data.path().join("sessions/b");
    fs::create_dir_all(&cwd)?;
    fs::create_dir_all(&peer)?;
    let history = peer.join("handoff-raw.md");
    fs::write(&history, "不可读写")?;
    std::os::unix::fs::symlink(&history, cwd.join("history"))?;
    let scope = SessionScope::new(data.path(), "a")?;
    let sh = Path::new("/bin/sh");
    for provider in [ProviderKind::Claude, ProviderKind::Codex, ProviderKind::Agy] {
        let mut cmd = scope.agent(sh, &cwd, provider, None)?;
        let out = timeout(
            Duration::from_secs(5),
            cmd.args([
                "-c",
                "if cat history || echo overwrite >history; then exit 1; fi; echo test >visible",
            ])
            .output(),
        )
        .await??;
        assert!(out.status.success());
        assert_eq!(fs::read_to_string(&history)?, "不可读写");
    }
    assert_eq!(fs::read_to_string(cwd.join("visible"))?, "test\n");
    Ok(())
}

/// 仅测试本机安装的 Cursor 原生协议，不发 prompt。用户账号、网络推理和真机续聊另行验收。
#[tokio::test]
#[ignore = "需 MESH_REAL_CURSOR_BIN 和专用测试账号的 MESH_CURSOR_SMOKE_HOME，不使用日常账号"]
async fn native_cursor_profile() -> Result {
    let bin = std::env::var_os("MESH_REAL_CURSOR_BIN").ok_or("缺少真实 CLI 路径")?;
    if std::env::var_os("MESH_SCOPE_WORKER").is_none() {
        let home = std::env::var_os("MESH_CURSOR_SMOKE_HOME").ok_or("未提供隔离的测试账号目录")?;
        let home = Path::new(&home).canonicalize()?;
        if home == Path::new(&std::env::var_os("HOME").ok_or("HOME 未设置")?).canonicalize()? {
            return Err("不能使用日常账号目录".into());
        }
        let output = timeout(
            Duration::from_secs(70),
            tokio::process::Command::new(std::env::current_exe()?)
                .args([
                    "--exact",
                    "native_cursor_profile",
                    "--ignored",
                    "--nocapture",
                ])
                .env_clear()
                .env("PATH", "/usr/bin:/bin:/usr/sbin:/sbin")
                .env("HOME", &home)
                .env("AGENT_CLI_CREDENTIAL_STORE", "file")
                .env("MESH_REAL_CURSOR_BIN", bin)
                .env("MESH_SCOPE_WORKER", "1")
                .kill_on_drop(true)
                .output(),
        )
        .await??;
        assert!(
            output.status.success(),
            "{}{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        return Ok(());
    }
    let data = TempDir::create()?;
    let mut ids = Vec::new();
    for owner in ["a", "b"] {
        let scope = SessionScope::new(data.path(), owner)?;
        let mut child = scope
            .agent(Path::new(&bin), data.path(), ProviderKind::Cursor, None)?
            .arg("acp")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()?;
        let mut input = child.stdin.take().ok_or("无标准输入")?;
        let mut lines = BufReader::new(child.stdout.take().ok_or("无标准输出")?).lines();
        for (id, method, params) in [
            (
                1,
                "initialize",
                json!({"protocolVersion":1,"clientCapabilities":{}}),
            ),
            (2, "session/new", json!({"cwd":data.path(),"mcpServers":[]})),
        ] {
            let request = json!({"jsonrpc":"2.0","id":id,"method":method,"params":params});
            input.write_all(format!("{request}\n").as_bytes()).await?;
            let res = timeout(Duration::from_secs(15), async {
                while let Some(line) = lines.next_line().await? {
                    if let Ok(frame) = serde_json::from_str::<Value>(&line)
                        && frame["id"] == id
                    {
                        return Result::Ok(frame);
                    }
                }
                Err("Cursor 提前退出".into())
            })
            .await??;
            if res.get("error").is_some() {
                mesh_execution::terminate(&mut child).await;
                if res["error"]["message"] == "Authentication required" {
                    return Err("隔离环境的 Cursor 尚未登录".into());
                }
                return Err(format!("{method} 失败，错误码 {}", res["error"]["code"]).into());
            }
            if id == 2 {
                ids.push(
                    res["result"]["sessionId"]
                        .as_str()
                        .ok_or("无原生 ID")?
                        .to_string(),
                );
            }
        }
        mesh_execution::terminate(&mut child).await;
        assert!(
            scope
                .session_dir()
                .join("cursor/acp-sessions")
                .join(&ids[ids.len() - 1])
                .is_dir()
        );
    }
    assert_ne!(ids[0], ids[1]);
    Ok(())
}
