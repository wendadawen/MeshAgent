use mesh_protocol::{Command, PermissionMode};

use super::*;
use crate::storage::SqliteStore;

async fn setup() -> Result<(AuthService, PathBuf), String> {
    let dir = std::env::temp_dir().join(format!("mesh-auth-{}", Uuid::new_v4()));
    let store: Arc<dyn Store> = Arc::new(
        SqliteStore::open_in_memory()
            .await
            .map_err(|err| err.to_string())?,
    );
    let auth = AuthService::open(store, &dir)
        .await
        .map_err(|err| err.to_string())?;
    Ok((auth, dir))
}

#[tokio::test]
async fn first_code_pairs_an_ordinary_admin_link_once() -> Result<(), String> {
    let (auth, dir) = setup().await?;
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
async fn levels_rename_and_last_admin_protection() -> Result<(), String> {
    let (auth, dir) = setup().await?;
    let addrs = vec!["127.0.0.1:1".to_owned()];
    let pair = |level| {
        let auth = &auth;
        let addrs = &addrs;
        async move {
            let (code, _) = auth
                .create_pairing_code(level, "测试 Hub", addrs, None)
                .await?;
            auth.redeem_pairing_code("127.0.0.1:10002", &code, " 手机 ")
                .await
        }
    };
    let (admin, _) = pair(LinkLevel::Admin)
        .await
        .map_err(|err| err.to_string())?;
    let (phone, phone_token) = pair(LinkLevel::Write)
        .await
        .map_err(|err| err.to_string())?;
    assert_eq!(phone.name, "手机");

    let principal = auth
        .authenticate("127.0.0.1:10002", &phone_token)
        .await
        .map_err(|err| err.to_string())?;
    let revoke = Command::RevokeLink {
        link_id: admin.id.clone(),
    };
    assert!(authorize(&principal, &revoke).is_err());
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
    assert!(authorize(&principal, &Command::CurrentLink).is_ok());

    let renamed = auth
        .rename_link(&phone.id, "工作手机")
        .await
        .map_err(|err| err.to_string())?;
    assert_eq!(renamed.name, "工作手机");
    assert!(auth.rename_link(&phone.id, "  ").await.is_err());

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
        Err(AuthError::LastAdmin)
    ));
    let promoted = auth
        .update_link_level(&phone.id, LinkLevel::Admin)
        .await
        .map_err(|err| err.to_string())?;
    assert_eq!(promoted.level, LinkLevel::Admin);
    let demoted = auth
        .update_link_level(&admin.id, LinkLevel::Write)
        .await
        .map_err(|err| err.to_string())?;
    assert_eq!(demoted.level, LinkLevel::Write);
    let _ = auth
        .update_link_level(&admin.id, LinkLevel::Admin)
        .await
        .map_err(|err| err.to_string())?;
    assert!(
        auth.revoke_link(&admin.id, &phone.id)
            .await
            .map_err(|err| err.to_string())?
    );
    assert!(
        auth.authenticate("127.0.0.1:10002", &phone_token)
            .await
            .is_err()
    );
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
