use super::*;
use serde_json::json;

#[test]
fn parses_auth_status_and_stream_rate_limits() {
    let oauth = parse_auth_status(
        r#"{"loggedIn":true,"authMethod":"oauth_token","configDirectory":"/tmp/.claude"}"#,
    )
    .expect("有效登录 JSON");
    assert!(oauth.logged_in);
    assert!(!oauth.is_api_key);
    assert_eq!(oauth.plan_label.as_deref(), Some("Claude 订阅"));
    let api_key =
        parse_auth_status(r#"{"loggedIn":true,"authMethod":"api_key"}"#).expect("API 密钥 JSON");
    assert!(api_key.logged_in && api_key.is_api_key);
    assert_eq!(api_key.plan_label.as_deref(), Some("API 密钥"));
    assert_eq!(
        parse_auth_status(r#"{"loggedIn":false}"#),
        Some(AuthStatus {
            logged_in: false,
            plan_label: None,
            is_api_key: false,
        })
    );
    assert_eq!(parse_auth_status("not json"), None);
    assert_eq!(parse_auth_status(r#"{"authMethod":"oauth_token"}"#), None);

    let buckets = parse_claude_rate_limits_with_overage(
        &json!({
            "rate_limits": {
                "five_hour": { "used_percentage": 23.5, "resets_at": 1738425600 },
                "seven_day": { "used_percentage": 41.2, "resets_at": 1738857600 }
            }
        }),
        None,
    );
    assert_eq!(buckets.len(), 2);
    assert_eq!(buckets[0].id.as_deref(), Some("five_hour"));
    assert_eq!(buckets[0].scope.as_deref(), Some("global"));
    assert_eq!(buckets[0].window_duration_mins, Some(300));
    assert_eq!(buckets[0].label, "5 小时");
    assert_eq!(buckets[0].remaining_percent, Some(77));
    assert_eq!(buckets[0].resets_at, Some(1_738_425_600_000));
    assert_eq!(buckets[1].id.as_deref(), Some("seven_day"));
    assert_eq!(buckets[1].window_duration_mins, Some(10_080));
    assert_eq!(buckets[1].remaining_percent, Some(59));
}

#[test]
fn auth_probe_clears_cache_only_on_explicit_logout_and_keeps_model_buckets() {
    let future_sec = chrono::Utc::now().timestamp() + 3600;
    let cache = ClaudeQuotaCache::default();
    cache.record_msg(&json!({
        "type": "rate_limit_event",
        "rate_limit_info": { "rateLimitType": "seven_day", "utilization": 0.2, "resetsAt": future_sec }
    }));
    cache.record_msg(&json!({
        "type": "rate_limit_event",
        "rate_limit_info": { "rateLimitType": "seven_day_sonnet", "utilization": 0.4, "resetsAt": future_sec }
    }));
    cache.record_msg(&json!({
        "type": "rate_limit_event",
        "rate_limit_info": { "rateLimitType": "seven_day_opus", "utilization": 0.7, "resetsAt": future_sec }
    }));

    // JSON 解析失败绝不误清有效缓存，并向注册表上报瞬态失败。
    let (malformed, skip_bad) = apply_auth_probe(&cache, Some((true, "warning: updating cli")));
    assert!(!malformed.logged_in);
    assert!(malformed.transient_failure);
    assert!(!malformed.confirmed_logged_out);
    assert!(malformed.buckets.is_empty());
    assert!(skip_bad);

    let (logged, skip_oauth) = apply_auth_probe(
        &cache,
        Some((true, r#"{"loggedIn":true,"subscriptionType":"Max"}"#)),
    );
    assert!(logged.logged_in);
    assert!(!skip_oauth);
    assert_eq!(logged.plan_label.as_deref(), Some("Max"));
    let labels: Vec<(&str, Option<&str>, Option<u8>)> = logged
        .buckets
        .iter()
        .map(|b| (b.label.as_str(), b.scope.as_deref(), b.remaining_percent))
        .collect();
    assert_eq!(
        labels,
        vec![
            ("7 天", Some("global"), Some(80)),
            ("7 天 (Sonnet)", Some("sonnet"), Some(60)),
            ("7 天 (Opus)", Some("opus"), Some(30)),
        ]
    );

    // api_key 模式直接跳过 get_usage 探针并清空残留订阅桶，防止冷启误判未登录或瞬态失败。
    let (api_snap, skip_api) = apply_auth_probe(
        &cache,
        Some((true, r#"{"loggedIn":true,"authMethod":"api_key"}"#)),
    );
    assert!(api_snap.logged_in && skip_api && !api_snap.transient_failure);
    assert_eq!(api_snap.plan_label.as_deref(), Some("API 密钥"));
    assert!(api_snap.buckets.is_empty());

    // 即使命令返回非零退出码，只要 JSON 明确声明 loggedIn: false，必须清空缓存。
    cache.record_msg(&json!({
        "type": "rate_limit_event",
        "rate_limit_info": { "rateLimitType": "seven_day", "utilization": 0.2, "resetsAt": future_sec }
    }));
    let (logged_out, skip_out) = apply_auth_probe(&cache, Some((false, r#"{"loggedIn":false}"#)));
    assert!(!logged_out.logged_in);
    assert!(logged_out.confirmed_logged_out);
    assert!(!logged_out.transient_failure);
    assert!(skip_out);
    assert!(logged_out.buckets.is_empty());
    assert!(cache.snapshot_with_timestamp(true).0.is_empty());
}

#[test]
fn overage_slug_deduplicates_with_get_usage_and_clears_on_none() {
    let future_sec = chrono::Utc::now().timestamp() + 3600;
    let cache = ClaudeQuotaCache::default();
    cache.set_overage_name(Some("Sonnet 4.5 (Beta)".into()));
    let (usage_buckets, overage) = crate::claude::usage::parse_get_usage_response(&json!({
        "subtype": "success",
        "response": {
            "rate_limits": {
                "model_scoped": [
                    { "display_name": "Sonnet 4.5 (Beta)", "utilization": 20.0, "resets_at": future_sec }
                ]
            }
        }
    }));
    assert_eq!(overage.as_deref(), Some("Sonnet 4.5 (Beta)"));
    cache.record_buckets(usage_buckets);
    cache.record_msg(&json!({
        "type": "rate_limit_event",
        "rate_limit_info": {
            "rateLimitType": "seven_day_overage_included",
            "utilization": 0.4,
            "resetsAt": future_sec
        }
    }));
    let buckets = cache.snapshot_with_timestamp(true).0;
    assert_eq!(buckets.len(), 1);
    assert_eq!(buckets[0].id.as_deref(), Some("seven_day_sonnet_4_5_beta"));
    assert_eq!(buckets[0].remaining_percent, Some(60));

    // 传入 None 必须清空旧 overage_name。
    cache.set_overage_name(None);
    let after_clear = parse_claude_rate_limits_with_overage(
        &json!({
            "type": "rate_limit_event",
            "rate_limit_info": { "rateLimitType": "seven_day_overage_included", "utilization": 0.5 }
        }),
        cache
            .state
            .lock()
            .ok()
            .and_then(|g| g.overage_name.clone())
            .as_deref(),
    );
    assert_eq!(
        after_clear[0].id.as_deref(),
        Some("seven_day_overage_included")
    );
}

#[test]
fn probe_failure_without_fresh_buckets_returns_transient_failure_and_filters_invalid_util() {
    let cache = ClaudeQuotaCache::default();
    let init_cache = ClaudeInitCache::default();
    let base = ProviderQuotaSnapshot {
        logged_in: true,
        plan_label: Some("Pro".into()),
        buckets: Vec::new(),
        checked_at: Some(12345),
        stale: None,
        transient_failure: false,
        confirmed_logged_out: false,
    };

    // 轻探针失败且无进程内新鲜桶 -> 必须返回 transient_failure: true 保旧磁盘缓存。
    let failed = finalize_quota_after_probe(base.clone(), &cache, &init_cache, None);
    assert!(failed.transient_failure);
    assert!(failed.checked_at.is_none());

    // 轻探针失败但进程内有超新鲜窗的实时流额度桶 -> 保留桶、回填真实 `updated_at` 并标 `stale: Some(true)`。
    cache.record_msg(&json!({
        "type": "rate_limit_event",
        "rate_limit_info": {
            "rateLimitType": "five_hour",
            "utilization": 0.25,
            "resetsAt": (now_epoch_ms() / 1000) + 3600
        }
    }));
    cache.state.lock().expect("state").buckets[0].updated_at = 77_777;
    let fallback_stream = finalize_quota_after_probe(base.clone(), &cache, &init_cache, None);
    assert_eq!(fallback_stream.buckets.len(), 1);
    assert!(!fallback_stream.transient_failure);
    assert_eq!(fallback_stream.checked_at, Some(77_777));
    assert_eq!(fallback_stream.stale, Some(true));
    assert!(fallback_stream.logged_in);

    // 新鲜流式桶回退时不标 `stale`。
    let now_ms = now_epoch_ms();
    cache.state.lock().expect("state").buckets[0].updated_at = now_ms;
    let fresh_stream = finalize_quota_after_probe(base.clone(), &cache, &init_cache, None);
    assert_eq!(fresh_stream.stale, None);

    // 缓存桶全部过期后探针仍失败 -> 退回 transient_failure: true 且 checked_at 为 None。
    cache.clear();
    cache.record_msg(&json!({
        "type": "rate_limit_event",
        "rate_limit_info": {
            "rateLimitType": "five_hour",
            "utilization": 0.25,
            "resetsAt": (now_epoch_ms() / 1000) - 60
        }
    }));
    let expired = finalize_quota_after_probe(base.clone(), &cache, &init_cache, None);
    assert!(expired.buckets.is_empty());
    assert!(expired.transient_failure);
    assert!(expired.checked_at.is_none());
    cache.clear();

    // `get_usage` 明确返回 `rate_limits_available: false` -> 非瞬态失败。
    let confirmed_none = finalize_quota_after_probe(
        base,
        &cache,
        &init_cache,
        Some(ProbeSnapshot {
            version: None,
            models: Vec::new(),
            suffix_1m_map: std::collections::HashMap::new(),
            account: None,
            usage_buckets: Vec::new(),
            overage_name: None,
            usage_ok: false,
            usage_confirmed_unavailable: true,
        }),
    );
    assert!(!confirmed_none.transient_failure);
    assert!(confirmed_none.buckets.is_empty());

    // 负数利用率必须被过滤，不产生脏桶。
    let invalid = parse_claude_rate_limits_with_overage(
        &json!({
            "rate_limits": {
                "five_hour": { "used_percentage": -5.0 },
                "seven_day": { "utilization": -0.2 }
            }
        }),
        None,
    );
    assert!(invalid.is_empty());
}

#[test]
fn tracks_per_bucket_updated_at_and_evicts_no_reset_after_ttl() {
    let cache = ClaudeQuotaCache::default();
    let now_ms = now_epoch_ms();
    let future_sec = (now_ms / 1000) + 3600;
    cache.record_msg(&json!({
        "type": "rate_limit_event",
        "rate_limit_info": { "rateLimitType": "five_hour", "utilization": 0.2, "resetsAt": future_sec }
    }));
    cache.record_msg(&json!({
        "type": "rate_limit_event",
        "rate_limit_info": { "rateLimitType": "seven_day", "utilization": 0.5, "resetsAt": future_sec }
    }));
    {
        let mut guard = cache.state.lock().expect("state");
        guard.buckets[0].updated_at = now_ms - 10_000;
        guard.buckets[1].updated_at = now_ms - 90_000;
    }
    let (buckets, oldest) = cache.snapshot_with_timestamp(true);
    assert_eq!(buckets.len(), 2);
    assert_eq!(
        oldest,
        Some(now_ms - 90_000),
        "汇总时间戳必须取最旧有效桶时间"
    );

    // 无 resets_at 的桶超过兜底 TTL 后必须被淘汰，未过期桶继续保留。
    cache.record_msg(&json!({
        "type": "rate_limit_event",
        "rate_limit_info": { "rateLimitType": "custom_no_reset", "utilization": 0.3 }
    }));
    {
        let mut guard = cache.state.lock().expect("state");
        let entry = guard
            .buckets
            .iter_mut()
            .find(|e| e.bucket.id.as_deref() == Some("custom_no_reset"))
            .expect("custom bucket");
        entry.updated_at = now_ms - crate::quota::NO_RESET_BUCKET_TTL_MS;
    }
    let (after, _) = cache.snapshot_with_timestamp(true);
    assert!(
        after
            .iter()
            .all(|b| b.id.as_deref() != Some("custom_no_reset")),
        "无 resets_at 的桶超过兜底 TTL 必须淘汰"
    );
    assert_eq!(after.len(), 2);
}

#[test]
fn fixed_ratio_scale_handles_overage_above_one_rfc3339_reset_and_authoritative_replacement() {
    let cache = ClaudeQuotaCache::default();
    let init_cache = ClaudeInitCache::default();

    // 1) rate_limit_info 固定按 0..1 比例量纲解析：1.01 表示已用 101%（剩余 0%），绝不能反转为剩余 99%，且支持 RFC3339 resetsAt。
    let overage_buckets = parse_claude_rate_limits_with_overage(
        &json!({
            "type": "rate_limit_event",
            "rate_limit_info": {
                "rateLimitType": "five_hour",
                "utilization": 1.01,
                "resetsAt": "2027-05-01T12:00:00Z"
            }
        }),
        None,
    );
    assert_eq!(overage_buckets.len(), 1);
    assert_eq!(overage_buckets[0].remaining_percent, Some(0));
    assert!(overage_buckets[0].resets_at.is_some());

    // 2) 权威 get_usage 全量替换旧流式桶（清除 get_usage 已不再上报的残留桶）。
    cache.record_msg(&json!({
        "type": "rate_limit_event",
        "rate_limit_info": {
            "rateLimitType": "seven_day_opus",
            "utilization": 0.4,
            "resetsAt": "2027-05-01T12:00:00Z"
        }
    }));
    let base = ProviderQuotaSnapshot {
        logged_in: true,
        plan_label: Some("Max".into()),
        ..Default::default()
    };
    let replaced = finalize_quota_after_probe(
        base.clone(),
        &cache,
        &init_cache,
        Some(ProbeSnapshot {
            version: Some("2.1.350".into()),
            models: Vec::new(),
            suffix_1m_map: std::collections::HashMap::new(),
            account: Some(crate::claude::dynamic::InitAccount {
                email: Some("u1@example.com".into()),
                workspace_id: Some("w1".into()),
                subscription_type: Some("Max".into()),
            }),
            usage_buckets: vec![crate::quota::quota_bucket(
                "five_hour",
                "global",
                Some(300),
                "5 小时",
                Some(80),
                None,
                None,
            )],
            overage_name: None,
            usage_ok: true,
            usage_confirmed_unavailable: false,
        }),
    );
    assert_eq!(replaced.buckets.len(), 1);
    assert_eq!(replaced.buckets[0].id.as_deref(), Some("five_hour"));

    // 3) 账号变为 None（登出）或 usage_confirmed_unavailable 时必须清空 quota_cache 残留桶。
    let after_account_none = finalize_quota_after_probe(
        base,
        &cache,
        &init_cache,
        Some(ProbeSnapshot {
            version: None,
            models: Vec::new(),
            suffix_1m_map: std::collections::HashMap::new(),
            account: None,
            usage_buckets: Vec::new(),
            overage_name: None,
            usage_ok: false,
            usage_confirmed_unavailable: false,
        }),
    );
    assert!(after_account_none.buckets.is_empty());
    assert!(after_account_none.transient_failure);
}

#[test]
fn v50_629_373_linear_auth_json_scan_and_non_string_error() {
    use crate::claude::usage::resolve_tool_result_output;
    use serde_json::json;

    // V50-629: 大量未闭合 `{` 前缀仍可线性时间解析登录态 JSON。
    let noise = "{\"a\":".repeat(5_000);
    let raw = format!("{noise}\n{{\"loggedIn\":true,\"subscriptionType\":\"Max\"}}");
    let parsed = parse_auth_status(&raw).expect("parse auth status");
    assert!(parsed.logged_in);
    assert_eq!(parsed.plan_label.as_deref(), Some("Max"));

    // V50-373: 非字符串工具错误对象保留 output_summary。
    let mut consumed = false;
    let out = resolve_tool_result_output(
        &json!({ "is_error": true, "content": { "error": "permission denied" } }),
        "t1",
        false,
        None,
        None,
        &mut consumed,
    );
    assert_eq!(out, "permission denied");
    let out_obj = resolve_tool_result_output(
        &json!({ "is_error": true, "content": { "code": 403 } }),
        "t2",
        false,
        None,
        None,
        &mut consumed,
    );
    assert!(out_obj.contains("403"));
}

#[test]
fn gateway_usage_outcome_updates_plan_cache_and_transient_flags() {
    let cache = ClaudeQuotaCache::default();
    let future_ms = now_epoch_ms() + 3_600_000;
    assert_eq!(
        extract_auth_config_dir(
            r#"{"loggedIn":true,"configDirectory":"/tmp/custom-claude","authMethod":"oauth_token"}"#
        ),
        Some(PathBuf::from("/tmp/custom-claude"))
    );

    let base = ProviderQuotaSnapshot {
        logged_in: true,
        plan_label: Some("Claude 订阅".into()),
        buckets: Vec::new(),
        checked_at: Some(12345),
        stale: None,
        transient_failure: false,
        confirmed_logged_out: false,
    };
    let gw_buckets = vec![crate::quota::quota_bucket(
        "five_hour",
        "global",
        Some(300),
        "5 小时",
        Some(90),
        Some(future_ms),
        None,
    )];
    let ok = apply_gateway_usage_outcome(
        base.clone(),
        &cache,
        GatewayUsageOutcome::Buckets(gw_buckets),
    );
    assert_eq!(ok.plan_label.as_deref(), Some("API 网关"));
    assert_eq!(ok.buckets.len(), 1);
    assert!(!ok.transient_failure);
    assert_eq!(cache.snapshot_with_timestamp(true).0.len(), 1);

    let unsupported =
        apply_gateway_usage_outcome(base.clone(), &cache, GatewayUsageOutcome::Unsupported);
    assert!(!unsupported.transient_failure);
    assert!(unsupported.buckets.is_empty());
    assert!(cache.snapshot_with_timestamp(true).0.is_empty());

    let transient = apply_gateway_usage_outcome(base, &cache, GatewayUsageOutcome::TransientError);
    assert!(transient.transient_failure);
    assert!(transient.checked_at.is_none());
}

impl ClaudeQuotaCache {
    fn record_msg(&self, msg: &serde_json::Value) {
        self.record_msg_if(msg, || true);
    }
}
