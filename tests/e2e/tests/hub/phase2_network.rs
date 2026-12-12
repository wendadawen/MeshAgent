//! 第 2 阶段端到端测试：Noise XX 端到端加密、WSS 中继自动回退、公钥钉扎与 Link 权限升降级。

use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::Duration;

use crate::common::{Running, TempDir, connect, legacy_link, server_config, wait_connected};
use mesh_connector::{ConnectionState, ConnectionVia, ConnectorError, HubConnector, HubPool};
use mesh_protocol::{Command, ErrorCode, LinkLevel, PairingPayload, ProviderKind, Reply};
use mesh_server::gateway::auth::FIRST_PAIRING_FILE;
use mesh_server::start_server;
use mesh_transport::{MeshTransport, NoiseKeypair, Transport};
use mesh_wss_relay::{RelayConfig, serve as serve_relay};
use tokio::net::TcpListener;
use tokio::time::timeout;

#[tokio::test]
async fn relay_fallback_noise_pinning_and_link_permissions() -> Result<(), String> {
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

    // 2. 启动真实 Hub 并用首次配对码配对首个管理级 Link
    let dir = TempDir::create()?;
    let handle = start_server(server_config(dir.path()))
        .await
        .map_err(|e| format!("启动 Hub 失败: {e}"))?;
    let hub_node_id = handle.info.node_id.clone();
    let hub_pub_key = handle.pub_key.clone();
    let first_code = std::fs::read_to_string(dir.path().join(FIRST_PAIRING_FILE))
        .map_err(|e| format!("读取首次配对码失败: {e}"))?;

    let transport: Arc<dyn Transport> = Arc::new(MeshTransport::client());
    let admin_pool = HubPool::new(Arc::clone(&transport));
    let admin_cfg = admin_pool
        .pair(&first_code, "桌面端")
        .await
        .map_err(|e| format!("首次配对失败: {e}"))?;
    assert_eq!(admin_cfg.hub_pub_key.as_deref(), Some(hub_pub_key.as_str()));

    let mut admin_events = admin_pool.subscribe();
    admin_pool
        .connect(admin_cfg.clone())
        .await
        .map_err(|e| format!("连接 Hub 失败: {e}"))?;
    wait_connected(&admin_pool, &hub_node_id, &mut admin_events).await?;

    // 3. 动态配置 WSS 中继地址（含注册口令）并生成新 Link 配对码
    let relay_with_token = format!("ws://{relay_addr}?token=relay-secret");
    let reply = admin_pool
        .send_command(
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
        .await
        .map_err(|e| format!("设置中继地址失败: {e}"))?;
    assert!(matches!(
        reply,
        Reply::HubSettings(ref s)
            if s.relay_url.as_deref() == Some(format!("ws://{relay_addr}").as_str())
    ));

    // 旧低权限配对码请求必须被 InvalidInput 拒绝，不得静默换出平等 Admin 配对码。
    let write_code_err = admin_pool
        .send_command(
            &hub_node_id,
            Command::CreatePairingCode {
                level: LinkLevel::Write,
            },
        )
        .await
        .expect_err("请求旧版 Write 配对码必须被拒绝");
    assert!(
        matches!(write_code_err, ConnectorError::Remote(ref e) if e.code == ErrorCode::InvalidInput)
    );

    let Reply::PairingCode {
        code: mobile_code, ..
    } = admin_pool
        .send_command(
            &hub_node_id,
            Command::CreatePairingCode {
                level: LinkLevel::Admin,
            },
        )
        .await
        .map_err(|e| format!("生成配对码失败: {e}"))?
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

    let Reply::Link(mobile_info) = mobile_pool
        .send_command(&hub_node_id, Command::CurrentLink)
        .await
        .map_err(|e| format!("查询手机 Link 失败: {e}"))?
    else {
        return Err("CurrentLink 返回类型不符".into());
    };
    assert_eq!(mobile_info.level, LinkLevel::Admin);

    // 4.5 验证经 WSS 中继双向传输 > 64 KiB 大帧（覆盖 /hub 显式 unlock 放行与 RFC 6455 64 KiB 分片重组）
    let work_dir = TempDir::create()?;
    let Reply::Session(session) = mobile_pool
        .send_command(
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
                roster: None,
                idempotency_key: None,
            },
        )
        .await
        .map_err(|e| format!("经中继创建会话失败: {e}"))?
    else {
        return Err("经中继创建会话返回类型不符".into());
    };
    let large_text = "R".repeat(96 * 1024);
    let large_reply = mobile_pool
        .send_command(
            &hub_node_id,
            Command::SendMessage {
                session_id: session.id.clone(),
                text: large_text,
                images: Vec::new(),
                steer: false,
                idempotency_key: None,
            },
        )
        .await
        .map_err(|e| format!("经中继发送 96 KiB 大帧失败: {e}"))?;
    assert!(matches!(large_reply, Reply::MessageAccepted { .. }));

    // 5. 公钥钉扎防中间人校验：伪造期望公钥时连接必须被拒绝
    let fake_key = NoiseKeypair::generate()
        .map_err(|e| e.to_string())?
        .public_base64();
    let bad_pool = HubPool::new(Arc::clone(&transport));
    let mut bad_events = bad_pool.subscribe();
    let mut bad_cfg = mobile_cfg.clone();
    bad_cfg.hub_pub_key = Some(fake_key);
    bad_pool.connect(bad_cfg).await.map_err(|e| e.to_string())?;
    timeout(Duration::from_secs(5), async {
        loop {
            if let Ok(mesh_connector::HubEvent::StateChanged {
                state: ConnectionState::Disconnected { reason: Some(_) },
                ..
            }) = bad_events.recv().await
            {
                return;
            }
        }
    })
    .await
    .map_err(|_| "错误公钥未被拒绝".to_string())?;

    // 6. 新端平等、禁止降级、旧 Write 重启不静默提权、显式批准升级即时生效与自撤/最后管理端保护
    let Reply::Link(admin_info) = admin_pool
        .send_command(&hub_node_id, Command::CurrentLink)
        .await
        .map_err(|e| e.to_string())?
    else {
        return Err("查询管理员 Link 失败".into());
    };
    for target_id in [&admin_info.id, &mobile_info.id] {
        let demote_err = admin_pool
            .send_command(
                &hub_node_id,
                Command::UpdateLinkLevel {
                    link_id: target_id.clone(),
                    level: LinkLevel::Write,
                },
            )
            .await
            .expect_err("平等设备一律禁止降级为 Write");
        assert!(
            matches!(demote_err, ConnectorError::Remote(ref e) if e.code == ErrorCode::InvalidInput)
        );
    }
    let self_revoke = admin_pool
        .send_command(
            &hub_node_id,
            Command::RevokeLink {
                link_id: admin_info.id.clone(),
            },
        )
        .await
        .expect_err("禁止撤销当前正在使用的 Link");
    assert!(
        matches!(self_revoke, ConnectorError::Remote(ref e) if e.code == ErrorCode::InvalidInput)
    );
    // 撤销新配对端后只剩单个管理员，在线连接立刻失效。
    assert_eq!(
        admin_pool
            .send_command(
                &hub_node_id,
                Command::RevokeLink {
                    link_id: mobile_info.id.clone(),
                },
            )
            .await
            .map_err(|e| e.to_string())?,
        Reply::Ok
    );
    assert!(
        mobile_pool
            .send_command(&hub_node_id, Command::ListLinks)
            .await
            .is_err()
    );
    let _ = admin_pool.disconnect(&hub_node_id).await;
    let _ = mobile_pool.disconnect(&hub_node_id).await;
    handle.shutdown_async().await;
    relay_task.abort();

    // 注入历史遗留 Write 凭证后重启 Hub：升级不得静默提权，仅管理员明确批准可单向升级。
    let (legacy_info, legacy_token) =
        legacy_link::seed_legacy_write_link(dir.path(), "旧版手机").await?;
    let admin_token = admin_cfg.token.ok_or("缺少管理员凭证")?;
    let mut restarted = Running::restart(dir.path(), admin_token).await?;
    let (admin2, _) = connect(
        restarted.ws_url(),
        restarted.pub_key(),
        Some(restarted.token()),
        "hub-admin2",
    )
    .await?;
    let (legacy_pool, _) = connect(
        restarted.ws_url(),
        restarted.pub_key(),
        Some(&legacy_token),
        "hub-legacy",
    )
    .await?;
    let Reply::Link(checked_legacy) = legacy_pool
        .send_command("hub-legacy", Command::CurrentLink)
        .await
        .map_err(|e| e.to_string())?
    else {
        return Err("CurrentLink 返回类型不符".into());
    };
    assert_eq!(checked_legacy.level, LinkLevel::Write);
    for cmd in [
        Command::ListLinks,
        Command::StopHub,
        Command::UpdateLinkLevel {
            link_id: legacy_info.id.clone(),
            level: LinkLevel::Admin,
        },
    ] {
        let denied = legacy_pool
            .send_command("hub-legacy", cmd)
            .await
            .expect_err("旧版 Write 仍应被拒绝管理指令");
        assert!(matches!(denied, ConnectorError::Remote(ref e) if e.code == ErrorCode::Forbidden));
    }

    let Reply::Link(promoted) = admin2
        .send_command(
            "hub-admin2",
            Command::UpdateLinkLevel {
                link_id: legacy_info.id.clone(),
                level: LinkLevel::Admin,
            },
        )
        .await
        .map_err(|e| e.to_string())?
    else {
        return Err("提权返回类型不符".into());
    };
    assert_eq!(promoted.level, LinkLevel::Admin);
    assert!(matches!(
        legacy_pool
            .send_command("hub-legacy", Command::ListLinks)
            .await
            .map_err(|e| e.to_string())?,
        Reply::Links { .. }
    ));
    let demote_after = legacy_pool
        .send_command(
            "hub-legacy",
            Command::UpdateLinkLevel {
                link_id: admin_info.id.clone(),
                level: LinkLevel::Write,
            },
        )
        .await
        .expect_err("升级后同样禁止降级原管理员");
    assert!(
        matches!(demote_after, ConnectorError::Remote(ref e) if e.code == ErrorCode::InvalidInput)
    );
    let _ = admin2.disconnect("hub-admin2").await;
    let _ = legacy_pool.disconnect("hub-legacy").await;
    restarted.shutdown();
    Ok(())
}

#[tokio::test]
async fn delegated_models_settings_isolation_permissions_and_persistence() -> Result<(), String> {
    let dir = TempDir::create()?;
    let mut running = Running::boot(dir.path()).await?;
    let admin_token = running.token().to_owned();
    let (admin_pool, _admin_events) = connect(
        running.ws_url(),
        running.pub_key(),
        Some(&admin_token),
        "hub",
    )
    .await?;

    // 1. 全新 Hub 默认空授权，不静默放行任何模型。
    let Reply::HubSettings(initial) = admin_pool
        .send_command("hub", Command::GetHubSettings)
        .await
        .map_err(|e| format!("读取初始设置失败: {e}"))?
    else {
        return Err("GetHubSettings 返回类型不符".into());
    };
    assert!(initial.delegated_models.is_empty());

    // 2. 更新 enabled_models 与名称（省略 delegated_models）不得静默授权。
    let Reply::HubSettings(after_enabled) = admin_pool
        .send_command(
            "hub",
            Command::UpdateHubSettings {
                name: Some("协作主机".into()),
                idle_minutes: None,
                enabled_models: Some(BTreeMap::from([(
                    ProviderKind::Claude,
                    vec!["sonnet".into()],
                )])),
                delegated_models: None,
                relay_url: None,
                auto_compact: None,
            },
        )
        .await
        .map_err(|e| format!("更新启用模型失败: {e}"))?
    else {
        return Err("UpdateHubSettings 返回类型不符".into());
    };
    assert_eq!(after_enabled.name, "协作主机");
    assert_eq!(
        after_enabled.enabled_models.get(&ProviderKind::Claude),
        Some(&vec!["sonnet".to_string()])
    );
    assert!(after_enabled.delegated_models.is_empty());

    // 3. 历史读写级 Link：允许读设置，但修改 delegated_models 必须被 Forbidden 拒绝。
    let write_hub_id = "legacy-write-hub".to_owned();
    let (_, _, write_pool, _write_events) = legacy_link::connect_legacy_write_link(
        dir.path(),
        running.ws_url(),
        running.pub_key(),
        &write_hub_id,
        "旧版读写设备",
    )
    .await?;

    let forbidden = write_pool
        .send_command(
            &write_hub_id,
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
        )
        .await
        .expect_err("读写 Link 不得修改 delegated_models");
    assert!(matches!(forbidden, ConnectorError::Remote(ref e) if e.code == ErrorCode::Forbidden));

    // 4. 管理员显式授权并清洗空白/重复/空厂商桶，且不影响 enabled_models。
    let Reply::HubSettings(granted) = admin_pool
        .send_command(
            "hub",
            Command::UpdateHubSettings {
                name: None,
                idle_minutes: None,
                enabled_models: None,
                delegated_models: Some(BTreeMap::from([
                    (
                        ProviderKind::Codex,
                        vec![" gpt-5.4 ".into(), "gpt-5.4".into(), "".into()],
                    ),
                    (ProviderKind::Cursor, vec!["  ".into()]),
                ])),
                relay_url: None,
                auto_compact: None,
            },
        )
        .await
        .map_err(|e| format!("更新派工授权失败: {e}"))?
    else {
        return Err("UpdateHubSettings 返回类型不符".into());
    };
    let expected_delegated = BTreeMap::from([(ProviderKind::Codex, vec!["gpt-5.4".to_string()])]);
    assert_eq!(granted.delegated_models, expected_delegated);
    assert_eq!(granted.enabled_models, after_enabled.enabled_models);

    let Reply::HubSettings(write_seen) = write_pool
        .send_command(&write_hub_id, Command::GetHubSettings)
        .await
        .map_err(|e| format!("读写 Link 读取设置失败: {e}"))?
    else {
        return Err("GetHubSettings 返回类型不符".into());
    };
    assert_eq!(write_seen.delegated_models, expected_delegated);

    // 5. 更新其它设置（省略 delegated_models）不得重置既有派工授权。
    let Reply::HubSettings(after_idle) = admin_pool
        .send_command(
            "hub",
            Command::UpdateHubSettings {
                name: None,
                idle_minutes: Some(45),
                enabled_models: None,
                delegated_models: None,
                relay_url: None,
                auto_compact: None,
            },
        )
        .await
        .map_err(|e| format!("更新空闲时长失败: {e}"))?
    else {
        return Err("UpdateHubSettings 返回类型不符".into());
    };
    assert_eq!(after_idle.idle_minutes, 45);
    assert_eq!(after_idle.delegated_models, expected_delegated);

    // 6. 重启 Hub 后 delegated_models 与 enabled_models 均独立持久化。
    let _ = write_pool.disconnect(&write_hub_id).await;
    let _ = admin_pool.disconnect("hub").await;
    running.shutdown();

    let mut restarted = Running::restart(dir.path(), admin_token).await?;
    let (admin_pool2, _events2) = connect(
        restarted.ws_url(),
        restarted.pub_key(),
        Some(restarted.token()),
        "hub",
    )
    .await?;
    let Reply::HubSettings(reloaded) = admin_pool2
        .send_command("hub", Command::GetHubSettings)
        .await
        .map_err(|e| format!("重启后读取设置失败: {e}"))?
    else {
        return Err("GetHubSettings 返回类型不符".into());
    };
    assert_eq!(reloaded.delegated_models, expected_delegated);
    assert_eq!(reloaded.enabled_models, after_enabled.enabled_models);
    assert_eq!(reloaded.idle_minutes, 45);

    // 7. 显式传入空集合撤销全部授权，且不改变 enabled_models。
    let Reply::HubSettings(revoked) = admin_pool2
        .send_command(
            "hub",
            Command::UpdateHubSettings {
                name: None,
                idle_minutes: None,
                enabled_models: None,
                delegated_models: Some(BTreeMap::new()),
                relay_url: None,
                auto_compact: None,
            },
        )
        .await
        .map_err(|e| format!("撤销派工授权失败: {e}"))?
    else {
        return Err("UpdateHubSettings 返回类型不符".into());
    };
    assert!(revoked.delegated_models.is_empty());
    assert_eq!(revoked.enabled_models, after_enabled.enabled_models);

    let _ = admin_pool2.disconnect("hub").await;
    restarted.shutdown();
    Ok(())
}
