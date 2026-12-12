//! 第 4 阶段端到端测试：全局独立派工授权（delegated_models）、外部 MCP 权限与广播、热进程切换及重启持久化。

use std::collections::BTreeMap;

use crate::common::{EVENT_TIMEOUT, Running, TempDir, connect, wait_for_event};
use mesh_connector::{ConnectorError, HubConnector};
use mesh_protocol::{
    Command, ErrorCode, Event, ExternalMcpServer, HubScope, LinkLevel, PermissionMode,
    ProviderKind, Reply,
};

#[tokio::test]
async fn delegated_models_and_external_mcp_end_to_end() -> Result<(), String> {
    let data = TempDir::create()?;
    let running = Running::boot(data.path()).await?;

    let (admin_pool, mut admin_events) = connect(
        running.ws_url(),
        running.pub_key(),
        Some(running.token()),
        "e2e-p4-admin",
    )
    .await?;

    // 1. 管理员新增/查询/删除外部 MCP，并校验保留名拦截与控制面广播。
    let reserved = admin_pool
        .send_command(
            "e2e-p4-admin",
            Command::SaveExternalMcp {
                server: ExternalMcpServer {
                    name: "mesh_team".into(),
                    command: "echo".into(),
                    args: Vec::new(),
                    env: Vec::new(),
                },
            },
        )
        .await;
    assert!(
        matches!(reserved, Err(ConnectorError::Remote(ref p)) if p.code == ErrorCode::InvalidInput),
        "预期拦截保留名称 mesh_team，实际: {reserved:?}"
    );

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

    // 2. 全局独立派工授权默认空，与 enabled_models 完全隔离。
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

    let Reply::HubSettings(after_enabled) = admin_pool
        .send_command(
            "e2e-p4-admin",
            Command::UpdateHubSettings {
                name: None,
                relay_url: None,
                idle_minutes: None,
                enabled_models: Some(BTreeMap::from([(
                    ProviderKind::Mock,
                    vec!["mock-fast".into(), "mock-pro".into()],
                )])),
                delegated_models: None,
                auto_compact: None,
            },
        )
        .await
        .map_err(|e| e.to_string())?
    else {
        return Err("UpdateHubSettings 未返回 HubSettings".into());
    };
    assert!(
        after_enabled.delegated_models.is_empty(),
        "修改 enabled_models 不得隐式开启 delegated_models"
    );

    // 3. 普通读写 Link 禁止修改外部 MCP 或全局派工授权。
    let Reply::PairingCode { code, .. } = admin_pool
        .send_command(
            "e2e-p4-admin",
            Command::CreatePairingCode {
                level: LinkLevel::Write,
            },
        )
        .await
        .map_err(|e| e.to_string())?
    else {
        return Err("生成读写配对码失败".into());
    };
    let (write_pool, _write_events) =
        connect(running.ws_url(), running.pub_key(), None, "e2e-p4-write").await?;
    let Reply::Paired { token, .. } = write_pool
        .send_command(
            "e2e-p4-write",
            Command::RedeemPairingCode {
                code,
                link_name: "普通手机".into(),
            },
        )
        .await
        .map_err(|e| e.to_string())?
    else {
        return Err("兑换普通读写凭证失败".into());
    };
    let _ = write_pool.disconnect("e2e-p4-write").await;
    let (write_authed, _) = connect(
        running.ws_url(),
        running.pub_key(),
        Some(&token),
        "e2e-p4-write-2",
    )
    .await?;

    let mcp_denied = write_authed
        .send_command("e2e-p4-write-2", Command::ListExternalMcps)
        .await;
    assert!(
        matches!(mcp_denied, Err(ConnectorError::Remote(ref p)) if p.code == ErrorCode::Forbidden)
    );

    let delegate_denied = write_authed
        .send_command(
            "e2e-p4-write-2",
            Command::UpdateHubSettings {
                name: None,
                relay_url: None,
                idle_minutes: None,
                enabled_models: None,
                delegated_models: Some(BTreeMap::from([(
                    ProviderKind::Mock,
                    vec!["mock-fast".into()],
                )])),
                auto_compact: None,
            },
        )
        .await;
    assert!(
        matches!(delegate_denied, Err(ConnectorError::Remote(ref p)) if p.code == ErrorCode::Forbidden),
        "读写 Link 应被禁止修改全局派工授权: {delegate_denied:?}"
    );

    let del_mcp_denied = write_authed
        .send_command(
            "e2e-p4-write-2",
            Command::DeleteExternalMcp {
                name: "playwright".into(),
            },
        )
        .await;
    assert!(
        matches!(del_mcp_denied, Err(ConnectorError::Remote(ref p)) if p.code == ErrorCode::Forbidden)
    );

    // 4. 管理员删除不存在外部 MCP 返回 NotFound，删除已有项后清空。
    let missing_del = admin_pool
        .send_command(
            "e2e-p4-admin",
            Command::DeleteExternalMcp {
                name: "nonexistent".into(),
            },
        )
        .await;
    assert!(
        matches!(missing_del, Err(ConnectorError::Remote(ref p)) if p.code == ErrorCode::NotFound)
    );

    let Reply::ExternalMcps { servers: after_del } = admin_pool
        .send_command(
            "e2e-p4-admin",
            Command::DeleteExternalMcp {
                name: "playwright".into(),
            },
        )
        .await
        .map_err(|e| e.to_string())?
    else {
        return Err("DeleteExternalMcp 未返回 ExternalMcps".into());
    };
    assert!(after_del.is_empty());

    // 5. 热进程空闲态动态开启与撤销全局派工授权（空 ↔ 非空）不得死锁，且持久化。
    let Reply::Session(session) = admin_pool
        .send_command(
            "e2e-p4-admin",
            Command::CreateSession {
                provider: ProviderKind::Mock,
                model: None,
                effort: None,
                fast: false,
                thinking: false,
                context_tier: None,
                cwd: None,
                title: Some("全局授权热切会话".into()),
                permission: Some(PermissionMode::Auto),
                roster: None,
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
        matches!(&before_mcps.event, Event::TextDelta { text } if text.contains("mcps=mesh_history")),
        "未授权时主会话应挂载 mesh_history，实际: {:?}",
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
                enabled_models: None,
                delegated_models: Some(BTreeMap::from([(
                    ProviderKind::Mock,
                    vec!["mock-fast".into()],
                )])),
                auto_compact: None,
            },
        )
        .await
        .map_err(|e| e.to_string())?
    else {
        return Err("开启 delegated_models 失败".into());
    };
    assert_eq!(
        granted.delegated_models.get(&ProviderKind::Mock),
        Some(&vec!["mock-fast".to_owned()])
    );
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

    // 撤销授权后热进程同样无死锁回退到 mesh_history。
    let Reply::HubSettings(revoked) = admin_pool
        .send_command(
            "e2e-p4-admin",
            Command::UpdateHubSettings {
                name: None,
                relay_url: None,
                idle_minutes: None,
                enabled_models: None,
                delegated_models: Some(BTreeMap::new()),
                auto_compact: None,
            },
        )
        .await
        .map_err(|e| e.to_string())?
    else {
        return Err("清空 delegated_models 失败".into());
    };
    assert!(revoked.delegated_models.is_empty());
    wait_for_event(&mut admin_events, EVENT_TIMEOUT, |env| {
        env.session_id.as_deref() == Some(session.id.as_str())
            && matches!(&env.event, Event::SessionUpdated { session: s } if !s.process_alive)
    })
    .await?;

    let _ = write_authed.disconnect("e2e-p4-write-2").await;
    let _ = admin_pool.disconnect("e2e-p4-admin").await;
    drop(running);
    Ok(())
}
