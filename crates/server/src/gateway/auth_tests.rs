use crate::gateway::router;
use mesh_protocol::{
    Command, ErrorCode, ExternalMcpServer, PermissionMode, ProviderKind, RpcResult,
};

use super::*;
use crate::storage::SqliteStore;

async fn setup() -> Result<(AuthService, Arc<dyn Store>, PathBuf), String> {
    let dir = std::env::temp_dir().join(format!("mesh-auth-{}", Uuid::new_v4()));
    let store: Arc<dyn Store> = Arc::new(
        SqliteStore::open_in_memory()
            .await
            .map_err(|err| err.to_string())?,
    );
    let auth = AuthService::open(Arc::clone(&store), &dir)
        .await
        .map_err(|err| err.to_string())?;
    Ok((auth, store, dir))
}

#[tokio::test]
async fn first_code_pairs_one_link_once() -> Result<(), String> {
    let (auth, _, dir) = setup().await?;
    let addrs = vec!["127.0.0.1:1".to_owned()];
    auth.issue_first_code("测试 Hub", &addrs, None)
        .await
        .map_err(|err| err.to_string())?;
    let file = dir.join(FIRST_PAIRING_FILE);
    let code = std::fs::read_to_string(&file).map_err(|err| err.to_string())?;
    let decoded = PairingPayload::decode(&code).map_err(|err| err.to_string())?;
    assert_eq!(decoded.hub_pub_key, auth.pub_key_base64());
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let meta = std::fs::metadata(&file).map_err(|err| err.to_string())?;
        assert_eq!(meta.permissions().mode() & 0o777, 0o600);
        let key_meta =
            std::fs::metadata(dir.join(NOISE_KEY_REL_PATH)).map_err(|err| err.to_string())?;
        assert_eq!(key_meta.permissions().mode() & 0o777, 0o600);
        let dir_meta = std::fs::metadata(&dir).map_err(|err| err.to_string())?;
        assert_eq!(dir_meta.permissions().mode() & 0o777, 0o700);
    }

    let (first, token) = auth
        .redeem_pairing_code("127.0.0.1:10001", &code, "MacBook")
        .await
        .map_err(|err| err.to_string())?;
    assert_eq!(
        auth.list_links().await.map_err(|e| e.to_string())?,
        std::slice::from_ref(&first)
    );
    assert!(!file.exists());
    assert!(
        auth.redeem_pairing_code("127.0.0.1:10001", &code, "再来一次")
            .await
            .is_err()
    );
    let principal = auth
        .authenticate("127.0.0.1:10001", &token)
        .await
        .map_err(|err| err.to_string())?;
    assert_eq!(principal.link_id, first.id);

    auth.issue_first_code("测试 Hub", &addrs, None)
        .await
        .map_err(|err| err.to_string())?;
    assert!(!file.exists());
    let _ = std::fs::remove_dir_all(&dir);
    Ok(())
}

async fn pair(auth: &AuthService, name: &str) -> Result<(Principal, String), String> {
    let (code, _) = auth
        .create_pairing_code("测试 Hub", &["127.0.0.1:1".into()], None)
        .await
        .map_err(|e| e.to_string())?;
    let (link, token) = auth
        .redeem_pairing_code("local", &code, name)
        .await
        .map_err(|e| e.to_string())?;
    let principal = auth
        .authenticate("local", &token)
        .await
        .map_err(|e| e.to_string())?;
    assert_eq!(principal.link_id, link.id);
    assert_eq!(link.name, name.trim());
    Ok((principal, token))
}

#[tokio::test]
async fn simultaneous_revocations_leave_one_device_and_invalidate_only_the_other()
-> Result<(), String> {
    let (auth, _, dir) = setup().await?;
    let (desktop, dt) = pair(&auth, " 桌面端 ").await?;
    let (phone, pt) = pair(&auth, "手机").await?;
    let renamed = auth
        .rename_link(&phone.link_id, "工作手机")
        .await
        .map_err(|e| e.to_string())?;
    assert_eq!(renamed.name, "工作手机");
    assert!(auth.rename_link(&phone.link_id, "  ").await.is_err());
    let mut changes = auth.subscribe_revocations();
    let (a, b) = tokio::join!(
        auth.revoke_link(&desktop.link_id, &phone.link_id),
        auth.revoke_link(&phone.link_id, &desktop.link_id)
    );
    assert!(matches!(
        (a, b),
        (Ok(true), Err(AuthError::Unauthorized)) | (Err(AuthError::Unauthorized), Ok(true))
    ));
    let remaining = auth.list_links().await.map_err(|e| e.to_string())?;
    assert_eq!(remaining.len(), 1);
    let id = &remaining[0].id;
    assert!(matches!(
        auth.revoke_link(id, id).await,
        Err(AuthError::SelfRevoke)
    ));
    let removed = changes.try_recv().map_err(|e| e.to_string())?;
    assert!(changes.try_recv().is_err());
    for (link, token) in [(desktop, dt), (phone, pt)] {
        let result = auth.authenticate("local", &token).await;
        if link.link_id == *id {
            assert_eq!(result.map_err(|e| e.to_string())?.link_id, *id);
        } else {
            assert_eq!(removed, link.link_id);
            assert!(matches!(result, Err(AuthError::Unauthorized)));
        }
    }
    let _ = std::fs::remove_dir_all(dir);
    Ok(())
}

#[tokio::test]
async fn unpaired_and_revoked_connections_cannot_dispatch_commands() -> Result<(), String> {
    let (_dir, state) = crate::gateway::tests::test_app_state().await?;
    let (a, _) = pair(&state.auth, "第一台").await?;
    let (b, _) = pair(&state.auth, "第二台").await?;
    let update = Command::UpdateHubSettings {
        name: None,
        idle_minutes: None,
        enabled_models: None,
        delegated_models: Some(std::collections::BTreeMap::new()),
        relay_url: None,
        auto_compact: None,
    };
    for caller in [&a, &b] {
        for cmd in [
            Command::GetHubSettings,
            update.clone(),
            Command::ListExternalMcps,
            Command::CreatePairingCode,
        ] {
            assert!(matches!(
                router::dispatch(&state, Some(caller), "local", cmd).await,
                RpcResult::Ok(_)
            ));
        }
    }
    state
        .auth
        .revoke_link(&b.link_id, &a.link_id)
        .await
        .map_err(|e| e.to_string())?;
    let mcp = ExternalMcpServer {
        name: "playwright".into(),
        command: "npx".into(),
        args: vec![],
        env: vec![],
    };
    for cmd in [
        update,
        Command::CurrentLink,
        Command::GetHubSettings,
        Command::CreatePairingCode,
        Command::StopHub,
        Command::RevokeLink {
            link_id: b.link_id.clone(),
        },
        Command::GrantHistory {
            session_id: "target".into(),
            approval_id: "request".into(),
            source_session_id: "source".into(),
        },
        Command::ListExternalMcps,
        Command::SaveExternalMcp {
            server: mcp.clone(),
        },
        Command::DeleteExternalMcp {
            name: "playwright".into(),
        },
        Command::SetSessionPermission {
            session_id: "s1".into(),
            permission: PermissionMode::Auto,
        },
        Command::CreateSession {
            provider: ProviderKind::Mock,
            model: None,
            effort: None,
            fast: false,
            thinking: false,
            context_tier: None,
            cwd: None,
            title: None,
            permission: Some(PermissionMode::Auto),
            idempotency_key: None,
        },
        Command::KillSessionProcess {
            session_id: "s1".into(),
            pid: 99999,
        },
        Command::BgTaskStop {
            session_id: "s1".into(),
            task_id: "bg-12345678".into(),
        },
        Command::ReadServerLog {
            tail_lines: Some(200),
        },
        Command::WebBrowserEnsure {
            session_id: Some("s1".into()),
        },
        Command::WebCdpAttach {
            session_id: "s1".into(),
            tab_id: "t1".into(),
            ws_url: "ws://127.0.0.1:9222/devtools/page/1".into(),
            max_width: 1024,
            max_height: 640,
            device_scale_factor: Some(2),
            mobile: Some(false),
        },
        Command::WebCdpResize {
            tab_id: "t1".into(),
            width: 390,
            height: 760,
            device_scale_factor: Some(2),
            mobile: Some(true),
        },
        Command::InterruptSessionAll {
            session_id: "p1".into(),
        },
        Command::DetachSession {
            session_id: "c1".into(),
        },
        Command::GetCollabTurnEvents {
            parent_id: "p1".into(),
            child_id: "c1".into(),
            turn_id: "t1".into(),
            after_seq: None,
            limit: Some(50),
        },
    ] {
        for principal in [None, Some(&a)] {
            let result = router::dispatch(&state, principal, "local", cmd.clone()).await;
            assert!(
                matches!(&result, RpcResult::Err(e) if e.code == ErrorCode::Unauthorized),
                "{cmd:?} 未拒绝：{result:?}"
            );
        }
    }
    Ok(())
}

fn seed_session(
    id: &str,
    parent_id: Option<&str>,
    permission: PermissionMode,
    archived: bool,
) -> mesh_protocol::Session {
    mesh_protocol::Session {
        id: id.to_owned(),
        title: format!("会话-{id}"),
        provider: ProviderKind::Mock,
        model: "mock-fast".into(),
        effort: None,
        fast: false,
        thinking: false,
        context_tier: None,
        agent_profiles: None,
        handoff_after_seq: None,
        cwd: None,
        permission,
        status: mesh_protocol::SessionStatus::Idle,
        external_id: None,
        parent_id: parent_id.map(str::to_owned),
        archived,
        unread: false,
        pinned_at: None,
        context_used: None,
        context_limit: 0,
        process_alive: false,
        created_at: 10,
        updated_at: 20,
    }
}

#[tokio::test]
async fn revoked_link_cannot_restore_even_when_parent_is_already_active() -> Result<(), String> {
    let (_dir, state) = crate::gateway::tests::test_app_state().await?;
    let (revoked, _) = pair(&state.auth, "旧设备").await?;
    let (paired, _) = pair(&state.auth, "当前设备").await?;
    state
        .auth
        .revoke_link(&paired.link_id, &revoked.link_id)
        .await
        .map_err(|e| e.to_string())?;
    for (parent, archived, permission) in [
        ("arch", true, PermissionMode::Auto),
        ("live", false, PermissionMode::Auto),
        ("ask", true, PermissionMode::Ask),
    ] {
        let child = format!("child-{parent}");
        for session in [
            seed_session(parent, None, PermissionMode::Ask, archived),
            seed_session(&child, Some(parent), permission, true),
        ] {
            state
                .store
                .save_session(&session)
                .await
                .map_err(|e| e.to_string())?;
        }
        let restore = Command::ArchiveSession {
            session_id: parent.into(),
            archived: false,
        };
        let result = router::dispatch(&state, Some(&revoked), "local", restore.clone()).await;
        assert!(matches!(result,RpcResult::Err(e) if e.code==ErrorCode::Unauthorized));
        assert!(
            state
                .sessions
                .get_session(&child)
                .await
                .map_err(|e| e.to_string())?
                .archived
        );
        assert!(matches!(
            router::dispatch(&state, Some(&paired), "local", restore).await,
            RpcResult::Ok(_)
        ));
        assert!(
            !state
                .sessions
                .get_session(&child)
                .await
                .map_err(|e| e.to_string())?
                .archived
        );
    }
    Ok(())
}
