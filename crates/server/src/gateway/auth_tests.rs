use mesh_protocol::{
    Command, ErrorCode, Event, ExternalMcpServer, PermissionMode, RpcResult, TurnKind,
};
use tokio::sync::Barrier;

use super::*;
use crate::gateway::tests::{dispatch_as, seed_session, test_app_state};
use crate::storage::SqliteStore;

type TestResult = Result<(), Box<dyn std::error::Error>>;

async fn setup() -> Result<(AuthService, Arc<SqliteStore>, PathBuf), Box<dyn std::error::Error>> {
    let dir = std::env::temp_dir().join(format!("mesh-auth-{}", Uuid::new_v4()));
    let store = Arc::new(SqliteStore::open_in_memory().await?);
    let auth = AuthService::open(Arc::clone(&store), &dir).await?;
    Ok((auth, store, dir))
}

async fn pair(
    auth: &AuthService,
    name: &str,
) -> Result<(LinkInfo, Principal, String), Box<dyn std::error::Error>> {
    let (code, _) = auth
        .create_pairing_code("测试 Hub", &["127.0.0.1:1".into()], None)
        .await?;
    let (link, token) = auth.redeem_pairing_code("local", &code, name).await?;
    let principal = auth.authenticate("local", &token).await?;
    assert_eq!(principal.link_id, link.id);
    assert_eq!(link.name, name.trim());
    Ok((link, principal, token))
}

#[tokio::test]
async fn first_code_pairs_one_link_once() -> TestResult {
    let (auth, _, dir) = setup().await?;
    let addrs = vec!["127.0.0.1:1".to_owned()];
    auth.issue_first_code("测试 Hub", &addrs, None).await?;
    let file = dir.join(FIRST_PAIRING_FILE);
    let code = std::fs::read_to_string(&file)?;
    let decoded = PairingPayload::decode(&code)?;
    assert_eq!(decoded.hub_pub_key, auth.pub_key_base64());
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        assert_eq!(
            std::fs::metadata(&file)?.permissions().mode() & 0o777,
            0o600
        );
        assert_eq!(
            std::fs::metadata(dir.join(NOISE_KEY_REL_PATH))?
                .permissions()
                .mode()
                & 0o777,
            0o600
        );
        assert_eq!(std::fs::metadata(&dir)?.permissions().mode() & 0o777, 0o700);
    }

    let (first, token) = auth
        .redeem_pairing_code("127.0.0.1:10001", &code, "MacBook")
        .await?;
    assert_eq!(auth.list_links().await?, std::slice::from_ref(&first));
    assert!(!file.exists());
    assert!(
        auth.redeem_pairing_code("127.0.0.1:10001", &code, "再来一次")
            .await
            .is_err()
    );
    assert_eq!(
        auth.authenticate("127.0.0.1:10001", &token).await?.link_id,
        first.id
    );

    auth.issue_first_code("测试 Hub", &addrs, None).await?;
    assert!(!file.exists());
    let _ = std::fs::remove_dir_all(&dir);
    Ok(())
}

#[tokio::test]
async fn simultaneous_revocations_leave_one_device_and_invalidate_only_the_other() -> TestResult {
    let (auth, _, dir) = setup().await?;
    let (_, desktop, dt) = pair(&auth, " 桌面端 ").await?;
    let (_, phone, pt) = pair(&auth, "手机").await?;
    assert_eq!(
        auth.rename_link(&phone.link_id, "工作手机").await?.name,
        "工作手机"
    );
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
    let remaining = auth.list_links().await?;
    assert_eq!(remaining.len(), 1);
    let id = &remaining[0].id;
    assert!(matches!(
        auth.revoke_link(id, id).await,
        Err(AuthError::SelfRevoke)
    ));
    let removed = changes.try_recv()?;
    assert!(changes.try_recv().is_err());
    for (link, token) in [(desktop, dt), (phone, pt)] {
        let result = auth.authenticate("local", &token).await;
        if link.link_id == *id {
            assert_eq!(result?.link_id, *id);
        } else {
            assert_eq!(removed, link.link_id);
            assert!(matches!(result, Err(AuthError::Unauthorized)));
        }
    }
    let _ = std::fs::remove_dir_all(dir);
    Ok(())
}

#[tokio::test]
async fn unpaired_and_revoked_connections_cannot_dispatch_commands() -> TestResult {
    let (_dir, state) = test_app_state().await?;
    let (_, a, _) = pair(&state.auth, "第一台").await?;
    let (_, b, _) = pair(&state.auth, "第二台").await?;
    let update = Command::UpdateHubSettings {
        name: None,
        idle_minutes: None,
        delegated_models: Some(std::collections::BTreeMap::new()),
        max_running_children: None,
        relay_url: None,
        auto_compact: None,
        claude_cache_ttl: None,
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
                dispatch_as(&state, Some(caller), cmd).await,
                RpcResult::Ok(_)
            ));
        }
    }
    state.auth.revoke_link(&b.link_id, &a.link_id).await?;
    let mcp = ExternalMcpServer {
        name: "playwright".into(),
        command: "npx".into(),
        args: vec![],
        env: vec![],
    };
    // 覆盖全部 8 大路由域的代表命令（设置、配对/启停、外部 MCP、会话、进程、后台任务、网页/CDP、协作）。
    for cmd in [
        update,
        Command::StopHub,
        Command::RevokeLink {
            link_id: b.link_id.clone(),
        },
        Command::SaveExternalMcp {
            server: mcp,
            previous_name: None,
        },
        Command::SetSessionPermission {
            session_id: "s1".into(),
            permission: PermissionMode::Auto,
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
        Command::RegisterDesktopBrowser {
            port: 9333,
            token: None,
        },
        Command::InterruptSession {
            turn_id: None,
            session_id: "p1".into(),
        },
    ] {
        for principal in [None, Some(&a)] {
            let result = dispatch_as(&state, principal, cmd.clone()).await;
            assert!(
                matches!(&result, RpcResult::Err(e) if e.code == ErrorCode::Unauthorized),
                "{cmd:?} 未拒绝：{result:?}"
            );
        }
    }
    Ok(())
}

#[tokio::test]
async fn revoked_link_cannot_restore_even_when_parent_is_already_active() -> TestResult {
    let (_dir, state) = test_app_state().await?;
    let (_, revoked, _) = pair(&state.auth, "旧设备").await?;
    let (_, paired, _) = pair(&state.auth, "当前设备").await?;
    state
        .auth
        .revoke_link(&paired.link_id, &revoked.link_id)
        .await?;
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
            state.store.save_session(&session).await?;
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
            .await?;
        let restore = Command::ArchiveSession {
            session_id: parent.into(),
            archived: false,
        };
        assert!(matches!(
            dispatch_as(&state, Some(&revoked), restore.clone()).await,
            RpcResult::Err(e) if e.code == ErrorCode::Unauthorized
        ));
        assert!(state.sessions.get_session(&child).await?.archived);
        assert!(matches!(
            dispatch_as(&state, Some(&paired), restore).await,
            RpcResult::Ok(_)
        ));
        assert!(!state.sessions.get_session(&child).await?.archived);
    }
    Ok(())
}

async fn evict_epoch(auth: &AuthService, id: &str) -> u64 {
    let mut guard = auth.links_cache.write().await;
    guard.1.remove(id);
    guard.0
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn link_cache_epoch_blocks_stale_backfill_across_revoke_and_rename() -> TestResult {
    let dir = std::env::temp_dir().join(format!("mesh-auth-toctou-{}", Uuid::new_v4()));
    let store = Arc::new(SqliteStore::open(&dir).await?);
    let auth = Arc::new(AuthService::open(store, &dir).await?);
    let (admin, _, _) = pair(&auth, "主端").await?;
    let (victim, _, _) = pair(&auth, "待撤端").await?;

    let stale_epoch = evict_epoch(&auth, &victim.id).await;
    assert!(auth.revoke_link(&admin.id, &victim.id).await?);
    auth.cache_link_if_epoch(&victim.id, &victim, stale_epoch)
        .await;
    assert!(matches!(
        auth.link(&victim.id).await,
        Err(AuthError::Unauthorized)
    ));

    let rename_epoch = evict_epoch(&auth, &admin.id).await;
    assert_eq!(
        auth.rename_link(&admin.id, "主端新名").await?.name,
        "主端新名"
    );
    auth.cache_link_if_epoch(&admin.id, &admin, rename_epoch)
        .await;
    assert_eq!(auth.link(&admin.id).await?.name, "主端新名");

    for round in 0..12 {
        let (temp, _, _) = pair(&auth, &format!("并发端-{round}")).await?;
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
            h.await?;
        }
        assert!(rev.await??);
        assert!(matches!(
            auth.link(&temp.id).await,
            Err(AuthError::Unauthorized)
        ));
    }
    let _ = std::fs::remove_dir_all(&dir);
    Ok(())
}

#[tokio::test]
async fn authenticate_allows_valid_link_when_touch_link_fails() -> TestResult {
    let (auth, store, dir) = setup().await?;
    let (info, principal, token) = pair(&auth, "Mac").await?;
    assert_eq!(principal.link_id, info.id);
    store.set_fail_touch_link_for_test(true);
    assert_eq!(auth.authenticate("local", &token).await?.link_id, info.id);
    let _ = std::fs::remove_dir_all(&dir);
    Ok(())
}

#[tokio::test]
async fn revoke_link_removes_only_target_hash_without_locking_out_other_links_under_rate_limit()
-> TestResult {
    let (auth, _, dir) = setup().await?;
    let (admin, _, admin_tok) = pair(&auth, "主端").await?;
    let (victim, _, victim_tok) = pair(&auth, "被撤端").await?;
    let (bystander, _, bystander_tok) = pair(&auth, "旁观端").await?;

    // 打满共享中继认证失败桶，模拟恶意探测占满 relay 限流窗口。
    for i in 0..AUTH_FAIL_LIMIT {
        let bad = format!("{i:064x}");
        let _ = auth.authenticate("relay:attacker", &bad).await;
    }
    assert!(matches!(
        auth.authenticate("relay:probe", &"f".repeat(64)).await,
        Err(AuthError::RateLimited)
    ));

    // 撤销单个设备：仅精准剔除 victim 的哈希，绝不清库连坐 admin 与 bystander。
    assert!(auth.revoke_link(&admin.id, &victim.id).await?);
    assert_eq!(
        auth.authenticate("relay:bystander", &bystander_tok)
            .await?
            .link_id,
        bystander.id
    );
    assert_eq!(
        auth.authenticate("relay:admin", &admin_tok).await?.link_id,
        admin.id
    );
    assert!(matches!(
        auth.authenticate("relay:victim", &victim_tok).await,
        Err(AuthError::RateLimited | AuthError::Unauthorized)
    ));
    let _ = std::fs::remove_dir_all(&dir);
    Ok(())
}

#[tokio::test]
async fn open_prewarms_valid_token_hashes_for_cold_start_under_relay_rate_limit() -> TestResult {
    let (auth, store, dir) = setup().await?;
    let (existing, _, existing_tok) = pair(&auth, "冷启旧设备").await?;
    drop(auth);

    // 模拟 Hub 重启冷启：重新打开 AuthService，尚未触发任何鉴权前先打满共享中继失败桶。
    let reopened = AuthService::open(Arc::clone(&store), &dir).await?;
    for i in 0..AUTH_FAIL_LIMIT {
        let bad = format!("{i:064x}");
        let _ = reopened.authenticate("relay:attacker", &bad).await;
    }
    assert!(matches!(
        reopened.authenticate("relay:probe", &"e".repeat(64)).await,
        Err(AuthError::RateLimited)
    ));

    // 冷启预热应已载入旧设备凭证哈希，打满中继限流桶后旧配对设备仍直接放行。
    assert_eq!(
        reopened
            .authenticate("relay:existing", &existing_tok)
            .await?
            .link_id,
        existing.id
    );
    let _ = std::fs::remove_dir_all(&dir);
    Ok(())
}

#[tokio::test]
async fn authenticate_refreshes_cached_last_seen_at() -> TestResult {
    let (auth, store, dir) = setup().await?;
    let (info, _, token) = pair(&auth, "Mac").await?;
    let old_ts = info.last_seen_at - 60_000;
    {
        let mut guard = auth.links_cache.write().await;
        if let Some(cached) = guard.1.get_mut(&info.id) {
            cached.last_seen_at = old_ts;
        }
    }
    auth.authenticate("127.0.0.1:9000", &token).await?;
    let refreshed = auth.link(&info.id).await?;
    let stored = store.get_link(&info.id).await?.ok_or("link missing")?;
    assert!(refreshed.last_seen_at > old_ts);
    assert_eq!(refreshed.last_seen_at, stored.last_seen_at);
    let _ = std::fs::remove_dir_all(&dir);
    Ok(())
}

#[cfg(unix)]
#[tokio::test]
async fn load_keypair_rejects_symlink_dir_and_fifo_and_tightens_loose_dir() -> TestResult {
    use std::os::unix::fs::PermissionsExt;

    let base = std::env::temp_dir().join(format!("mesh-auth-key-{}", Uuid::new_v4()));
    let outside = base.join("outside");
    std::fs::create_dir_all(&outside)?;
    let victim = outside.join("noise.key");
    std::fs::write(&victim, "secret")?;
    std::fs::set_permissions(&victim, std::fs::Permissions::from_mode(0o644))?;

    // 软链 secrets/ 必须被拒绝且不能跨链修改外部文件权限。
    let d1 = base.join("d1");
    std::fs::create_dir_all(&d1)?;
    std::os::unix::fs::symlink(&outside, d1.join("secrets"))?;
    let store = Arc::new(SqliteStore::open_in_memory().await?);
    assert!(AuthService::open(Arc::clone(&store), &d1).await.is_err());
    assert_eq!(
        std::fs::metadata(&victim)?.permissions().mode() & 0o777,
        0o644
    );

    // 宽松 0o755 secrets/ 目录必须被收紧至 0o700。
    let d2 = base.join("d2");
    std::fs::create_dir_all(d2.join("secrets"))?;
    std::fs::set_permissions(d2.join("secrets"), std::fs::Permissions::from_mode(0o755))?;
    let _ = AuthService::open(Arc::clone(&store), &d2).await?;
    assert_eq!(
        std::fs::metadata(d2.join("secrets"))?.permissions().mode() & 0o777,
        0o700
    );

    // FIFO noise.key 必须立即报错，不得挂死启动。
    let d3 = base.join("d3");
    let secrets3 = d3.join("secrets");
    std::fs::create_dir_all(&secrets3)?;
    let status = std::process::Command::new("mkfifo")
        .arg(secrets3.join("noise.key"))
        .status()?;
    assert!(status.success());
    let res = tokio::time::timeout(
        std::time::Duration::from_secs(2),
        AuthService::open(store, &d3),
    )
    .await?;
    assert!(res.is_err());

    let _ = std::fs::remove_dir_all(&base);
    Ok(())
}

#[test]
fn failure_limiter_keeps_active_attacker_and_unwraps_ipv4_mapped_v6() {
    assert_eq!(rate_limit_bucket("[::ffff:127.0.0.1]:12345"), "127.0.0.1");
    assert_eq!(rate_limit_bucket("::ffff:127.0.0.1"), "127.0.0.1");
    assert_eq!(rate_limit_bucket("127.0.0.1:8080"), "127.0.0.1");

    let mut limiter = FailureLimiter::default();
    for _ in 0..AUTH_FAIL_LIMIT {
        limiter.record("pair:attacker");
    }
    assert!(limiter.is_limited("pair:attacker"));
    // 先填满其余 255 个已限流桶，再刷新活跃攻击者时间戳，再插入第 257 个桶。
    for i in 0..255 {
        let key = format!("pair:old-{i}");
        for _ in 0..AUTH_FAIL_LIMIT {
            limiter.record(&key);
        }
    }
    limiter.record("pair:attacker");
    for _ in 0..AUTH_FAIL_LIMIT {
        limiter.record("pair:new");
    }
    assert!(
        limiter.is_limited("pair:attacker"),
        "活跃攻击桶不得被反向驱逐"
    );
}

#[tokio::test]
async fn pairing_rejects_control_bidi_names_tampered_pub_key_and_short_circuits_lan() -> TestResult
{
    let (auth, _, dir) = setup().await?;
    let lan = ["127.0.0.1:39771".to_owned()];
    for bad_name in ["a\0b", "a\r\nb", "a\x1b[31mb", "a\u{202e}b"] {
        assert!(
            auth.create_pairing_code(bad_name, &lan, None)
                .await
                .is_err()
        );
        assert!(matches!(valid_name(bad_name), Err(AuthError::Invalid(_))));
    }

    // 篡改 hub_pub_key 的配对码必须被拒绝。
    let (code, _) = auth.create_pairing_code("Hub", &lan, None).await?;
    let mut tampered = PairingPayload::decode(&code)?;
    tampered.hub_pub_key = NoiseKeypair::generate()?.public_base64();
    let bad_code = tampered.encode()?;
    assert!(matches!(
        auth.redeem_pairing_code("10.0.0.9:1234", &bad_code, "Phone")
            .await,
        Err(AuthError::PairingInvalid)
    ));

    // 非法 link_name 必须计数并触发限流；LAN 桶满后即使携带合法配对码也短路返回 RateLimited。
    let (valid_code, _) = auth.create_pairing_code("Hub", &lan, None).await?;
    for _ in 0..AUTH_FAIL_LIMIT {
        let _ = auth
            .redeem_pairing_code("10.0.0.5:1111", &valid_code, "bad\nname")
            .await;
    }
    assert!(matches!(
        auth.redeem_pairing_code("[::ffff:10.0.0.5]:2222", &valid_code, "Valid")
            .await,
        Err(AuthError::RateLimited)
    ));
    let _ = std::fs::remove_dir_all(&dir);
    Ok(())
}

#[tokio::test]
async fn redeeming_regular_code_clears_first_code_and_blocks_invisible_names() -> TestResult {
    let (auth, _, dir) = setup().await?;
    let lan = ["127.0.0.1:39771".to_owned()];
    auth.issue_first_code("Hub", &lan, None).await?;
    let first_code = std::fs::read_to_string(dir.join(FIRST_PAIRING_FILE))?;
    let (other_code, _) = auth.create_pairing_code("Hub", &lan, None).await?;
    let _ = auth
        .redeem_pairing_code("127.0.0.1:1001", &other_code, "Normal")
        .await?;
    assert!(
        auth.redeem_pairing_code("127.0.0.1:1002", &first_code, "Ghost")
            .await
            .is_err(),
        "其它配对码核销后内存中的首次配对码必须失效"
    );
    for invisible in [
        "\u{200B}", "\u{200C}", "\u{200D}", "\u{2060}", "\u{00AD}", "\u{3164}",
    ] {
        assert!(matches!(valid_name(invisible), Err(AuthError::Invalid(_))));
    }
    let _ = std::fs::remove_dir_all(&dir);
    Ok(())
}
