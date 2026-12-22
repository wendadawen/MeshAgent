use super::*;

#[test]
fn register_get_and_revoke_roundtrip() {
    let store = HtmlPreviewStore::new();
    let handle = store.register("<h1>ok</h1>".into()).expect("register");
    assert!(handle.url.ends_with(&format!("/{}", handle.id)));
    let raw = store.get(&format!("/{}", handle.id)).expect("stored html");
    let text = String::from_utf8(raw).expect("utf8");
    assert!(text.contains("<h1>ok</h1>"));
    assert!(text.contains(BRIDGE_MARKER));
    assert!(text.contains("data-mesh-preview-theme"));
    store.revoke(&handle.id);
    assert!(store.get(&handle.id).is_none());
}

#[test]
fn inject_bridge_preserves_doctype_html_head_and_resists_spoofing() {
    let with_head =
        r#"<!DOCTYPE html><html><HEAD data-x="a>b"><title>T</title></HEAD><body>hi</body></html>"#;
    let injected = inject_preview_bridge(with_head);
    let after_head = r#"<!DOCTYPE html><html><HEAD data-x="a>b">"#.len();
    assert!(injected.starts_with(r#"<!DOCTYPE html><html><HEAD data-x="a>b">"#));
    assert!(injected[after_head..].starts_with(HTML_PREVIEW_BRIDGE_SCRIPT));
    assert!(injected.ends_with("<title>T</title></HEAD><body>hi</body></html>"));

    // 省略 <head> 时注入到 <html ...> 之后，保留 lang/class 属性
    let no_head = r#"<!doctype html><html lang="zh" class="dark"><body>hi</body></html>"#;
    let out = inject_preview_bridge(no_head);
    let after_html = r#"<!doctype html><html lang="zh" class="dark">"#.len();
    assert!(out.starts_with(r#"<!doctype html><html lang="zh" class="dark">"#));
    assert!(out[after_html..].starts_with(HTML_PREVIEW_BRIDGE_SCRIPT));
    assert!(out.ends_with("<body>hi</body></html>"));

    // UTF-8 BOM 保持在首位，短注释与 <head/attr> 正确越过
    let bom_doc = "\u{feff}<!--><!---><!-- x --!><!doctype html><head/data-a=\"1\">ok</head>";
    let out_bom = inject_preview_bridge(bom_doc);
    assert!(
        out_bom.starts_with("\u{feff}<!--><!---><!-- x --!><!doctype html><head/data-a=\"1\">")
    );
    assert!(out_bom.ends_with("ok</head>"));

    // 不可被伪造 marker、注释、前置 <script> 或 <header> 误导
    let spoofed = format!("<!-- {BRIDGE_MARKER} --><p>payload</p>");
    assert!(inject_preview_bridge(&spoofed).starts_with(HTML_PREVIEW_BRIDGE_SCRIPT));

    let tricky = concat!(
        r#"<!doctype html><!-- <head> fake --><header>顶部</header>"#,
        r#"<script>var s = "<head><title>";</script>"#,
    );
    let injected_tricky = inject_preview_bridge(tricky);
    let after_dt = "<!doctype html>".len();
    assert!(injected_tricky.starts_with("<!doctype html>"));
    assert!(injected_tricky[after_dt..].starts_with(HTML_PREVIEW_BRIDGE_SCRIPT));
    assert!(injected_tricky.ends_with(&tricky[after_dt..]));

    let script_first = "<script>window.open=null;</script><head></head>";
    let out_script = inject_preview_bridge(script_first);
    assert!(out_script.starts_with(HTML_PREVIEW_BRIDGE_SCRIPT));
    assert!(out_script.ends_with(script_first));

    let fragment = "<p>中文报告 🚀</p>";
    let injected_frag = inject_preview_bridge(fragment);
    assert!(injected_frag.starts_with(HTML_PREVIEW_BRIDGE_SCRIPT));
    assert!(injected_frag.ends_with(fragment));
}

#[test]
fn bridge_script_and_csp_allow_web_assets_while_keeping_sandbox_isolation() {
    assert!(
        HTML_PREVIEW_CSP
            .contains("script-src 'unsafe-inline' 'unsafe-eval' blob: data: https: http:")
    );
    assert!(HTML_PREVIEW_CSP.contains("style-src 'unsafe-inline' blob: data: https: http:"));
    assert!(HTML_PREVIEW_CSP.contains("font-src data: blob: https: http:"));
    assert!(HTML_PREVIEW_CSP.contains("img-src data: blob: https: http:"));
    assert!(HTML_PREVIEW_CSP.contains("connect-src data: blob: https: http:"));
    assert!(HTML_PREVIEW_CSP.contains("worker-src blob:"));
    assert!(HTML_PREVIEW_CSP.contains("child-src 'none'"));
    assert!(HTML_PREVIEW_CSP.contains("form-action 'none'"));
    assert!(HTML_PREVIEW_CSP.contains("base-uri 'none'"));
    assert!(HTML_PREVIEW_CSP.contains("object-src 'none'"));
    assert!(!HTML_PREVIEW_CSP.contains("frame-ancestors 'self'"));
    assert!(HTML_PREVIEW_CSP.contains(
        "frame-ancestors tauri://localhost http://tauri.localhost https://tauri.localhost"
    ));
    #[cfg(debug_assertions)]
    {
        assert!(HTML_PREVIEW_CSP.contains("http://localhost:1420"));
        assert!(HTML_PREVIEW_CSP.contains("http://127.0.0.1:1420"));
    }
    #[cfg(not(debug_assertions))]
    {
        assert!(!HTML_PREVIEW_CSP.contains("localhost:1420"));
        assert!(!HTML_PREVIEW_CSP.contains("127.0.0.1:1420"));
    }

    assert!(HTML_PREVIEW_BRIDGE_SCRIPT.contains("mesh-preview-external-link"));
    assert!(HTML_PREVIEW_BRIDGE_SCRIPT.contains("mesh-preview-blocked-link"));
    assert!(HTML_PREVIEW_BRIDGE_SCRIPT.contains("closest(\"a,area\")"));
    assert!(HTML_PREVIEW_BRIDGE_SCRIPT.contains("xlink:href"));
    assert!(HTML_PREVIEW_BRIDGE_SCRIPT.contains("charAt(0)===\"#\""));
    assert!(HTML_PREVIEW_BRIDGE_SCRIPT.contains("\"auxclick\""));
    assert!(HTML_PREVIEW_BRIDGE_SCRIPT.contains(
        "Object.defineProperty(window,\"open\",{value:openGuard,writable:false,configurable:false})"
    ));
    assert!(!HTML_PREVIEW_BRIDGE_SCRIPT.contains("replaceState"));
    assert!(HTML_PREVIEW_BRIDGE_SCRIPT.contains("mesh-preview-theme"));
    assert!(HTML_PREVIEW_BRIDGE_SCRIPT.contains("mesh-preview-restore-scroll"));
}

#[test]
fn build_http_preview_response_enforces_methods_headers_and_url_extraction() {
    let store = HtmlPreviewStore::new();
    let handle = store.register("<h1>ok</h1>".into()).expect("register");

    let denied = build_http_preview_response(&store, "POST", &handle.url);
    assert_eq!(denied.status, 405);
    assert_eq!(denied.body, b"Method Not Allowed");

    let missing = build_http_preview_response(&store, "GET", "/deadbeef");
    assert_eq!(missing.status, 404);

    let full_url = format!("{}?v=1#mesh-theme=dark", handle.url);
    let ok = build_http_preview_response(&store, "GET", &full_url);
    assert_eq!(ok.status, 200);
    assert_eq!(ok.content_type, "text/html; charset=utf-8");
    assert_eq!(ok.csp, Some(HTML_PREVIEW_CSP));
    assert_eq!(ok.cache_control, Some("no-store"));
    assert_eq!(ok.x_content_type_options, Some("nosniff"));
    assert!(String::from_utf8_lossy(&ok.body).contains("<h1>ok</h1>"));

    let head = build_http_preview_response(&store, "HEAD", &format!("/{}", handle.id));
    assert_eq!(head.status, 200);
    assert_eq!(head.csp, Some(HTML_PREVIEW_CSP));
    assert!(head.body.is_empty());
}

#[test]
fn evicts_oldest_and_rejects_invalid_ids_or_oversize_html() {
    let store = HtmlPreviewStore::new();
    let mut handles = Vec::new();
    for i in 0..=MAX_ENTRIES {
        handles.push(store.register(format!("<p>{i}</p>")).expect("register"));
    }
    assert!(store.get(&handles[0].id).is_none());
    assert!(store.get(&handles[MAX_ENTRIES].id).is_some());

    assert_eq!(parse_preview_id(""), None);
    assert_eq!(parse_preview_id("/../etc/passwd"), None);
    assert_eq!(parse_preview_id("/abc/def"), None);
    assert_eq!(parse_preview_id("/1-deadbeef"), Some("1-deadbeef"));

    let huge = "a".repeat(MAX_HTML_BYTES + 1);
    assert!(store.register(huge).is_err());
}
