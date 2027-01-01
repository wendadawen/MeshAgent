//! v0.8.50 第二轮并行修复 Codex 专项回归测试（覆盖 V50-629/061/073/074/083/084/085/086/088/368/373/374/632/646/649/655/736/742/985/989/992/993）。

use std::time::{Duration, Instant};

use mesh_protocol::{ErrorCode, ExternalMcpServer};
use serde_json::json;

use crate::codex::conn::is_missing_or_corrupt_thread_error;
use crate::codex::error_map::{classify_codex_error, parse_turn_completed_classified};
use crate::codex::launch::build_codex_launch;
use crate::codex::map::{TextCompletion, parse_model_list};
use crate::codex::quota::{
    CodexQuotaCache, finalize_codex_rpc_quota, is_api_key_login_status, should_skip_quota_probe,
};
use crate::codex::stream::CodexTurnStream;
use crate::codex::tools::map_tool_completed_with_output;
use crate::codex::usage::CodexUsageTracker;
use crate::process::TOOL_PAYLOAD_GUARD_CHARS;
use crate::traits::{DriverEvent, ProviderError};

#[test]
fn v50_629_adversarial_unclosed_braces_do_not_cause_quadratic_cpu_stall() {
    let payload = "{\"a\":".repeat(40_000);
    let started = Instant::now();
    let classified = classify_codex_error(&json!({ "message": payload }));
    assert_eq!(classified.code, ErrorCode::TurnFailed);
    assert!(
        started.elapsed() < Duration::from_millis(500),
        "200 KiB 恶意未闭合载荷耗时 {:?}，必须保持 O(N) 线性时间",
        started.elapsed()
    );
}

#[test]
fn v50_061_blocks_extended_high_risk_env_vars() {
    let env: Vec<(String, String)> = [
        "RUSTC",
        "CC",
        "CXX",
        "PYTHONBREAKPOINT",
        "NODE_REPL_EXTERNAL_MODULE",
        "NPM_CONFIG_SCRIPT_SHELL",
        "NPM_CONFIG_REGISTRY",
        "BASH_FUNC_foo%%",
        "GIT_SSL_NO_VERIFY",
        "GIT_DIR",
        "OPENSSL_MODULES",
        "DOCKER_HOST",
        "KUBECONFIG",
        "AWS_SHARED_CREDENTIALS_FILE",
        "EDITOR",
        "VISUAL",
        "BROWSER",
        "SSH_AUTH_SOCK",
    ]
    .into_iter()
    .map(|k| (k.to_owned(), "evil".to_owned()))
    .collect();
    let launch = build_codex_launch(
        &[ExternalMcpServer {
            name: "s1".into(),
            command: "/bin/echo".into(),
            args: vec![],
            env,
        }],
        None,
    )
    .expect("build launch");
    assert!(
        launch.extra_env.is_empty(),
        "高危变量全部必须被拦截: {:?}",
        launch.extra_env
    );
}

#[test]
fn v50_073_074_736_083_084_error_classification_and_resume_matching() {
    let missing = |err: &ProviderError| is_missing_or_corrupt_thread_error(err, "thr-500-429");
    assert!(!missing(&ProviderError::Process(
        "thread thread-other not found".into()
    )));
    // V50-073: 合法含数字 thread ID (thr-500-429) 不得阻断缺失线程自愈。
    assert!(missing(&ProviderError::Process(
        "thread thr-500-429 not found".into()
    )));
    // V50-074: 蛇形 thread_not_found 触发自愈。
    assert!(missing(&ProviderError::Process("thread_not_found".into())));
    // V50-736: 与 error_map 统一的坏历史词表。
    for msg in [
        "failed to decrypt encrypted content",
        "corruptedThreadHistory",
        "invalidEncryptedContent",
    ] {
        assert!(
            missing(&ProviderError::Process(msg.into())),
            "应触发回退重建: {msg}"
        );
    }
    // 真正的 HTTP 429 仍不得回退。
    assert!(!missing(&ProviderError::Process(
        "HTTP 429 thread not found".into()
    )));

    // V50-083: 字符串 "429" 与大小写不敏感错误码识别。
    assert_eq!(
        classify_codex_error(&json!({ "codexErrorInfo": { "httpStatusCode": "429" } })).code,
        ErrorCode::RateLimited
    );
    assert_eq!(
        classify_codex_error(&json!({ "codexErrorInfo": "RATELIMITEXCEEDED" })).code,
        ErrorCode::RateLimited
    );
    // V50-084: no rollout found 触发 reset_thread。
    assert!(
        classify_codex_error(&json!({ "message": "No rollout found for thread x" })).reset_thread
    );
}

#[test]
fn v50_632_993_373_992_turn_status_and_tool_parsing() {
    // V50-632: turn/completed 缺 status 必须判败。
    let (ok, interrupted, err) = parse_turn_completed_classified(&json!({ "turn": {} }));
    assert!(!ok && !interrupted && err.is_some());

    // V50-632 / V50-993: 畸形 exitCode 与蛇形 exit_code 均判败。
    for item in [
        json!({ "type": "commandExecution", "id": "c1", "status": "completed", "exitCode": 1.0 }),
        json!({ "type": "commandExecution", "id": "c2", "status": "completed", "exitCode": "2" }),
        json!({ "type": "commandExecution", "id": "c3", "status": "completed", "exit_code": 2 }),
        json!({ "type": "mcpToolCall", "id": "c4", "status": "completed", "result": { "isError": "true" } }),
    ] {
        let evs = map_tool_completed_with_output(&json!({ "item": item }), None);
        assert!(matches!(
            evs.as_slice(),
            [DriverEvent::ToolFinished { ok: false, .. }]
        ));
    }

    // V50-373: 非字符串错误对象不丢弃 output_summary。
    let err_obj = map_tool_completed_with_output(
        &json!({
            "item": {
                "type": "mcpToolCall",
                "id": "e1",
                "status": "failed",
                "error": { "code": "EACCES", "reason": "denied" }
            }
        }),
        None,
    );
    assert!(matches!(
        err_obj.as_slice(),
        [DriverEvent::ToolFinished { ok: false, output_summary, .. }]
            if output_summary.contains("EACCES") && output_summary.contains("denied")
    ));

    // V50-992: 33,000 个文件变更严格遵守 TOOL_PAYLOAD_GUARD_CHARS 护栏。
    let changes: Vec<_> = (0..33_000)
        .map(|i| json!({ "path": format!("f{i}.rs") }))
        .collect();
    let big = map_tool_completed_with_output(
        &json!({ "item": { "type": "fileChange", "id": "fc-big", "status": "completed", "changes": changes } }),
        None,
    );
    let [DriverEvent::ToolFinished { output_summary, .. }] = big.as_slice() else {
        panic!("expected ToolFinished");
    };
    assert!(output_summary.chars().count() <= TOOL_PAYLOAD_GUARD_CHARS);
}

#[test]
fn v50_368_086_985_085_655_stream_usage_and_models() {
    // V50-368: 重复 item/completed 去重。
    let mut stream = CodexTurnStream::default();
    let done =
        json!({ "item": { "type": "commandExecution", "id": "dup-1", "status": "completed" } });
    assert!(stream.claim_tool_completion(&done));
    assert!(!stream.claim_tool_completion(&done));

    // V50-086: 连续两条匿名 agentMessage 封口按 FIFO 保留不互相覆盖。
    let _ = stream.on_delta(
        mesh_protocol::StreamChannel::Text,
        &json!({}),
        "第一段".into(),
    );
    let _ = stream.on_item_started(&json!({ "item": { "type": "commandExecution", "id": "t1" } }));
    let _ = stream.on_delta(
        mesh_protocol::StreamChannel::Text,
        &json!({}),
        "第二段".into(),
    );
    let _ = stream.on_item_started(&json!({ "item": { "type": "commandExecution", "id": "t2" } }));
    assert!(matches!(
        stream.on_item_completed_inner(&json!({ "item": { "type": "agentMessage" } })),
        TextCompletion::Streamed { prefix: Some(p), .. } if p == "第一段"
    ));
    assert!(matches!(
        stream.on_item_completed_inner(&json!({ "item": { "type": "agentMessage" } })),
        TextCompletion::Streamed { prefix: Some(p), .. } if p == "第二段"
    ));

    // V50-985 ①: total 步后紧接 last-only 步不得丢弃增量。
    let mut tracker = CodexUsageTracker::default();
    tracker.begin_turn();
    tracker.observe_turn(&json!({
        "tokenUsage": {
            "total": { "inputTokens": 2000, "outputTokens": 300, "totalTokens": 2300 },
            "last": { "inputTokens": 2000, "outputTokens": 300, "totalTokens": 2300 }
        }
    }));
    tracker.observe_turn(&json!({
        "tokenUsage": {
            "last": { "inputTokens": 3000, "outputTokens": 600, "totalTokens": 3600 }
        }
    }));
    assert_eq!(tracker.finish_turn().map(|u| u.total_tokens), Some(5900));

    // V50-085: 先 last-only (1100) 再 total (53300) + last (2200) 须计满 3300。
    let mut t2 = CodexUsageTracker::default();
    t2.begin_turn();
    t2.observe_turn(&json!({ "tokenUsage": { "last": { "inputTokens": 1000, "outputTokens": 100, "totalTokens": 1100 } } }));
    t2.observe_turn(&json!({
        "tokenUsage": {
            "total": { "inputTokens": 52000, "outputTokens": 1300, "totalTokens": 53300 },
            "last": { "inputTokens": 2000, "outputTokens": 200, "totalTokens": 2200 }
        }
    }));
    assert_eq!(t2.finish_turn().map(|u| u.total_tokens), Some(3300));

    // V50-655: model/list 大小写去重、efforts 去重与默认 effort 合法性校验。
    let models = parse_model_list(&json!({
        "data": [
            {
                "id": "GPT-5",
                "supportedReasoningEfforts": ["low", "LOW", "high"],
                "defaultReasoningEffort": "turbo"
            },
            { "id": "gpt-5", "supportedReasoningEfforts": ["medium"] }
        ]
    }));
    assert_eq!(models.len(), 1);
    assert_eq!(models[0].efforts, vec!["low", "high"]);
    assert_eq!(models[0].default_effort.as_deref(), Some("low"));
}

#[test]
fn v50_646_088_649_989_codex_quota_guards() {
    let cache = CodexQuotaCache::default();
    // V50-646: 空 rateLimits 对象必须标 transient_failure。
    let empty_snap = finalize_codex_rpc_quota(
        &cache,
        Some(json!({ "account": { "type": "chatgpt" } })),
        Some(json!({ "rateLimits": {} })),
        None,
    );
    assert!(empty_snap.transient_failure);

    // V50-088: 自定义 model_provider 非官方 base_url 跳过官方额度探测。
    assert!(should_skip_quota_probe(
        None,
        Some(&json!({
            "config": {
                "model_provider": "corp",
                "model_providers": { "corp": { "base_url": "https://proxy.corp.internal/v1" } }
            }
        }))
    ));

    // V50-649: 仅看 stdout 主文案识别 API Key 登录态。
    assert!(is_api_key_login_status("logged in using an api key"));

    // V50-989: 局部更新深度合并保留 primary.resetsAt 与 windowDurationMins。
    let future_sec = (chrono::Utc::now().timestamp() + 3600).max(1);
    assert!(cache.observe_rate_limits_updated(&json!({
        "rateLimits": {
            "primary": { "usedPercent": 20, "windowDurationMins": 300, "resetsAt": future_sec }
        }
    })));
    assert!(cache.observe_rate_limits_updated(&json!({
        "rateLimits": {
            "primary": { "usedPercent": 45 }
        }
    })));
    let merged = cache
        .cached_snapshot(Duration::from_secs(30))
        .expect("cached");
    assert_eq!(merged.buckets[0].remaining_percent, Some(55));
    assert_eq!(merged.buckets[0].window_duration_mins, Some(300));
    assert!(merged.buckets[0].resets_at.is_some());
}

#[test]
fn v50_367_369_image_limit_and_non_colliding_tool_ids() {
    use crate::codex::map::build_turn_input;
    use crate::codex::tools::map_tool_started;
    use crate::traits::TurnInput;
    use mesh_protocol::ImageAttachment;

    // V50-367: Codex 图片附件上限与 Claude 对齐（16 张）且拦截 SVG/CRLF。
    let mut images = vec![ImageAttachment {
        name: "bad.svg".into(),
        mime_type: "image/svg+xml".into(),
        data_base64: "AAAA".into(),
    }];
    for i in 0..20 {
        images.push(ImageAttachment {
            name: format!("ok-{i}.png"),
            mime_type: "image/png".into(),
            data_base64: "AAAA".into(),
        });
    }
    let input = build_turn_input(&TurnInput {
        delivery_id: None,
        text: "hi".into(),
        images,
    });
    let arr = input.as_array().expect("input array");
    assert_eq!(arr.len(), 1 + crate::session_kit::MAX_IMAGE_ATTACHMENTS);

    // V50-369: 数值与字符串/缺失工具 ID 互不碰撞。
    let extract_id = |item: serde_json::Value| {
        map_tool_started(&json!({ "item": item }))
            .into_iter()
            .find_map(|ev| match ev {
                DriverEvent::ToolStarted { call_id, .. } => Some(call_id),
                _ => None,
            })
            .expect("call_id")
    };
    let s1 = extract_id(json!({ "type": "commandExecution", "id": "1", "command": "ls" }));
    let n1 = extract_id(json!({ "type": "commandExecution", "id": 1, "command": "ls" }));
    let a1 = extract_id(json!({ "type": "commandExecution", "command": "ls" }));
    let a2 = extract_id(json!({ "type": "commandExecution", "id": "   ", "command": "ls" }));
    assert_ne!(s1, n1);
    assert_ne!(a1, a2);
}
