//! 第 2 阶段端到端测试：Noise XX 端到端加密、WSS 中继自动回退、公钥钉扎、平等 Link、并发互撤与补齐保护。

use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::Duration;

use crate::common::{
    EVENT_TIMEOUT, Running, TempDir, connect, pairing, rpc, server_config, wait_connected,
    wait_for_event,
};
use mesh_connector::{ConnectionState, ConnectionVia, HubConnector, HubPool};
use mesh_protocol::{
    Command, ErrorCode, Event, HubSettings, PairingPayload, ProviderKind, Reply, ServerFrame,
};
use mesh_server::gateway::auth::FIRST_PAIRING_FILE;
use mesh_server::start_server;
use mesh_transport::{MeshTransport, NoiseKeypair, Transport};
use mesh_wss_relay::{RelayConfig, serve as serve_relay};
use tokio::net::TcpListener;
use tokio::time::timeout;

#[tokio::test]
async fn relay_fallback_noise_pinning_and_equal_links() -> Result<(), String> {
    // 1. 启动带口令校验的本地 WSS 盲转中继
    let relay_listener = TcpListener::bind("127.0.0.1:0")
        .await
        .map_err(|e| format!("绑定中继端口失败: {e}"))?;
    let relay_addr = relay_listener
        .local_addr()
        .map_err(|e| format!("获取中继地址失败: {e}"))?;
    let relay_task = tokio::spawn(async move {
        let _ = serve_relay(
            relay_listener,
            RelayConfig {
                token: Some("relay-secret".into()),
                trusted_proxies: Vec::new(),
            },
        )
        .await;
    });

    // 2. 启动真实 Hub 并用首次配对码配对首个 Link
    let dir = TempDir::create()?;
    let handle = start_server(server_config(dir.path()))
        .await
        .map_err(|e| format!("启动 Hub 失败: {e}"))?;
    let hub_ws_url = handle.ws_url.clone();
    let hub_node_id = handle.info.node_id.clone();
    let hub_pub_key = handle.pub_key.clone();
    let first_code = std::fs::read_to_string(dir.path().join(FIRST_PAIRING_FILE))
        .map_err(|e| format!("读取首次配对码失败: {e}"))?;

    let transport: Arc<dyn Transport> = Arc::new(MeshTransport::client());
    let desktop_pool = HubPool::new(Arc::clone(&transport));
    let desktop_cfg = desktop_pool
        .pair(&first_code, "桌面端")
        .await
        .map_err(|e| format!("首次配对失败: {e}"))?;
    assert_eq!(
        desktop_cfg.hub_pub_key.as_deref(),
        Some(hub_pub_key.as_str())
    );
    let desktop_token = desktop_cfg.token.clone().ok_or("首次配对未返回凭证")?;

    let mut desktop_events = desktop_pool.subscribe();
    desktop_pool
        .connect(desktop_cfg.clone())
        .await
        .map_err(|e| format!("连接 Hub 失败: {e}"))?;
    wait_connected(&desktop_pool, &hub_node_id, &mut desktop_events).await?;

    // 3. 动态配置 WSS 中继地址（含注册口令）并生成新 Link 配对码
    let relay_with_token = format!("ws://{relay_addr}?token=relay-secret");
    let reply = rpc(
        &desktop_pool,
        &hub_node_id,
        Command::UpdateHubSettings {
            name: None,
            idle_minutes: None,
            enabled_models: None,
            delegated_models: None,
            relay_url: Some(relay_with_token),
            auto_compact: None,
        },
    )
    .await?;
    assert!(matches!(
        reply,
        Reply::HubSettings(ref s)
            if s.relay_url.as_deref() == Some(format!("ws://{relay_addr}").as_str())
    ));

    // 已退役的带 level 配对与改级指令在线路上必须被拒绝。
    pairing::assert_retired_role_commands_rejected(
        &hub_ws_url,
        &hub_pub_key,
        &desktop_token,
        "any",
    )
    .await?;

    let Reply::PairingCode {
        code: mobile_code, ..
    } = rpc(&desktop_pool, &hub_node_id, Command::CreatePairingCode).await?
    else {
        return Err("生成配对码返回类型不符".into());
    };
    let parsed = PairingPayload::decode(&mobile_code).map_err(|e| e.to_string())?;
    assert_eq!(parsed.hub_pub_key, hub_pub_key);
    assert_eq!(
        parsed.relay_url.as_deref(),
        Some(format!("ws://{relay_addr}").as_str()),
        "配对码中必须剥离 Hub 私有中继注册口令"
    );

    // 4. 构造纯公网场景（局域网地址不可达），验证经 WSS 中继完成配对与加密通信
    let dead_port = TcpListener::bind("127.0.0.1:0")
        .await
        .map_err(|e| e.to_string())?;
    let dead_addr = dead_port.local_addr().map_err(|e| e.to_string())?;
    drop(dead_port);

    let mut relay_only_payload = parsed;
    relay_only_payload.lan_addrs = vec![dead_addr.to_string()];
    let relay_only_code = relay_only_payload.encode().map_err(|e| e.to_string())?;

    // 等待 Hub 控制通道连上中继（重试配对直到连通，最长 5 秒，无固定 sleep）
    let mobile_pool = HubPool::new(Arc::clone(&transport));
    let mobile_cfg = timeout(Duration::from_secs(5), async {
        loop {
            match mobile_pool.pair(&relay_only_code, "测试手机").await {
                Ok(cfg) => return cfg,
                Err(_) => tokio::task::yield_now().await,
            }
        }
    })
    .await
    .map_err(|_| "经 WSS 中继配对超时".to_string())?;
    let mobile_token = mobile_cfg.token.clone().ok_or("中继配对未返回凭证")?;

    let mut mobile_events = mobile_pool.subscribe();
    mobile_pool
        .connect(mobile_cfg.clone())
        .await
        .map_err(|e| format!("手机中继连接失败: {e}"))?;
    wait_connected(&mobile_pool, &hub_node_id, &mut mobile_events).await?;
    assert!(matches!(
        mobile_pool.state(&hub_node_id).await,
        Some(ConnectionState::Connected {
            via: ConnectionVia::Relay,
            ..
        })
    ));

    let Reply::Link(mobile_info) = rpc(&mobile_pool, &hub_node_id, Command::CurrentLink).await?
    else {
        return Err("CurrentLink 返回类型不符".into());
    };
    assert_eq!(mobile_info.name, "测试手机");

    // 4.5 验证经 WSS 中继双向传输 > 64 KiB 大帧（覆盖 /hub 显式 unlock 放行与 RFC 6455 64 KiB 分片重组）
    let work_dir = TempDir::create()?;
    let Reply::Session(session) = rpc(
        &mobile_pool,
        &hub_node_id,
        Command::CreateSession {
            provider: ProviderKind::Mock,
            model: None,
            effort: None,
            fast: false,
            thinking: false,
            context_tier: None,
            cwd: Some(work_dir.path().display().to_string()),
            title: Some("relay-large-frame".into()),
            permission: None,
            idempotency_key: None,
        },
    )
    .await?
    else {
        return Err("经中继创建会话返回类型不符".into());
    };
    let large_text = "R".repeat(96 * 1024);
    let large_reply = rpc(
        &mobile_pool,
        &hub_node_id,
        Command::SendMessage {
            session_id: session.id.clone(),
            text: large_text,
            images: Vec::new(),
            steer: false,
            idempotency_key: None,
        },
    )
    .await?;
    assert!(matches!(large_reply, Reply::MessageAccepted { .. }));
    wait_for_event(&mut desktop_events, EVENT_TIMEOUT, |env| {
        env.session_id.as_deref() == Some(session.id.as_str())
            && matches!(env.event, Event::TurnFinished { ok: true, .. })
    })
    .await?;

    // 5. 公钥钉扎防中间人校验：伪造期望公钥时连接必须被 HubKeyMismatch 拒绝
    let fake_key = NoiseKeypair::generate()
        .map_err(|e| e.to_string())?
        .public_base64();
    let bad_pool = HubPool::new(Arc::clone(&transport));
    let mut bad_events = bad_pool.subscribe();
    let mut bad_cfg = mobile_cfg.clone();
    bad_cfg.hub_pub_key = Some(fake_key);
    bad_pool.connect(bad_cfg).await.map_err(|e| e.to_string())?;
    pairing::wait_disconnected_code(
        &bad_pool,
        &hub_node_id,
        &mut bad_events,
        ErrorCode::HubKeyMismatch,
        true,
    )
    .await?;
    let _ = bad_pool.disconnect(&hub_node_id).await;

    // 6. 两端平等、不能自撤、并发互撤至少保留一端、落后补齐拒绝被撤销端且重启后保持生效
    let Reply::Link(desktop_info) = rpc(&desktop_pool, &hub_node_id, Command::CurrentLink).await?
    else {
        return Err("查询桌面端 Link 失败".into());
    };
    for (pool, info) in [(&desktop_pool, &desktop_info), (&mobile_pool, &mobile_info)] {
        let Reply::Links { links } = rpc(pool, &hub_node_id, Command::ListLinks).await? else {
            return Err("ListLinks 返回类型不符".into());
        };
        assert_eq!(links.len(), 2);
        assert!(matches!(
            rpc(pool, &hub_node_id, Command::CreatePairingCode).await?,
            Reply::PairingCode { .. }
        ));
        pairing::assert_remote_code(
            pool,
            &hub_node_id,
            Command::RevokeLink {
                link_id: info.id.clone(),
            },
            ErrorCode::InvalidInput,
        )
        .await?;
    }

    // 并发互撤：服务端在写锁内复核调用方，必然恰好一端成功、一端失败，至少保留一台有效设备。
    let (desktop_res, mobile_res) = tokio::join!(
        desktop_pool.send_command(
            &hub_node_id,
            Command::RevokeLink {
                link_id: mobile_info.id.clone(),
            },
        ),
        mobile_pool.send_command(
            &hub_node_id,
            Command::RevokeLink {
                link_id: desktop_info.id.clone(),
            },
        ),
    );
    let (survivor_pool, survivor_id, survivor_token, revoked_pool, revoked_events, revoked_token) =
        match (desktop_res, mobile_res) {
            (Ok(Reply::Ok), Err(_)) => (
                &desktop_pool,
                &desktop_info.id,
                &desktop_token,
                &mobile_pool,
                &mut mobile_events,
                &mobile_token,
            ),
            (Err(_), Ok(Reply::Ok)) => (
                &mobile_pool,
                &mobile_info.id,
                &mobile_token,
                &desktop_pool,
                &mut desktop_events,
                &desktop_token,
            ),
            other => return Err(format!("并发互撤应恰好一方成功、一方失败，实际: {other:?}")),
        };

    pairing::wait_disconnected_code(
        revoked_pool,
        &hub_node_id,
        revoked_events,
        ErrorCode::Unauthorized,
        false,
    )
    .await?;
    assert!(
        revoked_pool
            .send_command(&hub_node_id, Command::ListLinks)
            .await
            .is_err()
    );
    let Reply::Links { links } = rpc(survivor_pool, &hub_node_id, Command::ListLinks).await? else {
        return Err("并发互撤后 ListLinks 返回类型不符".into());
    };
    assert_eq!(links.len(), 1);
    assert_eq!(&links[0].id, survivor_id);
    pairing::assert_remote_code(
        survivor_pool,
        &hub_node_id,
        Command::RevokeLink {
            link_id: survivor_id.clone(),
        },
        ErrorCode::InvalidInput,
    )
    .await?;

    // 被撤销凭证带 since_seq 重连补齐必须直接拒绝且不泄露 Welcome/历史事件；有效端补齐完整。
    let rejected_frames =
        pairing::raw_hello_since_seq(&hub_ws_url, &hub_pub_key, Some(revoked_token), 0).await?;
    assert!(
        rejected_frames.len() == 1
            && matches!(
                rejected_frames.first(),
                Some(ServerFrame::Rejected { error }) if error.code == ErrorCode::Unauthorized
            ),
        "被撤销端重连补齐应立即被 Unauthorized 拒绝且无泄露: {rejected_frames:?}"
    );
    let unpaired_frames = pairing::raw_hello_since_seq(&hub_ws_url, &hub_pub_key, None, 0).await?;
    assert!(matches!(
        unpaired_frames.as_slice(),
        [ServerFrame::Welcome {
            latest_seq: 0,
            link: None,
            ..
        }]
    ));
    let catchup_frames =
        pairing::raw_hello_since_seq(&hub_ws_url, &hub_pub_key, Some(survivor_token), 0).await?;
    let Some(ServerFrame::Welcome { latest_seq, .. }) = catchup_frames.first() else {
        return Err(format!("有效端重连补齐缺少 Welcome: {catchup_frames:?}"));
    };
    assert!(*latest_seq > 0);
    let caught_events: Vec<_> = catchup_frames
        .iter()
        .filter_map(|f| match f {
            ServerFrame::Event { envelope } => Some(envelope.seq),
            _ => None,
        })
        .collect();
    assert_eq!(caught_events.last().copied(), Some(*latest_seq));

    let survivor_token = survivor_token.clone();
    let revoked_token = revoked_token.clone();
    let survivor_id = survivor_id.clone();
    let _ = desktop_pool.disconnect(&hub_node_id).await;
    let _ = mobile_pool.disconnect(&hub_node_id).await;
    handle.shutdown_async().await;
    relay_task.abort();

    // 重启 Hub 后撤销保持持久化：旧凭证不可登录，留存端可重新配对新平等设备。
    let mut restarted = Running::restart(dir.path(), survivor_token).await?;
    pairing::assert_connect_rejected(
        restarted.ws_url(),
        restarted.pub_key(),
        &revoked_token,
        ErrorCode::Unauthorized,
    )
    .await?;
    let (survivor2, _) = connect(
        restarted.ws_url(),
        restarted.pub_key(),
        Some(restarted.token()),
        "hub-survivor",
    )
    .await?;
    let (repaired_info, _, repaired_pool, _) = pairing::pair_link(
        &survivor2,
        "hub-survivor",
        restarted.ws_url(),
        restarted.pub_key(),
        "hub-repaired",
        "重新配对手机",
    )
    .await?;
    let Reply::Links { links } = rpc(&repaired_pool, "hub-repaired", Command::ListLinks).await?
    else {
        return Err("重新配对后 ListLinks 失败".into());
    };
    assert_eq!(links.len(), 2);
    assert!(links.iter().any(|l| l.id == survivor_id));
    assert!(links.iter().any(|l| l.id == repaired_info.id));

    let _ = survivor2.disconnect("hub-survivor").await;
    let _ = repaired_pool.disconnect("hub-repaired").await;
    restarted.shutdown();
    Ok(())
}

async fn get_settings(pool: &HubPool, hub_id: &str) -> Result<HubSettings, String> {
    match rpc(pool, hub_id, Command::GetHubSettings).await? {
        Reply::HubSettings(s) => Ok(s),
        other => Err(format!("GetHubSettings 返回类型不符: {other:?}")),
    }
}

async fn update_settings(
    pool: &HubPool,
    hub_id: &str,
    name: Option<&str>,
    idle_minutes: Option<u32>,
    enabled_models: Option<BTreeMap<ProviderKind, Vec<String>>>,
    delegated_models: Option<BTreeMap<ProviderKind, Vec<String>>>,
) -> Result<HubSettings, String> {
    let cmd = Command::UpdateHubSettings {
        name: name.map(str::to_owned),
        idle_minutes,
        enabled_models,
        delegated_models,
        relay_url: None,
        auto_compact: None,
    };
    match rpc(pool, hub_id, cmd).await? {
        Reply::HubSettings(s) => Ok(s),
        other => Err(format!("UpdateHubSettings 返回类型不符: {other:?}")),
    }
}

#[tokio::test]
async fn delegated_models_settings_isolation_permissions_and_persistence() -> Result<(), String> {
    let dir = TempDir::create()?;
    let mut running = Running::boot(dir.path()).await?;
    let admin_token = running.token().to_owned();
    let (admin_pool, _) = connect(
        running.ws_url(),
        running.pub_key(),
        Some(&admin_token),
        "hub",
    )
    .await?;

    // 1. 全新 Hub 默认空授权，更新 enabled_models（省略 delegated_models）不得静默授权。
    assert!(
        get_settings(&admin_pool, "hub")
            .await?
            .delegated_models
            .is_empty()
    );
    let enabled = BTreeMap::from([(ProviderKind::Claude, vec!["sonnet".into()])]);
    let after_enabled = update_settings(
        &admin_pool,
        "hub",
        Some("协作主机"),
        None,
        Some(enabled),
        None,
    )
    .await?;
    assert_eq!(after_enabled.name, "协作主机");
    assert_eq!(
        after_enabled.enabled_models.get(&ProviderKind::Claude),
        Some(&vec!["sonnet".to_string()])
    );
    assert!(after_enabled.delegated_models.is_empty());

    // 2. 未配对连接一律被 Unauthorized 拒绝；第二台真实配对端平等管理 delegated_models。
    pairing::assert_unpaired_unauthorized(
        running.ws_url(),
        running.pub_key(),
        [
            Command::GetHubSettings,
            Command::UpdateHubSettings {
                name: None,
                idle_minutes: None,
                enabled_models: None,
                delegated_models: Some(BTreeMap::from([(
                    ProviderKind::Codex,
                    vec!["gpt-5.4".into()],
                )])),
                relay_url: None,
                auto_compact: None,
            },
        ],
    )
    .await?;

    let peer_hub = "paired-peer-hub";
    let (peer_info, peer_token, peer_pool, mut peer_events) = pairing::pair_link(
        &admin_pool,
        "hub",
        running.ws_url(),
        running.pub_key(),
        peer_hub,
        "第二端设备",
    )
    .await?;

    // 3. 第二台已配对端显式授权并清洗空白/重复/空厂商桶，且不影响 enabled_models。
    let granted = update_settings(
        &peer_pool,
        peer_hub,
        None,
        None,
        None,
        Some(BTreeMap::from([
            (
                ProviderKind::Codex,
                vec![" gpt-5.4 ".into(), "gpt-5.4".into(), "".into()],
            ),
            (ProviderKind::Cursor, vec!["  ".into()]),
        ])),
    )
    .await?;
    let expected_delegated = BTreeMap::from([(ProviderKind::Codex, vec!["gpt-5.4".to_string()])]);
    assert_eq!(granted.delegated_models, expected_delegated);
    assert_eq!(granted.enabled_models, after_enabled.enabled_models);
    assert_eq!(
        get_settings(&admin_pool, "hub").await?.delegated_models,
        expected_delegated
    );

    // 4. 更新其它设置不得重置既有授权；第二端禁止自撤，被撤销后即刻退出且无法重连。
    let after_idle = update_settings(&admin_pool, "hub", None, Some(45), None, None).await?;
    assert_eq!(after_idle.idle_minutes, 45);
    assert_eq!(after_idle.delegated_models, expected_delegated);

    pairing::revoke_and_verify_kicked(
        &admin_pool,
        "hub",
        &peer_info.id,
        &peer_token,
        &peer_pool,
        peer_hub,
        &mut peer_events,
        running.ws_url(),
        running.pub_key(),
    )
    .await?;

    // 5. 重启 Hub 后 delegated_models、enabled_models 与撤销状态持久化；显式空集合可清空授权。
    let _ = admin_pool.disconnect("hub").await;
    running.shutdown();

    let mut restarted = Running::restart(dir.path(), admin_token).await?;
    pairing::assert_connect_rejected(
        restarted.ws_url(),
        restarted.pub_key(),
        &peer_token,
        ErrorCode::Unauthorized,
    )
    .await?;
    let (admin_pool2, _) = connect(
        restarted.ws_url(),
        restarted.pub_key(),
        Some(restarted.token()),
        "hub",
    )
    .await?;
    let reloaded = get_settings(&admin_pool2, "hub").await?;
    assert_eq!(reloaded.delegated_models, expected_delegated);
    assert_eq!(reloaded.enabled_models, after_enabled.enabled_models);
    assert_eq!(reloaded.idle_minutes, 45);

    let revoked =
        update_settings(&admin_pool2, "hub", None, None, None, Some(BTreeMap::new())).await?;
    assert!(revoked.delegated_models.is_empty());
    assert_eq!(revoked.enabled_models, after_enabled.enabled_models);

    let _ = admin_pool2.disconnect("hub").await;
    restarted.shutdown();
    Ok(())
}
