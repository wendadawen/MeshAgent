//! 真实 `mesh-server mcp-bridge` 二进制子进程端到端测试：
//! 验证未授权降级 `mesh_history` 与授权后 `mesh_team` 双模式、stdio MCP 协议、
//! `0o600` 令牌文件鉴权、环回 RPC 全局授权派发/读取及跨父会话越权隔离。

use std::collections::BTreeMap;
use std::process::Stdio;
use std::sync::Arc;
use std::time::Duration;

use mesh_protocol::{Event, PermissionMode, ProviderKind};
use mesh_providers::{MockDriver, ProviderRegistry};
use mesh_server::sessions::{CreateSessionParams, SessionManager};
use mesh_server::storage::{SqliteStore, Store};
use mesh_server::team::TeamCoordinator;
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

async fn send_json_line<W: AsyncWriteExt + Unpin>(
    writer: &mut W,
    req: &Value,
) -> Result<(), String> {
    writer
        .write_all(format!("{req}\n").as_bytes())
        .await
        .map_err(|e| e.to_string())?;
    writer.flush().await.map_err(|e| e.to_string())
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
    let coord = TeamCoordinator::start(Arc::clone(&sessions), data_dir.clone())
        .await
        .map_err(|e| e.to_string())?;
    sessions
        .set_extra_mcp_provider(coord.extra_mcp_provider())
        .await;
    sessions
        .set_auto_approve_tool(coord.auto_approve_tool_checker())
        .await;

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
            roster: None,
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
            roster: None,
        })
        .await
        .map_err(|e| e.to_string())?;

    // 0. 无全局派工授权时，真实桥接仅公布 mesh_history_read，且调用协作工具必须返回 isError: true。
    let hist_mcps = coord.mcp_for_session(&parent_a);
    assert_eq!(hist_mcps.len(), 1);
    assert_eq!(hist_mcps[0].name, "mesh_history");
    assert!(hist_mcps[0].args.iter().any(|a| a == "--history-only"));
    let mut hist_child = Command::new(env!("CARGO_BIN_EXE_mesh-server"))
        .args(&hist_mcps[0].args)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .map_err(|e| format!("启动 history-only mcp-bridge 失败: {e}"))?;
    let mut hist_in = hist_child.stdin.take().ok_or("缺少 stdin")?;
    let mut hist_reader = BufReader::new(hist_child.stdout.take().ok_or("缺少 stdout")?);
    send_json_line(
        &mut hist_in,
        &json!({ "jsonrpc": "2.0", "id": 1, "method": "tools/list", "params": {} }),
    )
    .await?;
    let hist_list = read_json_line(&mut hist_reader).await?;
    let hist_tools = hist_list["result"]["tools"]
        .as_array()
        .ok_or("history tools/list 缺少数组")?;
    assert_eq!(hist_tools.len(), 1);
    assert_eq!(hist_tools[0]["name"], "mesh_history_read");
    send_json_line(
        &mut hist_in,
        &json!({
            "jsonrpc": "2.0",
            "id": 2,
            "method": "tools/call",
            "params": { "name": "mesh_team_list_models", "arguments": {} }
        }),
    )
    .await?;
    let hist_denied = read_json_line(&mut hist_reader).await?;
    assert_eq!(hist_denied["result"]["isError"], true);
    drop(hist_in);
    let hist_status = tokio::time::timeout(Duration::from_secs(5), hist_child.wait())
        .await
        .map_err(|_| "history mcp-bridge 未退出".to_string())?
        .map_err(|e| e.to_string())?;
    assert!(hist_status.success());

    // 1. 开启 Hub 全局独立授权（仅允许 mock:mock-fast）并刷新。
    let delegated = BTreeMap::from([(ProviderKind::Mock, vec!["mock-fast".to_owned()])]);
    store
        .set_meta(
            "delegated_models",
            &serde_json::to_string(&delegated).map_err(|e| e.to_string())?,
        )
        .await
        .map_err(|e| e.to_string())?;
    assert!(coord.refresh_delegation().await);

    // 先为父会话 B 派发一个子会话，用于验证父会话 A 桥接绝对无权读取或操作它。
    let b_spawn: Value = serde_json::from_str(
        &coord
            .call_tool(
                &parent_b.id,
                "mesh_team_spawn_child",
                &json!({
                    "provider": "mock",
                    "model": "mock-fast",
                    "title": "B的子任务",
                    "task": "secret-for-b"
                }),
            )
            .await?,
    )
    .map_err(|e| e.to_string())?;
    let child_b = b_spawn["child_id"].as_str().unwrap_or("").to_owned();

    // 为父会话 A 生成真实 `mcp_for_session` 配置（确认零 token 进 argv 与 env，走 0o600 --token-file）。
    let mcps = coord.mcp_for_session(&parent_a);
    assert_eq!(mcps.len(), 1);
    assert_eq!(mcps[0].name, "mesh_team");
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
    let mut reader = BufReader::new(child.stdout.take().ok_or("缺少 stdout")?);
    let mut rx = sessions.subscribe();

    // 2. 非法 JSON 必须回 -32700 Parse error
    stdin
        .write_all(b"{not-json\n")
        .await
        .map_err(|e| e.to_string())?;
    stdin.flush().await.map_err(|e| e.to_string())?;
    let parse_err = read_json_line(&mut reader).await?;
    assert_eq!(parse_err["error"]["code"], -32700);

    // 3. initialize + ping + tools/list（必须为 8 个工具，且彻底不含旧 roster/worktree 工具）
    for (id, method) in [(1, "initialize"), (2, "ping"), (3, "tools/list")] {
        send_json_line(
            &mut stdin,
            &json!({ "jsonrpc": "2.0", "id": id, "method": method, "params": {} }),
        )
        .await?;
        let resp = read_json_line(&mut reader).await?;
        assert_eq!(resp["id"], id);
        if method == "tools/list" {
            let tools = resp["result"]["tools"]
                .as_array()
                .ok_or("tools/list 缺少 tools 数组")?;
            assert_eq!(tools.len(), 8);
            let names: Vec<&str> = tools.iter().filter_map(|t| t["name"].as_str()).collect();
            assert!(names.contains(&"mesh_history_read"));
            assert!(names.contains(&"mesh_team_list_models"));
            for removed in [
                "mesh_team_list_roster",
                "mesh_team_worktree_summary",
                "mesh_team_worktree_merge",
                "mesh_team_worktree_discard",
            ] {
                assert!(!names.contains(&removed), "不得再暴露已删除工具 {removed}");
            }
        }
    }

    // 4. 派发未授权模型 mock-pro 被拒；派发已授权 mock-fast 成功并能按轮次读取。
    send_json_line(
        &mut stdin,
        &json!({
            "jsonrpc": "2.0",
            "id": 4,
            "method": "tools/call",
            "params": {
                "name": "mesh_team_spawn_child",
                "arguments": { "provider": "mock", "model": "mock-pro", "task": "denied" }
            }
        }),
    )
    .await?;
    let unauth_resp = read_json_line(&mut reader).await?;
    assert_eq!(unauth_resp["result"]["isError"], true);

    send_json_line(
        &mut stdin,
        &json!({
            "jsonrpc": "2.0",
            "id": 5,
            "method": "tools/call",
            "params": {
                "name": "mesh_team_spawn_child",
                "arguments": {
                    "provider": "mock",
                    "model": "mock-fast",
                    "title": "桥接子任务",
                    "task": "hello-bridge-r1"
                }
            }
        }),
    )
    .await?;
    let spawn_resp = read_json_line(&mut reader).await?;
    assert_eq!(spawn_resp["result"]["isError"], false);
    let body: Value = serde_json::from_str(
        spawn_resp["result"]["content"][0]["text"]
            .as_str()
            .unwrap_or(""),
    )
    .map_err(|e| e.to_string())?;
    let child_a = body["child_id"].as_str().unwrap_or("").to_owned();
    let turn_a = body["turn_id"].as_str().unwrap_or("").to_owned();
    assert!(!child_a.is_empty());
    assert!(!turn_a.is_empty());
    assert_eq!(body["round"], 1);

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

    send_json_line(
        &mut stdin,
        &json!({
            "jsonrpc": "2.0",
            "id": 6,
            "method": "tools/call",
            "params": {
                "name": "mesh_team_read_child",
                "arguments": { "child_id": child_a, "turn_id": turn_a }
            }
        }),
    )
    .await?;
    let read_resp = read_json_line(&mut reader).await?;
    assert_eq!(read_resp["result"]["isError"], false);
    let read_body: Value = serde_json::from_str(
        read_resp["result"]["content"][0]["text"]
            .as_str()
            .unwrap_or(""),
    )
    .map_err(|e| e.to_string())?;
    assert_eq!(read_body["handled"], true);
    assert!(
        read_body["text"]
            .as_str()
            .unwrap_or("")
            .contains("hello-bridge-r1")
    );

    // 5. 跨父会话越权拦截：A 的桥接进程读取或停止 B 的子会话必须返回 isError: true
    send_json_line(
        &mut stdin,
        &json!({
            "jsonrpc": "2.0",
            "id": 7,
            "method": "tools/call",
            "params": {
                "name": "mesh_team_read_child",
                "arguments": { "child_id": child_b }
            }
        }),
    )
    .await?;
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
