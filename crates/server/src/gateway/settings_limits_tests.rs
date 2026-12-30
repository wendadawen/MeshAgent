//! `settings` 列表长度与模型偏好字段边界单测。

use super::*;

#[test]
fn validate_model_list_map_rejects_oversized_raw_list_and_control_whitespace() {
    let empties = vec![String::new(); MAX_RAW_MODEL_LIST_LEN + 1];
    let err = validate_model_list_map(
        "派工授权模型",
        BTreeMap::from([(ProviderKind::Mock, empties)]),
    )
    .expect_err("超长原始空串列表必须在去重前被拦截");
    assert!(matches!(err, SettingsError::Invalid(_)));

    let padded = format!("{}mock-fast", " ".repeat(MAX_MODEL_NAME_CHARS * 4 + 65));
    for bad in [
        "\tmock-fast",
        "mock-fast\r\n",
        "\u{0085}mock-fast",
        padded.as_str(),
    ] {
        let err = validate_model_list_map(
            "派工授权模型",
            BTreeMap::from([(ProviderKind::Mock, vec![bad.to_owned()])]),
        )
        .expect_err("首尾控制空白与超长原始模型名必须在 trim 前被拒绝");
        assert!(matches!(err, SettingsError::Invalid(_)), "bad={bad:?}");
    }

    let dups = vec!["mock-fast".to_owned(); MAX_RAW_MODEL_LIST_LEN];
    let ok = validate_model_list_map("派工授权模型", BTreeMap::from([(ProviderKind::Mock, dups)]))
        .expect("上限内重复列表去重后应正常通过");
    assert_eq!(ok.get(&ProviderKind::Mock).map(Vec::len), Some(1));
}

#[test]
fn clean_model_pref_rejects_oversized_and_forbidden_chars() {
    let mk = |model: String, effort: Option<&str>, tier: Option<&str>| ModelPref {
        model,
        effort: effort.map(str::to_owned),
        fast: false,
        thinking: false,
        context_tier: tier.map(str::to_owned),
    };
    assert!(clean_model_pref(mk("m".repeat(MAX_MODEL_NAME_CHARS + 1), None, None)).is_none());
    assert!(clean_model_pref(mk("mock\u{202E}fast".into(), None, None)).is_none());
    assert!(clean_model_pref(mk("mock\u{200B}fast".into(), None, None)).is_none());
    let cleaned = clean_model_pref(mk(
        " mock-fast ".into(),
        Some("high\u{200B}"),
        Some(&"x".repeat(MAX_MODEL_NAME_CHARS + 1)),
    ))
    .expect("合法模型名应保留，非法 effort/context_tier 应剥离");
    assert_eq!(cleaned.model, "mock-fast");
    assert_eq!(cleaned.effort, None);
    assert_eq!(cleaned.context_tier, None);
    assert!(clean_model_pref(mk("\tmock-fast".into(), None, None)).is_none());
    assert!(clean_model_pref(mk("mock-fast\r\n".into(), None, None)).is_none());
    assert!(clean_model_pref(mk("\u{2028}mock-fast".into(), None, None)).is_none());
    let padded_name = format!("{}Hub", " ".repeat(NAME_MAX_CHARS * 4 + 65));
    for bad_node in [
        "\tHub",
        "Hub\r\n",
        "\u{0085}Hub",
        "\u{2029}Hub",
        padded_name.as_str(),
    ] {
        assert!(
            crate::ServerConfig::normalize_node_name(bad_node).is_err(),
            "{bad_node:?}"
        );
    }
}

#[tokio::test]
async fn relay_update_preserves_token_across_leading_zero_ports_and_ipv6_forms()
-> Result<(), Box<dyn std::error::Error>> {
    for (stored, submitted) in [
        (
            "wss://relay.example.com:0443/ws?token=secret",
            "wss://relay.example.com/ws",
        ),
        ("ws://[::1]:0080/ws?token=secret", "ws://[::1]/ws"),
        (
            "ws://[0:0:0:0:0:0:0:1]:0080/ws?token=secret",
            "ws://[::1]/ws",
        ),
        (
            "wss://relay.example.com:08443/ws?token=secret",
            "wss://relay.example.com:8443/ws",
        ),
    ] {
        assert_eq!(
            normalize_relay_base_for_compare(stored),
            normalize_relay_base_for_compare(submitted),
            "基址规范化必须等价: {stored} vs {submitted}"
        );
        let store = Arc::new(SqliteStore::open_in_memory().await?);
        store.set_meta(RELAY_URL_KEY, stored).await?;
        let service = SettingsService::load(Arc::clone(&store), "Hub".into()).await?;
        let updated = service
            .update(SettingsPatch {
                relay_url: Some(submitted.to_owned()),
                ..Default::default()
            })
            .await?
            .settings;
        assert_eq!(updated.relay_url.as_deref(), Some(stored));
        assert_eq!(
            store.get_meta(RELAY_URL_KEY).await?.as_deref(),
            Some(stored)
        );
    }
    Ok(())
}

#[tokio::test]
async fn max_running_children_defaults_validates_persists_and_syncs_sessions()
-> Result<(), Box<dyn std::error::Error>> {
    let (_dir, state) = crate::gateway::tests::test_app_state().await?;
    assert_eq!(
        state.settings.get().await.max_running_children,
        DEFAULT_MAX_RUNNING_CHILDREN
    );
    assert_eq!(
        state.sessions.max_running_children(),
        DEFAULT_MAX_RUNNING_CHILDREN as usize
    );

    for bad in [0, MAX_RUNNING_CHILDREN_LIMIT + 1] {
        let err = apply(
            &state,
            SettingsPatch {
                max_running_children: Some(bad),
                ..Default::default()
            },
        )
        .await
        .expect_err("越界子代理并发上限必须被拒");
        assert!(matches!(err, SettingsError::Invalid(_)), "bad={bad}");
    }
    assert_eq!(
        state.settings.get().await.max_running_children,
        DEFAULT_MAX_RUNNING_CHILDREN
    );

    let updated = apply(
        &state,
        SettingsPatch {
            max_running_children: Some(64),
            ..Default::default()
        },
    )
    .await?;
    assert_eq!(updated.max_running_children, 64);
    assert_eq!(state.sessions.max_running_children(), 64);
    assert_eq!(
        state
            .store
            .get_meta(MAX_RUNNING_CHILDREN_KEY)
            .await?
            .as_deref(),
        Some("64")
    );

    // 重载读取应持久化；库中损坏值（0 或超上限）自动回退或钳位。
    let reloaded = SettingsService::load(Arc::clone(&state.store), "Hub".into()).await?;
    assert_eq!(reloaded.get().await.max_running_children, 64);

    state.store.set_meta(MAX_RUNNING_CHILDREN_KEY, "0").await?;
    let zero_fallback = SettingsService::load(Arc::clone(&state.store), "Hub".into()).await?;
    assert_eq!(
        zero_fallback.get().await.max_running_children,
        DEFAULT_MAX_RUNNING_CHILDREN
    );

    state
        .store
        .set_meta(MAX_RUNNING_CHILDREN_KEY, "999")
        .await?;
    let clamped = SettingsService::load(Arc::clone(&state.store), "Hub".into()).await?;
    assert_eq!(
        clamped.get().await.max_running_children,
        MAX_RUNNING_CHILDREN_LIMIT
    );
    Ok(())
}
