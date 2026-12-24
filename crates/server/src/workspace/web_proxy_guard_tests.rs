//! `web_proxy_guard` 与 `web_proxy_policy` 的无外部进程确定性回归测试。

use std::path::PathBuf;

use serde_json::{Value, json};
use tokio::sync::broadcast;

use super::policy::{
    is_globally_forbidden_method, is_reserved_client_id, sanitize_download_behavior,
};
use super::{
    MAX_TRACKED_CDP_SESSIONS, ProxyGuardState, UpstreamAction, filter_upstream_cdp_message,
    inspect_client_cdp_command,
};
use crate::workspace::web::WebPreviewManager;

fn make_mgr(tag: &str) -> (PathBuf, WebPreviewManager) {
    let dir = std::env::temp_dir().join(format!("mesh-guard-{tag}-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&dir).expect("mkdir");
    let (tx, _) = broadcast::channel(8);
    (dir.clone(), WebPreviewManager::new(dir, tx))
}

#[test]
fn forbidden_methods_block_shared_network_cookie_and_cache_ops() {
    for method in super::policy::FORBIDDEN_METHODS {
        assert!(is_globally_forbidden_method(method), "应禁止 {method}");
    }
    assert!(is_globally_forbidden_method("Storage.getCookies"));
}

#[test]
fn download_behavior_rewrites_default_rejects_context_id_and_isolates_owners() {
    let dir = std::env::temp_dir().join(format!("mesh-dl-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&dir).expect("mkdir");

    // default 改写为 deny 并移除 downloadPath。
    let mut def = json!({
        "id": 1,
        "method": "Browser.setDownloadBehavior",
        "params": {"behavior": "default", "downloadPath": "/tmp/escape"}
    });
    sanitize_download_behavior(&dir, "sess-a", &mut def).expect("default ok");
    assert_eq!(def["params"]["behavior"], "deny");
    assert!(def["params"].get("downloadPath").is_none());

    // 非空 browserContextId 拒绝；null browserContextId 移除。
    let mut with_ctx = json!({
        "id": 2,
        "method": "Browser.setDownloadBehavior",
        "params": {"behavior": "deny", "browserContextId": "other-ctx"}
    });
    assert!(sanitize_download_behavior(&dir, "sess-a", &mut with_ctx).is_err());

    let mut with_null_ctx = json!({
        "id": 3,
        "method": "Browser.setDownloadBehavior",
        "params": {"behavior": "deny", "browserContextId": null}
    });
    sanitize_download_behavior(&dir, "sess-a", &mut with_null_ctx).expect("null ctx ok");
    assert!(with_null_ctx["params"].get("browserContextId").is_none());

    // allow/allowAndName 按 owner_id 派生隔离私有子目录。
    let mut allow_a = json!({
        "id": 4,
        "method": "Browser.setDownloadBehavior",
        "params": {"behavior": "allowAndName", "downloadPath": "/etc"}
    });
    let mut allow_b = json!({
        "id": 5,
        "method": "Browser.setDownloadBehavior",
        "params": {"behavior": "allow", "downloadPath": "/etc"}
    });
    sanitize_download_behavior(&dir, "sess-a", &mut allow_a).expect("allow a");
    sanitize_download_behavior(&dir, "sess-b", &mut allow_b).expect("allow b");
    let path_a = allow_a["params"]["downloadPath"].as_str().expect("path a");
    let path_b = allow_b["params"]["downloadPath"].as_str().expect("path b");
    let root = std::fs::canonicalize(dir.join("browser-output")).expect("root");
    assert!(path_a.starts_with(root.to_string_lossy().as_ref()));
    assert!(path_b.starts_with(root.to_string_lossy().as_ref()));
    assert_ne!(path_a, path_b);

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn attached_to_target_enforces_child_whitelist_and_releases_on_capacity_drop() {
    let (dir, mgr) = make_mgr("attach");
    mgr.record_ai_tab_owner("t-a", "sess-a");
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
            }
            _ => panic!("{ttype} 必须拒绝并释放 waitingForDebugger"),
        }
        assert!(!guard.session_targets.contains_key(&sid));
    }

    // 满额 Drop 分支若 waitingForDebugger=true，也必须补发释放与解绑指令。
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
async fn client_guard_rejects_negative_ids_null_create_id_and_scopes_other_session_lock() {
    let (dir, mgr) = make_mgr("client");
    mgr.record_ai_tab_owner("t-a", "sess-a");
    mgr.record_ai_tab_owner("t-b", "sess-b");
    let mut guard = ProxyGuardState::new();

    // 负值请求 id 拒绝。
    let mut neg = json!({"id": -42, "method": "Browser.getVersion", "params": {}});
    let err = inspect_client_cdp_command(
        &mgr,
        "sess-a",
        "Browser.getVersion",
        &mut neg,
        "",
        &mut guard,
    )
    .await
    .expect("neg id denied");
    assert_eq!(err["error"]["data"]["reason"], "invalid_cdp_message");

    // Target.createTarget 缺少 id 或 id 为 null 时拒绝。
    for bad in [
        json!({"method": "Target.createTarget", "params": {"url": "https://example.com"}}),
        json!({"id": Value::Null, "method": "Target.createTarget", "params": {"url": "https://example.com"}}),
    ] {
        let mut msg = bad;
        let err = inspect_client_cdp_command(
            &mgr,
            "sess-a",
            "Target.createTarget",
            &mut msg,
            "",
            &mut guard,
        )
        .await
        .expect("missing id denied");
        assert_eq!(err["error"]["data"]["reason"], "invalid_cdp_message");
    }

    // 正常放行 Target.* 握手与开页，且 Target.setAutoAttach 强制改写 waitForDebuggerOnStart=false。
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
        let res =
            inspect_client_cdp_command(&mgr, "sess-a", method, &mut msg, "", &mut guard).await;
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
    mgr.record_ai_tab_owner("t-a", "sess-a");
    mgr.record_ai_tab_owner("t-b", "sess-b");
    let mut guard = ProxyGuardState::new();

    // 无 targetId / 空 / null 的 Target.getTargetInfo 均在浏览器级 WS 放行。
    for req in [
        json!({"id": 1, "method": "Target.getTargetInfo"}),
        json!({"id": 2, "method": "Target.getTargetInfo", "params": {}}),
        json!({"id": 3, "method": "Target.getTargetInfo", "params": {"targetId": Value::Null}}),
        json!({"id": 4, "method": "Target.getTargetInfo", "params": {"targetId": ""}}),
    ] {
        let mut msg = req.clone();
        let res = inspect_client_cdp_command(
            &mgr,
            "sess-a",
            "Target.getTargetInfo",
            &mut msg,
            "",
            &mut guard,
        )
        .await;
        assert!(
            res.is_none(),
            "浏览器自身 Target.getTargetInfo 应放行: {req} -> {res:?}"
        );
    }

    // 携带本会话 targetId 放行；携带他会话 targetId 必须严格按 cross_session_denied 拒绝。
    let mut own_tid =
        json!({"id": 5, "method": "Target.getTargetInfo", "params": {"targetId": "t-a"}});
    assert!(
        inspect_client_cdp_command(
            &mgr,
            "sess-a",
            "Target.getTargetInfo",
            &mut own_tid,
            "",
            &mut guard,
        )
        .await
        .is_none()
    );

    let mut other_tid =
        json!({"id": 6, "method": "Target.getTargetInfo", "params": {"targetId": "t-b"}});
    let err = inspect_client_cdp_command(
        &mgr,
        "sess-a",
        "Target.getTargetInfo",
        &mut other_tid,
        "",
        &mut guard,
    )
    .await
    .expect("other session targetId must be denied");
    assert_eq!(err["error"]["data"]["reason"], "cross_session_denied");

    // 非字符串 targetId 拒绝，避免绕过归属解析落入 BrowserGlobal。
    let mut bad_tid =
        json!({"id": 7, "method": "Target.getTargetInfo", "params": {"targetId": 123}});
    let bad_err = inspect_client_cdp_command(
        &mgr,
        "sess-a",
        "Target.getTargetInfo",
        &mut bad_tid,
        "",
        &mut guard,
    )
    .await
    .expect("non-string targetId must be denied");
    assert_eq!(
        bad_err["error"]["data"]["reason"],
        "unauthorized_cdp_session"
    );

    // 页面级 WS 仍禁止调用 Target.getTargetInfo。
    let mut on_page = json!({"id": 8, "method": "Target.getTargetInfo"});
    let page_err = inspect_client_cdp_command(
        &mgr,
        "sess-a",
        "Target.getTargetInfo",
        &mut on_page,
        "t-a",
        &mut guard,
    )
    .await
    .expect("page ws must deny Target.getTargetInfo");
    assert_eq!(page_err["error"]["data"]["reason"], "browser_method_denied");

    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn create_target_replays_own_pre_reply_attached_event_and_drops_other_session() {
    let (dir, mgr) = make_mgr("defer-create");
    let mut guard = ProxyGuardState::new();

    let mut create_req =
        json!({"id": 9, "method": "Target.createTarget", "params": {"url": "about:blank"}});
    assert!(
        inspect_client_cdp_command(
            &mgr,
            "sess-a",
            "Target.createTarget",
            &mut create_req,
            "",
            &mut guard,
        )
        .await
        .is_none()
    );

    // Chrome 在 Target.createTarget 响应前推送本会话新建页与并发他会话页的 attachedToTarget。
    let own_attach = json!({
        "method": "Target.attachedToTarget",
        "params": {
            "sessionId": "sid-new",
            "targetInfo": {"targetId": "t-new", "type": "page"},
            "waitingForDebugger": false
        }
    });
    let other_attach = json!({
        "method": "Target.attachedToTarget",
        "params": {
            "sessionId": "sid-other",
            "targetInfo": {"targetId": "t-other", "type": "page"},
            "waitingForDebugger": true
        }
    });
    assert!(matches!(
        filter_upstream_cdp_message(&mgr, "sess-a", own_attach, &mut guard),
        UpstreamAction::Drop
    ));
    assert!(matches!(
        filter_upstream_cdp_message(&mgr, "sess-a", other_attach, &mut guard),
        UpstreamAction::Drop
    ));
    assert!(!guard.session_targets.contains_key("sid-new"));
    assert!(!guard.session_targets.contains_key("sid-other"));

    // 响应到达后：仅回放 t-new 的附着事件 + createTarget 响应，且向上游释放 sid-other。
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
            assert_eq!(to_client[0]["method"], "Target.attachedToTarget");
            assert_eq!(to_client[0]["params"]["sessionId"], "sid-new");
            assert_eq!(to_client[1]["id"], 9);
            assert_eq!(to_client[1]["result"]["targetId"], "t-new");
            assert_eq!(to_upstream.len(), 2);
            assert_eq!(to_upstream[0]["method"], "Runtime.runIfWaitingForDebugger");
            assert_eq!(to_upstream[0]["sessionId"], "sid-other");
            assert_eq!(to_upstream[1]["method"], "Target.detachFromTarget");
            assert_eq!(to_upstream[1]["params"]["sessionId"], "sid-other");
        }
        _ => panic!("必须通过 ForwardMany 先回放本会话新建页附着事件再返回 createTarget 响应"),
    }
    assert!(mgr.is_target_strictly_owned_by("t-new", "sess-a"));
    assert!(!mgr.is_target_strictly_owned_by("t-other", "sess-a"));
    assert_eq!(
        guard.session_targets.get("sid-new").map(String::as_str),
        Some("t-new")
    );
    assert!(!guard.session_targets.contains_key("sid-other"));

    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn rewrites_normalized_urls_blocks_page_fetch_io_load_resource_and_detaches_non_waiting_foreign_attach()
 {
    let (dir, mgr) = make_mgr("rewrite-and-block");
    mgr.record_ai_tab_owner("t-a", "sess-a");
    let mut guard = ProxyGuardState::new();
    guard
        .session_targets
        .insert("sid-a".to_owned(), "t-a".to_owned());

    // 1) Page.navigate 与 Target.createTarget 必须将归一化后的完整 URL 写回请求参数。
    let mut nav = json!({
        "id": 1,
        "method": "Page.navigate",
        "params": { "url": "localhost:5173/app" }
    });
    assert!(
        inspect_client_cdp_command(&mgr, "sess-a", "Page.navigate", &mut nav, "t-a", &mut guard)
            .await
            .is_none()
    );
    assert_eq!(nav["params"]["url"], "http://localhost:5173/app");

    let mut create = json!({
        "id": 2,
        "method": "Target.createTarget",
        "params": { "url": "example.com/docs" }
    });
    assert!(
        inspect_client_cdp_command(
            &mgr,
            "sess-a",
            "Target.createTarget",
            &mut create,
            "",
            &mut guard,
        )
        .await
        .is_none()
    );
    assert_eq!(create["params"]["url"], "https://example.com/docs");
    guard.pending_create_ids.clear();

    // 2) 页面级直连与 flattened 页级会话均必须拦截 Fetch.*、Network.loadNetworkResource、IO.*。
    for forbidden in [
        "Fetch.enable",
        "Fetch.fulfillRequest",
        "Network.loadNetworkResource",
        "IO.read",
        "IO.resolveBlob",
    ] {
        let mut page_msg = json!({ "id": 10, "method": forbidden, "params": {} });
        let err =
            inspect_client_cdp_command(&mgr, "sess-a", forbidden, &mut page_msg, "t-a", &mut guard)
                .await
                .expect("page ws must block");
        assert_eq!(err["error"]["data"]["reason"], "browser_method_denied");

        let mut flat_msg =
            json!({ "id": 11, "sessionId": "sid-a", "method": forbidden, "params": {} });
        let flat_err =
            inspect_client_cdp_command(&mgr, "sess-a", forbidden, &mut flat_msg, "", &mut guard)
                .await
                .expect("flattened page session must block");
        assert_eq!(flat_err["error"]["data"]["reason"], "browser_method_denied");
    }

    // 3) 非 waitingForDebugger 的跨会话 Target.attachedToTarget 只要 sessionId 非空也必须无条件回发 Target.detachFromTarget。
    let foreign_attach = json!({
        "method": "Target.attachedToTarget",
        "params": {
            "sessionId": "sid-foreign-no-wait",
            "targetInfo": { "targetId": "t-foreign", "type": "page" },
            "waitingForDebugger": false
        }
    });
    match filter_upstream_cdp_message(&mgr, "sess-a", foreign_attach, &mut guard) {
        UpstreamAction::DropAndSendUpstream(cmds) => {
            assert_eq!(cmds.len(), 1);
            assert_eq!(cmds[0]["method"], "Target.detachFromTarget");
            assert_eq!(cmds[0]["params"]["sessionId"], "sid-foreign-no-wait");
        }
        _ => panic!("非空 sessionId 的丢弃附着事件必须无条件补发 Target.detachFromTarget"),
    }

    let _ = std::fs::remove_dir_all(&dir);
}
