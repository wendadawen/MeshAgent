//! Phase 3-B1 Codex 协议补充测试：额度修复与实时推送、模型分页、`thread/closed`、Fast Mode 与实时命令输出。

use std::time::Duration;

use serde_json::json;
use tokio::io::BufReader;

use super::fetch_all_codex_models;
use super::map::{build_thread_params, parse_model_list};
use super::output_buf::{CommandOutputBuffer, MAX_COMMAND_OUTPUT_BYTES};
use super::protocol_tests::{recv_event, recv_frame, send_frame, setup_duplex};
use super::quota::{
    CodexQuotaCache, is_api_key_login_status, parse_codex_rate_limits, pick_preferred_plan_label,
    should_skip_quota_probe,
};
use crate::stdio::jsonrpc::JsonRpcClient;
use crate::stdio::ndjson::NdjsonChannel;
use crate::traits::{DriverEvent, DriverSession, TurnInput};

#[test]
fn quota_fixes_limit_id_plan_priority_monthly_window_and_api_key_skip() {
    // 1. 优先选 rateLimitsByLimitId.codex，忽略非 codex 子限额。
    let multi = json!({
        "rateLimits": { "limitId": "o3-mini", "primary": { "usedPercent": 99.0 } },
        "rateLimitsByLimitId": {
            "codex": {
                "limitId": "codex",
                "planType": "pro",
                "primary": { "usedPercent": 10.0, "windowDurationMins": 300 },
                "secondary": { "usedPercent": 30.0, "windowDurationMins": 10080 }
            }
        }
    });
    let (plan, buckets) = parse_codex_rate_limits(&multi);
    assert_eq!(plan.as_deref(), Some("Pro"));
    assert_eq!(buckets[0].remaining_percent, Some(90));

    let sub_only = json!({
        "rateLimits": { "limitId": "special-model", "primary": { "usedPercent": 95.0 } }
    });
    assert!(parse_codex_rate_limits(&sub_only).1.is_empty());

    let missing_codex_map = json!({
        "rateLimitsByLimitId": {
            "special-model": { "limitId": "special-model", "primary": { "usedPercent": 95.0 } }
        }
    });
    assert!(parse_codex_rate_limits(&missing_codex_map).1.is_empty());

    // 2. planType 实时响应优先于本地缓存。
    assert_eq!(
        pick_preferred_plan_label(Some("Pro".into()), Some("Plus".into())).as_deref(),
        Some("Pro")
    );
    assert_eq!(
        pick_preferred_plan_label(Some("unknown".into()), Some("Plus".into())).as_deref(),
        Some("Plus")
    );

    // 3. Free 套餐缺省窗口为月度 43200m / 30 天；Plus 为 5 小时 / 7 天。
    let (free_plan, free_buckets) = parse_codex_rate_limits(&json!({
        "rateLimits": { "planType": "free", "primary": { "usedPercent": 40.0 } }
    }));
    assert_eq!(free_plan.as_deref(), Some("Free"));
    assert_eq!(free_buckets[0].window_duration_mins, Some(43_200));
    assert_eq!(free_buckets[0].label, "30 天");
    assert_eq!(free_buckets[0].id.as_deref(), Some("monthly"));

    let (_, plus_buckets) = parse_codex_rate_limits(&json!({
        "rateLimits": { "planType": "plus", "primary": { "usedPercent": 20.0 } }
    }));
    assert_eq!(plus_buckets[0].window_duration_mins, Some(300));
    assert_eq!(plus_buckets[0].label, "5 小时");

    // 4. 纯 API Key / 非官方 base_url 跳过额度探测。
    assert!(is_api_key_login_status("logged in using an api key"));
    assert!(!is_api_key_login_status("logged in using chatgpt"));
    assert!(should_skip_quota_probe(
        Some(&json!({ "account": { "type": "apiKey" } })),
        None
    ));
    assert!(should_skip_quota_probe(
        None,
        Some(&json!({ "config": { "base_url": "https://proxy.example.com/v1" } }))
    ));
    assert!(!should_skip_quota_probe(
        Some(&json!({ "account": { "type": "chatgpt" } })),
        Some(&json!({ "config": { "base_url": "https://api.openai.com/v1" } }))
    ));
}

#[tokio::test]
async fn rate_limits_updated_merges_partials_and_refreshes_cache_without_thread_id() {
    let cache = CodexQuotaCache::default();
    assert!(cache.observe_rate_limits_updated(&json!({
        "rateLimits": {
            "limitId": "codex",
            "planType": "plus",
            "primary": { "usedPercent": 25.0, "windowDurationMins": 300 },
            "secondary": { "usedPercent": 50.0, "windowDurationMins": 10080 }
        }
    })));
    assert!(!cache.observe_rate_limits_updated(&json!({
        "rateLimits": { "limitId": "other-model", "primary": { "usedPercent": 99.0 } }
    })));
    assert!(cache.observe_rate_limits_updated(&json!({
        "rateLimits": { "primary": { "usedPercent": 60.0, "windowDurationMins": 300 } }
    })));
    let snap = cache
        .cached_snapshot(Duration::from_secs(60))
        .expect("应命中缓存");
    assert_eq!(snap.plan_label.as_deref(), Some("Plus"));
    assert_eq!(snap.buckets.len(), 2);
    assert_eq!(snap.buckets[0].remaining_percent, Some(40));
    assert_eq!(snap.buckets[1].remaining_percent, Some(50));

    // 清空缓存后不得残留旧账号数据。
    cache.clear();
    assert!(cache.cached_snapshot(Duration::from_secs(60)).is_none());

    // 通过双向流验证不带 threadId 的 account/rateLimits/updated 通知可实时覆盖所属会话驱动的缓存。
    let (session, _events, mut peer) = setup_duplex().await;
    send_frame(
        &mut peer,
        json!({
            "method": "account/rateLimits/updated",
            "params": {
                "rateLimits": {
                    "limitId": "codex",
                    "planType": "pro",
                    "primary": { "usedPercent": 15.0, "windowDurationMins": 300 }
                }
            }
        }),
    )
    .await;
    // 以同连接后续请求的回包作为屏障，确保通知已被泵线程消费完毕。
    send_frame(
        &mut peer,
        json!({ "id": 999, "method": "unknown/barrier", "params": {} }),
    )
    .await;
    assert_eq!(recv_frame(&mut peer).await["id"], 999);

    let snap = session
        .state()
        .quota_cache
        .cached_snapshot(Duration::from_secs(60))
        .expect("应刷新实例级额度缓存");
    assert_eq!(snap.plan_label.as_deref(), Some("Pro"));
    assert_eq!(snap.buckets[0].remaining_percent, Some(85));
}

#[tokio::test]
async fn model_list_paginates_deduplicates_and_guards_cycles() {
    let (io, peer) = tokio::io::duplex(8192);
    let (r, w) = tokio::io::split(io);
    let (ch, frames) = NdjsonChannel::from_streams(w, r);
    let (rpc, _inbound) = JsonRpcClient::new(ch, frames);
    let mut peer = BufReader::new(peer);

    let server = tokio::spawn(async move {
        let req1 = recv_frame(&mut peer).await;
        assert_eq!(req1["method"], "model/list");
        assert!(req1["params"].get("cursor").is_none());
        send_frame(
            &mut peer,
            json!({
                "id": req1["id"],
                "result": {
                    "data": [{ "id": "gpt-5", "serviceTiers": [{ "id": "fast" }] }],
                    "nextCursor": "c1"
                }
            }),
        )
        .await;

        let req2 = recv_frame(&mut peer).await;
        assert_eq!(req2["params"]["cursor"], "c1");
        send_frame(
            &mut peer,
            json!({
                "id": req2["id"],
                "result": {
                    "data": [
                        { "id": "gpt-5" },
                        { "id": "gpt-5-mini", "additionalSpeedTiers": ["priority"] }
                    ],
                    // 重复游标必须触发防死循环终止。
                    "nextCursor": "c1"
                }
            }),
        )
        .await;
    });

    let models = fetch_all_codex_models(&rpc, Duration::from_secs(2)).await;
    server.await.expect("模拟服务端结束");
    assert_eq!(models.len(), 2);
    assert_eq!(models[0].id, "gpt-5");
    assert!(models[0].supports_fast);
    assert_eq!(models[1].id, "gpt-5-mini");
    assert!(models[1].supports_fast);
}

#[tokio::test]
async fn thread_closed_resets_session_and_finishes_inflight_turn() {
    let (session, mut events, mut peer) = setup_duplex().await;
    *session.state().external_id.lock().await = Some("thr-1".into());
    session.begin_turn_for_test("turn-live").await;

    send_frame(
        &mut peer,
        json!({ "method": "thread/closed", "params": { "threadId": "thr-1" } }),
    )
    .await;

    assert!(matches!(
        recv_event(&mut events).await,
        DriverEvent::SessionReset { .. }
    ));
    assert!(matches!(
        recv_event(&mut events).await,
        DriverEvent::TurnFinished {
            ok: false,
            interrupted: false,
            ..
        }
    ));
    assert!(session.state().external_id.lock().await.is_none());
    assert!(session.state().conn.get().await.is_none());
}

#[tokio::test]
async fn fast_mode_propagates_to_models_thread_settings_and_turn_start() {
    let models = parse_model_list(&json!({
        "data": [
            { "id": "m-fast", "serviceTiers": [{ "id": "fast" }] },
            { "id": "m-std", "serviceTiers": [{ "id": "default" }] }
        ]
    }));
    assert!(models[0].supports_fast);
    assert!(!models[1].supports_fast);
    assert_eq!(
        build_thread_params(None, "/repo", "m-fast", "never", None, true)["serviceTier"],
        "fast"
    );

    let (session, _events, mut peer) = setup_duplex().await;
    let toggle = session.set_model("m-fast", Some("high"), true, false, None);
    let answer_settings = async {
        let req = recv_frame(&mut peer).await;
        assert_eq!(req["method"], "thread/settings/update");
        assert_eq!(req["params"]["serviceTier"], "fast");
        send_frame(&mut peer, json!({ "id": req["id"], "result": {} })).await;
    };
    let (res, ()) = tokio::join!(toggle, answer_settings);
    res.expect("切换 fast 模式");

    session
        .send_turn(TurnInput::text("hi"))
        .await
        .expect("发起轮次");
    let turn_req = recv_frame(&mut peer).await;
    assert_eq!(turn_req["method"], "turn/start");
    assert_eq!(turn_req["params"]["serviceTier"], "fast");
    send_frame(
        &mut peer,
        json!({ "id": turn_req["id"], "result": { "turn": { "id": "t-fast" } } }),
    )
    .await;
}

#[tokio::test]
async fn command_output_delta_accumulates_bounded_utf8_and_backfills_tool_finished() {
    // 边界：多字节中文在字节上限处不 panic 且严格 <= 上限。
    let mut buf = CommandOutputBuffer::default();
    let chunk = "中".repeat(1000);
    for _ in 0..30 {
        buf.append("cmd-big", &chunk);
    }
    let out = buf.take("cmd-big").expect("应有截断输出");
    assert!(out.len() <= MAX_COMMAND_OUTPUT_BYTES);
    assert!(buf.is_empty());

    // 在线集成：outputDelta 在 item/completed 缺失 aggregatedOutput 时回填；存在时优先官方输出。
    let (session, mut events, mut peer) = setup_duplex().await;
    session.begin_turn_for_test("turn-cmd").await;
    for (item_id, delta) in [("c1", "hello "), ("c1", "world\n"), ("c2", "streamed")] {
        send_frame(
            &mut peer,
            json!({
                "method": "item/commandExecution/outputDelta",
                "params": { "threadId": "thr-1", "turnId": "turn-cmd", "itemId": item_id, "delta": delta }
            }),
        )
        .await;
    }
    send_frame(
        &mut peer,
        json!({
            "method": "item/completed",
            "params": {
                "threadId": "thr-1",
                "turnId": "turn-cmd",
                "item": { "type": "commandExecution", "id": "c1", "status": "completed", "exitCode": 0 }
            }
        }),
    )
    .await;
    send_frame(
        &mut peer,
        json!({
            "method": "item/completed",
            "params": {
                "threadId": "thr-1",
                "turnId": "turn-cmd",
                "item": {
                    "type": "commandExecution",
                    "id": "c2",
                    "status": "completed",
                    "exitCode": 0,
                    "aggregatedOutput": "official output"
                }
            }
        }),
    )
    .await;

    assert!(matches!(
        recv_event(&mut events).await,
        DriverEvent::ToolFinished { call_id, ok: true, output_summary, .. }
            if call_id == "c1" && output_summary == "hello world\n"
    ));
    assert!(matches!(
        recv_event(&mut events).await,
        DriverEvent::ToolFinished { call_id, ok: true, output_summary, .. }
            if call_id == "c2" && output_summary == "official output"
    ));
}
