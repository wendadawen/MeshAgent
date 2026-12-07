//! 第 4 阶段端到端测试：编组配置与权限隔离、外部 MCP 管理与控制面广播、总控环回 RPC 与子会话调度闭环。

mod common;

use common::{EVENT_TIMEOUT, Running, TempDir, connect, wait_for_event};
use mesh_connector::{ConnectorError, HubConnector};
use mesh_protocol::{
    Command, ErrorCode, Event, ExternalMcpServer, HubScope, LinkLevel, PermissionMode,
    ProviderKind, Reply, RosterRow, SessionRoster,
};

#[tokio::test]
async fn roster_and_external_mcp_end_to_end() -> Result<(), String> {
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

    // 2. 创建带编组的顶层会话，并通过 SetSessionRoster 动态修改。
    let initial_roster = SessionRoster {
        rows: vec![RosterRow {
            id: "r1".into(),
            provider: ProviderKind::Mock,
            model: "mock-fast".into(),
            effort: None,
            fast: false,
            thinking: false,
            permission: Some(PermissionMode::Ask),
            count: 2,
        }],
        silent_wake_minutes: 6,
    };
    let Reply::Session(session) = admin_pool
        .send_command(
            "e2e-p4-admin",
            Command::CreateSession {
                provider: ProviderKind::Mock,
                model: None,
                effort: None,
                fast: false,
                thinking: false,
                cwd: None,
                title: Some("编组主会话".into()),
                permission: Some(PermissionMode::Auto),
                roster: Some(initial_roster),
                idempotency_key: None,
            },
        )
        .await
        .map_err(|e| e.to_string())?
    else {
        return Err("创建编组会话失败".into());
    };
    assert_eq!(session.roster.rows.len(), 1);
    assert_eq!(session.roster.rows[0].count, 2);
    assert_eq!(session.roster.silent_wake_minutes, 6);

    let Reply::Session(updated) = admin_pool
        .send_command(
            "e2e-p4-admin",
            Command::SetSessionRoster {
                session_id: session.id.clone(),
                roster: SessionRoster {
                    rows: vec![RosterRow {
                        id: "r1".into(),
                        provider: ProviderKind::Mock,
                        model: "mock-pro".into(),
                        effort: None,
                        fast: false,
                        thinking: false,
                        permission: None,
                        count: 4,
                    }],
                    silent_wake_minutes: 10,
                },
            },
        )
        .await
        .map_err(|e| e.to_string())?
    else {
        return Err("SetSessionRoster 失败".into());
    };
    assert_eq!(updated.roster.rows[0].model, "mock-pro");
    assert_eq!(updated.roster.rows[0].count, 4);
    assert_eq!(updated.roster.silent_wake_minutes, 10);

    // 3. 配对一个普通读写 Link：禁止增删外部 MCP，也禁止在编组里配置 Auto 提权。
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
        matches!(mcp_denied, Err(ConnectorError::Remote(ref p)) if p.code == ErrorCode::Forbidden),
        "读写 Link 应被禁止访问外部 MCP: {mcp_denied:?}"
    );

    let auto_roster_denied = write_authed
        .send_command(
            "e2e-p4-write-2",
            Command::SetSessionRoster {
                session_id: session.id.clone(),
                roster: SessionRoster {
                    rows: vec![RosterRow {
                        id: "r-auto".into(),
                        provider: ProviderKind::Mock,
                        model: "mock-fast".into(),
                        effort: None,
                        fast: false,
                        thinking: false,
                        permission: Some(PermissionMode::Auto),
                        count: 1,
                    }],
                    silent_wake_minutes: 5,
                },
            },
        )
        .await;
    assert!(
        matches!(auto_roster_denied, Err(ConnectorError::Remote(ref p)) if p.code == ErrorCode::Forbidden),
        "读写 Link 应被禁止在编组中配置 Auto 权限: {auto_roster_denied:?}"
    );

    // 4. 管理员删除外部 MCP 后列表清空。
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

    let _ = write_authed.disconnect("e2e-p4-write-2").await;
    let _ = admin_pool.disconnect("e2e-p4-admin").await;
    drop(running);
    Ok(())
}
