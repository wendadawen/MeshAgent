//! `web_proxy_guard` 与 `web_proxy_policy` 的无外部进程确定性回归测试。

use std::path::PathBuf;

use mesh_protocol::WebControlHolder;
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
    for method in [
        "Network.getAllCookies",
        "Network.getCookies",
        "Network.setCookie",
        "Network.setCookies",
        "Network.deleteCookies",
        "Network.clearBrowserCookies",
        "Network.clearBrowserCache",
    ] {
        assert!(is_globally_forbidden_method(method), "应禁止 {method}");
    }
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

    // 会话 B 持有人机锁时，会话 A 隔离后的 Target.* 放行，但全局 Browser.setDownloadBehavior 仍被拦截。
    mgr.set_control("sess-b", WebControlHolder::Human);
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
        assert!(res.is_none(), "他会话锁不应误杀 {method}: {res:?}");
        if method == "Target.setAutoAttach" {
            assert_eq!(msg["params"]["waitForDebuggerOnStart"], false);
        }
    }
    let mut dl = json!({
        "id": 11,
        "method": "Browser.setDownloadBehavior",
        "params": {"behavior": "deny"}
    });
    let dl_err = inspect_client_cdp_command(
        &mgr,
        "sess-a",
        "Browser.setDownloadBehavior",
        &mut dl,
        "",
        &mut guard,
    )
    .await
    .expect("global download blocked");
    assert_eq!(dl_err["error"]["data"]["reason"], "human_control_locked");

    // 会话 A 自身被锁时，Target.createTarget 同样拦截。
    mgr.set_control("sess-a", WebControlHolder::Human);
    let mut own_create = json!({"id": 12, "method": "Target.createTarget", "params": {"url": "https://example.com"}});
    let own_err = inspect_client_cdp_command(
        &mgr,
        "sess-a",
        "Target.createTarget",
        &mut own_create,
        "",
        &mut guard,
    )
    .await
    .expect("own lock blocks create");
    assert_eq!(own_err["error"]["data"]["reason"], "human_control_locked");

    let _ = std::fs::remove_dir_all(&dir);
}
