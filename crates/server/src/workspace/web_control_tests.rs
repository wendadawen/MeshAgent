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
    parse_js_dialog_opening, parse_select_probe_result, validate_file_input_paths,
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

    for write_method in [
        "Input.dispatchMouseEvent",
        "Input.dispatchKeyEvent",
        "Input.insertText",
        "Page.navigate",
        "Page.reload",
        "Page.handleJavaScriptDialog",
        "DOM.setFileInputFiles",
        "Target.createTarget",
        "Target.closeTarget",
    ] {
        assert!(
            is_cdp_write_method(write_method),
            "应拦截写操作 {write_method}"
        );
    }
    for read_method in [
        "Page.captureScreenshot",
        "Accessibility.getFullAXTree",
        "DOM.getDocument",
        "Runtime.evaluate",
        "Page.getNavigationHistory",
        "Console.enable",
    ] {
        assert!(
            !is_cdp_write_method(read_method),
            "应放行只读操作 {read_method}"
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
    let evict = quota.eviction_candidates("sess-a", &live, &active);
    assert_eq!(evict, vec!["t-1".to_owned(), "t-2".to_owned()]);
}

#[test]
fn cdp_dialog_select_and_file_chooser_helpers_roundtrip_and_confine_paths() {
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

    let validated = validate_file_input_paths(&root, &["docs/a.txt".into()]).unwrap();
    assert_eq!(validated.len(), 1);
    assert!(validate_file_input_paths(&root, &["../secret.txt".into()]).is_err());
    assert!(validate_file_input_paths(&root, &[bad_file.to_string_lossy().into_owned()]).is_err());
    assert!(validate_file_input_paths(&root, &["docs".into()]).is_err());
    assert!(validate_file_input_paths(&root, &[]).is_err());

    let _ = std::fs::remove_dir_all(&root);
    let _ = std::fs::remove_dir_all(&outside);
}
