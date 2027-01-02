//! 第 4 阶段端到端测试：全局独立派工授权（delegated_models）、平等 Link 外部 MCP 管理与未配对/撤销拒绝、热进程切换。

use std::collections::BTreeMap;

use crate::common::{
    EVENT_TIMEOUT, Running, pairing, rpc_expect, send_text, temp_dir, wait_for_event,
    wait_invalidated, wait_process_exited, wait_text_delta, wait_turn_ok,
};
use mesh_protocol::{
    Command, ErrorCode, Event, ExternalMcpServer, HubScope, ModelSelection, PermissionMode,
    ProviderKind, Reply,
};

#[tokio::test]
async fn delegated_models_and_external_mcp_end_to_end() -> Result<(), String> {
    let data = temp_dir()?;
    let mut running = Running::boot(data.path()).await?;
    let admin_token = running.token().to_owned();

    let (admin_pool, mut admin_events) = running.connect("e2e-p4-admin").await?;

    // 1. 首端新增/查询外部 MCP，并校验保留名拦截与控制面广播。
    pairing::assert_remote_code(
        &admin_pool,
        "e2e-p4-admin",
        Command::SaveExternalMcp {
            server: ExternalMcpServer {
                name: "mesh_team".into(),
                command: "echo".into(),
                args: Vec::new(),
                env: Vec::new(),
            },
            previous_name: None,
        },
        ErrorCode::InvalidInput,
    )
    .await?;

    let servers = rpc_expect!(
        &admin_pool,
        "e2e-p4-admin",
        Command::SaveExternalMcp {
            server: ExternalMcpServer {
                name: "playwright".into(),
                command: "npx".into(),
                args: vec!["-y".into(), "@playwright/mcp@latest".into()],
                env: vec![("HEADLESS".into(), "1".into())],
            },
            previous_name: None,
        },
        Reply::ExternalMcps { servers } => servers
    );
    assert_eq!(servers.len(), 1);
    assert_eq!(servers[0].name, "playwright");

    wait_invalidated(&mut admin_events, HubScope::Mcps, EVENT_TIMEOUT).await?;

    // 2. 全局独立派工授权默认空，与 hidden_models / pinned_models 完全隔离。
    let initial_settings = rpc_expect!(
        &admin_pool,
        "e2e-p4-admin",
        Command::GetHubSettings,
        Reply::HubSettings(s) => s
    );
    assert!(
        initial_settings.delegated_models.is_empty(),
        "全局派工授权默认必须为空"
    );
    assert_eq!(
        initial_settings.max_running_children,
        mesh_protocol::DEFAULT_MAX_RUNNING_CHILDREN,
        "单会话同时运行子代理上限默认必须为 32"
    );

    let after_visibility = rpc_expect!(
        &admin_pool,
        "e2e-p4-admin",
        Command::UpdateHubSettings {
            name: None,
            relay_url: None,
            idle_minutes: None,
            hidden_models: Some(BTreeMap::from([(
                ProviderKind::Mock,
                vec!["mock-pro".into()],
            )])),
            pinned_models: Some(BTreeMap::from([(
                ProviderKind::Mock,
                vec!["mock-fast".into()],
            )])),
            delegated_models: None,
            max_running_children: None,
            auto_compact: None,
            claude_cache_ttl: None,
            browser_mcp_enabled: None,
        },
        Reply::HubSettings(s) => s
    );
    assert!(
        after_visibility.delegated_models.is_empty(),
        "修改 hidden_models / pinned_models 不得隐式开启 delegated_models"
    );

    // 3. 未配对连接一律被 Unauthorized 拒绝；第二台真实配对端平等管理外部 MCP 且同样受保留名/自撤保护。
    pairing::assert_unpaired_unauthorized(
        running.ws_url(),
        running.pub_key(),
        [
            Command::ListExternalMcps,
            Command::SaveExternalMcp {
                server: ExternalMcpServer {
                    name: "unpaired-mcp".into(),
                    command: "echo".into(),
                    args: Vec::new(),
                    env: Vec::new(),
                },
                previous_name: None,
            },
            Command::DeleteExternalMcp {
                name: "playwright".into(),
            },
            Command::UpdateHubSettings {
                name: None,
                relay_url: None,
                idle_minutes: None,
                hidden_models: None,
                pinned_models: None,
                delegated_models: Some(BTreeMap::from([(
                    ProviderKind::Mock,
                    vec!["mock-fast".into()],
                )])),
                max_running_children: None,
                auto_compact: None,
                claude_cache_ttl: None,
                browser_mcp_enabled: None,
            },
        ],
    )
    .await?;

    let peer_hub = "e2e-p4-peer";
    let (_, _, peer_pool, _) = running
        .pair_link(&admin_pool, "e2e-p4-admin", peer_hub, "普通手机")
        .await?;

    let peer_seen = rpc_expect!(
        &peer_pool,
        peer_hub,
        Command::ListExternalMcps,
        Reply::ExternalMcps { servers } => servers
    );
    assert_eq!(peer_seen.len(), 1);
    assert_eq!(peer_seen[0].name, "playwright");
    pairing::assert_remote_code(
        &peer_pool,
        peer_hub,
        Command::SaveExternalMcp {
            server: ExternalMcpServer {
                name: "mesh_team".into(),
                command: "echo".into(),
                args: Vec::new(),
                env: Vec::new(),
            },
            previous_name: None,
        },
        ErrorCode::InvalidInput,
    )
    .await?;

    // 4. 第二端删除不存在外部 MCP 返回 NotFound，删除已有项后清空；禁止自撤，被撤销后即刻失效。
    pairing::assert_remote_code(
        &peer_pool,
        peer_hub,
        Command::DeleteExternalMcp {
            name: "nonexistent".into(),
        },
        ErrorCode::NotFound,
    )
    .await?;

    let after_del = rpc_expect!(
        &peer_pool,
        peer_hub,
        Command::DeleteExternalMcp {
            name: "playwright".into(),
        },
        Reply::ExternalMcps { servers } => servers
    );
    assert!(after_del.is_empty());
    let _ = peer_pool.disconnect(peer_hub).await;

    // 5. 热进程空闲态动态开启全局派工授权（含空白/重复/空厂商清洗与其它设置不覆写），并验证持久化与清空。
    let session = rpc_expect!(
        &admin_pool,
        "e2e-p4-admin",
        Command::CreateSession {
            provider: ProviderKind::Mock,
            selection: ModelSelection::default(),
            cwd: None,
            title: Some("全局授权热切会话".into()),
            permission: Some(PermissionMode::Auto),
            idempotency_key: None,
        },
        Reply::Session(session) => session
    );

    send_text(&admin_pool, "e2e-p4-admin", &session.id, "[mcps]", false).await?;
    let before_mcps =
        wait_text_delta(&mut admin_events, &session.id, "mcps=", EVENT_TIMEOUT).await?;
    assert!(
        !before_mcps.contains("mesh_team") && !before_mcps.contains("mesh_history"),
        "未授权时主会话不应挂载 mesh_team 或已删 mesh_history，实际: {before_mcps}"
    );
    wait_turn_ok(&mut admin_events, &session.id, EVENT_TIMEOUT).await?;

    let granted = rpc_expect!(
        &admin_pool,
        "e2e-p4-admin",
        Command::UpdateHubSettings {
            name: None,
            relay_url: None,
            idle_minutes: None,
            hidden_models: None,
            pinned_models: None,
            delegated_models: Some(BTreeMap::from([
                (
                    ProviderKind::Mock,
                    vec![" mock-fast ".into(), "mock-fast".into(), "".into()],
                ),
                (ProviderKind::Agy, vec!["  ".into()]),
            ])),
            max_running_children: Some(48),
            auto_compact: None,
            claude_cache_ttl: None,
            browser_mcp_enabled: None,
        },
        Reply::HubSettings(s) => s
    );
    let expected_delegated = BTreeMap::from([(ProviderKind::Mock, vec!["mock-fast".to_owned()])]);
    assert_eq!(granted.delegated_models, expected_delegated);
    assert_eq!(granted.max_running_children, 48);
    assert_eq!(
        granted.model_prefs.hidden_models,
        after_visibility.model_prefs.hidden_models
    );

    // 修改其它设置不得覆盖既有授权。
    let after_idle = rpc_expect!(
        &admin_pool,
        "e2e-p4-admin",
        Command::UpdateHubSettings {
            name: None,
            relay_url: None,
            idle_minutes: Some(45),
            hidden_models: None,
            pinned_models: None,
            delegated_models: None,
            max_running_children: None,
            auto_compact: None,
            claude_cache_ttl: None,
            browser_mcp_enabled: None,
        },
        Reply::HubSettings(s) => s
    );
    assert_eq!(after_idle.idle_minutes, 45);
    assert_eq!(after_idle.delegated_models, expected_delegated);
    assert_eq!(after_idle.max_running_children, 48);
    // 设置广播与空闲热进程卸载来自不同异步源，单循环同步收集以消除先后顺序耦合。
    let (mut saw_invalidated, mut saw_exited) = (false, false);
    let deadline = tokio::time::Instant::now() + EVENT_TIMEOUT;
    while !saw_invalidated || !saw_exited {
        let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
        if remaining.is_zero() {
            return Err(format!(
                "等待设置广播与热进程卸载超时: invalidated={saw_invalidated}, exited={saw_exited}"
            ));
        }
        let env = wait_for_event(&mut admin_events, remaining, |e| {
            (!saw_invalidated
                && matches!(
                    e.event,
                    Event::HubInvalidated {
                        scope: HubScope::Settings
                    }
                ))
                || (!saw_exited
                    && e.session_id.as_deref() == Some(session.id.as_str())
                    && matches!(&e.event, Event::SessionUpdated { session } if !session.process_alive))
        })
        .await?;
        if matches!(
            env.event,
            Event::HubInvalidated {
                scope: HubScope::Settings
            }
        ) {
            saw_invalidated = true;
        } else {
            saw_exited = true;
        }
    }

    send_text(&admin_pool, "e2e-p4-admin", &session.id, "[mcps]", false).await?;
    let after_mcps =
        wait_text_delta(&mut admin_events, &session.id, "mcps=", EVENT_TIMEOUT).await?;
    assert!(
        after_mcps.contains("mcps=mesh_team"),
        "授权后主会话应热切换到 mesh_team，实际: {after_mcps}"
    );
    wait_turn_ok(&mut admin_events, &session.id, EVENT_TIMEOUT).await?;

    // 重启 Hub 验证 delegated_models / hidden_models / idle_minutes 持久化，再以显式 {} 清空并确认热进程无死锁卸载。
    let _ = admin_pool.disconnect("e2e-p4-admin").await;
    running.shutdown_async().await;

    let mut restarted = Running::restart(data.path(), admin_token).await?;
    let (admin_pool2, mut admin_events2) = restarted.connect("e2e-p4-admin").await?;
    let reloaded = rpc_expect!(
        &admin_pool2,
        "e2e-p4-admin",
        Command::GetHubSettings,
        Reply::HubSettings(s) => s
    );
    assert_eq!(reloaded.delegated_models, expected_delegated);
    assert_eq!(
        reloaded.model_prefs.hidden_models,
        after_visibility.model_prefs.hidden_models
    );
    assert_eq!(reloaded.idle_minutes, 45);
    assert_eq!(reloaded.max_running_children, 48);

    // 唤醒会话进程后清空授权，验证热进程无死锁卸载且保留 hidden_models。
    send_text(&admin_pool2, "e2e-p4-admin", &session.id, "[mcps]", false).await?;
    wait_turn_ok(&mut admin_events2, &session.id, EVENT_TIMEOUT).await?;

    let revoked = rpc_expect!(
        &admin_pool2,
        "e2e-p4-admin",
        Command::UpdateHubSettings {
            name: None,
            relay_url: None,
            idle_minutes: None,
            hidden_models: None,
            pinned_models: None,
            delegated_models: Some(BTreeMap::new()),
            max_running_children: None,
            auto_compact: None,
            claude_cache_ttl: None,
            browser_mcp_enabled: None,
        },
        Reply::HubSettings(s) => s
    );
    assert!(revoked.delegated_models.is_empty());
    assert_eq!(revoked.max_running_children, 48);
    assert_eq!(
        revoked.model_prefs.hidden_models,
        after_visibility.model_prefs.hidden_models
    );
    wait_process_exited(&mut admin_events2, &session.id, EVENT_TIMEOUT).await?;

    let _ = admin_pool2.disconnect("e2e-p4-admin").await;
    restarted.shutdown_async().await;
    Ok(())
}
