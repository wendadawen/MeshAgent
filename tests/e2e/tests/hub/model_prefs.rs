//! 按 Hub 与 Agent 持久化与跨端同步模型偏好：
//! 规范化落盘、跨 Link 广播、重启恢复、Hub 隔离、不改变已有会话、
//! 浏览/失败/重复提交不覆盖偏好，且不存权限/路径/草稿/密钥。

use std::collections::BTreeMap;

use crate::common::{EVENT_TIMEOUT, Running, TempDir, connect, pairing, wait_for_event};
use mesh_connector::{HubEvent, HubPool};
use mesh_protocol::{
    Command, Event, HubScope, ModelPref, ModelPrefs, ModelSelection, PermissionMode, ProviderKind,
    Reply, Session,
};
use mesh_server::storage::{SqliteStore, Store};
use tokio::sync::broadcast;

async fn rpc(pool: &HubPool, hub: &str, cmd: Command) -> Result<Reply, String> {
    pool.send_command(hub, cmd)
        .await
        .map_err(|err| format!("RPC 失败: {err}"))
}

async fn prefs(pool: &HubPool, hub: &str) -> Result<ModelPrefs, String> {
    match rpc(pool, hub, Command::GetHubSettings).await? {
        Reply::HubSettings(settings) => Ok(settings.model_prefs),
        other => Err(format!("GetHubSettings 返回异常: {other:?}")),
    }
}

async fn session_of(pool: &HubPool, hub: &str, id: &str) -> Result<Session, String> {
    match rpc(
        pool,
        hub,
        Command::GetSession {
            session_id: id.into(),
            before_seq: None,
            limit: Some(10),
        },
    )
    .await?
    {
        Reply::SessionDetail { session, .. } => Ok(*session),
        other => Err(format!("GetSession 返回异常: {other:?}")),
    }
}

async fn wait_settings(rx: &mut broadcast::Receiver<HubEvent>) -> Result<(), String> {
    wait_for_event(rx, EVENT_TIMEOUT, |env| {
        matches!(
            env.event,
            Event::HubInvalidated {
                scope: HubScope::Settings
            }
        )
    })
    .await?;
    Ok(())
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
    let data1 = TempDir::create()?;
    let project_dir = TempDir::create()?;
    let mut hub1 = Running::boot(data1.path()).await?;
    let (pool_a, _) = connect(hub1.ws_url(), hub1.pub_key(), Some(hub1.token()), "a").await?;

    let (_, _, pool_b, mut events_b) = pairing::pair_link(
        &pool_a,
        "a",
        hub1.ws_url(),
        hub1.pub_key(),
        "b",
        "e2e-phone",
    )
    .await?;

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
    let Reply::Session(s1) = rpc(
        &pool_a,
        "a",
        create_cmd(
            ProviderKind::Mock,
            pref("mock-pro", Some("low"), true, true, Some("1M")),
            Some(project_str.clone()),
            Some(PermissionMode::Auto),
            None,
        ),
    )
    .await?
    else {
        return Err("创建 S1 失败".into());
    };
    wait_settings(&mut events_b).await?;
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
    let inspect_store = SqliteStore::open(data1.path())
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
    let Reply::Session(s2) = rpc(
        &pool_a,
        "a",
        create_cmd(
            ProviderKind::Mock,
            pref("mock-fast", Some("low"), true, true, Some("1m")),
            None,
            Some(PermissionMode::Ask),
            Some("idem-s2"),
        ),
    )
    .await?
    else {
        return Err("创建 S2 失败".into());
    };
    wait_settings(&mut events_b).await?;
    let s1_now = session_of(&pool_a, "a", &s1.id).await?;
    assert_eq!(
        (
            s1_now.model.as_str(),
            s1_now.effort.as_deref(),
            s1_now.context_tier.as_deref(),
        ),
        ("mock-pro", Some("high"), Some("1m"))
    );

    let Reply::Session(_) = rpc(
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
    )
    .await?
    else {
        return Err("SetSessionModel 失败".into());
    };
    wait_settings(&mut events_b).await?;
    let p_pro_mid = pref("mock-pro", Some("medium"), false, false, Some("200k"));
    assert_eq!(
        prefs(&pool_b, "b")
            .await?
            .by_provider
            .get(&ProviderKind::Mock),
        Some(&p_pro_mid)
    );

    // 4. 幂等重放与各类失败（含同键异参冲突）均不得覆盖最新偏好。
    let Reply::Session(s2_dup) = rpc(
        &pool_a,
        "a",
        create_cmd(
            ProviderKind::Mock,
            pref("mock-fast", Some("low"), true, true, Some("1m")),
            None,
            Some(PermissionMode::Ask),
            Some("idem-s2"),
        ),
    )
    .await?
    else {
        return Err("幂等重放失败".into());
    };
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
    let Reply::Session(_) = rpc(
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
    )
    .await?
    else {
        return Err("SwitchSessionAgent 失败".into());
    };
    wait_settings(&mut events_b).await?;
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
            relay_url: None,
            auto_compact: None,
            browser_mcp_enabled: None,
        },
    )
    .await?;
    wait_settings(&mut events_b).await?;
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
    hub1.shutdown();

    let hub1_r = Running::restart(data1.path(), token_a).await?;
    let (pool_r, _) = connect(hub1_r.ws_url(), hub1_r.pub_key(), Some(hub1_r.token()), "r").await?;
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

    let data2 = TempDir::create()?;
    let hub2 = Running::boot(data2.path()).await?;
    let (pool_2, _) = connect(hub2.ws_url(), hub2.pub_key(), Some(hub2.token()), "h2").await?;
    assert_eq!(prefs(&pool_2, "h2").await?, ModelPrefs::default());
    let _ = pool_2.disconnect("h2").await;
    Ok(())
}
