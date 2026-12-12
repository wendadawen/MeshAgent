//! 真实 `mesh-server mcp-bridge` 二进制子进程端到端测试：
//! 验证 stdio MCP 协议（initialize/ping/tools/list/tools/call/非法 JSON）、
//! 0o600 令牌文件鉴权、环回 RPC 子会话派发与跨父会话越权隔离。

use std::process::Stdio;
use std::sync::Arc;
use std::time::Duration;

use mesh_protocol::{Event, PermissionMode, ProviderKind, RosterRow, SessionRoster};
use mesh_providers::{MockDriver, ProviderRegistry};
use mesh_server::sessions::{CreateSessionParams, SessionManager};
use mesh_server::storage::{SqliteStore, Store};
use mesh_server::team::TeamCoordinator;
use mesh_server::workspace::LocalGitOps;
use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::process::Command;

async fn read_json_line<R: AsyncBufReadExt + Unpin>(reader: &mut R) -> Result<Value, String> {
    let mut line = String::new();
    let n = tokio::time::timeout(Duration::from_secs(10), reader.read_line(&mut line))
        .await
        .map_err(|_| "等待 mcp-bridge 响应超时".to_string())?
        .map_err(|e| format!("读取 mcp-bridge stdout 失败: {e}"))?;
    if n == 0 {
        return Err("mcp-bridge 提前关闭了 stdout".into());
    }
    serde_json::from_str(&line).map_err(|e| format!("解析 mcp-bridge JSON 失败: {e}; raw={line}"))
}

#[tokio::test]
async fn real_mcp_bridge_subprocess_handles_protocol_and_isolates_parents() -> Result<(), String> {
    let data_dir = std::env::temp_dir().join(format!("mesh-bridge-e2e-{}", uuid::Uuid::new_v4()));
    tokio::fs::create_dir_all(&data_dir)
        .await
        .map_err(|e| e.to_string())?;

    let store = Arc::new(
        SqliteStore::open_in_memory()
            .await
            .map_err(|e| e.to_string())?,
    );
    let mut providers = ProviderRegistry::new();
    providers.register(Arc::new(MockDriver::new()));
    let sessions = Arc::new(SessionManager::new(
        Arc::clone(&store) as Arc<dyn Store>,
        Arc::new(providers),
        data_dir.clone(),
    ));
    let coord = TeamCoordinator::start(
        Arc::clone(&sessions),
        Arc::new(LocalGitOps::new()),
        data_dir.clone(),
    )
    .await
    .map_err(|e| e.to_string())?;
    sessions
        .set_extra_mcp_provider(coord.extra_mcp_provider())
        .await;
    sessions
        .set_auto_approve_tool(coord.auto_approve_tool_checker())
        .await;

    let roster = SessionRoster {
        rows: vec![RosterRow {
            id: "r1".into(),
            provider: ProviderKind::Mock,
            model: "mock-fast".into(),
            effort: None,
            fast: false,
            thinking: false,
            context_tier: None,
            permission: Some(PermissionMode::Auto),
            count: 2,
        }],
        silent_wake_minutes: 5,
    };
    let parent_a = sessions
        .create_session(CreateSessionParams {
            provider: ProviderKind::Mock,
            model: Some("mock-fast".into()),
            effort: None,
            fast: false,
            thinking: false,
            context_tier: None,
            cwd: None,
            title: Some("父会话A".into()),
            permission: Some(PermissionMode::Auto),
            roster: Some(roster.clone()),
        })
        .await
        .map_err(|e| e.to_string())?;
    let parent_b = sessions
        .create_session(CreateSessionParams {
            provider: ProviderKind::Mock,
            model: Some("mock-fast".into()),
            effort: None,
            fast: false,
            thinking: false,
            context_tier: None,
            cwd: None,
            title: Some("父会话B".into()),
            permission: Some(PermissionMode::Auto),
            roster: Some(roster),
        })
        .await
        .map_err(|e| e.to_string())?;

    // 先为父会话 B 派发一个子会话，用于验证父会话 A 的桥接进程绝对无权读取或停止它。
    let b_spawn: Value = serde_json::from_str(
        &coord
            .call_tool(
                &parent_b.id,
                "mesh_team_spawn_child",
                &json!({ "row_id": "r1", "title": "B的子任务", "task": "secret-for-b" }),
            )
            .await?,
    )
    .map_err(|e| e.to_string())?;
    let child_b = b_spawn["child_id"].as_str().unwrap_or("").to_owned();

    // 为父会话 A 生成真实 `mcp_for_session` 配置（确认零 token 进 argv 与 env，走 0o600 --token-file）。
    let mcps = coord.mcp_for_session(&parent_a);
    assert_eq!(mcps.len(), 1);
    assert!(mcps[0].env.is_empty(), "令牌不得通过 env 泄露");
    assert!(
        mcps[0].args.iter().any(|a| a == "--token-file"),
        "必须通过 --token-file 传递私有凭据文件"
    );
    let token_idx = mcps[0]
        .args
        .iter()
        .position(|a| a == "--token-file")
        .ok_or("缺少 --token-file")?;
    let token_path = &mcps[0].args[token_idx + 1];
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = std::fs::metadata(token_path)
            .map_err(|e| e.to_string())?
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(mode, 0o600, "令牌文件权限必须为 0o600");
    }

    // 拒绝非环回地址（防令牌外泄）
    let non_loopback = Command::new(env!("CARGO_BIN_EXE_mesh-server"))
        .args([
            "mcp-bridge",
            "--addr",
            "8.8.8.8:39999",
            "--token-file",
            token_path,
        ])
        .output()
        .await
        .map_err(|e| e.to_string())?;
    assert!(!non_loopback.status.success());

    // 启动真实 `mesh-server mcp-bridge` 二进制子进程
    let mut child = Command::new(env!("CARGO_BIN_EXE_mesh-server"))
        .args(&mcps[0].args)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .map_err(|e| format!("启动 mesh-server mcp-bridge 失败: {e}"))?;
    let mut stdin = child.stdin.take().ok_or("缺少 stdin")?;
    let stdout = child.stdout.take().ok_or("缺少 stdout")?;
    let mut reader = BufReader::new(stdout);
    let mut rx = sessions.subscribe();

    // 1. 非法 JSON 必须回 -32700 Parse error
    stdin
        .write_all(b"{not-json\n")
        .await
        .map_err(|e| e.to_string())?;
    stdin.flush().await.map_err(|e| e.to_string())?;
    let parse_err = read_json_line(&mut reader).await?;
    assert_eq!(parse_err["error"]["code"], -32700);

    // 2. initialize + ping + tools/list
    for (id, method) in [(1, "initialize"), (2, "ping"), (3, "tools/list")] {
        let req = json!({ "jsonrpc": "2.0", "id": id, "method": method, "params": {} });
        stdin
            .write_all(format!("{req}\n").as_bytes())
            .await
            .map_err(|e| e.to_string())?;
        stdin.flush().await.map_err(|e| e.to_string())?;
        let resp = read_json_line(&mut reader).await?;
        assert_eq!(resp["id"], id);
        if method == "tools/list" {
            let tools = resp["result"]["tools"]
                .as_array()
                .ok_or("tools/list 缺少 tools 数组")?;
            assert_eq!(tools.len(), 11);
            assert_eq!(
                tools
                    .iter()
                    .filter(|t| t["name"]
                        .as_str()
                        .is_some_and(|s| s.starts_with("mesh_team_")))
                    .count(),
                10
            );
            assert!(tools.iter().any(|t| t["name"] == "mesh_history_read"));
        }
    }

    // 3. tools/call 派发父会话 A 的子会话并等待完工后读取输出
    let spawn_req = json!({
        "jsonrpc": "2.0",
        "id": 4,
        "method": "tools/call",
        "params": {
            "name": "mesh_team_spawn_child",
            "arguments": { "row_id": "r1", "title": "桥接子任务", "task": "hello-bridge" }
        }
    });
    stdin
        .write_all(format!("{spawn_req}\n").as_bytes())
        .await
        .map_err(|e| e.to_string())?;
    stdin.flush().await.map_err(|e| e.to_string())?;
    let spawn_resp = read_json_line(&mut reader).await?;
    assert_eq!(spawn_resp["result"]["isError"], false);
    let body_text = spawn_resp["result"]["content"][0]["text"]
        .as_str()
        .unwrap_or("");
    let body: Value = serde_json::from_str(body_text).map_err(|e| e.to_string())?;
    let child_a = body["child_id"].as_str().unwrap_or("").to_owned();
    assert!(!child_a.is_empty());

    // 等待 child_a 完工
    let deadline = tokio::time::Instant::now() + Duration::from_secs(6);
    loop {
        let remain = deadline.saturating_duration_since(tokio::time::Instant::now());
        if remain.is_zero() {
            return Err("等待桥接子会话完工超时".into());
        }
        if let Ok(Ok(env)) = tokio::time::timeout(remain, rx.recv()).await
            && env.session_id.as_deref() == Some(child_a.as_str())
            && matches!(env.event, Event::TurnFinished { ok: true, .. })
        {
            break;
        }
    }

    // 4. 跨父会话越权拦截：A 的桥接进程读取 B 的子会话必须返回 isError: true
    let cross_req = json!({
        "jsonrpc": "2.0",
        "id": 5,
        "method": "tools/call",
        "params": {
            "name": "mesh_team_read_child",
            "arguments": { "child_id": child_b }
        }
    });
    stdin
        .write_all(format!("{cross_req}\n").as_bytes())
        .await
        .map_err(|e| e.to_string())?;
    stdin.flush().await.map_err(|e| e.to_string())?;
    let cross_resp = read_json_line(&mut reader).await?;
    assert_eq!(
        cross_resp["result"]["isError"], true,
        "父会话 A 的桥接进程绝不能越权读取父会话 B 的子会话"
    );

    drop(stdin);
    let status = tokio::time::timeout(Duration::from_secs(5), child.wait())
        .await
        .map_err(|_| "mcp-bridge 未在 stdin 关闭后退出".to_string())?
        .map_err(|e| e.to_string())?;
    assert!(status.success());

    coord.shutdown();
    let _ = tokio::fs::remove_dir_all(&data_dir).await;
    Ok(())
}
