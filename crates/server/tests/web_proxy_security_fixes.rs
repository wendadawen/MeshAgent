//! Web CDP Proxy 安全与并发生命周期回归测试（覆盖 BUG-077/459/460/916/946/927/928/929）。

use std::error::Error;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Barrier};
use std::time::Duration;

use mesh_server::workspace::web_proxy::{CdpGuardSession, UpstreamAction};
use mesh_server::workspace::{WebCdpProxy, WebPreviewManager};
use serde_json::json;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;
use tokio_tungstenite::tungstenite::http::Uri;

type TestResult<T = ()> = Result<T, Box<dyn Error + Send + Sync>>;

fn make_temp_mgr(tag: &str) -> TestResult<(PathBuf, WebPreviewManager)> {
    let dir =
        std::env::temp_dir().join(format!("mesh-web-proxy-sec-{tag}-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&dir)?;
    Ok((dir.clone(), WebPreviewManager::new(dir)))
}

fn parse_endpoint(ep: &str) -> TestResult<(u16, String)> {
    let uri: Uri = ep.parse()?;
    let port = uri.port_u16().ok_or("missing proxy port")?;
    let token = uri.path().trim_matches('/').to_owned();
    Ok((port, token))
}

async fn http_get_status(port: u16, path: &str) -> TestResult<String> {
    let mut sock = TcpStream::connect(("127.0.0.1", port)).await?;
    let req = format!("GET {path} HTTP/1.1\r\nHost: 127.0.0.1\r\n\r\n");
    sock.write_all(req.as_bytes()).await?;
    let mut buf = String::new();
    let _ = tokio::time::timeout(Duration::from_secs(2), sock.read_to_string(&mut buf)).await;
    Ok(buf)
}

fn count_token_files(data_dir: &Path) -> usize {
    let token_dir = data_dir.join("runtime").join("browser-tokens");
    let Ok(entries) = std::fs::read_dir(&token_dir) else {
        return 0;
    };
    entries
        .flatten()
        .filter(|e| e.file_name().to_string_lossy().ends_with(".token"))
        .count()
}

/// 通过真实 CDP `Target.createTarget` + `Target.attachedToTarget` 流程为会话登记自有页面与 flattened 会话。
async fn create_and_attach_tab(
    mgr: &WebPreviewManager,
    browser_guard: &mut CdpGuardSession,
    owner: &str,
    req_id: i64,
    tid: &str,
    sid: &str,
) {
    let mut create =
        json!({"id": req_id, "method": "Target.createTarget", "params": {"url": "about:blank"}});
    assert!(
        browser_guard
            .inspect_client_command(mgr, owner, &mut create)
            .await
            .is_none()
    );
    assert!(matches!(
        browser_guard.filter_upstream(
            mgr,
            owner,
            json!({"id": req_id, "result": {"targetId": tid}})
        ),
        UpstreamAction::Forward
    ));
    let attach = json!({
        "method": "Target.attachedToTarget",
        "params": {"sessionId": sid, "targetInfo": {"targetId": tid, "type": "page"}}
    });
    assert!(matches!(
        browser_guard.filter_upstream(mgr, owner, attach),
        UpstreamAction::Forward
    ));
}

#[tokio::test]
async fn blocks_unsafe_urls_across_page_and_browser_commands() -> TestResult {
    let (dir, mgr) = make_temp_mgr("bug077")?;
    let mut browser = CdpGuardSession::new("", &[9222, 41234]);
    create_and_attach_tab(&mgr, &mut browser, "sess-a", 100, "t-a", "sid-a").await;
    let mut page = CdpGuardSession::new("t-a", &[9222, 41234]);

    for bad in [
        "file:///etc/passwd",
        "file:///C|/Windows/win.ini",
        "file:///Users/alice/demo.html#sec",
        "file://evil.example/a.html",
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
        for (is_page, mut req) in [
            (
                true,
                json!({"id": 1, "method": "Network.loadNetworkResource", "params": {"url": bad}}),
            ),
            (
                true,
                json!({"id": 10, "method": "Page.navigate", "params": {"url": bad}}),
            ),
            (
                true,
                json!({"id": 11, "method": "Fetch.continueRequest", "params": {"requestId": "r", "url": bad}}),
            ),
            (
                false,
                json!({"id": 12, "method": "Target.createTarget", "params": {"url": bad}}),
            ),
        ] {
            let guard = if is_page { &mut page } else { &mut browser };
            let err = guard
                .inspect_client_command(&mgr, "sess-a", &mut req)
                .await
                .ok_or_else(|| format!("必须拦截 {req}"))?;
            assert_eq!(err["error"]["data"]["reason"], "invalid_navigate_url");
        }
        let mut req_flat = json!({"id": 2, "sessionId": "sid-a", "method": "Network.loadNetworkResource", "params": {"url": bad}});
        let err_flat = browser
            .inspect_client_command(&mgr, "sess-a", &mut req_flat)
            .await
            .ok_or_else(|| format!("flattened 会话必须拦截 {bad}"))?;
        assert_eq!(err_flat["error"]["data"]["reason"], "invalid_navigate_url");
    }

    for good in ["https://example.com/app.js", "http://localhost:5173/api"] {
        let mut req =
            json!({"id": 3, "method": "Network.loadNetworkResource", "params": {"url": good}});
        assert!(
            page.inspect_client_command(&mgr, "sess-a", &mut req)
                .await
                .is_none(),
            "合法地址应放行: {good}"
        );
    }

    let _ = std::fs::remove_dir_all(&dir);
    Ok(())
}

#[tokio::test]
async fn bug_459_fetch_fulfill_and_continue_response_block_redirect_ssrf() -> TestResult {
    let (dir, mgr) = make_temp_mgr("bug459")?;
    let mut browser = CdpGuardSession::new("", &[9222, 41234]);
    create_and_attach_tab(&mgr, &mut browser, "sess-a", 100, "t-a", "sid-a").await;
    let mut page = CdpGuardSession::new("t-a", &[9222, 41234]);

    let dangerous_headers = [
        ("location", "http://169.254.169.254/latest/meta-data/"),
        ("LOCATION", "http://127.0.0.1:9222/json/list"),
        ("Location", "file:///etc/passwd"),
        ("Location", "//127.0.0.1:41234/tok/json/list"),
        ("Location", "/\\169.254.169.254/latest/meta-data/"),
        ("refresh", "0; url=http://169.254.169.254/latest/"),
        ("Refresh", "0, URL='http://127.0.0.1:9222/json/version'"),
        ("REFRESH", "0; url=\"file:///etc/passwd\""),
        ("Refresh", "0; http://localhost:41234/tok/json/list"),
        ("X-Custom", "ok\r\nLocation: http://169.254.169.254/"),
    ];

    for method in ["Fetch.fulfillRequest", "Fetch.continueResponse"] {
        for (name, value) in dangerous_headers {
            let mut req = json!({
                "id": 10,
                "method": method,
                "params": {
                    "requestId": "req-1",
                    "responseCode": 302,
                    "responseHeaders": [{"name": name, "value": value}]
                }
            });
            let err = page
                .inspect_client_command(&mgr, "sess-a", &mut req)
                .await
                .ok_or_else(|| format!("{method} 必须拦截 {name}: {value}"))?;
            assert_eq!(err["error"]["data"]["reason"], "invalid_navigate_url");
        }
        for (name, value) in [
            ("Location", "/dashboard?tab=1"),
            ("Location", "https://example.com/ok"),
            ("Location", "http://localhost:5173/home"),
            ("Refresh", "5"),
            ("Refresh", "0; url=https://example.com/next"),
        ] {
            let mut ok = json!({
                "id": 11,
                "sessionId": "sid-a",
                "method": method,
                "params": {
                    "requestId": "req-2",
                    "responseCode": 302,
                    "responseHeaders": [{"name": name, "value": value}]
                }
            });
            assert!(
                browser
                    .inspect_client_command(&mgr, "sess-a", &mut ok)
                    .await
                    .is_none(),
                "{method} 应放行安全头 {name}: {value}"
            );
        }
    }

    let _ = std::fs::remove_dir_all(&dir);
    Ok(())
}

#[tokio::test]
async fn bug_460_page_ws_and_flattened_sessions_block_dangerous_domains_and_methods() -> TestResult
{
    let (dir, mgr) = make_temp_mgr("bug460")?;
    let mut browser = CdpGuardSession::new("", &[]);
    create_and_attach_tab(&mgr, &mut browser, "sess-a", 100, "t-a", "sid-a").await;
    let mut page = CdpGuardSession::new("t-a", &[]);

    for method in [
        "Extensions.loadUnpacked",
        "Tethering.bind",
        "Tracing.start",
        "SystemInfo.getProcessInfo",
        "Network.deleteCookies",
        "Network.clearBrowserCache",
        "Storage.clearDataForOrigin",
        "Storage.clearDataForStorageKey",
        "PWA.install",
    ] {
        let mut req_page = json!({"id": 20, "method": method, "params": {}});
        let err_page = page
            .inspect_client_command(&mgr, "sess-a", &mut req_page)
            .await
            .ok_or_else(|| format!("页面 WS 必须禁止 {method}"))?;
        assert_eq!(err_page["error"]["data"]["reason"], "browser_method_denied");

        let mut req_flat = json!({"id": 21, "sessionId": "sid-a", "method": method, "params": {}});
        let err_flat = browser
            .inspect_client_command(&mgr, "sess-a", &mut req_flat)
            .await
            .ok_or_else(|| format!("flattened 会话必须禁止 {method}"))?;
        assert_eq!(err_flat["error"]["data"]["reason"], "browser_method_denied");
    }

    for allowed in ["DOM.getDocument", "Runtime.evaluate", "Network.getCookies"] {
        let mut p_req = json!({"id": 22, "method": allowed, "params": {}});
        assert!(
            page.inspect_client_command(&mgr, "sess-a", &mut p_req)
                .await
                .is_none()
        );
        let mut f_req = json!({"id": 23, "sessionId": "sid-a", "method": allowed, "params": {}});
        assert!(
            browser
                .inspect_client_command(&mgr, "sess-a", &mut f_req)
                .await
                .is_none()
        );
    }

    let _ = std::fs::remove_dir_all(&dir);
    Ok(())
}

#[tokio::test]
async fn bug_927_928_929_inflight_destroy_duplicate_id_and_child_detach() -> TestResult {
    let (dir, mgr) = make_temp_mgr("bug927-928-929")?;
    let mut guard = CdpGuardSession::new("", &[]);

    // BUG-928: 同 id（含等值浮点 1.0）并发 createTarget + createBrowserContext 必须拒绝冲突 id。
    let mut c1 =
        json!({"id": 1, "method": "Target.createTarget", "params": {"url": "about:blank"}});
    assert!(
        guard
            .inspect_client_command(&mgr, "sess-a", &mut c1)
            .await
            .is_none()
    );
    for mut dup in [
        json!({"id": 1, "method": "Target.createBrowserContext", "params": {}}),
        json!({"id": 1.0, "method": "Target.createTarget", "params": {"url": "about:blank"}}),
    ] {
        let err = guard
            .inspect_client_command(&mgr, "sess-a", &mut dup)
            .await
            .ok_or("冲突在途请求 id 必须被拒")?;
        assert_eq!(err["error"]["data"]["reason"], "invalid_cdp_message");
    }

    // BUG-927a: createTarget 在途期间先到达 attached -> detached + targetDestroyed，响应到达后不得泄漏死目标与死 sessionId。
    for ev in [
        json!({"method": "Target.attachedToTarget", "params": {"sessionId": "sid-dead", "targetInfo": {"targetId": "t-dead", "type": "page"}}}),
        json!({"method": "Target.detachedFromTarget", "params": {"sessionId": "sid-dead"}}),
        json!({"method": "Target.targetDestroyed", "params": {"targetId": "t-dead"}}),
    ] {
        assert!(matches!(
            guard.filter_upstream(&mgr, "sess-a", ev),
            UpstreamAction::Drop
        ));
    }
    let UpstreamAction::ForwardMany { to_client, .. } = guard.filter_upstream(
        &mgr,
        "sess-a",
        json!({"id": 1, "result": {"targetId": "t-dead"}}),
    ) else {
        return Err("应转发 createTarget 响应并补发对应的 targetDestroyed".into());
    };
    assert_eq!(to_client.len(), 2);
    assert_eq!(to_client[0]["result"]["targetId"], "t-dead");
    assert_eq!(to_client[1]["method"], "Target.targetDestroyed");
    assert!(!guard.has_session("sid-dead"), "死 sessionId 不得入账泄漏");
    let mut probe_dead =
        json!({"id": 2, "method": "Target.getTargetInfo", "params": {"targetId": "t-dead"}});
    let dead_err = guard
        .inspect_client_command(&mgr, "sess-a", &mut probe_dead)
        .await
        .ok_or("死 targetId 不得登记归属")?;
    assert_eq!(dead_err["error"]["data"]["reason"], "cross_session_denied");

    // BUG-927b: createTarget 在途期间仅先到达 detachedFromTarget（目标仍存活），响应后目标应入账但已解绑 sid 不得泄漏。
    let mut c3 =
        json!({"id": 3, "method": "Target.createTarget", "params": {"url": "about:blank"}});
    assert!(
        guard
            .inspect_client_command(&mgr, "sess-a", &mut c3)
            .await
            .is_none()
    );
    assert!(matches!(
        guard.filter_upstream(
            &mgr,
            "sess-a",
            json!({"method": "Target.attachedToTarget", "params": {"sessionId": "sid-early-det", "targetInfo": {"targetId": "t-alive", "type": "page"}}}),
        ),
        UpstreamAction::Drop
    ));
    assert!(matches!(
        guard.filter_upstream(
            &mgr,
            "sess-a",
            json!({"method": "Target.detachedFromTarget", "params": {"sessionId": "sid-early-det"}}),
        ),
        UpstreamAction::Drop
    ));
    assert!(matches!(
        guard.filter_upstream(
            &mgr,
            "sess-a",
            json!({"id": 3, "result": {"targetId": "t-alive"}})
        ),
        UpstreamAction::Forward
    ));
    assert!(!guard.has_session("sid-early-det"), "已解绑 sid 不得入账");
    let mut probe_alive =
        json!({"id": 4, "method": "Target.getTargetInfo", "params": {"targetId": "t-alive"}});
    assert!(
        guard
            .inspect_client_command(&mgr, "sess-a", &mut probe_alive)
            .await
            .is_none()
    );

    // BUG-929: 父目标销毁后若父 detachedFromTarget 先于子 OOPIF iframe/worker detach 到达，不得误吞子级 detach。
    create_and_attach_tab(&mgr, &mut guard, "sess-a", 10, "t-parent", "sid-parent").await;
    for (sid, tid, kind) in [
        ("sid-iframe", "c-iframe", "iframe"),
        ("sid-worker", "c-worker", "worker"),
    ] {
        let ev = json!({
            "sessionId": "sid-parent",
            "method": "Target.attachedToTarget",
            "params": {"sessionId": sid, "targetInfo": {"targetId": tid, "type": kind}}
        });
        assert!(matches!(
            guard.filter_upstream(&mgr, "sess-a", ev),
            UpstreamAction::Forward
        ));
    }
    assert!(matches!(
        guard.filter_upstream(
            &mgr,
            "sess-a",
            json!({"method": "Target.targetDestroyed", "params": {"targetId": "t-parent"}}),
        ),
        UpstreamAction::Forward
    ));
    assert!(matches!(
        guard.filter_upstream(
            &mgr,
            "sess-a",
            json!({"method": "Target.detachedFromTarget", "params": {"sessionId": "sid-parent"}}),
        ),
        UpstreamAction::Forward
    ));
    for child_sid in ["sid-iframe", "sid-worker"] {
        assert!(matches!(
            guard.filter_upstream(
                &mgr,
                "sess-a",
                json!({"sessionId": "sid-parent", "method": "Target.detachedFromTarget", "params": {"sessionId": child_sid}}),
            ),
            UpstreamAction::Forward
        ));
    }
    for drop_ev in [
        json!({"sessionId": "sid-evil", "method": "Target.detachedFromTarget", "params": {"sessionId": "sid-iframe"}}),
        json!({"sessionId": "sid-parent", "method": "Target.detachedFromTarget", "params": {"sessionId": "sid-iframe"}}),
    ] {
        assert!(matches!(
            guard.filter_upstream(&mgr, "sess-a", drop_ev),
            UpstreamAction::Drop
        ));
    }

    let _ = std::fs::remove_dir_all(&dir);
    Ok(())
}

#[tokio::test]
async fn bug_916_disable_latch_blocks_issuance_and_reenable_restores() -> TestResult {
    let (dir, mgr) = make_temp_mgr("bug916-latch")?;
    let proxy = WebCdpProxy::start(mgr.clone()).await?;
    assert!(proxy.is_enabled());

    let mcp = proxy
        .mcp_for_owner("sess-1", &dir)
        .ok_or("启用态应成功签发 browser MCP")?;
    let token_file = mcp
        .env
        .iter()
        .find(|(k, _)| k == "MESH_BROWSER_CDP_TOKEN_FILE")
        .map(|(_, v)| PathBuf::from(v))
        .ok_or("应包含令牌文件路径")?;
    assert!(token_file.is_file());

    let (port, old_tok) = parse_endpoint(&proxy.endpoint_for_owner("sess-1"))?;
    assert!(!old_tok.is_empty());

    proxy.set_enabled(false);
    assert!(!proxy.is_enabled());
    assert!(!token_file.exists(), "禁用后必须删除已有令牌文件");
    assert!(proxy.mcp_for_owner("sess-2", &dir).is_none());
    assert!(proxy.endpoint_for_owner("sess-2").is_empty());
    assert_eq!(count_token_files(&dir), 0);

    let resp = http_get_status(port, &format!("/{old_tok}/json/list")).await?;
    assert!(resp.starts_with("HTTP/1.1 403"), "got: {resp}");

    proxy.set_enabled(true);
    assert!(proxy.is_enabled());
    let mcp_again = proxy
        .mcp_for_owner("sess-1", &dir)
        .ok_or("重新开启后应恢复签发")?;
    let new_file = mcp_again
        .env
        .iter()
        .find(|(k, _)| k == "MESH_BROWSER_CDP_TOKEN_FILE")
        .map(|(_, v)| PathBuf::from(v))
        .ok_or("新令牌文件")?;
    assert!(new_file.is_file());
    let (_, new_tok) = parse_endpoint(&proxy.endpoint_for_owner("sess-1"))?;
    assert_ne!(new_tok, old_tok);

    drop(proxy);
    mgr.shutdown().await;
    let _ = std::fs::remove_dir_all(&dir);
    Ok(())
}

#[tokio::test]
async fn bug_916_concurrent_toctou_disable_leaves_no_usable_token_or_file() -> TestResult {
    let (dir, mgr) = make_temp_mgr("bug916-toctou")?;
    let proxy = WebCdpProxy::start(mgr.clone()).await?;
    let (port, _) = parse_endpoint(&proxy.endpoint_for_owner("seed"))?;

    let barrier = Arc::new(Barrier::new(5));
    let mut handles = Vec::new();
    for i in 0..4 {
        let (p, d, b) = (Arc::clone(&proxy), dir.clone(), Arc::clone(&barrier));
        handles.push(std::thread::spawn(move || {
            b.wait();
            let mut minted = Vec::new();
            for j in 0..32 {
                let owner = format!("sess-{i}-{j}");
                let _ = p.mcp_for_owner(&owner, &d);
                let ep = p.endpoint_for_owner(&owner);
                if !ep.is_empty() {
                    minted.push(ep);
                }
            }
            minted
        }));
    }
    let (p_dis, b_dis) = (Arc::clone(&proxy), Arc::clone(&barrier));
    let disabler = std::thread::spawn(move || {
        b_dis.wait();
        p_dis.set_enabled(false);
    });

    assert!(disabler.join().is_ok());
    let mut all_minted = Vec::new();
    for h in handles {
        let list = h.join().map_err(|_| "issuer thread panicked")?;
        all_minted.extend(list);
    }

    assert!(!proxy.is_enabled());
    assert_eq!(count_token_files(&dir), 0);
    for ep in all_minted {
        let (_, tok) = parse_endpoint(&ep)?;
        let resp = http_get_status(port, &format!("/{tok}/json/list")).await?;
        assert!(resp.starts_with("HTTP/1.1 403"), "got: {resp}");
    }

    drop(proxy);
    mgr.shutdown().await;
    let _ = std::fs::remove_dir_all(&dir);
    Ok(())
}

#[tokio::test]
async fn dropping_proxy_stops_listener_and_revokes_tokens() -> TestResult {
    let (dir, mgr) = make_temp_mgr("bug946-drop")?;
    let proxy = WebCdpProxy::start(mgr.clone()).await?;
    let mcp = proxy.mcp_for_owner("sess-drop", &dir).ok_or("签发令牌")?;
    let token_file = mcp
        .env
        .iter()
        .find(|(k, _)| k == "MESH_BROWSER_CDP_TOKEN_FILE")
        .map(|(_, v)| PathBuf::from(v))
        .ok_or("令牌路径")?;
    assert!(token_file.is_file());

    let (port, _) = parse_endpoint(&proxy.endpoint_for_owner("sess-drop"))?;
    let mut client = TcpStream::connect(("127.0.0.1", port)).await?;
    // 监听任务持有预注册的停机通知，随任务退出释放。避免重绑已归还系统的端口。
    let listener = Arc::downgrade(&proxy.shutdown_handle());

    drop(proxy);
    assert!(!token_file.exists(), "Drop 必须立即清理令牌文件");
    assert_eq!(count_token_files(&dir), 0);

    let closed = tokio::time::timeout(Duration::from_secs(3), async {
        while listener.upgrade().is_some() {
            tokio::task::yield_now().await;
        }
        client.read(&mut [0]).await
    })
    .await?;
    match closed {
        Ok(size) => assert_eq!(size, 0),
        Err(err) => assert_eq!(err.kind(), std::io::ErrorKind::ConnectionReset),
    }

    mgr.shutdown().await;
    let _ = std::fs::remove_dir_all(&dir);
    Ok(())
}
