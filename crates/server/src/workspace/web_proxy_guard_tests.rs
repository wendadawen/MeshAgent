//! `web_proxy_guard` 与 `web_proxy_policy` 的无外部进程确定性回归测试。

use std::path::PathBuf;

use serde_json::{Value, json};

use super::policy::{
    is_browser_global_allowed_method, is_globally_forbidden_method, is_reserved_client_id,
    sanitize_download_behavior,
};
use super::{
    MAX_TRACKED_CDP_SESSIONS, ProxyGuardState, UpstreamAction, filter_upstream_cdp_message,
    inspect_client_cdp_command,
};
use crate::workspace::web::WebPreviewManager;

fn make_mgr(tag: &str) -> (PathBuf, WebPreviewManager) {
    let dir = std::env::temp_dir().join(format!("mesh-guard-{tag}-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&dir).expect("mkdir");
    (dir.clone(), WebPreviewManager::new(dir))
}

async fn inspect_cmd(
    mgr: &WebPreviewManager,
    owner: &str,
    page_tid: &str,
    guard: &mut ProxyGuardState,
    val: &mut Value,
) -> Option<Value> {
    let method = val
        .get("method")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_owned();
    inspect_client_cdp_command(mgr, owner, &method, val, page_tid, guard).await
}

#[test]
fn forbidden_methods_and_browser_global_allowlist_enforce_strict_boundary() {
    for method in super::policy::FORBIDDEN_METHODS {
        assert!(is_globally_forbidden_method(method), "应禁止 {method}");
        assert!(!is_browser_global_allowed_method(method));
    }
    for m in [
        "Network.getCookies",
        "Fetch.enable",
        "IO.read",
        "Browser.grantPermissions",
    ] {
        assert!(!is_globally_forbidden_method(m));
    }
    assert!(is_globally_forbidden_method("Page.setDownloadBehavior"));
    for m in [
        "Browser.getVersion",
        "Browser.setDownloadBehavior",
        "Browser.grantPermissions",
        "Target.createTarget",
        "Target.createBrowserContext",
        "Target.disposeBrowserContext",
        "Target.getBrowserContexts",
        "Storage.getCookies",
    ] {
        assert!(is_browser_global_allowed_method(m));
    }
    for m in [
        "SystemInfo.getProcessInfo",
        "Tracing.start",
        "Browser.getBrowserCommandLine",
        "Browser.setWindowBounds",
        "Fetch.enable",
        "Network.getCookies",
        "Tethering.bind",
        "Extensions.loadUnpacked",
        "DOM.setFileInputFiles",
        "Page.setDownloadBehavior",
        "Target.closeTarget",
    ] {
        assert!(!is_browser_global_allowed_method(m));
    }
}

#[test]
fn download_behavior_enforces_path_policy_and_defaults_missing_path_to_owner_dir() {
    let dir = std::env::temp_dir().join(format!("mesh-dl-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(dir.join("secrets")).expect("mkdir");
    let existing_file = dir.join("note.txt");
    std::fs::write(&existing_file, "x").expect("write");

    let mut def = json!({"id": 1, "method": "Browser.setDownloadBehavior", "params": {"behavior": "default"}});
    sanitize_download_behavior(&dir, "sess-a", &mut def).expect("default ok");
    assert_eq!(def["params"]["behavior"], "default");

    for bad_path in [
        "/tmp/custom-downloads".to_owned(),
        dir.to_string_lossy().into_owned(),
        dir.join("secrets").to_string_lossy().into_owned(),
        dir.join("browser-profile").to_string_lossy().into_owned(),
        dir.join("runtime").to_string_lossy().into_owned(),
        dir.join("browser-output/../secrets")
            .to_string_lossy()
            .into_owned(),
        existing_file.to_string_lossy().into_owned(),
        "../secrets".to_owned(),
    ] {
        let mut req = json!({"id": 3, "method": "Page.setDownloadBehavior", "params": {"behavior": "allow", "downloadPath": bad_path}});
        assert!(
            sanitize_download_behavior(&dir, "sess-a", &mut req).is_err(),
            "应拒绝 {bad_path}"
        );
    }

    let mut allow_a = json!({"id": 4, "method": "Browser.setDownloadBehavior", "params": {"behavior": "allowAndName"}});
    let mut allow_b =
        json!({"id": 5, "method": "Browser.setDownloadBehavior", "params": {"behavior": "allow"}});
    sanitize_download_behavior(&dir, "sess-a", &mut allow_a).expect("allow a");
    sanitize_download_behavior(&dir, "sess-b", &mut allow_b).expect("allow b");
    assert_eq!(allow_b["params"]["behavior"], "allowAndName");
    let path_a = allow_a["params"]["downloadPath"].as_str().expect("path a");
    let path_b = allow_b["params"]["downloadPath"].as_str().expect("path b");
    let root = crate::workspace::external_files::strip_verbatim_prefix(
        &std::fs::canonicalize(dir.join("browser-output"))
            .expect("root")
            .to_string_lossy(),
    );
    assert!(path_a.starts_with(&root));
    assert!(path_b.starts_with(&root));
    assert_ne!(path_a, path_b);
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn attached_to_target_enforces_child_whitelist_and_releases_on_capacity_drop() {
    let (dir, mgr) = make_mgr("attach");
    mgr.register_session_target("t-a", "sess-a");
    let mut guard = ProxyGuardState::new();
    guard
        .session_targets
        .insert("sid-parent".to_owned(), "t-a".to_owned());

    // iframe 与 worker 允许挂载到自有父页。
    for (sid, ttype) in [("sid-iframe", "iframe"), ("sid-worker", "worker")] {
        let ev = json!({
            "sessionId": "sid-parent",
            "method": "Target.attachedToTarget",
            "params": {
                "sessionId": sid,
                "targetInfo": {"targetId": format!("child-{ttype}"), "type": ttype}
            }
        });
        assert!(matches!(
            filter_upstream_cdp_message(&mgr, "sess-a", ev, &mut guard),
            UpstreamAction::Forward
        ));
        assert_eq!(
            guard.session_targets.get(sid).map(String::as_str),
            Some("t-a")
        );
    }

    // service_worker/shared_worker/tab/browser 等一律拒绝并释放 waitingForDebugger。
    for ttype in ["service_worker", "shared_worker", "tab", "browser"] {
        let sid = format!("sid-deny-{ttype}");
        let ev = json!({
            "sessionId": "sid-parent",
            "method": "Target.attachedToTarget",
            "params": {
                "sessionId": sid,
                "targetInfo": {"targetId": format!("tid-{ttype}"), "type": ttype},
                "waitingForDebugger": true
            }
        });
        match filter_upstream_cdp_message(&mgr, "sess-a", ev, &mut guard) {
            UpstreamAction::DropAndSendUpstream(cmds) => {
                assert_eq!(cmds.len(), 2);
                assert_eq!(cmds[0]["method"], "Runtime.runIfWaitingForDebugger");
                assert_eq!(cmds[0]["sessionId"], sid);
                assert!(cmds[0]["id"].as_i64().is_some_and(|n| n < 0));
                assert_eq!(cmds[1]["method"], "Target.detachFromTarget");
                assert_eq!(cmds[1]["params"]["sessionId"], sid);
                assert_eq!(cmds[1]["sessionId"], "sid-parent");
            }
            _ => panic!("{ttype} 必须拒绝并释放 waitingForDebugger"),
        }
        assert!(!guard.session_targets.contains_key(&sid));
    }

    // 满额 Drop 分支若 waitingForDebugger=true，也必须补发释放与解绑指令（无父 sessionId 时不附顶层 sessionId）。
    guard.session_targets.clear();
    for i in 0..MAX_TRACKED_CDP_SESSIONS {
        guard
            .session_targets
            .insert(format!("s-{i}"), "t-a".to_owned());
    }
    let full_ev = json!({
        "method": "Target.attachedToTarget",
        "params": {
            "sessionId": "sid-full",
            "targetInfo": {"targetId": "t-a", "type": "page"},
            "waitingForDebugger": true
        }
    });
    match filter_upstream_cdp_message(&mgr, "sess-a", full_ev, &mut guard) {
        UpstreamAction::DropAndSendUpstream(cmds) => {
            assert_eq!(cmds.len(), 2);
            assert_eq!(cmds[0]["method"], "Runtime.runIfWaitingForDebugger");
            assert_eq!(cmds[0]["sessionId"], "sid-full");
            assert_eq!(cmds[1]["method"], "Target.detachFromTarget");
            assert_eq!(cmds[1]["params"]["sessionId"], "sid-full");
            assert!(cmds[1].get("sessionId").is_none());
        }
        _ => panic!("满额 Drop 分支必须释放 waitingForDebugger"),
    }

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn internal_request_ids_use_negative_fifo_without_clear() {
    let (dir, mgr) = make_mgr("fifo");
    let mut guard = ProxyGuardState::new();
    let first = guard.alloc_internal_id();
    let mut last = first;
    for _ in 0..MAX_TRACKED_CDP_SESSIONS {
        last = guard.alloc_internal_id();
    }
    assert!(first < 0 && last < 0 && first != last);

    // 最旧 ID 已被 FIFO 淘汰，不再被误吞；最新 ID 仍在集合内并被精准吞掉。
    assert!(matches!(
        filter_upstream_cdp_message(
            &mgr,
            "sess-a",
            json!({"id": first, "result": {}}),
            &mut guard
        ),
        UpstreamAction::Forward
    ));
    assert!(matches!(
        filter_upstream_cdp_message(
            &mgr,
            "sess-a",
            json!({"id": last, "result": {}}),
            &mut guard
        ),
        UpstreamAction::Drop
    ));
    assert!(matches!(
        filter_upstream_cdp_message(
            &mgr,
            "sess-a",
            json!({"id": last, "result": {}}),
            &mut guard
        ),
        UpstreamAction::Forward
    ));
    assert!(is_reserved_client_id(&json!({"id": -1})));
    assert!(is_reserved_client_id(&json!({"id": -1.5})));
    assert!(!is_reserved_client_id(&json!({"id": 1})));

    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn client_guard_rejects_negative_ids_null_create_id_and_allows_isolated_handshake() {
    let (dir, mgr) = make_mgr("client");
    mgr.register_session_target("t-a", "sess-a");
    mgr.register_session_target("t-b", "sess-b");
    let mut guard = ProxyGuardState::new();

    for mut bad in [
        json!({"id": -42, "method": "Browser.getVersion", "params": {}}),
        json!({"method": "Target.createTarget", "params": {"url": "https://example.com"}}),
        json!({"id": Value::Null, "method": "Target.createTarget", "params": {"url": "https://example.com"}}),
    ] {
        let err = inspect_cmd(&mgr, "sess-a", "", &mut guard, &mut bad)
            .await
            .expect("bad id denied");
        assert_eq!(err["error"]["data"]["reason"], "invalid_cdp_message");
    }

    for (method, params) in [
        ("Target.getTargets", json!({})),
        ("Target.setDiscoverTargets", json!({"discover": true})),
        (
            "Target.setAutoAttach",
            json!({"autoAttach": true, "flatten": true, "waitForDebuggerOnStart": true}),
        ),
        ("Target.createTarget", json!({"url": "https://example.com"})),
    ] {
        let mut msg = json!({"id": 10, "method": method, "params": params});
        let res = inspect_cmd(&mgr, "sess-a", "", &mut guard, &mut msg).await;
        assert!(res.is_none(), "正常隔离方法应放行 {method}: {res:?}");
        if method == "Target.setAutoAttach" {
            assert_eq!(msg["params"]["waitForDebuggerOnStart"], false);
        }
    }
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn get_target_info_allows_browser_self_query_and_enforces_target_ownership() {
    let (dir, mgr) = make_mgr("target-info");
    mgr.register_session_target("t-a", "sess-a");
    mgr.register_session_target("t-b", "sess-b");
    let mut guard = ProxyGuardState::new();

    for mut msg in [
        json!({"id": 1, "method": "Target.getTargetInfo"}),
        json!({"id": 2, "method": "Target.getTargetInfo", "params": {}}),
        json!({"id": 3, "method": "Target.getTargetInfo", "params": {"targetId": Value::Null}}),
        json!({"id": 4, "method": "Target.getTargetInfo", "params": {"targetId": ""}}),
        json!({"id": 5, "method": "Target.getTargetInfo", "params": {"targetId": "t-a"}}),
    ] {
        assert!(
            inspect_cmd(&mgr, "sess-a", "", &mut guard, &mut msg)
                .await
                .is_none()
        );
    }
    for (page_tid, mut msg, expected) in [
        (
            "",
            json!({"id": 6, "method": "Target.getTargetInfo", "params": {"targetId": "t-b"}}),
            "cross_session_denied",
        ),
        (
            "",
            json!({"id": 7, "method": "Target.getTargetInfo", "params": {"targetId": 123}}),
            "unauthorized_cdp_session",
        ),
        (
            "t-a",
            json!({"id": 8, "method": "Target.getTargetInfo"}),
            "browser_method_denied",
        ),
    ] {
        let err = inspect_cmd(&mgr, "sess-a", page_tid, &mut guard, &mut msg)
            .await
            .expect("denied");
        assert_eq!(err["error"]["data"]["reason"], expected);
    }
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn create_target_replays_own_pre_reply_attached_event_and_drops_other_session() {
    let (dir, mgr) = make_mgr("defer-create");
    let mut guard = ProxyGuardState::new();

    let mut create_req =
        json!({"id": 9, "method": "Target.createTarget", "params": {"url": "about:blank"}});
    assert!(
        inspect_cmd(&mgr, "sess-a", "", &mut guard, &mut create_req)
            .await
            .is_none()
    );

    for ev in [
        json!({"method": "Target.attachedToTarget", "params": {"sessionId": "sid-new", "targetInfo": {"targetId": "t-new", "type": "page"}, "waitingForDebugger": false}}),
        json!({"method": "Target.attachedToTarget", "params": {"sessionId": "sid-other", "targetInfo": {"targetId": "t-other", "type": "page"}, "waitingForDebugger": true}}),
    ] {
        assert!(matches!(
            filter_upstream_cdp_message(&mgr, "sess-a", ev, &mut guard),
            UpstreamAction::Drop
        ));
    }
    assert!(!guard.session_targets.contains_key("sid-new"));
    assert!(!guard.session_targets.contains_key("sid-other"));

    match filter_upstream_cdp_message(
        &mgr,
        "sess-a",
        json!({"id": 9, "result": {"targetId": "t-new"}}),
        &mut guard,
    ) {
        UpstreamAction::ForwardMany {
            to_client,
            to_upstream,
        } => {
            assert_eq!(to_client.len(), 2);
            assert_eq!(to_client[0]["params"]["sessionId"], "sid-new");
            assert_eq!(to_client[1]["result"]["targetId"], "t-new");
            assert_eq!(to_upstream.len(), 2);
            assert_eq!(to_upstream[0]["method"], "Runtime.runIfWaitingForDebugger");
            assert_eq!(to_upstream[0]["sessionId"], "sid-other");
            assert_eq!(to_upstream[1]["method"], "Target.detachFromTarget");
            assert_eq!(to_upstream[1]["params"]["sessionId"], "sid-other");
        }
        _ => panic!("必须先回放本会话新建页附着事件再返回 createTarget 响应"),
    }
    assert!(mgr.is_target_owned("t-new", "sess-a"));
    assert!(!mgr.is_target_owned("t-other", "sess-a"));
    assert_eq!(
        guard.session_targets.get("sid-new").map(String::as_str),
        Some("t-new")
    );
    assert!(!guard.session_targets.contains_key("sid-other"));
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn rewrites_urls_enforces_path_policy_and_preserves_destroyed_events() {
    let (dir, mgr) = make_mgr("rewrite-and-block");
    mgr.register_session_target("t-a", "sess-a");
    let mut guard = ProxyGuardState::new();
    guard
        .session_targets
        .insert("sid-a".to_owned(), "t-a".to_owned());

    // 1) Page.navigate 与 Target.createTarget 写回归一化 URL。
    let mut nav =
        json!({"id": 1, "method": "Page.navigate", "params": {"url": "localhost:5173/app"}});
    assert!(
        inspect_cmd(&mgr, "sess-a", "t-a", &mut guard, &mut nav)
            .await
            .is_none()
    );
    assert_eq!(nav["params"]["url"], "http://localhost:5173/app");

    let mut create =
        json!({"id": 2, "method": "Target.createTarget", "params": {"url": "example.com/docs"}});
    assert!(
        inspect_cmd(&mgr, "sess-a", "", &mut guard, &mut create)
            .await
            .is_none()
    );
    assert_eq!(create["params"]["url"], "https://example.com/docs");
    guard.pending_create_ids.clear();

    // 2) 页面级直连与 flattened 页级会话放行常规调试接口，同时彻底禁止 file:// 导航。
    for allowed in [
        "Fetch.enable",
        "Fetch.fulfillRequest",
        "Network.loadNetworkResource",
        "IO.read",
        "IO.resolveBlob",
    ] {
        let mut page_msg = json!({"id": 10, "method": allowed, "params": {}});
        assert!(
            inspect_cmd(&mgr, "sess-a", "t-a", &mut guard, &mut page_msg)
                .await
                .is_none()
        );
        let mut flat_msg = json!({"id": 11, "sessionId": "sid-a", "method": allowed, "params": {}});
        assert!(
            inspect_cmd(&mgr, "sess-a", "", &mut guard, &mut flat_msg)
                .await
                .is_none()
        );
    }
    let mut file_nav = json!({"id": 12, "method": "Page.navigate", "params": {"url": "file:///Users/alice/demo.html#sec"}});
    let file_err = inspect_cmd(&mgr, "sess-a", "t-a", &mut guard, &mut file_nav)
        .await
        .expect("file:// 导航必须被彻底拒绝");
    assert_eq!(file_err["error"]["data"]["reason"], "invalid_navigate_url");

    // 3) 非 waitingForDebugger 的跨会话附着事件也须无条件补发 Target.detachFromTarget。
    let foreign_attach = json!({"method": "Target.attachedToTarget", "params": {"sessionId": "sid-foreign-no-wait", "targetInfo": {"targetId": "t-foreign", "type": "page"}, "waitingForDebugger": false}});
    match filter_upstream_cdp_message(&mgr, "sess-a", foreign_attach, &mut guard) {
        UpstreamAction::DropAndSendUpstream(cmds) => {
            assert_eq!(cmds.len(), 1);
            assert_eq!(cmds[0]["method"], "Target.detachFromTarget");
            assert_eq!(cmds[0]["params"]["sessionId"], "sid-foreign-no-wait");
        }
        _ => panic!("丢弃非空 sessionId 附着事件须补发 Target.detachFromTarget"),
    }

    // 4) DOM.setFileInputFiles、Page.setDownloadBehavior 与 file:// 导航统一受白名单与 PathPolicy 约束。
    let ok_dir = crate::workspace::web_upload::owner_download_subdir(&dir, "sess-a").expect("out");
    let ok_file = ok_dir.join("upload.txt");
    let host_file = dir.join("upload-outside.txt");
    std::fs::create_dir_all(dir.join("secrets")).expect("mkdir secrets");
    let secret_file = dir.join("secrets/hub.token");
    std::fs::write(&ok_file, "ok").expect("write ok");
    std::fs::write(&host_file, "outside").expect("write outside");
    std::fs::write(&secret_file, "sec").expect("write sec");
    for mut allowed in [
        json!({"id": 20, "method": "DOM.setFileInputFiles", "params": {"files": []}}),
        json!({"id": 21, "method": "DOM.setFileInputFiles", "params": {"files": [ok_file.to_string_lossy()]}}),
    ] {
        assert!(
            inspect_cmd(&mgr, "sess-a", "t-a", &mut guard, &mut allowed)
                .await
                .is_none()
        );
    }
    let secret_slash = secret_file.to_string_lossy().replace('\\', "/");
    let secret_url = if secret_slash.starts_with('/') {
        format!("file://{secret_slash}")
    } else {
        format!("file:///{secret_slash}")
    };
    for (mut denied, expected) in [
        (
            json!({"id": 22, "method": "DOM.setFileInputFiles", "params": {"files": [secret_file.to_string_lossy()]}}),
            "browser_method_denied",
        ),
        (
            json!({"id": 26, "method": "DOM.setFileInputFiles", "params": {"files": [host_file.to_string_lossy()]}}),
            "browser_method_denied",
        ),
        (
            json!({"id": 23, "method": "Page.setDownloadBehavior", "params": {"behavior": "allow", "downloadPath": dir.join("secrets").to_string_lossy()}}),
            "browser_method_denied",
        ),
        (
            json!({"id": 24, "method": "Page.navigate", "params": {"url": secret_url}}),
            "invalid_navigate_url",
        ),
        (
            json!({"id": 25, "method": "Page.navigate", "params": {"url": "file://evil.example/a.html"}}),
            "invalid_navigate_url",
        ),
    ] {
        let err = inspect_cmd(&mgr, "sess-a", "t-a", &mut guard, &mut denied)
            .await
            .expect("denied");
        assert_eq!(err["error"]["data"]["reason"], expected);
    }

    // 5) known_targets + pending_detach_sids：账本先行移除标签后，targetDestroyed 与晚到的 detachedFromTarget 仍须透传。
    guard.session_targets.clear();
    let attached = json!({"method": "Target.attachedToTarget", "params": {"sessionId": "sid-close", "targetInfo": {"targetId": "t-a", "type": "page"}}});
    assert!(matches!(
        filter_upstream_cdp_message(&mgr, "sess-a", attached, &mut guard),
        UpstreamAction::Forward
    ));
    mgr.cleanup_session_owner("sess-a").await;
    assert!(!mgr.is_target_owned("t-a", "sess-a"));
    assert!(matches!(
        filter_upstream_cdp_message(
            &mgr,
            "sess-a",
            json!({"method": "Target.targetDestroyed", "params": {"targetId": "t-a"}}),
            &mut guard
        ),
        UpstreamAction::Forward
    ));
    assert!(matches!(
        filter_upstream_cdp_message(
            &mgr,
            "sess-a",
            json!({"method": "Target.detachedFromTarget", "params": {"sessionId": "sid-close"}}),
            &mut guard
        ),
        UpstreamAction::Forward
    ));
    assert!(matches!(
        filter_upstream_cdp_message(
            &mgr,
            "sess-a",
            json!({"method": "Target.targetDestroyed", "params": {"targetId": "t-unknown"}}),
            &mut guard
        ),
        UpstreamAction::Drop
    ));

    // 6) Target.createBrowserContext 严格白名单（仅允许省略/null/空对象/布尔 disposeOnDetach）。
    for (i, ok) in [
        None,
        Some(Value::Null),
        Some(json!({})),
        Some(json!({"disposeOnDetach": true})),
    ]
    .into_iter()
    .enumerate()
    {
        let mut msg = json!({"id": 40 + i, "method": "Target.createBrowserContext"});
        if let Some(p) = ok {
            msg["params"] = p;
        }
        assert!(
            inspect_cmd(&mgr, "sess-a", "", &mut guard, &mut msg)
                .await
                .is_none()
        );
    }
    for (i, bad) in [
        json!({"proxyServer": "http://127.0.0.1:9222"}),
        json!({"proxyBypassList": "*"}),
        json!({"originsWithUniversalNetworkAccess": ["*"]}),
        json!({"disposeOnDetach": "yes"}),
        json!({"unknownField": true}),
        json!([]),
    ]
    .into_iter()
    .enumerate()
    {
        let mut msg = json!({"id": 50 + i, "method": "Target.createBrowserContext", "params": bad});
        let err = inspect_cmd(&mgr, "sess-a", "", &mut guard, &mut msg)
            .await
            .expect("必须被拒");
        assert_eq!(err["error"]["data"]["reason"], "invalid_cdp_message");
    }

    let _ = std::fs::remove_dir_all(&dir);
}
