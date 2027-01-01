//! R2 安全加固回归测试：禁绝 `file://`、拦截 `Fetch.continueRequest` SSRF、
//! 默认 BrowserContext Cookie/权限/下载隔离、`browser-output` 归属隔离、缺省 `flatten` 与 `noopener` 上下文认领。

use std::path::PathBuf;

use serde_json::{Value, json};

use super::policy::PAGE_FORBIDDEN_METHODS;
use super::{
    ProxyGuardState, UpstreamAction, filter_upstream_cdp_message, inspect_client_cdp_command,
};
use crate::workspace::web::WebPreviewManager;
use crate::workspace::web_upload::owner_download_subdir;

fn make_mgr(tag: &str) -> (PathBuf, WebPreviewManager) {
    let dir = std::env::temp_dir().join(format!("mesh-guard-r2-{tag}-{}", uuid::Uuid::new_v4()));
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

#[tokio::test]
async fn blocks_file_urls_and_ssrf_across_navigate_create_and_fetch_continue() {
    let (dir, mgr) = make_mgr("ssrf");
    mgr.register_session_target("t-a", "sess-a");
    let mut guard = ProxyGuardState::new().with_blocked_ports(&[9222, 41234]);
    guard
        .session_targets
        .insert("sid-a".to_owned(), "t-a".to_owned());

    // Fetch.continueRequest 不带 url 或携带安全 http(s)/用户本地开发端口均放行。
    for mut ok in [
        json!({"id": 1, "method": "Fetch.continueRequest", "params": {"requestId": "r1"}}),
        json!({"id": 2, "method": "Fetch.continueRequest", "params": {"requestId": "r2", "url": Value::Null}}),
        json!({"id": 3, "method": "Fetch.continueRequest", "params": {"requestId": "r3", "url": "https://api.example.com/v1"}}),
        json!({"id": 4, "method": "Fetch.continueRequest", "params": {"requestId": "r4", "url": "http://localhost:5173/api"}}),
    ] {
        assert!(
            inspect_cmd(&mgr, "sess-a", "t-a", &mut guard, &mut ok)
                .await
                .is_none(),
            "合法 Fetch.continueRequest 应放行: {ok}"
        );
    }

    // file://、Windows C|、云元数据、Chrome 端口与 WebCdpProxy 端口一律在三处入口拦截。
    for bad_url in [
        "file:///etc/passwd",
        "file:///C|/Windows/win.ini",
        "/etc/passwd",
        "http://169.254.169.254/latest/meta-data/",
        "http://[fe80::1]/latest",
        "http://metadata.google.internal/computeMetadata/v1/",
        "http://127.0.0.1:9222/json/list",
        "http://localhost:41234/tok/json/list",
        "http://2130706433:9222/json/close/t1",
        "http://0x:9222/json/list",
        "http://0x7f.0x.0x.1:9222/json/list",
        "http://169.254.0x.1/latest/meta-data/",
    ] {
        for (page_tid, mut req) in [
            (
                "t-a",
                json!({"id": 10, "method": "Page.navigate", "params": {"url": bad_url}}),
            ),
            (
                "t-a",
                json!({"id": 11, "method": "Fetch.continueRequest", "params": {"requestId": "r", "url": bad_url}}),
            ),
            (
                "",
                json!({"id": 12, "method": "Target.createTarget", "params": {"url": bad_url}}),
            ),
        ] {
            let err = inspect_cmd(&mgr, "sess-a", page_tid, &mut guard, &mut req)
                .await
                .unwrap_or_else(|| panic!("必须拦截 {req}"));
            assert_eq!(err["error"]["data"]["reason"], "invalid_navigate_url");
        }
    }
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn enforces_owned_browser_context_on_global_methods_and_blocks_page_cookie_methods() {
    let (dir, mgr) = make_mgr("ctx-cookie");
    mgr.register_session_target("t-a", "sess-a");
    mgr.record_browser_context_owner("ctx-a", "sess-a");
    mgr.record_browser_context_owner("ctx-b", "sess-b");
    let mut guard = ProxyGuardState::new();
    guard
        .session_targets
        .insert("sid-a".to_owned(), "t-a".to_owned());

    let ctx_methods = [
        ("Storage.getCookies", json!({})),
        ("Storage.setCookies", json!({"cookies": []})),
        ("Storage.clearCookies", json!({})),
        ("Browser.grantPermissions", json!({"permissions": []})),
        (
            "Browser.setPermission",
            json!({"permission": {"name": "clipboard-read"}, "setting": "granted"}),
        ),
        ("Browser.resetPermissions", json!({})),
        ("Browser.cancelDownload", json!({"guid": "g1"})),
    ];

    for (method, base_params) in &ctx_methods {
        let mut omitted = json!({"id": 1, "method": method, "params": base_params.clone()});
        assert!(
            inspect_cmd(&mgr, "sess-a", "", &mut guard, &mut omitted)
                .await
                .is_none(),
            "{method}"
        );
        for bad_ctx in [json!(""), json!("   "), Value::Null, json!(123)] {
            let mut p = base_params.clone();
            p["browserContextId"] = bad_ctx;
            let mut bad = json!({"id": 11, "method": method, "params": p});
            let err = inspect_cmd(&mgr, "sess-a", "", &mut guard, &mut bad)
                .await
                .expect("invalid ctx");
            assert_eq!(err["error"]["data"]["reason"], "invalid_cdp_message");
        }
        let mut fp = base_params.clone();
        fp["browserContextId"] = json!("ctx-b");
        let mut foreign = json!({"id": 2, "method": method, "params": fp});
        let err = inspect_cmd(&mgr, "sess-a", "", &mut guard, &mut foreign)
            .await
            .expect("foreign ctx");
        assert_eq!(err["error"]["data"]["reason"], "cross_session_denied");
        let mut op = base_params.clone();
        op["browserContextId"] = json!("ctx-a");
        let mut own = json!({"id": 3, "method": method, "params": op});
        assert!(
            inspect_cmd(&mgr, "sess-a", "", &mut guard, &mut own)
                .await
                .is_none()
        );
    }

    // Target.disposeBrowserContext 强制非空 browserContextId；Browser.setDownloadBehavior 拒绝空白 context，省略则本地返回空确认不转发上游。
    for mut bad_req in [
        json!({"id": 12, "method": "Target.disposeBrowserContext", "params": {}}),
        json!({"id": 13, "method": "Target.disposeBrowserContext", "params": {"browserContextId": ""}}),
        json!({"id": 14, "method": "Target.disposeBrowserContext", "params": {"browserContextId": "   "}}),
        json!({"id": 16, "method": "Browser.setDownloadBehavior", "params": {"behavior": "allowAndName", "browserContextId": "   "}}),
    ] {
        let err = inspect_cmd(&mgr, "sess-a", "", &mut guard, &mut bad_req)
            .await
            .expect("应被拒");
        assert_eq!(err["error"]["data"]["reason"], "invalid_cdp_message");
    }
    let mut default_dl =
        json!({"id": 15, "method": "Browser.setDownloadBehavior", "params": {"behavior": "deny"}});
    assert_eq!(
        inspect_cmd(&mgr, "sess-a", "", &mut guard, &mut default_dl).await,
        Some(json!({"id": 15, "result": {}}))
    );
    let mut foreign_dl = json!({"id": 17, "method": "Browser.setDownloadBehavior", "params": {"behavior": "allowAndName", "browserContextId": "ctx-b"}});
    assert_eq!(
        inspect_cmd(&mgr, "sess-a", "", &mut guard, &mut foreign_dl)
            .await
            .expect("他会话 browserContextId 必须被拒")["error"]["data"]["reason"],
        "cross_session_denied"
    );

    // 5) 页级会话（直连 page WS 与 flattened sessionId）一律禁止全量 Cookie 及已废弃请求改写方法。
    for method in PAGE_FORBIDDEN_METHODS {
        let mut direct = json!({"id": 20, "method": method, "params": {}});
        let err_direct = inspect_cmd(&mgr, "sess-a", "t-a", &mut guard, &mut direct)
            .await
            .unwrap_or_else(|| panic!("直连页会话必须禁止 {method}"));
        assert_eq!(
            err_direct["error"]["data"]["reason"],
            "browser_method_denied"
        );

        let mut flat = json!({"id": 21, "sessionId": "sid-a", "method": method, "params": {}});
        let err_flat = inspect_cmd(&mgr, "sess-a", "", &mut guard, &mut flat)
            .await
            .unwrap_or_else(|| panic!("flattened 页会话必须禁止 {method}"));
        assert_eq!(err_flat["error"]["data"]["reason"], "browser_method_denied");
    }

    // 已废弃 Network.continueInterceptedRequest 携带改写 URL 时也必须被拒。
    let mut legacy_rewrite = json!({
        "id": 22,
        "sessionId": "sid-a",
        "method": "Network.continueInterceptedRequest",
        "params": {"interceptionId": "i-1", "url": "http://169.254.169.254/latest/meta-data/"}
    });
    let err_legacy = inspect_cmd(&mgr, "sess-a", "", &mut guard, &mut legacy_rewrite)
        .await
        .expect("Network.continueInterceptedRequest 必须被拒");
    assert_eq!(
        err_legacy["error"]["data"]["reason"],
        "browser_method_denied"
    );

    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn allows_playwright_mcp_connect_over_cdp_init_and_isolates_downloads() {
    let (dir, mgr) = make_mgr("pw-mcp-init");
    mgr.record_browser_context_owner("ctx-a", "sess-a");
    mgr.record_browser_context_owner("ctx-b", "sess-b");
    let mut guard = ProxyGuardState::new();

    let out_a = owner_download_subdir(&dir, "sess-a").expect("owner a dir");
    let out_b = owner_download_subdir(&dir, "sess-b").expect("owner b dir");

    // Browser.setDownloadBehavior 省略 browserContextId（Playwright connectOverCDP 默认上下文初始化）
    // 本地拦截返回空确认（不转发上游劫持全局目录）；非法 behavior 仍拒绝。
    let mut init_no_ctx = json!({
        "id": 10, "method": "Browser.setDownloadBehavior",
        "params": {"behavior": "allowAndName", "downloadPath": "/tmp/playwright-artifacts-xyz", "eventsEnabled": true}
    });
    assert_eq!(
        inspect_cmd(&mgr, "sess-a", "", &mut guard, &mut init_no_ctx).await,
        Some(json!({"id": 10, "result": {}}))
    );
    let mut bad_behavior = json!({"id": 11, "method": "Browser.setDownloadBehavior", "params": {"behavior": "invalid"}});
    assert_eq!(
        inspect_cmd(&mgr, "sess-a", "", &mut guard, &mut bad_behavior)
            .await
            .expect("非法 behavior 应被拒")["error"]["data"]["reason"],
        "browser_method_denied"
    );

    // 携带自有隔离 browserContextId 时自动补齐或放行本会话 outputDir。
    let mut init_auto = json!({
        "id": 1,
        "method": "Browser.setDownloadBehavior",
        "params": {"behavior": "allowAndName", "browserContextId": "ctx-a", "eventsEnabled": true}
    });
    assert!(
        inspect_cmd(&mgr, "sess-a", "", &mut guard, &mut init_auto)
            .await
            .is_none()
    );
    assert_eq!(
        init_auto["params"]["downloadPath"],
        out_a.to_string_lossy().as_ref()
    );

    let own_sub = out_a.join("downloads");
    let mut init_own_dir = json!({
        "id": 2,
        "method": "Browser.setDownloadBehavior",
        "params": {"behavior": "allowAndName", "browserContextId": "ctx-a", "downloadPath": own_sub.to_string_lossy(), "eventsEnabled": true}
    });
    assert!(
        inspect_cmd(&mgr, "sess-a", "", &mut guard, &mut init_own_dir)
            .await
            .is_none()
    );

    // 显式传他人 browserContextId 仍严格拒绝。
    let mut foreign_ctx = json!({
        "id": 3,
        "method": "Browser.setDownloadBehavior",
        "params": {"behavior": "allowAndName", "browserContextId": "ctx-b", "downloadPath": own_sub.to_string_lossy()}
    });
    let err_ctx = inspect_cmd(&mgr, "sess-a", "", &mut guard, &mut foreign_ctx)
        .await
        .expect("他人 browserContextId 必须被拒");
    assert_eq!(err_ctx["error"]["data"]["reason"], "cross_session_denied");

    // 自有上下文但指向他会话 outputDir 或 secrets 目录仍严格拒绝。
    for bad_path in [
        out_b.to_string_lossy().into_owned(),
        dir.join("secrets").to_string_lossy().into_owned(),
    ] {
        let mut bad_dl = json!({
            "id": 4,
            "method": "Browser.setDownloadBehavior",
            "params": {"behavior": "allowAndName", "browserContextId": "ctx-a", "downloadPath": bad_path}
        });
        let err_dl = inspect_cmd(&mgr, "sess-a", "", &mut guard, &mut bad_dl)
            .await
            .expect("非法下载目录必须被拒");
        assert_eq!(err_dl["error"]["data"]["reason"], "browser_method_denied");
    }

    let _ = std::fs::remove_dir_all(&dir);
}

#[cfg(unix)]
#[tokio::test]
async fn rejects_dangling_symlink_download_paths() {
    use std::os::unix::fs::symlink;

    let (dir, mgr) = make_mgr("dangling-dl");
    mgr.register_session_target("t-a", "sess-a");
    mgr.record_browser_context_owner("ctx-a", "sess-a");
    let mut guard = ProxyGuardState::new();

    let out_a = owner_download_subdir(&dir, "sess-a").expect("owner a dir");
    let out_b = owner_download_subdir(&dir, "sess-b").expect("owner b dir");
    let link_secrets = out_a.join("escape-secrets");
    let link_other = out_a.join("escape-other");
    symlink(dir.join("secrets/newsub"), &link_secrets).expect("symlink secrets");
    symlink(out_b.join("newsub"), &link_other).expect("symlink other");

    for bad_path in [
        link_secrets.clone(),
        link_secrets.join("leaf"),
        link_other.clone(),
        link_other.join("leaf"),
    ] {
        let mut browser_dl = json!({
            "id": 1, "method": "Browser.setDownloadBehavior",
            "params": {"behavior": "allow", "browserContextId": "ctx-a", "downloadPath": bad_path.to_string_lossy()}
        });
        let err = inspect_cmd(&mgr, "sess-a", "", &mut guard, &mut browser_dl)
            .await
            .expect("悬空符号链接下载目录必须被拒");
        assert_eq!(err["error"]["data"]["reason"], "browser_method_denied");
    }
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn isolates_browser_output_per_owner_and_preserves_space_filenames() {
    let (dir, mgr) = make_mgr("out-iso");
    mgr.register_session_target("t-a", "sess-a");
    mgr.record_browser_context_owner("ctx-a", "sess-a");
    let mut guard = ProxyGuardState::new();

    let out_a = owner_download_subdir(&dir, "sess-a").expect("owner a dir");
    let out_b = owner_download_subdir(&dir, "sess-b").expect("owner b dir");
    let file_a = out_a.join(" spaced report .txt ");
    let file_b = out_b.join("secret.txt");
    std::fs::write(&file_a, "mine").expect("write a");
    std::fs::write(&file_b, "theirs").expect("write b");

    // 1) 上传：允许自己 hash16 下带首尾空格文件名，拒绝他会话 hash16、browser-output 根目录与纯空白路径。
    let mut ok_upload = json!({
        "id": 1,
        "method": "DOM.setFileInputFiles",
        "params": {"files": [file_a.to_string_lossy()]}
    });
    assert!(
        inspect_cmd(&mgr, "sess-a", "t-a", &mut guard, &mut ok_upload)
            .await
            .is_none()
    );
    assert!(
        ok_upload["params"]["files"][0]
            .as_str()
            .is_some_and(|p| p.ends_with(" spaced report .txt "))
    );

    for bad in [file_b.to_string_lossy().into_owned(), "   ".to_owned()] {
        let mut deny_upload = json!({
            "id": 2,
            "method": "DOM.setFileInputFiles",
            "params": {"files": [bad]}
        });
        let err = inspect_cmd(&mgr, "sess-a", "t-a", &mut guard, &mut deny_upload)
            .await
            .expect("跨会话 browser-output 或纯空白上传必须被拒");
        assert_eq!(err["error"]["data"]["reason"], "browser_method_denied");
    }

    // 2) 下载：强制走 Browser.setDownloadBehavior + 自有隔离 browserContextId，
    //    并重写 allow -> allowAndName；Page.setDownloadBehavior 一律禁用。
    let own_sub = out_a.join("sub ");
    let mut ok_dl = json!({
        "id": 3,
        "method": "Browser.setDownloadBehavior",
        "params": {"behavior": "allow", "browserContextId": "ctx-a", "downloadPath": own_sub.to_string_lossy()}
    });
    assert!(
        inspect_cmd(&mgr, "sess-a", "", &mut guard, &mut ok_dl)
            .await
            .is_none()
    );
    assert_eq!(ok_dl["params"]["behavior"], "allowAndName");
    assert!(
        ok_dl["params"]["downloadPath"]
            .as_str()
            .is_some_and(|p| p.ends_with("sub "))
    );
    let mut page_dl = json!({"id": 5, "method": "Page.setDownloadBehavior", "params": {"behavior": "allow", "downloadPath": own_sub.to_string_lossy()}});
    assert_eq!(
        inspect_cmd(&mgr, "sess-a", "t-a", &mut guard, &mut page_dl)
            .await
            .expect("Page.setDownloadBehavior 必须被禁用")["error"]["data"]["reason"],
        "browser_method_denied"
    );

    for bad_dir in [
        dir.join("browser-output").to_string_lossy().into_owned(),
        out_b.to_string_lossy().into_owned(),
        out_b.join("nested").to_string_lossy().into_owned(),
        "   ".to_owned(),
    ] {
        let mut deny_dl = json!({
            "id": 4,
            "method": "Browser.setDownloadBehavior",
            "params": {"behavior": "allow", "browserContextId": "ctx-a", "downloadPath": bad_dir}
        });
        let err = inspect_cmd(&mgr, "sess-a", "", &mut guard, &mut deny_dl)
            .await
            .expect("跨会话或根 browser-output 下载必须被拒");
        assert_eq!(err["error"]["data"]["reason"], "browser_method_denied");
    }

    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn requires_explicit_flatten_true_and_claims_noopener_popup_by_context() {
    let (dir, mgr) = make_mgr("flatten-noopener");
    mgr.register_session_target("t-a", "sess-a");
    mgr.record_browser_context_owner("ctx-a", "sess-a");
    let mut guard = ProxyGuardState::new();
    let page = json!({"method":"Target.attachedToTarget","params":{"sessionId":"sid-panel",
        "targetInfo":{"type":"page","targetId":"manual","meshOwner":"sess-a"}}});
    assert!(matches!(
        filter_upstream_cdp_message(&mgr, "sess-a", page.clone(), &mut guard),
        UpstreamAction::Forward
    ));
    assert!(!matches!(
        filter_upstream_cdp_message(&mgr, "sess-b", page, &mut ProxyGuardState::new()),
        UpstreamAction::Forward
    ));

    // 1) Target.attachToTarget 省略 flatten 或 flatten=false 一律拒绝；仅 flatten=true 放行。
    for mut bad in [
        json!({"id": 1, "method": "Target.attachToTarget", "params": {"targetId": "t-a"}}),
        json!({"id": 2, "method": "Target.attachToTarget", "params": {"targetId": "t-a", "flatten": false}}),
    ] {
        let err = inspect_cmd(&mgr, "sess-a", "", &mut guard, &mut bad)
            .await
            .expect("非 flatten=true 必须被拒");
        assert_eq!(err["error"]["data"]["reason"], "browser_method_denied");
    }
    let mut ok = json!({"id": 3, "method": "Target.attachToTarget", "params": {"targetId": "t-a", "flatten": true}});
    assert!(
        inspect_cmd(&mgr, "sess-a", "", &mut guard, &mut ok)
            .await
            .is_none()
    );

    // 2) noopener 弹窗（无 openerId，仅有自有 browserContextId）须在 targetCreated 与 attachedToTarget 中认领归属。
    let created = json!({"method": "Target.targetCreated", "params": {"targetInfo": {"targetId": "t-noopener", "type": "page", "browserContextId": "ctx-a"}}});
    assert!(matches!(
        filter_upstream_cdp_message(&mgr, "sess-a", created, &mut guard),
        UpstreamAction::Forward
    ));
    assert!(mgr.is_target_owned("t-noopener", "sess-a"));

    let attached = json!({"method": "Target.attachedToTarget", "params": {"sessionId": "sid-noopener", "targetInfo": {"targetId": "t-noopener-2", "type": "page", "browserContextId": "ctx-a"}}});
    assert!(matches!(
        filter_upstream_cdp_message(&mgr, "sess-a", attached, &mut guard),
        UpstreamAction::Forward
    ));
    assert!(mgr.is_target_owned("t-noopener-2", "sess-a"));
    assert_eq!(
        guard
            .session_targets
            .get("sid-noopener")
            .map(String::as_str),
        Some("t-noopener-2")
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn refresh_parser_child_parent_cdp_id_and_quota_hardening() {
    use super::extract_refresh_url;
    use super::policy::cdp_id_key;

    // V50-132 + 严格单分隔符解析：UTF-8 边界无 panic，禁止切段跳扫。
    assert_eq!(extract_refresh_url("0;a中"), Some("a中"));
    assert_eq!(
        extract_refresh_url("+0;url=http://169.254.169.254/latest"),
        Some("http://169.254.169.254/latest")
    );
    assert_eq!(
        extract_refresh_url("0; file:///etc/passwd#;url=https://example.com"),
        Some("file:///etc/passwd#;url=https://example.com")
    );
    assert_eq!(
        extract_refresh_url("0; url=\"\";url=http://169.254.169.254/"),
        None
    );

    // 超出 IEEE-754 安全整数范围（2^53 - 1）的 id 一律拒绝返回 None，绝不发生碰撞。
    assert!(cdp_id_key(&json!({"id": i64::MAX})).is_none());
    assert!(cdp_id_key(&json!({"id": 9223372036854775808.0_f64})).is_none());
    assert!(cdp_id_key(&json!({"id": 1u64 << 53})).is_none());
    assert_eq!(
        cdp_id_key(&json!({"id": 42})),
        cdp_id_key(&json!({"id": 42.0}))
    );

    // V50-138 + V50-949: 无关父会话不可越权，非字符串 sessionId 必须丢弃。
    let (dir, mgr) = make_mgr("r3-hard");
    mgr.register_session_target("t-1", "sess-a");
    mgr.register_session_target("t-2", "sess-a");
    let mut guard = ProxyGuardState::new();
    guard.record_attached_session("s-parent", "t-1".into(), None);
    guard.record_attached_session("s-other", "t-2".into(), None);
    for msg in [
        json!({"sessionId": "s-parent", "method": "Target.detachedFromTarget", "params": {"sessionId": "s-other"}}),
        json!({"sessionId": 123, "method": "Runtime.consoleAPICalled", "params": {}}),
    ] {
        assert!(matches!(
            filter_upstream_cdp_message(&mgr, "sess-a", msg, &mut guard),
            UpstreamAction::Drop
        ));
    }

    // V50-144 / V50-140: waitForDebuggerOnStart=false 强制改写；disposeBrowserContext 缺 id 拒绝。
    let mut auto_attach = json!({"id": 5, "sessionId": "s-parent", "method": "Target.setAutoAttach", "params": {"autoAttach": true, "flatten": true, "waitForDebuggerOnStart": true}});
    assert!(
        inspect_cmd(&mgr, "sess-a", "", &mut guard, &mut auto_attach)
            .await
            .is_none()
    );
    assert_eq!(
        auto_attach["params"]["waitForDebuggerOnStart"],
        json!(false)
    );
    let mut no_id_dispose =
        json!({"method": "Target.disposeBrowserContext", "params": {"browserContextId": "ctx-1"}});
    assert!(
        inspect_cmd(&mgr, "sess-a", "", &mut guard, &mut no_id_dispose)
            .await
            .is_some()
    );

    // V50-141 / V50-145: 上下文上限拦截；register_session_target 不覆盖他会话标签。
    for i in 0..crate::workspace::web_quota::MAX_TRACKED_BROWSER_CONTEXTS {
        mgr.record_browser_context_owner(&format!("ctx-{i}"), "sess-a");
    }
    let mut create_over = json!({"id": 99, "method": "Target.createBrowserContext", "params": {}});
    let err = inspect_cmd(&mgr, "sess-a", "", &mut guard, &mut create_over)
        .await
        .expect("超过上下文上限应被代理拦截");
    assert_eq!(err["error"]["data"]["reason"], "cdp_context_limit");
    assert!(mgr.register_session_target("t-owned", "sess-a"));
    assert!(
        !mgr.register_session_target("t-owned", "sess-b")
            && mgr.is_target_owned("t-owned", "sess-a")
    );

    // V50-139: deferred_destroyed 超过 64 条后仍能拦截已死新建目标复活。
    guard.pending_create_ids.insert(("".into(), "77".into()));
    guard.record_deferred_destroyed(
        "dead-new",
        json!({"method": "Target.targetDestroyed", "params": {"targetId": "dead-new"}}),
    );
    for i in 0..80 {
        let tid = format!("churn-{i}");
        guard.record_deferred_destroyed(
            &tid,
            json!({"method": "Target.targetDestroyed", "params": {"targetId": tid}}),
        );
    }
    let res = filter_upstream_cdp_message(
        &mgr,
        "sess-a",
        json!({"id": 77, "result": {"targetId": "dead-new"}}),
        &mut guard,
    );
    assert!(matches!(
        res,
        UpstreamAction::ForwardMany { .. } | UpstreamAction::Forward
    ));
    assert!(!mgr.is_target_owned("dead-new", "sess-a"));
    let _ = std::fs::remove_dir_all(&dir);
}
