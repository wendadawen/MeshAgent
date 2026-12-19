//! `web_control` 与 `web_dialog` 单元测试（零外部重进程、零固定 sleep）。

use std::collections::HashSet;
use std::time::Duration;

use mesh_protocol::{
    CdpTargetInfo, Event, WebControlHolder, WebDialogKind, WebFileChooserMode, WebPointerAction,
};
use serde_json::json;
use tokio::time::Instant;

use super::{
    AdaptiveFrameWindow, FrameDedup, HUMAN_LOCK_DENIED_MSG, MAX_FRAMES_IN_FLIGHT,
    MAX_TABS_PER_SESSION, MIN_FRAMES_IN_FLIGHT, SessionTabQuota, WebControlRegistry,
    extract_agent_pointer, human_lock_error_response, is_cdp_write_method,
};
use crate::workspace::web_dialog::{
    build_apply_select_expr, handle_js_dialog_params, parse_file_chooser_intercepted,
    parse_js_dialog_opening, parse_select_probe_result, validate_file_input_paths_async,
};

fn target(id: &str, url: &str) -> CdpTargetInfo {
    CdpTargetInfo {
        id: id.into(),
        title: id.into(),
        url: url.into(),
        ws_url: format!("ws://127.0.0.1:9222/devtools/page/{id}"),
    }
}

#[tokio::test(start_paused = true)]
async fn adaptive_frame_window_scales_with_rtt_and_expires_lost_acks() {
    let mut win = AdaptiveFrameWindow::new(2);
    assert_eq!(win.window(), 2);

    // 低延迟（<= 33ms）连续确认应逐步放宽在途帧窗至上限 6。
    let mut frame_id = 1;
    for _ in 0..10 {
        let now = Instant::now();
        assert!(win.can_send(now));
        win.on_send(frame_id, now);
        tokio::time::advance(Duration::from_millis(12)).await;
        let rtt = win.on_ack(frame_id, Instant::now());
        assert_eq!(rtt, Some(12));
        frame_id += 1;
    }
    assert_eq!(win.window(), MAX_FRAMES_IN_FLIGHT);
    assert_eq!(win.target_jpeg_quality(), 68);
    assert_eq!(win.min_frame_interval(), Duration::from_millis(33));

    // 高延迟（> 120ms）连续确认应迅速收敛到 1 帧并降低画质防堆积。
    for _ in 0..2 {
        let now = Instant::now();
        win.on_send(frame_id, now);
        tokio::time::advance(Duration::from_millis(180)).await;
        assert_eq!(win.on_ack(frame_id, Instant::now()), Some(180));
        frame_id += 1;
    }
    assert_eq!(win.window(), MIN_FRAMES_IN_FLIGHT);
    assert_eq!(win.target_jpeg_quality(), 46);
    assert_eq!(win.min_frame_interval(), Duration::from_millis(100));

    // 占满窗口后阻止继续发送，丢包超时后自动回收槽位不死锁。
    let start = Instant::now();
    win.on_send(frame_id, start);
    assert!(!win.can_send(start));
    tokio::time::advance(Duration::from_secs(3)).await;
    assert!(win.can_send(Instant::now()));
    assert_eq!(win.in_flight_len(), 0);

    // 累积 ACK：确认较新帧自动清理之前跳过的旧帧；cancel_in_flight 即时撤销被覆盖帧占位。
    let mut win2 = AdaptiveFrameWindow::new(4);
    let t0 = Instant::now();
    win2.on_send(10, t0);
    win2.on_send(11, t0);
    win2.on_send(12, t0);
    win2.cancel_in_flight(11);
    assert_eq!(win2.in_flight_len(), 2);
    tokio::time::advance(Duration::from_millis(15)).await;
    assert_eq!(win2.on_ack(12, Instant::now()), Some(15));
    assert_eq!(win2.in_flight_len(), 0);
}

#[test]
fn frame_dedup_skips_exact_duplicates_and_resets_cleanly() {
    let mut dedup = FrameDedup::default();
    assert!(!dedup.is_duplicate("frame-a"));
    assert!(dedup.is_duplicate("frame-a"));
    assert!(!dedup.is_duplicate("frame-b"));
    dedup.reset();
    assert!(!dedup.is_duplicate("frame-b"));
}

#[test]
fn control_registry_locks_writes_and_allows_reads() {
    let reg = WebControlRegistry::default();
    assert!(!reg.is_human_locked("s1"));
    assert_eq!(reg.get("s1").holder, WebControlHolder::Ai);

    let locked = reg.set("s1", WebControlHolder::Human);
    assert_eq!(locked.holder, WebControlHolder::Human);
    assert!(reg.is_human_locked("s1"));
    assert!(!reg.is_human_locked("s2"));
    assert!(reg.has_any_human_lock());

    for write_method in [
        "Input.dispatchMouseEvent",
        "Input.dispatchKeyEvent",
        "Input.insertText",
        "Page.navigate",
        "Page.reload",
        "Page.captureScreenshot",
        "Page.getResourceContent",
        "Page.handleJavaScriptDialog",
        "DOM.setFileInputFiles",
        "DOM.getOuterHTML",
        "DOM.getAttributes",
        "DOM.requestChildNodes",
        "Target.createTarget",
        "Target.closeTarget",
        "Target.getTargets",
        "Target.getTargetInfo",
        "Target.attachToTarget",
        "Target.detachFromTarget",
        "Target.setAutoAttach",
        "Target.setDiscoverTargets",
        "Target.sendMessageToTarget",
        "Runtime.evaluate",
        "Runtime.callFunctionOn",
        "Runtime.getProperties",
        "Runtime.releaseObject",
        "Runtime.releaseObjectGroup",
        "Network.enable",
        "Network.getResponseBody",
        "Network.setCookie",
        "Storage.clearDataForOrigin",
        "DOMStorage.setDOMStorageItem",
        "Browser.close",
    ] {
        assert!(
            is_cdp_write_method(write_method),
            "人工锁期间必须拦截写/执行/高敏方法 {write_method}"
        );
    }
    for read_method in [
        "Page.enable",
        "Accessibility.getFullAXTree",
        "DOM.getDocument",
        "DOM.describeNode",
        "Runtime.enable",
        "Page.getNavigationHistory",
        "Console.enable",
    ] {
        assert!(
            !is_cdp_write_method(read_method),
            "人工锁期间应放行严格只读白名单方法 {read_method}"
        );
    }

    let err = human_lock_error_response(Some(&json!(42)), Some(&json!("sess-x")));
    assert_eq!(err["id"], 42);
    assert_eq!(err["sessionId"], "sess-x");
    assert_eq!(err["error"]["code"], -32000);
    assert_eq!(err["error"]["message"], HUMAN_LOCK_DENIED_MSG);
    assert_eq!(err["error"]["data"]["reason"], "human_control_locked");

    let unlocked = reg.set("s1", WebControlHolder::Ai);
    assert_eq!(unlocked.holder, WebControlHolder::Ai);
    assert!(!reg.is_human_locked("s1"));
    assert!(!reg.has_any_human_lock());
    reg.remove("s1");
    assert_eq!(reg.get("s1").updated_at, 0);
}

#[test]
fn agent_pointer_extraction_covers_mouse_and_touch() {
    assert_eq!(
        extract_agent_pointer(
            "Input.dispatchMouseEvent",
            &json!({"type":"mousePressed","x":120.4,"y":240.6})
        ),
        Some((120, 241, WebPointerAction::Click))
    );
    assert_eq!(
        extract_agent_pointer(
            "Input.dispatchMouseEvent",
            &json!({"type":"mouseMoved","x":10,"y":20})
        ),
        Some((10, 20, WebPointerAction::Move))
    );
    assert_eq!(
        extract_agent_pointer(
            "Input.dispatchTouchEvent",
            &json!({"type":"touchStart","touchPoints":[{"x":55.2,"y":88.8}]})
        ),
        Some((55, 89, WebPointerAction::Click))
    );
    assert_eq!(
        extract_agent_pointer(
            "Input.dispatchMouseEvent",
            &json!({"type":"mouseReleased","x":10,"y":20})
        ),
        None
    );
}

#[test]
fn session_tab_quota_reuses_blank_and_evicts_lru_idle_tabs() {
    let mut quota = SessionTabQuota::default();
    let blank_a = target("blank-a", "about:blank");
    let blank_b = target("blank-b", "chrome://newtab/");
    quota.record_tab("blank-a", "sess-a", 10);
    quota.record_tab("blank-b", "sess-b", 20);

    let reused = quota.find_reusable_blank("sess-a", &[blank_a.clone(), blank_b.clone()]);
    assert_eq!(reused.as_ref().map(|t| t.id.as_str()), Some("blank-a"));

    // 超出单会话上限时只回收最久未用的非当前标签。
    let mut live = Vec::new();
    for i in 0..(MAX_TABS_PER_SESSION + 2) {
        let id = format!("t-{i}");
        live.push(target(&id, "https://example.com"));
        quota.record_tab(&id, "sess-a", (i as u64 + 1) * 100);
    }
    let active = HashSet::from(["t-0".to_owned()]);
    let evict = quota.eviction_candidates_for_add("sess-a", &live, &active, 0);
    assert_eq!(evict, vec!["t-1".to_owned(), "t-2".to_owned()]);

    // 配额恰好满（len == MAX_TABS_PER_SESSION）时准备新建 1 个标签必须先腾出 1 槽，且遵守真 LRU。
    let mut q2 = SessionTabQuota::default();
    let mut exact = Vec::new();
    for i in 0..MAX_TABS_PER_SESSION {
        let id = format!("e-{i}");
        exact.push(target(&id, "https://example.com"));
        q2.record_tab(&id, "sess-b", (i as u64 + 1) * 100);
    }
    // 触摸最早创建的 e-0 后，最久未用应变为 e-1。
    q2.touch_tab("e-0", 99_999);
    let (reused_none, evict_one) =
        q2.cdp_new_tab_quota_prepare("sess-b", &exact, &HashSet::new(), false, 100_000);
    assert!(reused_none.is_none());
    assert_eq!(evict_one, vec!["e-1".to_owned()]);
    // 未实际关页前不得提前删除账本。
    assert_eq!(q2.owner_of("e-1"), Some("sess-b"));
    q2.remove_session("sess-b");
    assert!(q2.owner_of("e-0").is_none());
}

#[tokio::test]
async fn cdp_dialog_select_and_file_chooser_helpers_roundtrip_and_confine_paths() {
    let ev = parse_js_dialog_opening(
        "tab-1",
        &json!({"type":"prompt","message":"请输入名称","defaultPrompt":"默认","url":"https://a.test"}),
    );
    assert!(matches!(
        ev,
        Some(Event::WebDialogOpening {
            dialog_type: WebDialogKind::Prompt,
            default_prompt: Some(ref p),
            ..
        }) if p == "默认"
    ));
    assert_eq!(
        handle_js_dialog_params(true, Some("hello")),
        json!({"accept": true, "promptText": "hello"})
    );

    let fc = parse_file_chooser_intercepted(
        "tab-1",
        &json!({"backendNodeId": 99, "mode": "selectMultiple", "accept": [".png"]}),
    );
    assert!(matches!(
        fc,
        Some(Event::WebFileChooser {
            backend_node_id: 99,
            mode: WebFileChooserMode::Multiple,
            ..
        })
    ));

    let sel = parse_select_probe_result(
        "tab-1",
        10,
        20,
        &json!({
            "result": { "result": { "value": {
                "selector_id": "sel-1",
                "multiple": false,
                "options": [
                    { "label": "选项 A", "value": "a", "index": 0, "selected": true, "disabled": false },
                    { "label": "选项 B", "value": "b", "index": 1, "selected": false, "disabled": false }
                ]
            }}}
        }),
    );
    assert!(matches!(
        sel,
        Some(Event::WebSelectMenu { ref selector_id, ref options, .. })
            if selector_id == "sel-1" && options.len() == 2
    ));
    let expr = build_apply_select_expr("sel\"1", &[1]);
    assert!(expr.contains("dispatchEvent(new Event('change'"));
    assert!(expr.contains("sel\\\"1"));

    // 工作区文件上传路径边界校验：拒绝越权与穿越，放行工作区内普通文件。
    let root = std::env::temp_dir().join(format!("mesh-web-upload-test-{}", uuid::Uuid::new_v4()));
    let outside = std::env::temp_dir().join(format!("mesh-web-outside-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(root.join("docs")).unwrap();
    std::fs::create_dir_all(&outside).unwrap();
    let ok_file = root.join("docs/a.txt");
    let bad_file = outside.join("secret.txt");
    std::fs::write(&ok_file, "ok").unwrap();
    std::fs::write(&bad_file, "secret").unwrap();

    let validated =
        validate_file_input_paths_async(root.clone(), outside.clone(), vec!["docs/a.txt".into()])
            .await
            .unwrap();
    assert_eq!(validated.len(), 1);
    for denied in [
        vec!["../secret.txt".into()],
        vec![bad_file.to_string_lossy().into_owned()],
        vec!["docs".into()],
        vec![],
    ] {
        assert!(
            validate_file_input_paths_async(root.clone(), outside.clone(), denied)
                .await
                .is_err()
        );
    }

    // 敏感凭据与 `.git/` 内部文件即便在工作区内也必须被拦截。
    std::fs::write(root.join(".env"), "SECRET=1").unwrap();
    std::fs::create_dir_all(root.join(".git")).unwrap();
    std::fs::write(root.join(".git/config"), "[core]").unwrap();
    assert!(
        validate_file_input_paths_async(root.clone(), outside.clone(), vec![".env".into()])
            .await
            .is_err()
    );
    assert!(
        validate_file_input_paths_async(root.clone(), outside.clone(), vec![".git/config".into()])
            .await
            .is_err()
    );

    let _ = std::fs::remove_dir_all(&root);
    let _ = std::fs::remove_dir_all(&outside);
}

#[tokio::test]
async fn validate_file_input_paths_async_blocks_data_dir_secrets() {
    let root = std::env::temp_dir().join(format!("mesh-web-upload-async-{}", uuid::Uuid::new_v4()));
    let secrets = root.join("secrets");
    std::fs::create_dir_all(&secrets).unwrap();
    let tok = secrets.join("hub.token");
    let ok = root.join("ok.txt");
    std::fs::write(&tok, "secret").unwrap();
    std::fs::write(&ok, "ok").unwrap();

    // 当工作区与 data_dir 重合时，异步校验必须接入 PathPolicy 拦截 secrets 目录。
    assert!(
        validate_file_input_paths_async(
            root.clone(),
            root.clone(),
            vec!["secrets/hub.token".into()],
        )
        .await
        .is_err()
    );
    assert!(
        validate_file_input_paths_async(root.clone(), root.clone(), vec!["ok.txt".into()])
            .await
            .is_ok()
    );
    let _ = std::fs::remove_dir_all(&root);
}
