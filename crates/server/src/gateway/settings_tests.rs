use super::*;

type TestResult = Result<(), Box<dyn std::error::Error>>;

async fn memory_store() -> Result<Arc<SqliteStore>, StoreError> {
    Ok(Arc::new(SqliteStore::open_in_memory().await?))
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

#[tokio::test]
async fn concurrent_renames_publish_discovery_in_commit_order() -> TestResult {
    let (_dir, state) = crate::gateway::tests::test_app_state().await?;
    let mut committed = state.settings.subscribe_relay();
    let blocked = state.discovery.write_lock.lock().await;
    let first = apply(
        &state,
        SettingsPatch {
            name: Some("先提交".into()),
            relay_url: Some("wss://relay.example.com".into()),
            ..Default::default()
        },
    );
    let second = async {
        committed.changed().await?;
        assert_eq!(state.settings.get().await.name, "先提交");
        assert!(state.settings.update_lock.try_lock().is_err());
        let next = apply(
            &state,
            SettingsPatch {
                name: Some("后提交".into()),
                ..Default::default()
            },
        );
        let (result, ()) = tokio::join!(biased; next, async { drop(blocked) });
        Ok::<_, Box<dyn std::error::Error>>(result?)
    };
    let (a, b) = tokio::time::timeout(std::time::Duration::from_secs(3), async {
        tokio::join!(first, second)
    })
    .await?;
    assert_eq!(a?.name, "先提交");
    assert_eq!(b?.name, "后提交");
    let file: serde_json::Value =
        serde_json::from_slice(&tokio::fs::read(&state.discovery.path).await?)?;
    assert_eq!(file["node_name"], "后提交");
    assert_eq!(state.settings.get().await.name, "后提交");
    assert_eq!(
        state.store.get_meta(NAME_KEY).await?.as_deref(),
        Some("后提交")
    );
    Ok(())
}

#[tokio::test]
async fn persists_and_validates_hub_settings() -> TestResult {
    let store = memory_store().await?;
    let service = SettingsService::load(Arc::clone(&store), "MacBook".into()).await?;
    let initial = service.get().await;
    assert_eq!(initial.name, "MacBook");
    assert_eq!(initial.idle_minutes, DEFAULT_IDLE_MINUTES);
    assert!(initial.delegated_models.is_empty());
    assert!(initial.browser_mcp_enabled);

    let outcome = service
        .update(SettingsPatch {
            name: Some("  工作站 ".into()),
            idle_minutes: Some(0),
            hidden_models: Some(BTreeMap::from([(
                ProviderKind::Agy,
                vec![
                    " gemini-2.5-pro ".into(),
                    "gemini-2.5-pro".into(),
                    "claude-sonnet-4".into(),
                ],
            )])),
            relay_url: Some("wss://relay.example.com".into()),
            auto_compact: Some(BTreeMap::from([
                (ProviderKind::Claude, "off".into()),
                (ProviderKind::Codex, "900K".into()),
            ])),
            browser_mcp_enabled: Some(false),
            ..Default::default()
        })
        .await?;
    let updated = outcome.settings;
    assert_eq!(updated.name, "工作站");
    assert_eq!(updated.idle_minutes, 0);
    assert!(!updated.browser_mcp_enabled);
    assert!(outcome.browser_mcp_changed);
    assert_eq!(
        updated.relay_url.as_deref(),
        Some("wss://relay.example.com")
    );
    assert_eq!(
        updated.model_prefs.hidden_models.get(&ProviderKind::Agy),
        Some(&vec![
            "gemini-2.5-pro".to_string(),
            "claude-sonnet-4".to_string()
        ])
    );
    assert!(updated.delegated_models.is_empty());
    assert_eq!(
        updated
            .auto_compact
            .get(&ProviderKind::Claude)
            .map(String::as_str),
        Some("off")
    );
    assert_eq!(
        updated
            .auto_compact
            .get(&ProviderKind::Codex)
            .map(String::as_str),
        Some("900000")
    );
    assert_eq!(outcome.changed_auto_compact.len(), 2);

    for invalid in [
        SettingsPatch {
            auto_compact: Some(BTreeMap::from([(ProviderKind::Agy, "80%".into())])),
            ..Default::default()
        },
        SettingsPatch {
            name: Some("   ".into()),
            ..Default::default()
        },
        SettingsPatch {
            idle_minutes: Some(IDLE_MAX_MINUTES + 1),
            ..Default::default()
        },
        SettingsPatch {
            relay_url: Some("https://invalid".into()),
            ..Default::default()
        },
        SettingsPatch {
            auto_compact: Some(BTreeMap::from([(ProviderKind::Agy, "off".into())])),
            ..Default::default()
        },
    ] {
        assert!(service.update(invalid).await.is_err());
    }
    assert_eq!(service.get().await, updated);
    assert_eq!(
        SettingsService::load(store, "MacBook".into())
            .await?
            .get()
            .await,
        updated
    );
    Ok(())
}

#[tokio::test]
async fn delegated_models_isolated_persisted_and_revoked() -> TestResult {
    let store = memory_store().await?;
    store
        .set_meta(DELEGATED_MODELS_KEY, "{invalid-json")
        .await?;
    let service = SettingsService::load(Arc::clone(&store), "Hub".into()).await?;
    assert!(service.get().await.delegated_models.is_empty());

    let granted = service
        .update(SettingsPatch {
            delegated_models: Some(BTreeMap::from([
                (
                    ProviderKind::Codex,
                    vec![" gpt-5.4 ".into(), "gpt-5.4".into(), "  ".into()],
                ),
                (ProviderKind::Agy, vec![" ".into()]),
            ])),
            ..Default::default()
        })
        .await?
        .settings;
    assert_eq!(
        granted.delegated_models,
        BTreeMap::from([(ProviderKind::Codex, vec!["gpt-5.4".to_string()])])
    );

    let after_other = service
        .update(SettingsPatch {
            name: Some("新名称".into()),
            idle_minutes: Some(30),
            hidden_models: Some(BTreeMap::from([(
                ProviderKind::Claude,
                vec!["opus".into()],
            )])),
            ..Default::default()
        })
        .await?
        .settings;
    assert_eq!(after_other.delegated_models, granted.delegated_models);
    assert_eq!(
        after_other.model_prefs.hidden_models,
        BTreeMap::from([(ProviderKind::Claude, vec!["opus".to_string()])])
    );

    assert!(
        service
            .update(SettingsPatch {
                name: Some("   ".into()),
                delegated_models: Some(BTreeMap::from([(
                    ProviderKind::Claude,
                    vec!["sonnet".into()],
                )])),
                ..Default::default()
            })
            .await
            .is_err()
    );
    assert_eq!(
        service.get().await.delegated_models,
        granted.delegated_models
    );

    let reloaded = SettingsService::load(Arc::clone(&store), "Hub".into()).await?;
    assert_eq!(reloaded.get().await, after_other);

    let revoked = reloaded
        .update(SettingsPatch {
            delegated_models: Some(BTreeMap::new()),
            ..Default::default()
        })
        .await?
        .settings;
    assert!(revoked.delegated_models.is_empty());
    assert_eq!(
        revoked.model_prefs.hidden_models,
        after_other.model_prefs.hidden_models
    );

    let after_revoke = SettingsService::load(store, "Hub".into()).await?;
    assert!(after_revoke.get().await.delegated_models.is_empty());
    assert_eq!(
        after_revoke.get().await.model_prefs.hidden_models,
        after_other.model_prefs.hidden_models
    );
    Ok(())
}

#[tokio::test]
async fn model_prefs_load_legacy_persist_by_provider_and_survive_settings_update() -> TestResult {
    let store = memory_store().await?;
    store.set_meta(MODEL_PREFS_KEY, "{broken-json").await?;
    let service = SettingsService::load(Arc::clone(&store), "Hub".into()).await?;
    assert_eq!(service.get().await.model_prefs, ModelPrefs::default());

    let claude_pref = pref("sonnet", Some("high"), false, true, Some("1m"));
    assert!(
        service
            .record_model_pref(
                ProviderKind::Claude,
                pref(" sonnet ", Some(" high "), false, true, Some(" 1M ")),
            )
            .await?
    );
    assert!(
        !service
            .record_model_pref(ProviderKind::Claude, claude_pref.clone())
            .await?
    );
    assert!(
        service
            .record_model_pref(
                ProviderKind::Codex,
                pref("gpt-5.4", Some("  "), true, false, None),
            )
            .await?
    );
    assert!(
        service
            .record_model_pref(ProviderKind::Agy, pref("   ", None, false, false, None))
            .await
            .is_err()
    );

    let after_update = service
        .update(SettingsPatch {
            name: Some("新名称".into()),
            idle_minutes: Some(20),
            ..Default::default()
        })
        .await?
        .settings;
    let expected = ModelPrefs {
        last_provider: Some(ProviderKind::Codex),
        by_provider: BTreeMap::from([
            (ProviderKind::Claude, claude_pref),
            (
                ProviderKind::Codex,
                pref("gpt-5.4", None, true, false, None),
            ),
        ]),
        hidden_models: BTreeMap::new(),
        pinned_models: BTreeMap::new(),
    };
    assert_eq!(after_update.model_prefs, expected);
    assert_eq!(
        SettingsService::load(Arc::clone(&store), "Hub".into())
            .await?
            .get()
            .await
            .model_prefs,
        expected
    );

    // 置顶列表与隐藏列表在后续 record_model_pref 后完整保留。
    let vis = service
        .update(SettingsPatch {
            hidden_models: Some(BTreeMap::from([(
                ProviderKind::Claude,
                vec![" haiku ".into(), "haiku".into(), "".into()],
            )])),
            pinned_models: Some(BTreeMap::from([(
                ProviderKind::Claude,
                vec!["sonnet".into(), " opus ".into(), "sonnet".into()],
            )])),
            ..Default::default()
        })
        .await?
        .settings;
    assert_eq!(
        vis.model_prefs.pinned_models,
        BTreeMap::from([(
            ProviderKind::Claude,
            vec!["sonnet".to_owned(), "opus".to_owned()]
        )])
    );
    let _ = service
        .record_model_pref(ProviderKind::Claude, pref("opus", None, false, false, None))
        .await?;
    let reloaded = SettingsService::load(store, "Hub".into())
        .await?
        .get()
        .await
        .model_prefs;
    assert_eq!(
        reloaded.hidden_models.get(&ProviderKind::Claude),
        Some(&vec!["haiku".to_owned()])
    );
    assert_eq!(
        reloaded.pinned_models.get(&ProviderKind::Claude),
        Some(&vec!["sonnet".to_owned(), "opus".to_owned()])
    );
    Ok(())
}

#[tokio::test]
async fn disabling_browser_mcp_immediately_revokes_cdp_proxy_tokens() -> TestResult {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    let (_dir, base) = crate::gateway::tests::test_app_state().await?;
    let proxy = crate::workspace::WebCdpProxy::start(base.web_preview.clone()).await?;
    let state = Arc::new(AppState {
        sessions: Arc::clone(&base.sessions),
        fs: Arc::clone(&base.fs),
        git: Arc::clone(&base.git),
        web_preview: base.web_preview.clone(),
        web_proxy: Some(Arc::clone(&proxy)),
        bg_tasks: Arc::clone(&base.bg_tasks),
        bg_mcp: Arc::clone(&base.bg_mcp),
        ephemeral_tx: base.ephemeral_tx.clone(),
        providers: Arc::clone(&base.providers),
        auth: Arc::clone(&base.auth),
        store: Arc::clone(&base.store),
        settings: SettingsService::load(Arc::clone(&base.store), "TestHub".into()).await?,
        discovery: crate::gateway::Discovery::new(crate::gateway::DiscoveryMeta {
            path: base.discovery.path.clone(),
            ws_url: "ws://127.0.0.1:0".into(),
            listen_addr: "127.0.0.1:0".into(),
            node_id: base.meta.node_id.clone(),
            pub_key: base.auth.pub_key_base64(),
            pid: std::process::id(),
            version: base.meta.version.clone(),
            embedded: false,
        }),
        meta: crate::gateway::ServerMeta {
            node_id: base.meta.node_id.clone(),
            version: base.meta.version.clone(),
            platform: base.meta.platform.clone(),
            data_dir: base.meta.data_dir.clone(),
            log_path: base.meta.log_path.clone(),
        },
        listen_addr: base.listen_addr.clone(),
        stop_request: Arc::clone(&base.stop_request),
        pre_hello_conns: Arc::new(tokio::sync::Semaphore::new(8)),
        unauth_conns: Arc::new(tokio::sync::Semaphore::new(8)),
        shutdown_rx: base.shutdown_rx.clone(),
        idempotency: Arc::clone(&base.idempotency),
        detached_tasks: Arc::clone(&base.detached_tasks),
        archive_locks: crate::util::KeyedLocks::default(),
        focus: crate::gateway::focus::FocusRegistry::default(),
        desktop_browser_conn: std::sync::Mutex::new(None),
        visible_latest_cache: tokio::sync::Mutex::new(None),
        lan_addrs: crate::gateway::LanAddrsSnapshot::default(),
        on_session_unarchived: None,
    });

    let data_path = std::path::Path::new(&state.meta.data_dir);
    let mcp = proxy
        .mcp_for_owner("sess-1", data_path)
        .ok_or("签发 browser MCP 令牌失败")?;
    let token_file = mcp
        .env
        .iter()
        .find(|(k, _)| k == "MESH_BROWSER_CDP_TOKEN_FILE")
        .map(|(_, v)| std::path::PathBuf::from(v))
        .ok_or("缺少令牌文件路径")?;
    assert!(token_file.is_file());

    let ep = proxy.endpoint_for_owner("sess-1");
    let uri: tokio_tungstenite::tungstenite::http::Uri = ep.parse()?;
    let proxy_port = uri.port_u16().ok_or("缺少代理端口")?;
    let token = uri.path().trim_matches('/').to_owned();

    // 关闭 browser_mcp_enabled：已落盘令牌文件必须立即删除，已签发口令访问 HTTP 必须立即 403。
    let updated = apply(
        &state,
        SettingsPatch {
            browser_mcp_enabled: Some(false),
            ..Default::default()
        },
    )
    .await?;
    assert!(!updated.browser_mcp_enabled);
    assert!(!token_file.exists(), "关闭开关后必须立即回收落盘令牌文件");

    let mut sock = tokio::net::TcpStream::connect(("127.0.0.1", proxy_port)).await?;
    sock.write_all(
        format!("GET /{token}/json/list HTTP/1.1\r\nHost: 127.0.0.1\r\n\r\n").as_bytes(),
    )
    .await?;
    let mut resp = String::new();
    let _ = tokio::time::timeout(
        std::time::Duration::from_secs(2),
        sock.read_to_string(&mut resp),
    )
    .await;
    assert!(
        resp.starts_with("HTTP/1.1 403"),
        "吊销后访问必须返回 403: {resp}"
    );

    proxy.shutdown_handle().notify_waiters();
    Ok(())
}

#[tokio::test]
async fn settings_validate_names_relay_base_model_lists_and_clamp_loaded_idle() -> TestResult {
    let store = memory_store().await?;
    store.set_meta(IDLE_KEY, &u32::MAX.to_string()).await?;
    let service = SettingsService::load(Arc::clone(&store), "Hub".into()).await?;
    assert_eq!(service.get().await.idle_minutes, IDLE_MAX_MINUTES);

    for bad_name in ["a\0b", "a\x1bb", "a\u{202E}b", "\u{200B}"] {
        assert!(crate::ServerConfig::normalize_node_name(bad_name).is_err());
    }

    // 大小写 host、空查询 `?`、默认端口 `:443` 均不得误清空已存 ?token=。
    let _ = service
        .update(SettingsPatch {
            relay_url: Some("wss://relay.example.com/ws?token=secret".into()),
            ..Default::default()
        })
        .await?;
    for redacted in [
        "wss://RELAY.EXAMPLE.COM/ws",
        "wss://relay.example.com/ws?",
        "wss://relay.example.com:443/ws",
    ] {
        let updated = service
            .update(SettingsPatch {
                relay_url: Some(redacted.into()),
                ..Default::default()
            })
            .await?
            .settings;
        assert_eq!(
            updated.relay_url.as_deref(),
            Some("wss://relay.example.com/ws?token=secret"),
            "{redacted} 不得清空已存口令"
        );
    }

    // hidden ∩ pinned 与控制符模型名必须被拒。
    assert!(
        service
            .update(SettingsPatch {
                hidden_models: Some(BTreeMap::from([(ProviderKind::Mock, vec!["m1".into()],)])),
                pinned_models: Some(BTreeMap::from([(ProviderKind::Mock, vec!["m1".into()],)])),
                ..Default::default()
            })
            .await
            .is_err()
    );
    assert!(
        service
            .update(SettingsPatch {
                delegated_models: Some(BTreeMap::from([(
                    ProviderKind::Mock,
                    vec!["bad\u{202E}model".into()],
                )])),
                ..Default::default()
            })
            .await
            .is_err()
    );
    Ok(())
}

#[tokio::test]
async fn partial_update_does_not_freeze_untouched_default_hub_name() -> TestResult {
    let store = memory_store().await?;
    let service = SettingsService::load(Arc::clone(&store), "OldMac".into()).await?;
    let updated = service
        .update(SettingsPatch {
            idle_minutes: Some(45),
            ..Default::default()
        })
        .await?
        .settings;
    assert_eq!(updated.name, "OldMac");
    assert_eq!(updated.idle_minutes, 45);
    assert_eq!(store.get_meta(NAME_KEY).await?, None);
    assert_eq!(store.get_meta(DELEGATED_MODELS_KEY).await?, None);
    assert_eq!(store.get_meta(RELAY_URL_KEY).await?, None);
    assert_eq!(store.get_meta(AUTO_COMPACT_KEY).await?, None);
    assert_eq!(store.get_meta(BROWSER_MCP_KEY).await?, None);
    assert_eq!(store.get_meta(IDLE_KEY).await?.as_deref(), Some("45"));

    let reloaded = SettingsService::load(Arc::clone(&store), "NewMac".into()).await?;
    assert_eq!(reloaded.get().await.name, "NewMac");
    assert_eq!(reloaded.get().await.idle_minutes, 45);

    // 显式传 name（即便与默认电脑名相同）时应落盘锁定。
    let _ = reloaded
        .update(SettingsPatch {
            name: Some("NewMac".into()),
            ..Default::default()
        })
        .await?;
    assert_eq!(store.get_meta(NAME_KEY).await?.as_deref(), Some("NewMac"));
    Ok(())
}

#[tokio::test]
async fn apply_as_preserves_unauthorized_and_strips_raw_sqlite_errors() -> TestResult {
    use mesh_protocol::{ErrorCode, ErrorPayload};
    let (_dir, state) = crate::gateway::tests::test_app_state().await?;
    let err = apply_as(
        &state,
        Some("revoked-link-id"),
        SettingsPatch {
            idle_minutes: Some(15),
            ..Default::default()
        },
    )
    .await
    .err()
    .ok_or("已撤销 Link 必须被拒")?;
    let payload = ErrorPayload::from(err);
    assert_eq!(payload.code, ErrorCode::Unauthorized);

    let auth_db_err = SettingsError::Auth(AuthError::Storage("sqlite locked: links".into()));
    assert!(!auth_db_err.to_string().contains("sqlite"));
    let auth_payload = ErrorPayload::from(auth_db_err);
    assert_eq!(auth_payload.code, ErrorCode::Storage);
    assert!(auth_payload.detail.is_empty());

    let store_err = SettingsError::Storage(StoreError::Query("database is locked".into()));
    assert!(!store_err.to_string().contains("database"));
    let store_payload = ErrorPayload::from(store_err);
    assert_eq!(store_payload.code, ErrorCode::Storage);
    assert!(store_payload.detail.is_empty());
    Ok(())
}
