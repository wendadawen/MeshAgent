use crate::gateway::router;
use async_trait::async_trait;
use mesh_protocol::{
    CollabTurn, Command, ErrorCode, Event, EventEnvelope, ExternalMcpServer, PermissionMode,
    ProviderKind, RpcResult, Session, TurnKind,
};
use tokio::sync::Barrier;

use super::*;
use crate::storage::{AgentProfile, SqliteStore};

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
        browser_mcp_enabled: None,
        hidden_models: None,
        pinned_models: None,
    };
    for caller in [&a, &b] {
        for cmd in [
            Command::GetHubSettings,
            update.clone(),
            Command::ListExternalMcps,
            Command::CreatePairingCode,
        ] {
            assert!(matches!(
                router::dispatch(&state, uuid::Uuid::nil(), Some(caller), "local", cmd).await,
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
        Command::GetHubSettings,
        Command::CreatePairingCode,
        Command::StopHub,
        Command::RevokeLink {
            link_id: b.link_id.clone(),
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
            selection: Default::default(),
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
            session_id: "s1".into(),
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
        Command::GetCollabTurnEvents {
            parent_id: "p1".into(),
            child_id: "c1".into(),
            turn_id: "t1".into(),
            after_seq: None,
            limit: Some(50),
        },
    ] {
        for principal in [None, Some(&a)] {
            let result =
                router::dispatch(&state, uuid::Uuid::nil(), principal, "local", cmd.clone()).await;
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
        agent_models: Default::default(),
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
        auto_compact_threshold: None,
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
        state
            .store
            .append_event(
                Some(&child),
                Event::TurnStarted {
                    turn_id: format!("t-{parent}"),
                    kind: TurnKind::Chat,
                },
            )
            .await
            .map_err(|e| e.to_string())?;
        let restore = Command::ArchiveSession {
            session_id: parent.into(),
            archived: false,
        };
        let result = router::dispatch(
            &state,
            uuid::Uuid::nil(),
            Some(&revoked),
            "local",
            restore.clone(),
        )
        .await;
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
            router::dispatch(&state, uuid::Uuid::nil(), Some(&paired), "local", restore).await,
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

async fn pair_device(auth: &AuthService, name: &str) -> LinkInfo {
    let (code, _) = auth.create_pairing_code("Hub", &[], None).await.unwrap();
    auth.redeem_pairing_code("local", &code, name)
        .await
        .unwrap()
        .0
}

async fn evict_epoch(auth: &AuthService, id: &str) -> u64 {
    let mut guard = auth.links_cache.write().await;
    guard.1.remove(id);
    guard.0
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn link_cache_epoch_blocks_stale_backfill_across_revoke_and_rename() {
    let dir = std::env::temp_dir().join(format!("mesh-auth-toctou-{}", Uuid::new_v4()));
    let store: Arc<dyn Store> = Arc::new(SqliteStore::open(&dir).await.unwrap());
    let auth = Arc::new(AuthService::open(store, &dir).await.unwrap());
    let admin = pair_device(&auth, "主端").await;
    let victim = pair_device(&auth, "待撤端").await;

    // 1. 读未命中后、写回前发生 revoke_link：旧代次回填必须被拒绝。
    let stale_epoch = evict_epoch(&auth, &victim.id).await;
    assert!(auth.revoke_link(&admin.id, &victim.id).await.unwrap());
    auth.cache_link_if_epoch(&victim.id, &victim, stale_epoch)
        .await;
    assert!(matches!(
        auth.link(&victim.id).await,
        Err(AuthError::Unauthorized)
    ));

    // 2. 读未命中后、写回前发生 rename_link：旧名称不得覆盖新名称。
    let rename_epoch = evict_epoch(&auth, &admin.id).await;
    assert_eq!(
        auth.rename_link(&admin.id, "主端新名").await.unwrap().name,
        "主端新名"
    );
    auth.cache_link_if_epoch(&admin.id, &admin, rename_epoch)
        .await;
    assert_eq!(auth.link(&admin.id).await.unwrap().name, "主端新名");

    // 3. 多轮并发竞态：多路 link() 与 revoke_link() 并发撞击，撤销后绝不被回填污染。
    for round in 0..12 {
        let temp = pair_device(&auth, &format!("并发端-{round}")).await;
        let _ = evict_epoch(&auth, &temp.id).await;
        let bar = Arc::new(Barrier::new(7));
        let mut tasks = Vec::with_capacity(6);
        for _ in 0..6 {
            let (a, b, id) = (Arc::clone(&auth), Arc::clone(&bar), temp.id.clone());
            tasks.push(tokio::spawn(async move {
                b.wait().await;
                let _ = a.link(&id).await;
            }));
        }
        let (a, aid, tid) = (Arc::clone(&auth), admin.id.clone(), temp.id.clone());
        let rev = tokio::spawn(async move {
            bar.wait().await;
            a.revoke_link(&aid, &tid).await
        });
        for h in tasks {
            h.await.unwrap();
        }
        assert!(rev.await.unwrap().unwrap());
        assert!(matches!(
            auth.link(&temp.id).await,
            Err(AuthError::Unauthorized)
        ));
    }
    let _ = std::fs::remove_dir_all(&dir);
}

struct FailTouchStore(Arc<SqliteStore>);

macro_rules! impl_fail_touch_store {
    ($(async fn $name:ident(&self $(, $arg:ident: $ty:ty)*) -> Result<$ret:ty, StoreError>;)*) => {
        #[async_trait]
        impl Store for FailTouchStore {
            async fn get_meta(&self, k: &str) -> Result<Option<String>, StoreError> {
                self.0.get_meta(k).await
            }
            async fn set_meta(&self, k: &str, v: &str) -> Result<(), StoreError> {
                self.0.set_meta(k, v).await
            }
            async fn set_meta_batch(&self, p: &[(&str, &str)]) -> Result<(), StoreError> {
                self.0.set_meta_batch(p).await
            }
            async fn save_link(&self, l: &StoredLink) -> Result<(), StoreError> {
                self.0.save_link(l).await
            }
            async fn get_link(&self, id: &str) -> Result<Option<LinkInfo>, StoreError> {
                self.0.get_link(id).await
            }
            async fn find_link_by_token_hash(&self, h: &str) -> Result<Option<StoredLink>, StoreError> {
                self.0.find_link_by_token_hash(h).await
            }
            async fn list_links(&self) -> Result<Vec<LinkInfo>, StoreError> {
                self.0.list_links().await
            }
            async fn touch_link(&self, _: &str, _: i64) -> Result<(), StoreError> {
                Err(StoreError::Query("模拟磁盘短暂写锁失败".into()))
            }
            async fn rename_link(&self, id: &str, n: &str) -> Result<bool, StoreError> {
                self.0.rename_link(id, n).await
            }
            async fn delete_link(&self, id: &str) -> Result<bool, StoreError> {
                self.0.delete_link(id).await
            }
            $(
                async fn $name(&self $(, $arg: $ty)*) -> Result<$ret, StoreError> {
                    $(let _ = $arg;)*
                    Err(StoreError::Query("测试桩未调用".into()))
                }
            )*
        }
    };
}

impl_fail_touch_store! {
    async fn save_session(&self, a: &Session) -> Result<(), StoreError>;
    async fn get_agent_profiles(&self, a: &str) -> Result<Vec<AgentProfile>, StoreError>;
    async fn save_session_switch_events(&self, a: &Session, b: &[AgentProfile], c: Vec<Event>) -> Result<Vec<EventEnvelope>, StoreError>;
    async fn save_session_events_and_resume(&self, a: &Session, b: Vec<Event>, c: bool) -> Result<Vec<EventEnvelope>, StoreError>;
    async fn get_session(&self, a: &str) -> Result<Option<Session>, StoreError>;
    async fn list_sessions(&self, a: bool, b: Option<&str>) -> Result<Vec<Session>, StoreError>;
    async fn reset_busy_sessions(&self, a: i64) -> Result<Vec<String>, StoreError>;
    async fn list_child_sessions(&self, a: &str, b: bool) -> Result<Vec<Session>, StoreError>;
    async fn is_auto_continue_paused(&self, a: &str) -> Result<bool, StoreError>;
    async fn set_auto_continue_paused(&self, a: &str, b: bool) -> Result<bool, StoreError>;
    async fn try_pause_auto_continue(&self, a: &str) -> Result<bool, StoreError>;
    async fn upsert_collab_turn(&self, a: &CollabTurn) -> Result<CollabTurn, StoreError>;
    async fn get_collab_turn(&self, a: &str, b: &str, c: Option<&str>) -> Result<Option<CollabTurn>, StoreError>;
    async fn next_collab_round(&self, a: &str, b: &str, c: &str) -> Result<Option<u32>, StoreError>;
    async fn list_collab_turns(&self, a: &str, b: Option<&str>, c: bool) -> Result<Vec<CollabTurn>, StoreError>;
    async fn mark_collab_turns_handled(&self, a: &str, b: &[String], c: i64) -> Result<Vec<CollabTurn>, StoreError>;
    async fn close_and_handle_parent_collab_turns(&self, a: &str, b: i64) -> Result<(), StoreError>;
    async fn append_event(&self, a: Option<&str>, b: Event) -> Result<EventEnvelope, StoreError>;
    async fn list_events_since(&self, a: u64, b: u32) -> Result<Vec<EventEnvelope>, StoreError>;
    async fn list_recent_events(&self, a: Option<u64>, b: u32) -> Result<Vec<EventEnvelope>, StoreError>;
    async fn recent_event_headers(&self, a:u64,b:u32)->Result<Vec<(u64,Option<String>,String)>, StoreError>;
    async fn history_candidates(&self, a: &str, b: Option<u64>, c: u32) -> Result<Vec<EventEnvelope>, StoreError>;
    async fn finish_history_page(&self, a:Vec<EventEnvelope>,b:usize)->Result<(Vec<EventEnvelope>,bool),StoreError>;
    async fn list_session_events_before(&self, a: &str, b: Option<u64>, c: u32) -> Result<Vec<EventEnvelope>, StoreError>;
    async fn list_session_events_range(&self, a: &str, b: Option<u64>, c: Option<u64>, d: u32) -> Result<Vec<EventEnvelope>, StoreError>;
    async fn list_session_events_range_by_types(&self, a: &str, b: Option<u64>, c: Option<u64>, d: &[&str], e: u32) -> Result<Vec<EventEnvelope>, StoreError>;
    async fn latest_seq(&self) -> Result<u64, StoreError>;
    async fn scan_session_telemetry_events(&self, a: &str, b: u64, c: u64, visit: &mut (dyn FnMut(EventEnvelope) + Send)) -> Result<(), StoreError>;
    async fn list_external_mcps(&self) -> Result<Vec<ExternalMcpServer>, StoreError>;
    async fn save_external_mcp(&self, a: &ExternalMcpServer) -> Result<(), StoreError>;
    async fn delete_external_mcp(&self, a: &str) -> Result<bool, StoreError>;
}

#[tokio::test]
async fn authenticate_allows_valid_link_when_touch_link_fails() -> Result<(), String> {
    let dir = std::env::temp_dir().join(format!("mesh-auth-touch-{}", Uuid::new_v4()));
    let inner = Arc::new(
        SqliteStore::open_in_memory()
            .await
            .map_err(|e| e.to_string())?,
    );
    let store: Arc<dyn Store> = Arc::new(FailTouchStore(inner));
    let auth = AuthService::open(store, &dir)
        .await
        .map_err(|e| e.to_string())?;
    let (code, _) = auth
        .create_pairing_code("Hub", &[], None)
        .await
        .map_err(|e| e.to_string())?;
    let (info, token) = auth
        .redeem_pairing_code("local", &code, "Mac")
        .await
        .map_err(|e| e.to_string())?;
    let principal = auth
        .authenticate("local", &token)
        .await
        .map_err(|e| e.to_string())?;
    assert_eq!(principal.link_id, info.id);
    let _ = std::fs::remove_dir_all(&dir);
    Ok(())
}
