//! `web_control` 与 `web_dialog` 单元测试（零外部重进程、零固定 sleep）。

use std::collections::HashSet;
use std::time::Duration;

use mesh_protocol::{CdpTargetInfo, Event, WebDialogKind, WebFileChooserMode, WebPointerAction};
use serde_json::json;
use tokio::time::Instant;

use super::{
    AdaptiveFrameWindow, FrameDedup, MAX_FRAMES_IN_FLIGHT, MAX_TABS_PER_SESSION,
    MIN_FRAMES_IN_FLIGHT, SessionTabQuota, extract_agent_pointer,
};
use crate::workspace::web_dialog::{
    build_apply_select_expr, handle_js_dialog_params, owner_download_subdir,
    parse_file_chooser_intercepted, parse_js_dialog_opening, parse_select_probe_result,
    validate_file_input_paths_async,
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

    // 未标记为冷启动占位页的无归属空白页（如其他会话在途 Target.createTarget 或探活页）绝不能被误抢复用。
    let inflight_blank = target("inflight-blank", "about:blank");
    assert!(
        quota
            .find_reusable_blank("sess-c", std::slice::from_ref(&inflight_blank))
            .is_none()
    );

    // 明确标记为冷启动占位页的空白页在被 sess-c 复用时，必须立刻登记归属给 sess-c 并移出 boot_blanks。
    let boot_blank = target("boot-blank", "about:blank");
    quota.mark_boot_blanks(std::slice::from_ref(&boot_blank));
    assert!(!quota.has_real_tabs(std::slice::from_ref(&boot_blank)));
    let (claimed, evict_none) = quota.cdp_new_tab_quota_prepare(
        "sess-c",
        std::slice::from_ref(&boot_blank),
        &HashSet::new(),
        true,
        50,
    );
    assert_eq!(claimed.as_ref().map(|t| t.id.as_str()), Some("boot-blank"));
    assert!(evict_none.is_empty());
    assert_eq!(quota.owner_of("boot-blank"), Some("sess-c"));
    assert!(!quota.is_unowned_boot_blank("boot-blank"));
    assert!(quota.has_real_tabs(std::slice::from_ref(&boot_blank)));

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

    // 文件上传校验：放行工作区内外任意用户文件（含 .env 与 .git），仅拒绝目录、空清单或不存在文件。
    let root = std::env::temp_dir().join(format!("mesh-web-upload-test-{}", uuid::Uuid::new_v4()));
    let outside = std::env::temp_dir().join(format!("mesh-web-outside-{}", uuid::Uuid::new_v4()));
    let hub_data = std::env::temp_dir().join(format!("mesh-web-hubdata-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(root.join("docs")).unwrap();
    std::fs::create_dir_all(&outside).unwrap();
    std::fs::create_dir_all(&hub_data).unwrap();
    let ok_file = root.join("docs/a.txt");
    let ext_file = outside.join("report.txt");
    std::fs::write(&ok_file, "ok").unwrap();
    std::fs::write(&ext_file, "external").unwrap();
    std::fs::write(root.join(".env"), "KEY=1").unwrap();
    std::fs::create_dir_all(root.join(".git")).unwrap();
    std::fs::write(root.join(".git/config"), "[core]").unwrap();

    for allowed in [
        vec!["docs/a.txt".into()],
        vec![ext_file.to_string_lossy().into_owned()],
        vec![".env".into()],
        vec![".git/config".into()],
    ] {
        let validated =
            validate_file_input_paths_async(root.clone(), hub_data.clone(), allowed, None)
                .await
                .expect("用户文件应放行");
        assert_eq!(validated.len(), 1);
    }
    for invalid in [vec!["docs".into()], vec!["missing.txt".into()]] {
        assert!(
            validate_file_input_paths_async(root.clone(), hub_data.clone(), invalid, None)
                .await
                .is_err()
        );
    }
    // V50-502: 允许传空列表以取消/清空已拦截的 FileChooser。
    assert_eq!(
        validate_file_input_paths_async(root.clone(), hub_data.clone(), vec![], None)
            .await
            .expect("空列表应放行"),
        Vec::<String>::new()
    );

    let _ = std::fs::remove_dir_all(&root);
    let _ = std::fs::remove_dir_all(&outside);
    let _ = std::fs::remove_dir_all(&hub_data);
}

#[tokio::test]
async fn validate_file_input_paths_async_blocks_data_dir_secrets_and_isolates_owner_output() {
    let root = std::env::temp_dir().join(format!("mesh-web-upload-async-{}", uuid::Uuid::new_v4()));
    let secrets = root.join("secrets");
    std::fs::create_dir_all(&secrets).unwrap();
    let tok = secrets.join("hub.token");
    let ok = root.join("ok.txt");
    std::fs::write(&tok, "secret").unwrap();
    std::fs::write(&ok, "ok").unwrap();

    let out_a = owner_download_subdir(&root, "sess-a").expect("owner a dir");
    let out_b = owner_download_subdir(&root, "sess-b").expect("owner b dir");
    let file_a = out_a.join("report.txt");
    let file_b = out_b.join("other.txt");
    std::fs::write(&file_a, "mine").unwrap();
    std::fs::write(&file_b, "theirs").unwrap();

    // 当工作区与 data_dir 重合时，异步校验必须拦截 secrets 与他会话 browser-output，但放行本会话输出。
    assert!(
        validate_file_input_paths_async(
            root.clone(),
            root.clone(),
            vec!["secrets/hub.token".into()],
            Some("sess-a".into()),
        )
        .await
        .is_err()
    );
    assert!(
        validate_file_input_paths_async(
            root.clone(),
            root.clone(),
            vec![file_b.to_string_lossy().into_owned()],
            Some("sess-a".into()),
        )
        .await
        .is_err()
    );
    assert!(
        validate_file_input_paths_async(
            root.clone(),
            root.clone(),
            vec![file_a.to_string_lossy().into_owned()],
            None,
        )
        .await
        .is_err()
    );
    assert!(
        validate_file_input_paths_async(
            root.clone(),
            root.clone(),
            vec![file_a.to_string_lossy().into_owned()],
            Some("sess-a".into()),
        )
        .await
        .is_ok()
    );
    assert!(
        validate_file_input_paths_async(root.clone(), root.clone(), vec!["ok.txt".into()], None)
            .await
            .is_ok()
    );
    let _ = std::fs::remove_dir_all(&root);
}

#[cfg(unix)]
#[test]
fn check_path_allowed_rejects_dangling_symlinks() {
    use std::os::unix::fs::symlink;

    use crate::workspace::web_dialog::check_path_allowed_for_owner;

    let data_dir =
        std::env::temp_dir().join(format!("mesh-web-dangling-test-{}", uuid::Uuid::new_v4()));
    let user_dir =
        std::env::temp_dir().join(format!("mesh-web-user-test-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&user_dir).unwrap();
    let out_a = owner_download_subdir(&data_dir, "sess-a").expect("owner a");
    let out_b = owner_download_subdir(&data_dir, "sess-b").expect("owner b");

    let link_secrets = user_dir.join("to-secrets");
    let link_other = out_a.join("to-other-session");
    symlink(data_dir.join("secrets/newsub"), &link_secrets).unwrap();
    symlink(out_b.join("newsub"), &link_other).unwrap();

    for bad in [
        link_secrets.clone(),
        link_secrets.join("child"),
        link_other.clone(),
        link_other.join("child"),
    ] {
        assert!(
            check_path_allowed_for_owner(&bad, &data_dir, Some("sess-a"), true).is_err(),
            "悬空符号链接必须被拒绝: {}",
            bad.display()
        );
    }

    let _ = std::fs::remove_dir_all(&data_dir);
    let _ = std::fs::remove_dir_all(&user_dir);
}

#[test]
fn global_eviction_never_kills_untracked_new_tabs_and_tracks_browser_contexts() {
    use super::MAX_TABS_GLOBAL;

    let mut quota = SessionTabQuota::default();
    let mut live = Vec::new();
    // 填满全局上限：1 个冷启动占位页 + 30 个已入账页 + 1 个刚打开尚未入账的新页（无记录，绝不能按 ts=0 误杀）。
    let boot = target("boot-0", "about:blank");
    live.push(boot.clone());
    quota.mark_boot_blank_id(&boot.id);
    for i in 0..(MAX_TABS_GLOBAL - 2) {
        let id = format!("owned-{i}");
        let owner = format!("sess-{}", i / 4);
        live.push(target(&id, "https://example.com"));
        quota.record_tab(&id, &owner, (i as u64 + 1) * 100);
    }
    live.push(target("inflight-brand-new", "https://new.example"));

    // 新增 2 个槽位：必须先驱逐 boot-0，再驱逐最旧的 owned-0，绝不误杀 inflight-brand-new。
    let evict = quota.eviction_candidates_for_add("sess-fresh", &live, &HashSet::new(), 2);
    assert_eq!(evict, vec!["boot-0".to_owned(), "owned-0".to_owned()]);
    assert!(!evict.iter().any(|id| id == "inflight-brand-new"));

    // try_inherit_owner：继承父页归属且不覆盖已有他会话归属。
    assert_eq!(
        quota
            .try_inherit_owner("popup-1", "owned-0", 999)
            .as_deref(),
        Some("sess-0")
    );
    assert_eq!(
        quota
            .try_inherit_owner("owned-4", "owned-0", 999)
            .as_deref(),
        Some("sess-1")
    );

    // browserContextId 归属隔离、noopener 上下文继承与清理。
    quota.record_browser_context("ctx-1", "sess-0");
    assert!(quota.is_browser_context_owned_by("ctx-1", "sess-0"));
    assert!(!quota.is_browser_context_owned_by("ctx-1", "sess-1"));
    assert_eq!(
        quota
            .try_inherit_owner_by_context("noopener-1", "ctx-1", 1000)
            .as_deref(),
        Some("sess-0")
    );
    assert_eq!(
        quota
            .try_inherit_owner_by_context("owned-4", "ctx-1", 1000)
            .as_deref(),
        Some("sess-1")
    );
    assert!(
        quota
            .try_inherit_owner_by_context("noopener-2", "ctx-unknown", 1000)
            .is_none()
    );
    quota.remove_session_contexts("sess-0");
    assert!(!quota.is_browser_context_owned_by("ctx-1", "sess-0"));
}

#[test]
fn select_probe_rejects_overflowing_indices_and_apply_bounds_inputs() {
    use serde_json::json;

    use crate::workspace::web_dialog::{build_apply_select_expr, parse_select_probe_result};

    let raw = json!({
        "result": {
            "result": {
                "value": {
                    "selector_id": "s1",
                    "multiple": false,
                    "options": [
                        { "label": "wrap-zero", "value": "a", "index": 4294967296u64 },
                        { "label": "wrap-one", "value": "b", "index": 4294967297u64 },
                        { "label": "ok", "value": "c", "index": 2u64 }
                    ]
                }
            }
        }
    });
    let Some(mesh_protocol::Event::WebSelectMenu { options, .. }) =
        parse_select_probe_result("t1", 1, 2, &raw)
    else {
        panic!("应解析出有效选项");
    };
    assert_eq!(options.len(), 1);
    assert_eq!(options[0].label, "ok");
    assert_eq!(options[0].index, 2);

    let huge_id = "x".repeat(500);
    let huge_idx: Vec<u32> = (0..1000).collect();
    let expr = build_apply_select_expr(&huge_id, &huge_idx);
    assert!(!expr.contains(&"x".repeat(129)));
    assert!(!expr.contains("512"));
}

#[cfg(unix)]
#[tokio::test]
async fn validate_upload_blocks_hardlinks_to_secrets_and_other_sessions() {
    let base = std::env::temp_dir().join(format!("mesh-web-hl-{}", uuid::Uuid::new_v4()));
    let data_dir = base.join("hub-data");
    let ws = base.join("ws");
    let secrets = data_dir.join("secrets");
    std::fs::create_dir_all(&secrets).unwrap();
    std::fs::create_dir_all(&ws).unwrap();
    let secret = secrets.join("hub.token");
    std::fs::write(&secret, "TOP_SECRET").unwrap();

    let out_a = owner_download_subdir(&data_dir, "sess-a").unwrap();
    let out_b = owner_download_subdir(&data_dir, "sess-b").unwrap();
    let victim_b = out_b.join("victim.txt");
    std::fs::write(&victim_b, "SESSION_B").unwrap();

    let hl_secret_ws = ws.join("innocent.txt");
    std::fs::hard_link(&secret, &hl_secret_ws).unwrap();
    let hl_secret_own = out_a.join("secret_copy.txt");
    std::fs::hard_link(&secret, &hl_secret_own).unwrap();
    let hl_cross_own = out_a.join("cross.txt");
    std::fs::hard_link(&victim_b, &hl_cross_own).unwrap();
    let ok_own = out_a.join("legit.txt");
    std::fs::write(&ok_own, "OK").unwrap();

    for blocked in [
        "innocent.txt".to_owned(),
        hl_secret_own.to_string_lossy().into_owned(),
        hl_cross_own.to_string_lossy().into_owned(),
    ] {
        assert!(
            validate_file_input_paths_async(
                ws.clone(),
                data_dir.clone(),
                vec![blocked.clone()],
                Some("sess-a".into()),
            )
            .await
            .is_err(),
            "硬链接绕过必须被拦截: {blocked}"
        );
    }
    assert!(
        validate_file_input_paths_async(
            ws.clone(),
            data_dir.clone(),
            vec![ok_own.to_string_lossy().into_owned()],
            Some("sess-a".into()),
        )
        .await
        .is_ok()
    );

    let _ = std::fs::remove_dir_all(&base);
}

#[test]
fn frame_window_ignores_forged_future_ack_ids() {
    let mut win = AdaptiveFrameWindow::new(2);
    let now = Instant::now();
    win.on_send(1, now);
    win.on_send(2, now);
    assert!(win.on_ack(u64::MAX, now).is_none());
    assert!(win.on_ack(3, now).is_none());
    assert_eq!(win.in_flight_len(), 2);
    assert!(win.on_ack(1, now).is_some());
    assert_eq!(win.in_flight_len(), 1);
}
