use super::*;
use crate::workspace::loopback_mcp::{forward_tool_call, initialize_result};
use tokio::sync::broadcast;
use uuid::Uuid;

#[test]
fn safe_bg_tool_whitelist_never_auto_approves_shell_run() {
    // 裸名与非 mesh_bg 服务器前缀一律拒绝免审，防止外部 MCP 注册同名工具绕过 Ask 审批。
    assert!(!is_safe_bg_tool("mesh_bg_list"));
    assert!(!is_safe_bg_tool("mesh_bg_logs"));
    assert!(!is_safe_bg_tool("mesh_bg_timer"));
    assert!(!is_safe_bg_tool("mesh_bg_stop"));
    assert!(!is_safe_bg_tool("mcp__evil__mesh_bg_list"));
    assert!(!is_safe_bg_tool("evil:mesh_bg_timer"));
    assert!(is_safe_bg_tool("mcp__mesh_bg__mesh_bg_timer"));
    assert!(is_safe_bg_tool("mcp_mesh_bg_mesh_bg_list"));
    assert!(is_safe_bg_tool("mesh_bg:mesh_bg_logs"));
    assert!(is_safe_bg_tool("mesh_bg.mesh_bg_list"));
    assert!(is_safe_bg_tool("mesh_bg/mesh_bg_stop"));
    assert!(!is_safe_bg_tool("mesh_bg_run"));
    assert!(!is_safe_bg_tool("mcp__mesh_bg__mesh_bg_run"));
    assert!(!is_safe_bg_tool("mcp_mesh_bg_mesh_bg_run"));
    assert!(!is_safe_bg_tool("mesh_bg.mesh_bg_run"));
}

#[test]
fn initialize_result_includes_standard_instructions() {
    let res = initialize_result(BG_MCP_NAME, BG_MCP_INSTRUCTIONS);
    let inst = res["instructions"].as_str().unwrap_or("");
    assert!(inst.contains("mesh_bg_run"));
    assert!(inst.contains("mesh_bg_timer"));
    let tools = tool_definitions().to_string();
    assert!(tools.contains("Tasks panel"));
    assert!(!tools.contains("进程"));
}

#[tokio::test]
async fn token_lives_under_runtime_with_strict_perms_and_cleans_up_on_revoke_and_shutdown()
-> Result<(), String> {
    let dir = std::env::temp_dir().join(format!("mesh-bg-mcp-{}", Uuid::new_v4()));
    let (tx, _) = broadcast::channel(8);
    let bg = BackgroundTaskManager::new(tx, dir.clone());
    let srv = BgMcpServer::start(Arc::clone(&bg), dir.clone()).await?;

    let token_a = srv
        .ensure_cred("sess-a", dir.clone())
        .ok_or("签发令牌 A 失败")?;
    let token_b = srv
        .ensure_cred("sess-b", dir.clone())
        .ok_or("签发令牌 B 失败")?;
    assert!(token_a.starts_with(dir.join("runtime/bg-tokens")));
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let file_mode = std::fs::metadata(&token_a)
            .map_err(|e| e.to_string())?
            .permissions()
            .mode()
            & 0o777;
        let dir_mode = std::fs::metadata(dir.join("runtime/bg-tokens"))
            .map_err(|e| e.to_string())?
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(file_mode, 0o600);
        assert_eq!(dir_mode, 0o700);
    }

    let raw_a = std::fs::read_to_string(&token_a).map_err(|e| e.to_string())?;
    let bad = forward_tool_call(
        srv.rpc_addr,
        "wrong-token",
        "mesh_bg_list".into(),
        json!({}),
        Duration::from_secs(2),
        "后台任务",
    )
    .await;
    assert!(!bad.ok);
    let ok = forward_tool_call(
        srv.rpc_addr,
        &raw_a,
        "mesh_bg_list".into(),
        json!({}),
        Duration::from_secs(2),
        "后台任务",
    )
    .await;
    assert!(ok.ok);

    srv.revoke_session("sess-a");
    assert!(!token_a.exists());
    // 吊销后未显式 reopen 前禁止重签落盘 `.token`，防止与并发 ensure_driver 竞态泄漏。
    assert!(srv.ensure_cred("sess-a", dir.clone()).is_none());
    assert!(!token_a.exists());
    srv.reopen_session("sess-a");
    let reissued_a = srv
        .ensure_cred("sess-a", dir.clone())
        .ok_or("reopen 后应允许重新签发令牌")?;
    assert!(reissued_a.exists());
    srv.revoke_session("sess-a");
    assert!(!reissued_a.exists());
    let revoked = forward_tool_call(
        srv.rpc_addr,
        &raw_a,
        "mesh_bg_list".into(),
        json!({}),
        Duration::from_secs(2),
        "后台任务",
    )
    .await;
    assert!(!revoked.ok);

    bg.begin_shutdown();
    let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
    while token_b.exists() && tokio::time::Instant::now() < deadline {
        tokio::task::yield_now().await;
    }
    assert!(!token_b.exists(), "停机后必须清理剩余令牌文件");

    let _ = std::fs::remove_dir_all(&dir);
    Ok(())
}

#[tokio::test]
async fn timer_returns_next_hint_deduplicates_rejects_conflict_and_aborts_on_revoke()
-> Result<(), String> {
    let dir = std::env::temp_dir().join(format!("mesh-bg-guard-{}", Uuid::new_v4()));
    tokio::fs::create_dir_all(&dir)
        .await
        .map_err(|e| e.to_string())?;
    let (tx, _) = broadcast::channel(8);
    let bg = BackgroundTaskManager::new(tx, dir.clone());
    let srv = BgMcpServer::start(Arc::clone(&bg), dir.clone()).await?;

    let timer_args = json!({
        "delay_secs": 300,
        "prompt": "稍后检查",
        "client_request_id": "tmr-req-1",
    });
    let first: Value = serde_json::from_str(
        &srv.call_tool("sess-1", dir.clone(), "mesh_bg_timer", &timer_args)
            .await?,
    )
    .map_err(|e| e.to_string())?;
    let task_id = first["id"].as_str().ok_or("缺少 id")?.to_owned();
    assert!(
        first["next"]
            .as_str()
            .is_some_and(|s| s.contains("Do not poll")),
        "mesh_bg_timer 应附带防轮询 next 指令"
    );

    let dup: Value = serde_json::from_str(
        &srv.call_tool("sess-1", dir.clone(), "mesh_bg_timer", &timer_args)
            .await?,
    )
    .map_err(|e| e.to_string())?;
    assert_eq!(dup["id"], task_id);
    assert_eq!(dup["deduplicated"], true);
    assert_eq!(bg.list("sess-1").await.len(), 1);

    // 同一 client_request_id 篡改参数或跨工具复用必须立即返回参数冲突错误，绝不静默复用旧结果。
    let conflict_prompt = srv
        .call_tool(
            "sess-1",
            dir.clone(),
            "mesh_bg_timer",
            &json!({
                "delay_secs": 300,
                "prompt": "篡改后的检查提示",
                "client_request_id": "tmr-req-1",
            }),
        )
        .await
        .err()
        .ok_or("同键异参必须返回冲突错误")?;
    assert!(conflict_prompt.contains("不同参数"));

    let conflict_tool = srv
        .call_tool(
            "sess-1",
            dir.clone(),
            "mesh_bg_run",
            &json!({
                "command": "echo should_not_run",
                "client_request_id": "tmr-req-1",
            }),
        )
        .await
        .err()
        .ok_or("同键跨工具复用必须返回冲突错误")?;
    assert!(conflict_tool.contains("不同参数"));
    assert_eq!(bg.list("sess-1").await.len(), 1);

    // 在途并发同键等待期间会话吊销，等待者必须立即收到 Revoked 中止错误而非死循环重跑。
    let fp = bg_tool_fingerprint("mesh_bg_timer", &json!([60, "wait", Value::Null]));
    let hold = match srv.dedup.reserve("sess-revoke", "inflight-1", &fp).await? {
        ReserveOutcome::Acquired(g) => g,
        ReserveOutcome::Deduplicated(_) => return Err("预期获得在途占位".into()),
    };
    let srv_wait = Arc::clone(&srv);
    let dir_wait = dir.clone();
    let waiter = tokio::spawn(async move {
        srv_wait
            .call_tool(
                "sess-revoke",
                dir_wait,
                "mesh_bg_timer",
                &json!({
                    "delay_secs": 60,
                    "prompt": "wait",
                    "client_request_id": "inflight-1",
                }),
            )
            .await
    });
    tokio::task::yield_now().await;
    srv.revoke_session("sess-revoke");
    let revoked_err = waiter
        .await
        .map_err(|e| e.to_string())?
        .err()
        .ok_or("会话吊销后等待者必须立即中止")?;
    assert!(revoked_err.contains("吊销") || revoked_err.contains("归档"));
    drop(hold);
    assert!(bg.list("sess-revoke").await.is_empty());

    // 直接写入中文日志验证 mesh_bg_logs 的 UTF-8 字节末尾截断（零外部进程）。
    bg.append_log_for_test("sess-1", &task_id, &"你好世界".repeat(10))
        .await?;
    let logs: Value = serde_json::from_str(
        &srv.call_tool(
            "sess-1",
            dir.clone(),
            "mesh_bg_logs",
            &json!({ "task_id": task_id, "max_bytes": 14 }),
        )
        .await?,
    )
    .map_err(|e| e.to_string())?;
    let log_text = logs["log"].as_str().ok_or("缺少 log")?;
    assert!(log_text.len() <= 14);
    assert_eq!(logs["truncated"], true);

    bg.begin_shutdown();
    let _ = bg.stop("sess-1", &task_id).await;
    bg.shutdown().await;
    let _ = std::fs::remove_dir_all(&dir);
    Ok(())
}

#[tokio::test]
async fn bg_run_attaches_next_hint_only_when_notify_on_finish_is_true() -> Result<(), String> {
    let dir = std::env::temp_dir().join(format!("mesh-bg-hint-{}", Uuid::new_v4()));
    tokio::fs::create_dir_all(&dir)
        .await
        .map_err(|e| e.to_string())?;
    let (tx, _) = broadcast::channel(8);
    let bg = BackgroundTaskManager::new(tx, dir.clone());
    let srv = BgMcpServer::start(Arc::clone(&bg), dir.clone()).await?;

    let silent: Value = serde_json::from_str(
        &srv.call_tool(
            "sess-hint",
            dir.clone(),
            "mesh_bg_run",
            &json!({ "command": "echo ok", "notify_on_finish": false }),
        )
        .await?,
    )
    .map_err(|e| e.to_string())?;
    assert!(
        silent.get("next").is_none(),
        "notify_on_finish=false 不应附带自动唤醒 next 提示"
    );

    let waking: Value = serde_json::from_str(
        &srv.call_tool(
            "sess-hint",
            dir.clone(),
            "mesh_bg_run",
            &json!({ "command": "echo ok", "notify_on_finish": true }),
        )
        .await?,
    )
    .map_err(|e| e.to_string())?;
    assert!(
        waking["next"]
            .as_str()
            .is_some_and(|s| s.contains("Do not poll")),
        "notify_on_finish=true 应附带自动唤醒 next 提示"
    );

    bg.shutdown().await;
    let _ = std::fs::remove_dir_all(&dir);
    Ok(())
}

#[test]
fn truncate_json_escaped_tail_bounds_ansi_control_expansion() {
    // BUG-416: ANSI \x1b expands 6x to \u001b in JSON; output must stay strictly <= max_bytes.
    let raw = "\x1b".repeat(400);
    let (bounded, truncated) = truncate_json_escaped_tail(&raw, 60);
    assert!(truncated);
    let encoded_inner_len = serde_json::to_string(&bounded)
        .map(|s| s.len().saturating_sub(2))
        .unwrap_or(usize::MAX);
    assert!(
        encoded_inner_len <= 60,
        "JSON 转义后字节数 {encoded_inner_len} 超过上限 60"
    );
}

#[tokio::test]
async fn rejects_invalid_timer_delay_non_string_request_id_and_non_positive_log_bounds()
-> Result<(), String> {
    let dir = std::env::temp_dir().join(format!("mesh-bg-mcp-val-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
    let (tx, _rx) = tokio::sync::broadcast::channel(16);
    let bg = BackgroundTaskManager::new(tx, dir.clone());
    let srv = BgMcpServer::start(Arc::clone(&bg), dir.clone()).await?;

    // BUG-417: non-string client_request_id, delay_secs=0, negative max_bytes/tail_chars.
    assert!(
        srv.call_tool(
            "s1",
            dir.clone(),
            "mesh_bg_timer",
            &json!({ "delay_secs": 0, "prompt": "hi" })
        )
        .await
        .is_err()
    );
    assert!(
        srv.call_tool(
            "s1",
            dir.clone(),
            "mesh_bg_timer",
            &json!({ "delay_secs": 5, "prompt": "hi", "client_request_id": 123 })
        )
        .await
        .is_err()
    );
    assert!(
        srv.call_tool(
            "s1",
            dir.clone(),
            "mesh_bg_logs",
            &json!({ "task_id": "missing", "max_bytes": -1 })
        )
        .await
        .is_err()
    );
    assert!(
        srv.call_tool(
            "s1",
            dir.clone(),
            "mesh_bg_logs",
            &json!({ "task_id": "missing", "tail_chars": 0 })
        )
        .await
        .is_err()
    );

    // BUG-947: dropping BgMcpServer without manual cleanup revokes token files immediately.
    let mcp = srv
        .mcp_for_session("s-drop", dir.clone())
        .ok_or("签发令牌失败")?;
    let tok_idx = mcp
        .args
        .iter()
        .position(|a| a == "--token-file")
        .ok_or("缺少 --token-file")?;
    let tok_path = std::path::PathBuf::from(&mcp.args[tok_idx + 1]);
    assert!(tok_path.exists());
    drop(srv);
    assert!(!tok_path.exists(), "Drop 后应回收 bg-tokens 凭据文件");

    bg.shutdown().await;
    let _ = std::fs::remove_dir_all(&dir);
    Ok(())
}

#[cfg(unix)]
#[tokio::test]
async fn start_rejects_symlink_runtime_dir() -> Result<(), String> {
    // BUG-235: <data_dir>/runtime symlink must fail startup instead of being swallowed.
    let dir = std::env::temp_dir().join(format!("mesh-bg-mcp-sym-{}", uuid::Uuid::new_v4()));
    let outside = std::env::temp_dir().join(format!("mesh-bg-mcp-out-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
    std::fs::create_dir_all(&outside).map_err(|e| e.to_string())?;
    std::os::unix::fs::symlink(&outside, dir.join("runtime")).map_err(|e| e.to_string())?;
    let (tx, _rx) = tokio::sync::broadcast::channel(16);
    let bg = BackgroundTaskManager::new(tx, dir.clone());
    assert!(
        BgMcpServer::start(Arc::clone(&bg), dir.clone())
            .await
            .is_err()
    );
    bg.shutdown().await;
    let _ = std::fs::remove_dir_all(&dir);
    let _ = std::fs::remove_dir_all(&outside);
    Ok(())
}

#[tokio::test]
async fn cleanup_latches_token_issuance_and_call_tool_rejects_bad_types() -> Result<(), String> {
    let dir = std::env::temp_dir().join(format!("mesh-bg-mcp-latch-{}", uuid::Uuid::new_v4()));
    let cwd = dir.join("ws");
    std::fs::create_dir_all(&cwd).map_err(|e| e.to_string())?;
    let (tx, _rx) = tokio::sync::broadcast::channel(16);
    let bg = BackgroundTaskManager::new(tx, dir.clone());
    let srv = BgMcpServer::start(Arc::clone(&bg), dir.clone()).await?;

    // V50-709: 严格校验参数类型，禁止静默强转。
    assert!(
        srv.call_tool(
            "s1",
            cwd.clone(),
            "mesh_bg_run",
            &json!({"command": "echo ok", "notify_on_finish": "false"}),
        )
        .await
        .is_err()
    );
    assert!(
        srv.call_tool(
            "s1",
            cwd.clone(),
            "mesh_bg_timer",
            &json!({"delay_secs": 10, "prompt": "hi", "name": 123}),
        )
        .await
        .is_err()
    );

    // V50-1010: schedule_timer 对越界延迟直接报错而非静默 clamp。
    assert!(
        bg.schedule_timer("s1", None, 0, "bad".into())
            .await
            .is_err()
    );
    assert!(
        bg.schedule_timer("s1", None, u64::MAX, "bad".into())
            .await
            .is_err()
    );

    // V50-360: cleanup_all_tokens 置位封禁闩锁后不再重签落盘 .token。
    srv.cleanup_all_tokens();
    assert!(srv.mcp_for_session("s1", cwd).is_none());

    bg.shutdown().await;
    let _ = std::fs::remove_dir_all(&dir);
    Ok(())
}
