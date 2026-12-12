use mesh_protocol::{Command, PermissionMode};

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

async fn seed_legacy_write(store: &dyn Store, name: &str) -> Result<(LinkInfo, String), String> {
    let token = random_token();
    let seen = now_ms();
    let info = LinkInfo {
        id: Uuid::new_v4().to_string(),
        name: name.to_owned(),
        level: LinkLevel::Write,
        paired_at: seen,
        last_seen_at: seen,
    };
    store
        .save_link(&StoredLink {
            info: info.clone(),
            token_hash: token_hash(&token),
        })
        .await
        .map_err(|err| err.to_string())?;
    Ok((info, token))
}

#[tokio::test]
async fn first_code_pairs_an_ordinary_admin_link_once() -> Result<(), String> {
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

    let (admin, token) = auth
        .redeem_pairing_code("127.0.0.1:10001", &code, "MacBook")
        .await
        .map_err(|err| err.to_string())?;
    assert_eq!(admin.level, LinkLevel::Admin);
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
    assert_eq!(principal.link_id, admin.id);

    auth.issue_first_code("测试 Hub", &addrs, None)
        .await
        .map_err(|err| err.to_string())?;
    assert!(!file.exists());
    let _ = std::fs::remove_dir_all(&dir);
    Ok(())
}

#[tokio::test]
async fn equal_pairing_legacy_write_upgrade_and_last_admin_protection() -> Result<(), String> {
    let (auth, store, dir) = setup().await?;
    let addrs = vec!["127.0.0.1:1".to_owned()];

    // 新配对仅签发平等 Admin 凭证，显式请求旧版 Write 配对码必须拒绝而非静默换出 Admin。
    assert!(matches!(
        auth.create_pairing_code(LinkLevel::Write, "测试 Hub", &addrs, None)
            .await,
        Err(AuthError::Invalid(_))
    ));
    let (admin_code, _) = auth
        .create_pairing_code(LinkLevel::Admin, "测试 Hub", &addrs, None)
        .await
        .map_err(|err| err.to_string())?;
    let (admin, _) = auth
        .redeem_pairing_code("127.0.0.1:10002", &admin_code, " 桌面端 ")
        .await
        .map_err(|err| err.to_string())?;
    assert_eq!(admin.name, "桌面端");
    assert_eq!(admin.level, LinkLevel::Admin);

    // 历史库中的旧版 Write 凭证保持受限，不静默提权。
    let (phone, phone_token) = seed_legacy_write(store.as_ref(), "手机").await?;
    let principal = auth
        .authenticate("127.0.0.1:10002", &phone_token)
        .await
        .map_err(|err| err.to_string())?;
    assert_eq!(principal.level, LinkLevel::Write);
    assert!(
        authorize(
            &principal,
            &Command::RevokeLink {
                link_id: admin.id.clone(),
            }
        )
        .is_err()
    );
    assert!(
        authorize(
            &principal,
            &Command::SetSessionPermission {
                session_id: "s1".into(),
                permission: PermissionMode::Auto,
            }
        )
        .is_err()
    );
    assert!(
        authorize(
            &principal,
            &Command::CreatePairingCode {
                level: LinkLevel::Admin,
            }
        )
        .is_err()
    );
    assert!(authorize(&principal, &Command::StopHub).is_err());
    assert!(authorize(&principal, &Command::CurrentLink).is_ok());

    let renamed = auth
        .rename_link(&phone.id, "工作手机")
        .await
        .map_err(|err| err.to_string())?;
    assert_eq!(renamed.name, "工作手机");
    assert!(auth.rename_link(&phone.id, "  ").await.is_err());

    // 保留当前端自撤保护、最后管理端保护，以及禁止任何降级到 Write。
    assert!(matches!(
        auth.revoke_link(&admin.id, &admin.id).await,
        Err(AuthError::SelfRevoke)
    ));
    assert!(matches!(
        auth.revoke_link(&phone.id, &admin.id).await,
        Err(AuthError::LastAdmin)
    ));
    assert!(matches!(
        auth.update_link_level(&admin.id, LinkLevel::Write).await,
        Err(AuthError::Invalid(_))
    ));
    assert!(matches!(
        auth.update_link_level(&phone.id, LinkLevel::Write).await,
        Err(AuthError::Invalid(_))
    ));

    // 仅明确管理员批准可将旧 Write 单向升级为 Admin，且之后仍禁止降级。
    let mut changes = auth.subscribe_revocations();
    let promoted = auth
        .update_link_level(&phone.id, LinkLevel::Admin)
        .await
        .map_err(|err| err.to_string())?;
    assert_eq!(promoted.level, LinkLevel::Admin);
    assert!(matches!(
        changes.try_recv(),
        Ok(LinkChange::LevelChanged { ref link_id, level: LinkLevel::Admin }) if link_id == &phone.id
    ));
    assert!(matches!(
        auth.update_link_level(&admin.id, LinkLevel::Write).await,
        Err(AuthError::Invalid(_))
    ));
    assert_eq!(
        auth.update_link_level(&admin.id, LinkLevel::Admin)
            .await
            .map_err(|err| err.to_string())?
            .level,
        LinkLevel::Admin
    );

    // 并发互撤最后两台管理员时，串行锁保证至少留存一台管理端。
    let (r1, r2) = tokio::join!(
        auth.revoke_link(&admin.id, &phone.id),
        auth.revoke_link(&phone.id, &admin.id)
    );
    let ok_count = [r1.is_ok(), r2.is_ok()].into_iter().filter(|v| *v).count();
    assert_eq!(ok_count, 1);
    let remaining = auth.list_links().await.map_err(|err| err.to_string())?;
    assert_eq!(remaining.len(), 1);
    assert_eq!(remaining[0].level, LinkLevel::Admin);
    if remaining[0].id == admin.id {
        assert!(
            auth.authenticate("127.0.0.1:10002", &phone_token)
                .await
                .is_err()
        );
    }
    let _ = std::fs::remove_dir_all(&dir);
    Ok(())
}

#[test]
fn write_link_cannot_manage_external_mcps_or_configure_auto_roster() {
    use mesh_protocol::{
        Command, ExternalMcpServer, PermissionMode, ProviderKind, RosterRow, SessionRoster,
    };

    let writer = Principal {
        link_id: "w1".into(),
        level: LinkLevel::Write,
    };
    let admin = Principal {
        link_id: "a1".into(),
        level: LinkLevel::Admin,
    };
    let mcp = ExternalMcpServer {
        name: "playwright".into(),
        command: "npx".into(),
        args: vec![],
        env: vec![],
    };
    let auto_roster = SessionRoster {
        rows: vec![RosterRow {
            id: "r1".into(),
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
    };

    for cmd in [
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
        Command::SetSessionRoster {
            session_id: "s1".into(),
            roster: auto_roster.clone(),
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
            permission: Some(PermissionMode::Ask),
            roster: Some(auto_roster),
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
    ] {
        assert!(authorize(&writer, &cmd).is_err(), "write link 应被拒绝");
        assert!(authorize(&admin, &cmd).is_ok(), "admin link 应允许");
    }
}

#[test]
fn collab_commands_level_allows_write_and_admin_before_target_guard() {
    let writer = Principal {
        link_id: "w1".into(),
        level: LinkLevel::Write,
    };
    let admin = Principal {
        link_id: "a1".into(),
        level: LinkLevel::Admin,
    };
    for cmd in [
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
        assert!(authorize(&writer, &cmd).is_ok(), "write link 静态级应放行");
        assert!(authorize(&admin, &cmd).is_ok(), "admin link 应放行");
    }
}
