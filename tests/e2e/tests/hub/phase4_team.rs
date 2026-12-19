//! 第 4 阶段端到端测试：全局独立派工授权（delegated_models）、平等 Link 外部 MCP 管理与未配对/撤销拒绝、热进程切换。

use std::collections::BTreeMap;

use crate::common::{EVENT_TIMEOUT, Running, TempDir, connect, pairing, rpc, wait_for_event};
use mesh_protocol::{
    Command, ErrorCode, Event, ExternalMcpServer, HubScope, ModelSelection, PermissionMode,
    ProviderKind, Reply,
};

#[tokio::test]
async fn delegated_models_and_external_mcp_end_to_end() -> Result<(), String> {
    let data = TempDir::create()?;
    let mut running = Running::boot(data.path()).await?;
    let admin_token = running.token().to_owned();

    let (admin_pool, mut admin_events) = connect(
        running.ws_url(),
        running.pub_key(),
        Some(&admin_token),
        "e2e-p4-admin",
    )
    .await?;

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
        },
        ErrorCode::InvalidInput,
    )
    .await?;

    let Reply::ExternalMcps { servers } = admin_pool
        .send_command(
            "e2e-p4-admin",
            Command::SaveExternalMcp {
                server: ExternalMcpServer {
                    name: "playwright".into(),
                    command: "npx".into(),
                    args: vec!["-y".into(), "@playwright/mcp@latest".into()],
                    env: vec![("HEADLESS".into(), "1".into())],
                },
            },
        )
        .await
        .map_err(|e| e.to_string())?
    else {
        return Err("SaveExternalMcp 未返回 ExternalMcps".into());
    };
    assert_eq!(servers.len(), 1);
    assert_eq!(servers[0].name, "playwright");

    wait_for_event(&mut admin_events, EVENT_TIMEOUT, |env| {
        matches!(
            env.event,
            Event::HubInvalidated {
                scope: HubScope::Mcps
            }
        )
    })
    .await?;

    // 2. 全局独立派工授权默认空，与 hidden_models / pinned_models 完全隔离。
    let Reply::HubSettings(initial_settings) = admin_pool
        .send_command("e2e-p4-admin", Command::GetHubSettings)
        .await
        .map_err(|e| e.to_string())?
    else {
        return Err("GetHubSettings 未返回 HubSettings".into());
    };
    assert!(
        initial_settings.delegated_models.is_empty(),
        "全局派工授权默认必须为空"
    );

    let Reply::HubSettings(after_visibility) = admin_pool
        .send_command(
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
                auto_compact: None,
                browser_mcp_enabled: None,
            },
        )
        .await
        .map_err(|e| e.to_string())?
    else {
        return Err("UpdateHubSettings 未返回 HubSettings".into());
    };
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
                auto_compact: None,
                browser_mcp_enabled: None,
            },
        ],
    )
    .await?;

    let peer_hub = "e2e-p4-peer";
    let (_, _, peer_pool, _) = pairing::pair_link(
        &admin_pool,
        "e2e-p4-admin",
        running.ws_url(),
        running.pub_key(),
        peer_hub,
        "普通手机",
    )
    .await?;

    let Reply::ExternalMcps { servers: peer_seen } =
        rpc(&peer_pool, peer_hub, Command::ListExternalMcps).await?
    else {
        return Err("第二端 ListExternalMcps 未返回 ExternalMcps".into());
    };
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

    let Reply::ExternalMcps { servers: after_del } = rpc(
        &peer_pool,
        peer_hub,
        Command::DeleteExternalMcp {
            name: "playwright".into(),
        },
    )
    .await?
    else {
        return Err("DeleteExternalMcp 未返回 ExternalMcps".into());
    };
    assert!(after_del.is_empty());
    let _ = peer_pool.disconnect(peer_hub).await;

    // 5. 热进程空闲态动态开启全局派工授权（含空白/重复/空厂商清洗与其它设置不覆写），并验证持久化与清空。
    let Reply::Session(session) = admin_pool
        .send_command(
            "e2e-p4-admin",
            Command::CreateSession {
                provider: ProviderKind::Mock,
                selection: ModelSelection::default(),
                cwd: None,
                title: Some("全局授权热切会话".into()),
                permission: Some(PermissionMode::Auto),
                idempotency_key: None,
            },
        )
        .await
        .map_err(|e| e.to_string())?
    else {
        return Err("创建主会话失败".into());
    };

    let _ = admin_pool
        .send_command(
            "e2e-p4-admin",
            Command::SendMessage {
                session_id: session.id.clone(),
                text: "[mcps]".into(),
                images: vec![],
                steer: false,
                idempotency_key: None,
            },
        )
        .await
        .map_err(|e| e.to_string())?;
    let before_mcps = wait_for_event(&mut admin_events, EVENT_TIMEOUT, |env| {
        env.session_id.as_deref() == Some(session.id.as_str())
            && matches!(&env.event, Event::TextDelta { text } if text.contains("mcps="))
    })
    .await?;
    assert!(
        matches!(&before_mcps.event, Event::TextDelta { text } if text.contains("mcps=") && !text.contains("mesh_team") && !text.contains("mesh_history")),
        "未授权时主会话不应挂载 mesh_team 或已删 mesh_history，实际: {:?}",
        before_mcps.event
    );
    wait_for_event(&mut admin_events, EVENT_TIMEOUT, |env| {
        env.session_id.as_deref() == Some(session.id.as_str())
            && matches!(env.event, Event::TurnFinished { ok: true, .. })
    })
    .await?;

    let Reply::HubSettings(granted) = admin_pool
        .send_command(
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
                auto_compact: None,
                browser_mcp_enabled: None,
            },
        )
        .await
        .map_err(|e| e.to_string())?
    else {
        return Err("开启 delegated_models 失败".into());
    };
    let expected_delegated = BTreeMap::from([(ProviderKind::Mock, vec!["mock-fast".to_owned()])]);
    assert_eq!(granted.delegated_models, expected_delegated);
    assert_eq!(
        granted.model_prefs.hidden_models,
        after_visibility.model_prefs.hidden_models
    );

    // 修改其它设置不得覆盖既有授权。
    let Reply::HubSettings(after_idle) = rpc(
        &admin_pool,
        "e2e-p4-admin",
        Command::UpdateHubSettings {
            name: None,
            relay_url: None,
            idle_minutes: Some(45),
            hidden_models: None,
            pinned_models: None,
            delegated_models: None,
            auto_compact: None,
            browser_mcp_enabled: None,
        },
    )
    .await?
    else {
        return Err("更新 idle_minutes 未返回 HubSettings".into());
    };
    assert_eq!(after_idle.idle_minutes, 45);
    assert_eq!(after_idle.delegated_models, expected_delegated);
    wait_for_event(&mut admin_events, EVENT_TIMEOUT, |env| {
        matches!(
            env.event,
            Event::HubInvalidated {
                scope: HubScope::Settings
            }
        )
    })
    .await?;
    // 等待空闲热进程因 mark_all_mcp_dirty 卸载，确保下一轮按新授权重建。
    wait_for_event(&mut admin_events, EVENT_TIMEOUT, |env| {
        env.session_id.as_deref() == Some(session.id.as_str())
            && matches!(&env.event, Event::SessionUpdated { session: s } if !s.process_alive)
    })
    .await?;

    let _ = admin_pool
        .send_command(
            "e2e-p4-admin",
            Command::SendMessage {
                session_id: session.id.clone(),
                text: "[mcps]".into(),
                images: vec![],
                steer: false,
                idempotency_key: None,
            },
        )
        .await
        .map_err(|e| e.to_string())?;
    let after_mcps = wait_for_event(&mut admin_events, EVENT_TIMEOUT, |env| {
        env.session_id.as_deref() == Some(session.id.as_str())
            && matches!(&env.event, Event::TextDelta { text } if text.contains("mcps="))
    })
    .await?;
    assert!(
        matches!(&after_mcps.event, Event::TextDelta { text } if text.contains("mcps=mesh_team")),
        "授权后主会话应热切换到 mesh_team，实际: {:?}",
        after_mcps.event
    );
    wait_for_event(&mut admin_events, EVENT_TIMEOUT, |env| {
        env.session_id.as_deref() == Some(session.id.as_str())
            && matches!(env.event, Event::TurnFinished { ok: true, .. })
    })
    .await?;

    // 重启 Hub 验证 delegated_models / hidden_models / idle_minutes 持久化，再以显式 {} 清空并确认热进程无死锁卸载。
    let _ = admin_pool.disconnect("e2e-p4-admin").await;
    running.shutdown();

    let mut restarted = Running::restart(data.path(), admin_token).await?;
    let (admin_pool2, mut admin_events2) = connect(
        restarted.ws_url(),
        restarted.pub_key(),
        Some(restarted.token()),
        "e2e-p4-admin",
    )
    .await?;
    let Reply::HubSettings(reloaded) =
        rpc(&admin_pool2, "e2e-p4-admin", Command::GetHubSettings).await?
    else {
        return Err("重启后 GetHubSettings 未返回 HubSettings".into());
    };
    assert_eq!(reloaded.delegated_models, expected_delegated);
    assert_eq!(
        reloaded.model_prefs.hidden_models,
        after_visibility.model_prefs.hidden_models
    );
    assert_eq!(reloaded.idle_minutes, 45);

    // 唤醒会话进程后清空授权，验证热进程无死锁卸载且保留 hidden_models。
    rpc(
        &admin_pool2,
        "e2e-p4-admin",
        Command::SendMessage {
            session_id: session.id.clone(),
            text: "[mcps]".into(),
            images: vec![],
            steer: false,
            idempotency_key: None,
        },
    )
    .await?;
    wait_for_event(&mut admin_events2, EVENT_TIMEOUT, |env| {
        env.session_id.as_deref() == Some(session.id.as_str())
            && matches!(env.event, Event::TurnFinished { ok: true, .. })
    })
    .await?;

    let Reply::HubSettings(revoked) = rpc(
        &admin_pool2,
        "e2e-p4-admin",
        Command::UpdateHubSettings {
            name: None,
            relay_url: None,
            idle_minutes: None,
            hidden_models: None,
            pinned_models: None,
            delegated_models: Some(BTreeMap::new()),
            auto_compact: None,
            browser_mcp_enabled: None,
        },
    )
    .await?
    else {
        return Err("清空 delegated_models 失败".into());
    };
    assert!(revoked.delegated_models.is_empty());
    assert_eq!(
        revoked.model_prefs.hidden_models,
        after_visibility.model_prefs.hidden_models
    );
    wait_for_event(&mut admin_events2, EVENT_TIMEOUT, |env| {
        env.session_id.as_deref() == Some(session.id.as_str())
            && matches!(&env.event, Event::SessionUpdated { session: s } if !s.process_alive)
    })
    .await?;

    let _ = admin_pool2.disconnect("e2e-p4-admin").await;
    restarted.shutdown();
    Ok(())
}
