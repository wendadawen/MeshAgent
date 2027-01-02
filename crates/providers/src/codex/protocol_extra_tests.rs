//! Codex 协议补充测试：额度与实时推送、模型分页、`thread/closed`、Fast Mode 与实时命令输出。

use std::time::Duration;

use serde_json::json;

use super::map::{build_thread_params, parse_approval_request, parse_model_list};
use super::quota::{
    CodexQuotaCache, finalize_codex_rpc_quota, is_api_key_login_status, parse_codex_rate_limits,
    pick_preferred_plan_label, should_skip_quota_probe,
};
use super::session::CodexSession;
use super::{CommandOutputBuffer, MAX_COMMAND_OUTPUT_BYTES, fetch_all_codex_models};
use crate::test_support::{duplex_rpc, recv_event};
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
    // 拒绝前缀伪装、userinfo、非标准端口与 HTTP 明文 URL。
    for bad_url in [
        "https://api.openai.com.evil.com/v1",
        "https://api.openai.com@evil.com/v1",
        "https://api.openai.com:8443/v1",
        "http://api.openai.com/v1",
    ] {
        assert!(
            should_skip_quota_probe(None, Some(&json!({ "config": { "base_url": bad_url } }))),
            "应跳过非官方域名 {bad_url}"
        );
    }
    assert!(!should_skip_quota_probe(
        Some(&json!({ "account": { "type": "chatgpt" } })),
        Some(&json!({ "config": { "base_url": "https://api.openai.com:443/v1" } }))
    ));

    // account: null（非 apiKey）明确识别为已登出并清空缓存，同时淘汰已过 resets_at 窗口。
    let cache = CodexQuotaCache::default();
    let now_sec = chrono::Utc::now().timestamp();
    assert!(cache.observe_rate_limits_updated(&json!({
        "rateLimits": {
            "limitId": "codex",
            "planType": "plus",
            "primary": { "usedPercent": 20.0, "windowDurationMins": 300, "resetsAt": now_sec + 3600 },
            "secondary": { "usedPercent": 90.0, "windowDurationMins": 10080, "resetsAt": now_sec - 60 }
        }
    })));
    let cached = cache
        .cached_snapshot(Duration::from_secs(60))
        .expect("保留未过期主窗");
    assert_eq!(cached.buckets.len(), 1);
    assert_eq!(cached.buckets[0].id.as_deref(), Some("five_hour"));
    let logged_out = finalize_codex_rpc_quota(
        &cache,
        Some(json!({ "account": null, "requiresOpenaiAuth": true })),
        None,
        None,
    );
    assert!(!logged_out.logged_in && logged_out.confirmed_logged_out);
    assert!(cache.cached_snapshot(Duration::from_secs(60)).is_none());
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
    let (session, _events, mut peer) = CodexSession::setup_duplex_for_test("thr-1").await;
    peer.send(&json!({
        "method": "account/rateLimits/updated",
        "params": {
            "rateLimits": {
                "limitId": "codex",
                "planType": "pro",
                "primary": { "usedPercent": 15.0, "windowDurationMins": 300 }
            }
        }
    }))
    .await;
    // 以同连接后续请求的回包作为屏障，确保通知已被泵线程消费完毕。
    peer.send(&json!({ "id": 999, "method": "unknown/barrier", "params": {} }))
        .await;
    assert_eq!(peer.recv().await["id"], 999);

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
    let (rpc, _inbound, mut peer) = duplex_rpc(8192);

    let server = tokio::spawn(async move {
        let req1 = peer.recv().await;
        assert_eq!(req1["method"], "model/list");
        assert!(req1["params"].get("cursor").is_none());
        peer.send(&json!({
            "id": req1["id"],
            "result": {
                "data": [{ "id": "gpt-5", "serviceTiers": [{ "id": "fast" }] }],
                "nextCursor": "c1"
            }
        }))
        .await;

        let req2 = peer.recv().await;
        assert_eq!(req2["params"]["cursor"], "c1");
        peer.send(&json!({
            "id": req2["id"],
            "result": {
                "data": [
                    { "id": "gpt-5" },
                    { "id": "gpt-5-mini", "additionalSpeedTiers": ["priority"] }
                ],
                // 重复游标必须触发防死循环终止。
                "nextCursor": "c1"
            }
        }))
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
    let (session, mut events, mut peer) = CodexSession::setup_duplex_for_test("thr-1").await;
    *session.state().external_id.lock().await = Some("thr-1".into());
    session.begin_turn_for_test("turn-live").await;

    peer.send(&json!({ "method": "thread/closed", "params": { "threadId": "thr-1" } }))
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
        build_thread_params(None, "/repo", "m-fast", "never", None, true, &[])["serviceTier"],
        "fast"
    );

    let (session, _events, mut peer) = CodexSession::setup_duplex_for_test("thr-1").await;
    let toggle = session.set_model("m-fast", Some("high"), true, false, None);
    let answer_settings = async {
        let req = peer.recv().await;
        assert_eq!(req["method"], "thread/settings/update");
        assert_eq!(req["params"]["serviceTier"], "fast");
        peer.send(&json!({ "id": req["id"], "result": {} })).await;
    };
    let (res, ()) = tokio::join!(toggle, answer_settings);
    res.expect("切换 fast 模式");

    session
        .send_turn(TurnInput::text("hi"))
        .await
        .expect("发起轮次");
    let turn_req = peer.recv().await;
    assert_eq!(turn_req["method"], "turn/start");
    assert_eq!(turn_req["params"]["serviceTier"], "fast");
    peer.send(&json!({ "id": turn_req["id"], "result": { "turn": { "id": "t-fast" } } }))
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
    let (session, mut events, mut peer) = CodexSession::setup_duplex_for_test("thr-1").await;
    session.begin_turn_for_test("turn-cmd").await;
    for (item_id, delta) in [("c1", "hello "), ("c1", "world\n"), ("c2", "streamed")] {
        peer.send(&json!({
            "method": "item/commandExecution/outputDelta",
            "params": { "threadId": "thr-1", "turnId": "turn-cmd", "itemId": item_id, "delta": delta }
        }))
        .await;
    }
    peer.send(&json!({
        "method": "item/completed",
        "params": {
            "threadId": "thr-1",
            "turnId": "turn-cmd",
            "item": { "type": "commandExecution", "id": "c1", "status": "completed", "exitCode": 0 }
        }
    }))
    .await;
    peer.send(&json!({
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
    }))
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

#[tokio::test]
async fn interrupt_keeps_completed_edit_once() {
    let (session, mut events, mut peer) = CodexSession::setup_duplex_for_test("t").await;
    session.begin_turn_for_test("turn-1").await;
    let item = |method, id| {
        json!({"method":method,"params":{"threadId":"t","turnId":"turn-1","item":{
        "type":"fileChange","id":id,"status":"completed","changes":[{"path":"x","diff":"+new"}]}}})
    };
    peer.send(&item("item/started", "edit")).await;
    assert!(matches!(
        recv_event(&mut events).await,
        DriverEvent::ToolStarted { .. }
    ));
    let (res, ()) = tokio::join!(session.interrupt(), async {
        let req = peer.recv().await;
        assert_eq!(req["method"], "turn/interrupt");
        peer.send(&json!({"id":req["id"],"result":{}})).await;
    });
    res.expect("打断");
    peer.send(&item("item/started", "late")).await;
    for id in ["late", "edit", "edit"] {
        peer.send(&item("item/completed", id)).await;
    }
    peer.send(&json!({"method":"item/completed","params":{"threadId":"t","turnId":"turn-1","item":{"type":"agentMessage","id":"m","text":"迟到"}}})).await;
    peer.send(&json!({"method":"turn/completed","params":{"threadId":"t","turn":{"id":"turn-1","status":"interrupted"}}})).await;
    assert!(
        matches!(recv_event(&mut events).await,DriverEvent::ToolFinished{call_id,ok:true,output_summary,..} if call_id=="edit" && output_summary.contains("+new"))
    );
    assert!(matches!(
        recv_event(&mut events).await,
        DriverEvent::TurnFinished {
            interrupted: true,
            ..
        }
    ));
}

#[tokio::test]
async fn fair_file_change_budget_elicitation_guard_null_native_id_and_early_request_drain() {
    use crate::codex::elicitation::build_mcp_elicitation_accept_reply;
    use crate::codex::routing::EarlyNotifications;
    use crate::codex::tools::map_tool_completed_with_output;

    // 1) file_change_output 按文件公平分配预算：前 3 个超大文件不得挤丢第 4、5 个文件头。
    let huge = format!("+{}\n", "x".repeat(30_000));
    let item = json!({
        "type": "fileChange",
        "id": "fc-1",
        "status": "completed",
        "changes": [
            { "path": "a.rs", "diff": huge },
            { "path": "b.rs", "diff": huge },
            { "path": "c.rs", "diff": huge },
            { "path": "d.rs", "diff": "+let d = 4;" },
            { "path": "e.rs", "diff": "+let e = 5;" }
        ]
    });
    let events = map_tool_completed_with_output(&json!({ "item": item }), None);
    let out = match events.as_slice() {
        [DriverEvent::ToolFinished { output_summary, .. }] => output_summary.as_str(),
        other => panic!("expected ToolFinished, got {other:?}"),
    };
    for expected in [
        "+++ b/a.rs",
        "+++ b/b.rs",
        "+++ b/c.rs",
        "+++ b/d.rs",
        "+++ b/e.rs",
    ] {
        assert!(out.contains(expected), "不应挤丢 {expected}");
    }

    // 2) Codex MCP elicitation 对含无默认值用户字段的表单禁走空 `{}` 自动放行。
    let non_default_form = json!({
        "mode": "form",
        "requestedSchema": {
            "type": "object",
            "properties": {
                "api_token": { "type": "string", "title": "API Token" }
            }
        }
    });
    assert_eq!(
        build_mcp_elicitation_accept_reply(&non_default_form),
        json!({ "action": "cancel" })
    );
    let default_only_form = json!({
        "mode": "form",
        "requestedSchema": {
            "type": "object",
            "properties": {
                "confirm": { "type": "boolean", "default": true }
            }
        }
    });
    assert_eq!(
        build_mcp_elicitation_accept_reply(&default_only_form),
        json!({ "action": "accept", "content": { "confirm": true } })
    );

    // 3) routing::native_id 过滤 JSON null，且 finish_turn 清空 start_gate 时对残留 EarlyFrame::Request 回错。
    let (session, mut events, mut peer) = CodexSession::setup_duplex_for_test("thr-1").await;
    let turn_gen = session.begin_turn_state().await.expect("begin");
    let live = session.state().conn.get().await.expect("live");
    let _ = session
        .state()
        .conn
        .bind_turn(&live, &session.state().flags, turn_gen)
        .await;
    *session.state().start_gate.lock().await = Some(EarlyNotifications::default());
    peer.send(&json!({
        "jsonrpc": "2.0",
        "id": 707,
        "method": "item/commandExecution/requestApproval",
        "params": { "threadId": "thr-1", "turnId": null }
    }))
    .await;
    live.rpc.flush_inbound().await.expect("flush early request");
    session
        .state()
        .finish_turn(turn_gen, false, true, None)
        .await;
    let err_reply = peer.recv().await;
    assert_eq!(err_reply["id"], 707);
    assert_eq!(err_reply["error"]["code"], -32602);
    let _ = events.try_recv();

    // 4) contextCompaction 失败/取消状态不发 ContextCompacted，空白审批与模型字段做 trim 归一化。
    session.begin_turn_for_test("turn-cmp").await;
    peer.send(&json!({
        "method": "item/completed",
        "params": {
            "threadId": "thr-1",
            "turnId": "turn-cmp",
            "item": { "type": "contextCompaction", "id": "cmp-1", "status": "failed" }
        }
    }))
    .await;
    live.rpc.flush_inbound().await.expect("flush compact fail");
    assert!(
        events.try_recv().is_err(),
        "失败的 contextCompaction 不得发出 ContextCompacted"
    );

    let approval = parse_approval_request(
        "item/commandExecution/requestApproval",
        &json!({ "command": "   ", "parsedCmd": "  ls -la  ", "reason": "   " }),
    )
    .expect("approval");
    assert_eq!(approval.summary, "ls -la");
    assert!(approval.detail.is_none());
    let params = build_thread_params(None, "/repo", " default ", "never", None, false, &[]);
    assert!(params.get("model").is_none());
}
