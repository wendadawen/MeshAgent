//! 第 4 阶段端到端测试：编组配置与权限隔离、外部 MCP 校验与控制面广播、热进程编组切换及重启恢复。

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
            context_tier: None,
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
                context_tier: None,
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
                        context_tier: None,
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
                        context_tier: None,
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

    // 读写 Link 同样不得通过 `permission: None` 继承全自动父会话权限来绕过红线。
    let inherit_auto_denied = write_authed
        .send_command(
            "e2e-p4-write-2",
            Command::SetSessionRoster {
                session_id: session.id.clone(),
                roster: SessionRoster {
                    rows: vec![RosterRow {
                        id: "r-inherit".into(),
                        provider: ProviderKind::Mock,
                        model: "mock-fast".into(),
                        effort: None,
                        fast: false,
                        thinking: false,
                        context_tier: None,
                        permission: None,
                        count: 1,
                    }],
                    silent_wake_minutes: 5,
                },
            },
        )
        .await;
    assert!(
        matches!(inherit_auto_denied, Err(ConnectorError::Remote(ref p)) if p.code == ErrorCode::Forbidden),
        "读写 Link 应被禁止继承 Auto 父会话权限: {inherit_auto_denied:?}"
    );

    let save_mcp_denied = write_authed
        .send_command(
            "e2e-p4-write-2",
            Command::SaveExternalMcp {
                server: ExternalMcpServer {
                    name: "other".into(),
                    command: "echo".into(),
                    args: vec![],
                    env: vec![],
                },
            },
        )
        .await;
    assert!(
        matches!(save_mcp_denied, Err(ConnectorError::Remote(ref p)) if p.code == ErrorCode::Forbidden)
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

    // 4. 管理员删除不存在的外部 MCP 应返回 NotFound；删除已有项后列表清空。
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

    // 5. 热进程空闲态通过真实 RPC 切换编组（空 ↔ 非空）不得死锁。
    let _ = admin_pool
        .send_command(
            "e2e-p4-admin",
            Command::SendMessage {
                session_id: session.id.clone(),
                text: "warm up".into(),
                images: vec![],
                steer: false,
                idempotency_key: None,
            },
        )
        .await
        .map_err(|e| e.to_string())?;
    wait_for_event(&mut admin_events, EVENT_TIMEOUT, |env| {
        env.session_id.as_deref() == Some(session.id.as_str())
            && matches!(env.event, Event::TurnFinished { ok: true, .. })
    })
    .await?;
    let Reply::Session(cleared_roster) = admin_pool
        .send_command(
            "e2e-p4-admin",
            Command::SetSessionRoster {
                session_id: session.id.clone(),
                roster: SessionRoster::default(),
            },
        )
        .await
        .map_err(|e| e.to_string())?
    else {
        return Err("热进程清空编组失败".into());
    };
    assert!(cleared_roster.roster.is_empty());

    let _ = write_authed.disconnect("e2e-p4-write-2").await;
    let _ = admin_pool.disconnect("e2e-p4-admin").await;
    drop(running);
    Ok(())
}

/// Git 拒绝删除被锁定的隔离目录时，归档必须报错，不得绕过 Git 强删文件。
#[tokio::test]
async fn archive_preserves_locked_worktree_and_retries_after_unlock()
-> Result<(), Box<dyn std::error::Error>> {
    use mesh_server::workspace::{GitOps, LocalGitOps};
    use std::process::Command as Git;

    let repo = TempDir::create()?;
    let temp = TempDir::create()?;
    let work = temp.path().join("work");
    let git = |args: &[&str]| -> Result<(), Box<dyn std::error::Error>> {
        let output = Git::new("git")
            .current_dir(repo.path())
            .args(args)
            .output()?;
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        Ok(())
    };
    git(&["init"])?;
    git(&[
        "-c",
        "user.name=MeshTest",
        "-c",
        "user.email=mesh@test.local",
        "-c",
        "commit.gpgsign=false",
        "commit",
        "--allow-empty",
        "-m",
        "init",
    ])?;
    let ops = LocalGitOps::new();
    let branch = "mesh/archive-test";
    ops.create_worktree(repo.path(), &work, branch).await?;
    let path = work.to_str().ok_or("工作目录路径无效")?;
    std::fs::write(work.join("progress.txt"), "未提交的工作")?;
    git(&["worktree", "lock", path])?;
    let failed = ops.remove_worktree(repo.path(), &work, branch, false).await;
    assert!(failed.is_err());
    assert_eq!(
        std::fs::read_to_string(work.join("progress.txt"))?,
        "未提交的工作"
    );
    git(&["worktree", "unlock", path])?;
    ops.remove_worktree(repo.path(), &work, branch, false)
        .await?;
    assert!(!work.exists());
    git(&["cat-file", "-e", "mesh/archive-test:progress.txt"])?;
    Ok(())
}
