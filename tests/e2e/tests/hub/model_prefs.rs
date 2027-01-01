//! 按 Hub 与 Agent 持久化与跨端同步模型偏好：
//! 规范化落盘、跨 Link 广播、重启恢复、Hub 隔离、不改变已有会话、
//! 浏览/失败/重复提交不覆盖偏好，且不存权限/路径/草稿/密钥。

use std::collections::BTreeMap;

use crate::common::{EVENT_TIMEOUT, Running, rpc, rpc_expect, temp_dir, wait_invalidated};
use mesh_protocol::{
    Command, HubScope, ModelPref, ModelPrefs, ModelSelection, PermissionMode, ProviderKind, Reply,
    Session,
};
use mesh_server::storage::SqliteStore;

async fn prefs(pool: &mesh_connector::HubPool, hub: &str) -> Result<ModelPrefs, String> {
    Ok(rpc_expect!(
        pool,
        hub,
        Command::GetHubSettings,
        Reply::HubSettings(settings) => settings.model_prefs
    ))
}

async fn session_of(
    pool: &mesh_connector::HubPool,
    hub: &str,
    id: &str,
) -> Result<Session, String> {
    Ok(*rpc_expect!(
        pool,
        hub,
        Command::GetSession {
            session_id: id.into(),
            limit: Some(10),
        },
        Reply::SessionDetail { session, .. } => session
    ))
}

fn pref(
    model: &str,
    effort: Option<&str>,
    fast: bool,
    thinking: bool,
    tier: Option<&str>,
) -> ModelPref {
    ModelPref {
        model: model.into(),
        effort: effort.map(str::to_owned),
        fast,
        thinking,
        context_tier: tier.map(str::to_owned),
    }
}

fn create_cmd(
    provider: ProviderKind,
    p: ModelPref,
    cwd: Option<String>,
    permission: Option<PermissionMode>,
    idem: Option<&str>,
) -> Command {
    Command::CreateSession {
        provider,
        selection: ModelSelection {
            model: Some(p.model),
            effort: p.effort,
            fast: p.fast,
            thinking: p.thinking,
            context_tier: p.context_tier,
        },
        cwd,
        title: None,
        permission,
        idempotency_key: idem.map(str::to_owned),
    }
}

#[tokio::test]
async fn model_prefs_persist_sync_isolate_and_ignore_noise() -> Result<(), String> {
    let data1 = temp_dir()?;
    let project_dir = temp_dir()?;
    let mut hub1 = Running::boot(data1.path()).await?;
    let (pool_a, _) = hub1.connect("a").await?;

    let (_, _, pool_b, mut events_b) = hub1.pair_link(&pool_a, "a", "b", "e2e-phone").await?;

    // 1. 初始为空，浏览厂商与会话不得写入偏好。
    let _ = rpc(
        &pool_a,
        "a",
        Command::ListProviders {
            force_refresh: false,
        },
    )
    .await?;
    let _ = rpc(
        &pool_a,
        "a",
        Command::ListSessions {
            include_archived: false,
            query: None,
        },
    )
    .await?;
    assert_eq!(prefs(&pool_b, "b").await?, ModelPrefs::default());

    // 2. 显式新建（含不支持参数与 cwd/permission）：规范化落盘、跨端同步且不含敏感/非模型字段。
    let project_str = project_dir.path().to_string_lossy().into_owned();
    let s1 = rpc_expect!(
        &pool_a,
        "a",
        create_cmd(
            ProviderKind::Mock,
            pref("mock-pro", Some("low"), true, true, Some("1M")),
            Some(project_str.clone()),
            Some(PermissionMode::Auto),
            None,
        ),
        Reply::Session(s1) => s1
    );
    wait_invalidated(&mut events_b, HubScope::Settings, EVENT_TIMEOUT).await?;
    let p_pro_high = pref("mock-pro", Some("high"), false, true, Some("1m"));
    assert_eq!(
        prefs(&pool_b, "b").await?,
        ModelPrefs {
            last_provider: Some(ProviderKind::Mock),
            by_provider: BTreeMap::from([(ProviderKind::Mock, p_pro_high)]),
            hidden_models: BTreeMap::new(),
            pinned_models: BTreeMap::new(),
        }
    );
    let inspect_store = SqliteStore::open_readonly(data1.path())
        .await
        .map_err(|err| err.to_string())?;
    let raw_meta = inspect_store
        .get_meta("model_prefs")
        .await
        .map_err(|err| err.to_string())?
        .ok_or("meta[\"model_prefs\"] 缺失")?;
    for forbidden in ["permission", "cwd", "dir", "draft", "token", "secret"] {
        assert!(!raw_meta.contains(forbidden), "不得含 {forbidden}");
    }
    assert!(!raw_meta.contains(&project_str));

    // 3. 新建 S2（带幂等键）与换模型（SetSessionModel）更新偏好，已有会话 S1 保持自身配置。
    let s2 = rpc_expect!(
        &pool_a,
        "a",
        create_cmd(
            ProviderKind::Mock,
            pref("mock-fast", Some("low"), true, true, Some("1m")),
            None,
            Some(PermissionMode::Ask),
            Some("idem-s2"),
        ),
        Reply::Session(s2) => s2
    );
    wait_invalidated(&mut events_b, HubScope::Settings, EVENT_TIMEOUT).await?;
    let s1_now = session_of(&pool_a, "a", &s1.id).await?;
    assert_eq!(
        (
            s1_now.model.as_str(),
            s1_now.effort.as_deref(),
            s1_now.context_tier.as_deref(),
        ),
        ("mock-pro", Some("high"), Some("1m"))
    );

    rpc_expect!(
        &pool_a,
        "a",
        Command::SetSessionModel {
            session_id: s2.id.clone(),
            model: "mock-pro".into(),
            effort: Some("medium".into()),
            fast: Some(true),
            thinking: Some(false),
            context_tier: Some("200k".into()),
        },
        Reply::Session(_) => ()
    );
    wait_invalidated(&mut events_b, HubScope::Settings, EVENT_TIMEOUT).await?;
    let p_pro_mid = pref("mock-pro", Some("medium"), false, false, Some("200k"));
    assert_eq!(
        prefs(&pool_b, "b")
            .await?
            .by_provider
            .get(&ProviderKind::Mock),
        Some(&p_pro_mid)
    );

    // 4. 幂等重放与各类失败（含同键异参冲突）均不得覆盖最新偏好。
    let s2_dup = rpc_expect!(
        &pool_a,
        "a",
        create_cmd(
            ProviderKind::Mock,
            pref("mock-fast", Some("low"), true, true, Some("1m")),
            None,
            Some(PermissionMode::Ask),
            Some("idem-s2"),
        ),
        Reply::Session(s2_dup) => s2_dup
    );
    assert_eq!(s2_dup.id, s2.id);
    for bad_cmd in [
        create_cmd(
            ProviderKind::Mock,
            pref("mock-fast", Some("low"), true, false, None),
            None,
            None,
            Some("idem-s2"),
        ),
        create_cmd(
            ProviderKind::Claude,
            pref("sonnet", None, false, false, None),
            None,
            None,
            None,
        ),
        create_cmd(
            ProviderKind::Mock,
            pref("mock-fast", None, false, false, None),
            Some("/nonexistent-meshagent-dir-xyz".into()),
            None,
            None,
        ),
        Command::SetSessionModel {
            session_id: s2.id.clone(),
            model: "   ".into(),
            effort: None,
            fast: None,
            thinking: None,
            context_tier: None,
        },
        Command::SwitchSessionAgent {
            session_id: s2.id.clone(),
            provider: ProviderKind::Claude,
            selection: ModelSelection {
                model: Some("sonnet".into()),
                ..ModelSelection::default()
            },
        },
    ] {
        assert!(pool_a.send_command("a", bad_cmd).await.is_err());
    }
    assert_eq!(
        prefs(&pool_a, "a")
            .await?
            .by_provider
            .get(&ProviderKind::Mock),
        Some(&p_pro_mid)
    );

    // 5. SwitchSessionAgent 成功更新偏好并广播；UpdateHubSettings 原样保留 model_prefs。
    rpc_expect!(
        &pool_a,
        "a",
        Command::SwitchSessionAgent {
            session_id: s2.id.clone(),
            provider: ProviderKind::Mock,
            selection: ModelSelection {
                model: Some("mock-fast".into()),
                effort: Some("high".into()),
                fast: true,
                thinking: false,
                context_tier: None,
            },
        },
        Reply::Session(_) => ()
    );
    wait_invalidated(&mut events_b, HubScope::Settings, EVENT_TIMEOUT).await?;
    let p_final = pref("mock-fast", Some("high"), true, false, None);
    let _ = rpc(
        &pool_a,
        "a",
        Command::UpdateHubSettings {
            name: Some("Hub-Renamed".into()),
            idle_minutes: Some(30),
            hidden_models: Some(BTreeMap::from([(
                ProviderKind::Mock,
                vec!["mock-pro".into()],
            )])),
            pinned_models: Some(BTreeMap::from([(
                ProviderKind::Mock,
                vec!["mock-fast".into()],
            )])),
            delegated_models: Some(BTreeMap::from([(
                ProviderKind::Mock,
                vec!["mock-pro".into()],
            )])),
            max_running_children: None,
            relay_url: None,
            auto_compact: None,
            claude_cache_ttl: None,
            browser_mcp_enabled: None,
        },
    )
    .await?;
    wait_invalidated(&mut events_b, HubScope::Settings, EVENT_TIMEOUT).await?;
    let prefs_b = prefs(&pool_b, "b").await?;
    assert_eq!(prefs_b.by_provider.get(&ProviderKind::Mock), Some(&p_final));
    assert_eq!(
        prefs_b.hidden_models.get(&ProviderKind::Mock),
        Some(&vec!["mock-pro".to_owned()])
    );
    assert_eq!(
        prefs_b.pinned_models.get(&ProviderKind::Mock),
        Some(&vec!["mock-fast".to_owned()])
    );

    // 6. 重启 Hub 1 持久化保留；Hub 2 严格隔离。
    let token_a = hub1.token().to_owned();
    let _ = pool_a.disconnect("a").await;
    let _ = pool_b.disconnect("b").await;
    drop(inspect_store);
    hub1.shutdown_async().await;

    let mut hub1_r = Running::restart(data1.path(), token_a).await?;
    let (pool_r, _) = hub1_r.connect("r").await?;
    assert_eq!(
        prefs(&pool_r, "r").await?,
        ModelPrefs {
            last_provider: Some(ProviderKind::Mock),
            by_provider: BTreeMap::from([(ProviderKind::Mock, p_final)]),
            hidden_models: BTreeMap::from([(ProviderKind::Mock, vec!["mock-pro".into()])]),
            pinned_models: BTreeMap::from([(ProviderKind::Mock, vec!["mock-fast".into()])]),
        }
    );
    let _ = pool_r.disconnect("r").await;
    hub1_r.shutdown_async().await;

    let data2 = temp_dir()?;
    let mut hub2 = Running::boot(data2.path()).await?;
    let (pool_2, _) = hub2.connect("h2").await?;
    assert_eq!(prefs(&pool_2, "h2").await?, ModelPrefs::default());
    let _ = pool_2.disconnect("h2").await;
    hub2.shutdown_async().await;
    Ok(())
}
