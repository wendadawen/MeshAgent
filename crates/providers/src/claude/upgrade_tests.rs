//! Claude Code 动态初始化、参数配置与升级能力单元测试（零外部重进程、零固定 `sleep`）。

use std::sync::Arc;

use mesh_protocol::{ErrorCode, PermissionMode};
use serde_json::{Value, json};
use tokio::sync::mpsc;

use crate::claude::conn::ClaudeState;
use crate::claude::conn::tests::{spawn_activated_pump, wait_pump};
use crate::claude::control::{EXIT_REASON_PREFIX, RESULT_ERROR_PREFIX, resume_session_missing};
use crate::claude::dynamic::{
    AppliedEffort, apply_resume_mcp_env, build_flag_settings_request, build_launch_settings_json,
    can_apply_flag_settings_live, extract_init_account, extract_init_version,
    is_flag_settings_unsupported, parse_initialize_models,
};
use crate::claude::map::ClaudeTurnParser;
use crate::claude::probe::{ClaudeInitCache, build_probe_args, build_probe_env};
use crate::claude::quota::parse_claude_rate_limits_with_overage;
use crate::claude::result_class::{classify_result, extract_user_facing_errors};
use crate::claude::session::ClaudeSession;
use crate::claude::usage::parse_get_usage_response;
use crate::test_support::duplex_ndjson;
use crate::traits::{DriverEvent, DriverSession, ProviderError};

async fn make_session_state() -> (Arc<ClaudeState>, mpsc::UnboundedReceiver<DriverEvent>) {
    let (state, rx) = ClaudeState::for_test(PermissionMode::Auto, None);
    {
        let mut m = state.model_state.lock().await;
        m.effort = Some("high".into());
        m.applied_effort = AppliedEffort::Set("high".into());
        m.applied_thinking = Some(false);
    }
    (state, rx)
}

#[test]
fn parses_initialize_models_capabilities_and_gateway_entries() {
    let init = json!({
        "type": "control_response",
        "response": {
            "subtype": "success",
            "response": {
                "claude_code_version": "2.1.341",
                "account": {
                    "email": "dev@example.com",
                    "workspaceId": "ws-1",
                    "subscriptionType": "Max"
                },
                "models": [
                    { "value": "default", "resolvedModel": "claude-sonnet-4-6", "displayName": "Default" },
                    {
                        "value": "sonnet",
                        "resolvedModel": "claude-sonnet-4-6",
                        "displayName": "Claude Sonnet 4.6",
                        "supportsEffort": true,
                        "supportedEffortLevels": ["low", "medium", "high"],
                        "supportsFastMode": false,
                        "supportsAdaptiveThinking": true
                    },
                    {
                        "value": "sonnet[1m]",
                        "resolvedModel": "claude-sonnet-4-6[1m]",
                        "displayName": "Sonnet 1M",
                        "supportsFastMode": true
                    },
                    {
                        "value": "opus",
                        "displayName": "Claude Opus",
                        "supportsEffort": true,
                        "supportedEffortLevels": ["low", "medium", "high", "xhigh", "max"],
                        "supportsFastMode": true,
                        "supportsThinkingOff": true
                    },
                    {
                        "value": "gateway/custom-model-1m",
                        "displayName": "Custom Gateway 1M",
                        "contextWindow": 1_000_000,
                        "supportsEffort": false
                    },
                    {
                        "value": "haiku",
                        "displayName": "Claude Haiku",
                        "supportsEffort": false
                    }
                ]
            }
        }
    });

    assert_eq!(extract_init_version(&init).as_deref(), Some("2.1.341"));
    let account = extract_init_account(&init).expect("解析账号");
    assert_eq!(account.email.as_deref(), Some("dev@example.com"));
    assert_eq!(account.subscription_type.as_deref(), Some("Max"));

    let models = parse_initialize_models(&init);
    assert_eq!(models.len(), 4);
    assert_eq!(models[0].id, "sonnet");
    assert_eq!(models[0].efforts, vec!["low", "medium", "high"]);
    assert_eq!(models[0].default_effort.as_deref(), Some("high"));
    assert!(models[0].supports_fast);
    assert!(models[0].supports_thinking);
    assert_eq!(models[0].context_tiers, vec!["200k", "1m"]);

    assert_eq!(models[1].id, "opus");
    assert!(models[1].supports_fast);
    assert!(models[1].supports_thinking);
    assert_eq!(models[1].efforts.len(), 5);

    assert_eq!(models[2].id, "gateway/custom-model-1m");
    assert_eq!(models[2].label, "Custom Gateway 1M");
    assert_eq!(models[2].context_tiers, vec!["1m"]);
    assert_eq!(models[2].default_context_tier.as_deref(), Some("1m"));

    assert_eq!(models[3].id, "haiku");
    assert!(models[3].efforts.is_empty());
    assert!(models[3].context_tiers.is_empty());
}

#[test]
fn init_cache_detects_account_switch_and_clears_on_logout() {
    let cache = ClaudeInitCache::default();
    let acc1 = json!({
        "claude_code_version": "2.1.341",
        "account": { "email": "a@example.com", "workspaceId": "w1" },
        "models": [{ "value": "sonnet", "displayName": "Sonnet" }]
    });
    assert!(cache.record_session_init(&acc1), "未知归属的额度须失效");
    let first = cache.quota_generation();
    assert_ne!(first, 0);
    assert!(!cache.record_account(extract_init_account(&acc1).as_ref()));
    assert_eq!(cache.quota_generation(), first);

    let acc2 = json!({
        "claude_code_version": "2.1.341",
        "account": { "email": "b@example.com", "workspaceId": "w2" },
        "models": [{ "value": "opus", "displayName": "Opus" }]
    });
    assert!(cache.record_session_init(&acc2));
    assert_ne!(cache.quota_generation(), first);
    assert!(!cache.record_account(extract_init_account(&acc2).as_ref()));

    cache.clear();
    assert!(cache.record_session_init(&acc1), "未知归属的额度须失效");
}

#[test]
fn live_flag_settings_helpers_cover_restart_boundaries() {
    let high = AppliedEffort::Set("high".into());
    assert!(can_apply_flag_settings_live(
        &high,
        Some("medium"),
        Some(false),
        false
    ));
    assert!(can_apply_flag_settings_live(
        &AppliedEffort::Unset,
        Some("low"),
        Some(false),
        false
    ));
    assert!(!can_apply_flag_settings_live(
        &high,
        None,
        Some(false),
        false
    ));
    assert!(!can_apply_flag_settings_live(
        &AppliedEffort::Dirty,
        None,
        Some(false),
        false
    ));
    assert!(can_apply_flag_settings_live(
        &AppliedEffort::Dirty,
        Some("medium"),
        Some(false),
        false
    ));
    assert!(!can_apply_flag_settings_live(
        &high,
        Some("high"),
        Some(false),
        true
    ));

    assert_eq!(
        build_flag_settings_request(Some("medium"), true),
        json!({
            "subtype": "apply_flag_settings",
            "settings": { "effortLevel": "medium", "fastMode": true }
        })
    );
    assert_eq!(
        build_flag_settings_request(None, false),
        json!({
            "subtype": "apply_flag_settings",
            "settings": { "fastMode": false }
        })
    );
    let default_launch: Value =
        serde_json::from_str(&build_launch_settings_json(false, false, None)).expect("JSON 合法");
    assert_eq!(
        default_launch,
        json!({
            "sandbox": { "enabled": false },
            "fastMode": false,
            "alwaysThinkingEnabled": false
        })
    );
    let custom: Value = serde_json::from_str(&build_launch_settings_json(
        true,
        true,
        Some(mesh_protocol::ClaudeCacheTtlConfig {
            main: mesh_protocol::ClaudeCacheTtl::OneHour,
            subagent: mesh_protocol::ClaudeCacheTtl::FiveMin,
        }),
    ))
    .expect("JSON 合法");
    assert_eq!(custom["fastMode"], true);
    assert_eq!(custom["alwaysThinkingEnabled"], true);
    assert_eq!(custom["promptCacheTtl"], "1h");
    assert_eq!(custom["subagentPromptCacheTtl"], "5m");
    let auto_only: Value = serde_json::from_str(&build_launch_settings_json(
        false,
        false,
        Some(mesh_protocol::ClaudeCacheTtlConfig {
            main: mesh_protocol::ClaudeCacheTtl::Auto,
            subagent: mesh_protocol::ClaudeCacheTtl::Auto,
        }),
    ))
    .expect("JSON 合法");
    assert!(auto_only.get("promptCacheTtl").is_none());
    assert!(auto_only.get("subagentPromptCacheTtl").is_none());
    assert!(is_flag_settings_unsupported(&ProviderError::Process(
        "Unknown control subtype: apply_flag_settings".into()
    )));
    assert!(!is_flag_settings_unsupported(&ProviderError::Process(
        "Unknown model: claude-foo".into()
    )));
    assert!(!is_flag_settings_unsupported(&ProviderError::Process(
        "channel timeout".into()
    )));
}

#[tokio::test]
async fn set_model_hot_applies_effort_and_fast_without_restarting_process() {
    let (state, mut events) = make_session_state().await;
    let (ch, inbound, mut peer) = duplex_ndjson(8192);
    state.channel.set(Arc::clone(&ch)).await;
    let pump = spawn_activated_pump(&state, &ch, inbound);

    let responder = tokio::spawn(async move {
        let req = peer.recv().await;
        assert_eq!(req["request"]["subtype"], "apply_flag_settings");
        assert_eq!(req["request"]["settings"]["effortLevel"], "medium");
        assert_eq!(req["request"]["settings"]["fastMode"], true);
        let rid = req["request_id"].as_str().expect("request_id");
        peer.send(&json!({
            "type": "control_response",
            "response": { "subtype": "success", "request_id": rid, "response": {} }
        }))
        .await;
        peer
    });

    let session = ClaudeSession::from_state(Arc::clone(&state));
    session
        .set_model("sonnet", Some("medium"), true, false, None)
        .await
        .expect("热切 effort 与 fast 成功");
    let _keep_alive = responder.await.expect("responder 完成");
    assert!(!ch.is_closed(), "热切不得重启/关闭常驻进程");

    let m = state.model_state.lock().await;
    assert_eq!(m.applied_effort.as_deref(), Some("medium"));
    assert_eq!(m.applied_fast, Some(true));
    drop(m);

    // 清空 effort（含纯空白 effort 规范化）时必须优雅关闭进程、清空已应用态并广播 alive: false。
    session
        .set_model("sonnet", Some("   "), false, false, None)
        .await
        .expect("清空 effort 触发重启");
    assert!(ch.is_closed());
    assert!(matches!(
        events.try_recv(),
        Ok(DriverEvent::ProcessStateChanged { alive: false })
    ));
    let m = state.model_state.lock().await;
    assert!(m.effort.is_none());
    assert!(m.applied_model.is_none());
    assert_eq!(m.applied_fast, None);
    drop(m);
    wait_pump(pump).await;
}

#[tokio::test]
async fn set_model_falls_back_to_restart_when_apply_flag_settings_unsupported() {
    let (state, _events) = make_session_state().await;
    let (ch, inbound, mut peer) = duplex_ndjson(8192);
    state.channel.set(Arc::clone(&ch)).await;
    let pump = spawn_activated_pump(&state, &ch, inbound);

    let responder = tokio::spawn(async move {
        let req = peer.recv().await;
        let rid = req["request_id"].as_str().expect("request_id");
        peer.send(&json!({
            "type": "control_response",
            "response": {
                "subtype": "error",
                "request_id": rid,
                "error": "unknown subtype: apply_flag_settings"
            }
        }))
        .await;
    });

    let session = ClaudeSession::from_state(Arc::clone(&state));
    session
        .set_model("sonnet", Some("max"), false, false, None)
        .await
        .expect("不支持时应平滑回退重启");
    responder.await.expect("responder 完成");
    assert!(ch.is_closed());
    wait_pump(pump).await;
}

#[test]
fn parses_get_usage_windows_model_scoped_and_spend_budget() {
    let resp = json!({
        "subtype": "success",
        "response": {
            "rate_limits_available": true,
            "rate_limits": {
                "five_hour": { "utilization": 42.5, "resets_at": "2026-12-19T12:00:00Z" },
                "seven_day": { "utilization": 18.0, "resets_at": 1_800_000_000 },
                "seven_day_opus": { "utilization": 10.0, "resets_at": null },
                "model_scoped": [
                    { "display_name": "Fable", "utilization": 70.0, "resets_at": "2026-12-25T00:00:00Z" },
                    { "display_name": "Empty", "utilization": null, "resets_at": null }
                ],
                "spend": {
                    "enabled": true,
                    "used": { "amount_minor": 4_500, "currency": "USD", "exponent": 2 },
                    "limit": { "amount_minor": 50_000, "currency": "USD", "exponent": 2 }
                },
                "extra_usage": { "is_enabled": true, "monthly_limit": 0 }
            }
        }
    });

    let (buckets, overage) = parse_get_usage_response(&resp);
    assert_eq!(overage.as_deref(), Some("Fable"));
    assert_eq!(buckets.len(), 5);
    assert_eq!(buckets[0].id.as_deref(), Some("five_hour"));
    assert_eq!(buckets[0].remaining_percent, Some(58));
    assert_eq!(buckets[1].id.as_deref(), Some("seven_day"));
    assert_eq!(buckets[1].remaining_percent, Some(82));
    assert_eq!(buckets[2].id.as_deref(), Some("seven_day_opus"));
    assert_eq!(buckets[3].id.as_deref(), Some("seven_day_fable"));
    assert_eq!(buckets[3].remaining_percent, Some(30));
    assert_eq!(buckets[4].id.as_deref(), Some("monthly_spend"));
    assert_eq!(buckets[4].remaining_percent, Some(91));
    // 有效 spend 比例存在时不再叠加 extra_usage 零上限提示（V50-079）。
    assert_eq!(buckets[4].detail, None);

    let streamed = parse_claude_rate_limits_with_overage(
        &json!({
            "type": "rate_limit_event",
            "rate_limit_info": { "rateLimitType": "seven_day_overage_included", "utilization": 0.75 }
        }),
        overage.as_deref(),
    );
    assert_eq!(streamed[0].id.as_deref(), Some("seven_day_fable"));
    assert_eq!(streamed[0].remaining_percent, Some(25));

    let unavailable = parse_get_usage_response(&json!({ "rate_limits_available": false }));
    assert!(unavailable.0.is_empty());
    assert!(unavailable.1.is_none());
}

#[test]
fn classifies_pseudo_success_errors_and_filters_ede_diagnostic() {
    let rate_limited = json!({
        "type": "result",
        "subtype": "success",
        "is_error": false,
        "api_error_status": 429,
        "result": "rate limit reached"
    });
    let cls = classify_result(&rate_limited);
    assert!(cls.is_error);
    assert_eq!(cls.error_code, Some(ErrorCode::RateLimited));

    let overloaded = json!({
        "type": "result",
        "subtype": "success",
        "is_error": false,
        "api_error_status": 529
    });
    let cls_529 = classify_result(&overloaded);
    assert!(cls_529.is_error);
    assert_eq!(cls_529.error_code, Some(ErrorCode::AgentConnection));

    let aborted = json!({
        "type": "result",
        "subtype": "success",
        "is_error": false,
        "terminal_reason": "aborted_streaming"
    });
    assert!(classify_result(&aborted).interrupted);
    assert!(!classify_result(&aborted).is_error);

    let too_long = json!({
        "type": "result",
        "subtype": "success",
        "terminal_reason": "prompt_too_long"
    });
    let cls_long = classify_result(&too_long);
    assert!(cls_long.is_error);
    assert_eq!(cls_long.error_code, Some(ErrorCode::TurnFailed));
    assert!(cls_long.message.unwrap_or_default().contains("/compact"));

    let diag = json!({
        "errors": ["[ede_diagnostic] internal=1", "实际业务错误"]
    });
    assert_eq!(
        extract_user_facing_errors(&diag).as_deref(),
        Some("实际业务错误")
    );

    let mut parser = ClaudeTurnParser::new(None);
    let (_, finish) = parser.push(&rate_limited);
    assert!(matches!(finish, Some((false, Some(_), _))));
    assert_eq!(
        parser.take_result_meta().error_code,
        Some(ErrorCode::RateLimited)
    );

    assert!(resume_session_missing(&ProviderError::Process(format!(
        "{RESULT_ERROR_PREFIX}: No conversation found"
    ))));
    assert!(resume_session_missing(&ProviderError::Process(format!(
        "{EXIT_REASON_PREFIX}退出: No conversation found"
    ))));
}

#[test]
fn resume_mcp_nonblocking_and_managed_mcp_detection() {
    let mut env = Vec::new();
    apply_resume_mcp_env(&mut env, false, true);
    assert!(env.is_empty());
    apply_resume_mcp_env(&mut env, true, false);
    assert!(env.is_empty());
    apply_resume_mcp_env(&mut env, true, true);
    assert_eq!(env, vec![("MCP_CONNECTION_NONBLOCKING".into(), "0".into())]);
    // 尊重显式用户配置，不覆盖。
    let mut custom = vec![("MCP_CONNECTION_NONBLOCKING".into(), "1".into())];
    apply_resume_mcp_env(&mut custom, true, true);
    assert_eq!(custom[0].1, "1");

    let strict_args = build_probe_args(false);
    let managed_args = build_probe_args(true);
    assert!(strict_args.contains(&"--strict-mcp-config".to_string()));
    assert!(!managed_args.contains(&"--strict-mcp-config".to_string()));
    for args in [&strict_args, &managed_args] {
        let idx = args
            .iter()
            .position(|a| a == "--mcp-config")
            .expect("探针参数必须包含 --mcp-config");
        let raw_cfg = args
            .get(idx + 1)
            .expect("--mcp-config 后必须紧跟空 MCP 配置 JSON");
        assert_eq!(raw_cfg, r#"{"mcpServers":{}}"#);
        let parsed: serde_json::Value =
            serde_json::from_str(raw_cfg).expect("--mcp-config 载荷必须为合法 JSON");
        assert_eq!(parsed, json!({ "mcpServers": {} }));
    }

    let probe_env = build_probe_env();
    assert!(probe_env.contains(&("ENABLE_CLAUDEAI_MCP_SERVERS".into(), "false".into())));
}

#[test]
fn compacting_status_lifecycle_deduplicates_context_compacted() {
    let mut parser = ClaudeTurnParser::new(None);
    let (ev1, _) = parser.push(&json!({
        "type": "system",
        "subtype": "status",
        "status": "compacting"
    }));
    assert!(ev1.is_empty());
    assert!(parser.is_compacting());

    let (ev2, _) = parser.push(&json!({
        "type": "system",
        "subtype": "status",
        "status": "compacting"
    }));
    assert!(ev2.is_empty());
    assert!(parser.is_compacting());

    let (ev3, _) = parser.push(&json!({
        "type": "system",
        "subtype": "compact_boundary",
        "uuid": "cmp-1"
    }));
    assert!(!parser.is_compacting());
    assert_eq!(ev3.len(), 1);
    assert!(matches!(ev3[0], DriverEvent::ContextCompacted));

    // 重复 uuid 与无 uuid 重复边界不得刷屏。
    let (ev4, _) = parser.push(&json!({
        "type": "system",
        "subtype": "compact_boundary",
        "uuid": "cmp-1"
    }));
    let (ev5, _) = parser.push(&json!({
        "type": "system",
        "subtype": "compact_boundary"
    }));
    assert!(ev4.is_empty());
    assert!(ev5.is_empty());

    // 非 compacting 状态结束时复位状态且不伪造 ContextCompacted。
    parser.push(&json!({ "type": "system", "subtype": "status", "status": "compacting" }));
    assert!(parser.is_compacting());
    let (ev6, _) = parser.push(&json!({ "type": "system", "subtype": "status", "status": null }));
    assert!(!parser.is_compacting());
    assert!(ev6.is_empty());

    // 新一轮压缩可再次触发一次 ContextCompacted。
    parser.push(&json!({ "type": "system", "subtype": "status", "status": "compacting" }));
    let (ev7, _) = parser.push(&json!({
        "type": "system",
        "subtype": "compact_boundary",
        "uuid": "cmp-2"
    }));
    assert_eq!(ev7.len(), 1);
    assert!(matches!(ev7[0], DriverEvent::ContextCompacted));
}

#[test]
fn wire_model_only_rewrites_1m_for_probed_variants_or_official_200k_family() {
    let init_cache = ClaudeInitCache::default();
    let init = json!({
        "models": [
            { "value": "sonnet", "displayName": "Sonnet", "contextWindow": 200_000 },
            { "value": "sonnet[1m]", "displayName": "Sonnet 1M", "contextWindow": 1_000_000 },
            { "value": "claude-opus-4-7", "displayName": "Opus Native 1M", "contextWindow": 1_000_000 },
            { "value": "gateway/deepseek-v3", "displayName": "DeepSeek 1M", "contextWindow": 1_048_576 }
        ]
    });
    let _ = init_cache.record_session_init(&init);

    assert_eq!(
        super::claude_wire_model_with_cache("sonnet", Some("1m"), Some(&init_cache)),
        "sonnet[1m]"
    );
    assert_eq!(
        super::claude_wire_model_with_cache("claude-opus-4-7", Some("1m"), Some(&init_cache)),
        "claude-opus-4-7",
        "原生单档 1M 官方模型未提供 [1m] 变体时必须原 ID 直传"
    );
    assert_eq!(
        super::claude_wire_model_with_cache("gateway/deepseek-v3", Some("1m"), Some(&init_cache)),
        "gateway/deepseek-v3",
        "自定义网关 ≥1M 模型严禁拼接非法 [1m] 后缀"
    );
    assert_eq!(
        super::claude_wire_model("openrouter/anthropic/claude-sonnet-4", Some("1m")),
        "openrouter/anthropic/claude-sonnet-4"
    );
}
