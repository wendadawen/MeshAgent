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
