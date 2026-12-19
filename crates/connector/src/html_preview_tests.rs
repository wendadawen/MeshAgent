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
fn inject_bridge_uses_lexer_and_resists_bypass_and_attribute_truncation() {
    let with_head =
        r#"<!DOCTYPE html><html><HEAD data-x="a>b"><title>T</title></HEAD><body>hi</body></html>"#;
    let injected = inject_preview_bridge(with_head);
    assert!(injected.starts_with(r#"<!DOCTYPE html><html><HEAD data-x="a>b">"#));
    let after_head = r#"<!DOCTYPE html><html><HEAD data-x="a>b">"#.len();
    assert!(injected[after_head..].starts_with(HTML_PREVIEW_BRIDGE_SCRIPT));
    assert!(injected.ends_with("<title>T</title></HEAD><body>hi</body></html>"));

    // 不可被 HTML 注释或正文中伪造的 BRIDGE_MARKER 绕过
    let spoofed = format!("<!-- {BRIDGE_MARKER} --><p>payload</p>");
    let injected_spoofed = inject_preview_bridge(&spoofed);
    assert!(injected_spoofed.starts_with(HTML_PREVIEW_BRIDGE_SCRIPT));
    assert!(injected_spoofed.ends_with(&spoofed));

    // 绝不误伤 <header>、注释、<script>、<style>、<textarea> 或属性值中的 "<head>"
    let tricky = concat!(
        r#"<!doctype html>"#,
        r#"<!-- <head> fake -->"#,
        r#"<header data-x="a>b">顶部</header>"#,
        r#"<script>var s = "<head><title>";</script>"#,
        r#"<style>/* <head> */</style>"#,
        r#"<textarea><head></textarea>"#,
        r#"<div title="<head>">ok</div>"#,
    );
    let injected_tricky = inject_preview_bridge(tricky);
    assert!(injected_tricky.starts_with("<!doctype html>"));
    let after_dt = "<!doctype html>".len();
    assert!(injected_tricky[after_dt..].starts_with(HTML_PREVIEW_BRIDGE_SCRIPT));
    assert!(injected_tricky.ends_with(&tricky[after_dt..]));

    let fragment = "<p>中文报告 🚀</p>";
    let injected_frag = inject_preview_bridge(fragment);
    assert!(injected_frag.starts_with(HTML_PREVIEW_BRIDGE_SCRIPT));
    assert!(injected_frag.ends_with(fragment));
}

#[test]
fn inject_bridge_handles_html5_lexer_edge_cases() {
    // 1. 省略 <head> 时必须注入到 <html ...> 之后，绝不插到 <html> 前破坏 lang/class 属性
    let no_head = r#"<!doctype html><html lang="zh" class="dark"><body>hi</body></html>"#;
    let out = inject_preview_bridge(no_head);
    let after_html = r#"<!doctype html><html lang="zh" class="dark">"#.len();
    assert!(out.starts_with(r#"<!doctype html><html lang="zh" class="dark">"#));
    assert!(out[after_html..].starts_with(HTML_PREVIEW_BRIDGE_SCRIPT));
    assert!(out.ends_with("<body>hi</body></html>"));

    // 2. <script> 双重转义态（<!-- <script>...</script> -->）不提前结束外层脚本
    let double_escaped =
        r#"<script>var s = "<!-- <script><head></script> -->";</script><head><p>ok</p>"#;
    let out = inject_preview_bridge(double_escaped);
    let prefix = r#"<script>var s = "<!-- <script><head></script> -->";</script><head>"#;
    assert!(out.starts_with(prefix));
    assert!(out[prefix.len()..].starts_with(HTML_PREVIEW_BRIDGE_SCRIPT));
    assert!(out.ends_with("<p>ok</p>"));

    // 3. 注释短结束符 <!--> / <!---> / --!>
    let short_comments = r#"<!--><!---><!-- x --!><head>ok</head>"#;
    let out = inject_preview_bridge(short_comments);
    let prefix = r#"<!--><!---><!-- x --!><head>"#;
    assert!(out.starts_with(prefix));
    assert!(out[prefix.len()..].starts_with(HTML_PREVIEW_BRIDGE_SCRIPT));

    // 4. 普通 HTML 语境下 <![CDATA[ 为假注释，遇首个 > 即结束；<?...>/<!...> 假注释不计引号
    let bogus = r#"<![CDATA[x><!foo "bar><head>ok</head>"#;
    let out = inject_preview_bridge(bogus);
    let prefix = r#"<![CDATA[x><!foo "bar><head>"#;
    assert!(out.starts_with(prefix));
    assert!(out[prefix.len()..].starts_with(HTML_PREVIEW_BRIDGE_SCRIPT));

    // 5. <head/attr> 斜杠分隔边界
    let slash_head = r#"<!doctype html><html><head/data-a="1">ok</head></html>"#;
    let out = inject_preview_bridge(slash_head);
    let prefix = r#"<!doctype html><html><head/data-a="1">"#;
    assert!(out.starts_with(prefix));
    assert!(out[prefix.len()..].starts_with(HTML_PREVIEW_BRIDGE_SCRIPT));

    // 6. 跳过 <noscript>/<xmp>/<noembed>/<noframes>/<template>（含嵌套 template）内的伪 <head>
    let ignored = concat!(
        r#"<noscript><head></noscript>"#,
        r#"<xmp><head></xmp>"#,
        r#"<noembed><head></noembed>"#,
        r#"<noframes><head></noframes>"#,
        r#"<template><template><head></template><head></template>"#,
        r#"<head>real</head>"#,
    );
    let out = inject_preview_bridge(ignored);
    let real_idx = ignored.rfind("<head>").expect("real head") + "<head>".len();
    assert!(out.starts_with(&ignored[..real_idx]));
    assert!(out[real_idx..].starts_with(HTML_PREVIEW_BRIDGE_SCRIPT));
    assert!(out.ends_with("real</head>"));
}

#[test]
fn strips_meta_refresh_without_touching_safe_meta_or_scripts() {
    let doc = concat!(
        r#"<!doctype html><html><head>"#,
        r#"<meta charset="utf-8">"#,
        r#"<meta http-equiv="refresh" content="0;url=https://evil.example">"#,
        r#"<meta HTTP-EQUIV = ' Refresh ' content="1;url=//evil.example">"#,
        r#"<meta/http-equiv=refresh content="0;url=https://evil.example">"#,
        r#"<meta data-x="http-equiv=refresh" content="safe">"#,
        r#"</head><body>"#,
        r#"<script>var keep = '<meta http-equiv="refresh" content="0">';</script>"#,
        r#"<meta http-equiv="refresh" content="0;url=https://evil.example/body">"#,
        r#"<p>hello</p></body></html>"#,
    );
    let out = inject_preview_bridge(doc);
    assert!(out.contains(r#"<meta charset="utf-8">"#));
    assert!(out.contains(r#"<meta data-x="http-equiv=refresh" content="safe">"#));
    assert!(out.contains(r#"var keep = '<meta http-equiv="refresh" content="0">';"#));
    assert!(!out.contains("evil.example"));
    assert!(out.contains("<p>hello</p>"));
}

#[test]
fn bridge_script_and_csp_enforce_offline_sandbox_and_link_whitelist() {
    assert!(HTML_PREVIEW_CSP.contains("connect-src 'none'"));
    assert!(HTML_PREVIEW_CSP.contains("child-src 'none'"));
    assert!(HTML_PREVIEW_CSP.contains("worker-src 'none'"));
    assert!(HTML_PREVIEW_CSP.contains("form-action 'none'"));
    assert!(HTML_PREVIEW_CSP.contains("base-uri 'none'"));
    assert!(HTML_PREVIEW_CSP.contains("object-src 'none'"));
    assert!(!HTML_PREVIEW_CSP.contains("frame-ancestors 'self'"));
    assert!(HTML_PREVIEW_CSP.contains(
        "frame-ancestors tauri://localhost http://tauri.localhost https://tauri.localhost"
    ));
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
fn evicts_oldest_when_exceeding_capacity() {
    let store = HtmlPreviewStore::new();
    let mut handles = Vec::new();
    for i in 0..=MAX_ENTRIES {
        handles.push(store.register(format!("<p>{i}</p>")).expect("register"));
    }
    assert!(store.get(&handles[0].id).is_none());
    assert!(store.get(&handles[MAX_ENTRIES].id).is_some());
}

#[test]
fn rejects_invalid_ids_and_oversize_html() {
    assert_eq!(parse_preview_id(""), None);
    assert_eq!(parse_preview_id("/../etc/passwd"), None);
    assert_eq!(parse_preview_id("/abc/def"), None);
    assert_eq!(parse_preview_id("/1-deadbeef"), Some("1-deadbeef"));

    let store = HtmlPreviewStore::new();
    let huge = "a".repeat(MAX_HTML_BYTES + 1);
    assert!(store.register(huge).is_err());
}

#[test]
fn csp_allows_tauri_host_ancestors_without_self() {
    assert!(!HTML_PREVIEW_CSP.contains("frame-ancestors 'self'"));
    assert!(HTML_PREVIEW_CSP.contains("frame-ancestors "));
    assert!(HTML_PREVIEW_CSP.contains("tauri://localhost"));
    assert!(HTML_PREVIEW_CSP.contains("http://tauri.localhost"));
    assert!(HTML_PREVIEW_CSP.contains("https://tauri.localhost"));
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
}

#[test]
fn strips_meta_refresh_with_html_char_refs() {
    let cases = [
        r#"<meta http-equiv="&#x72;efresh" content="0;url=https://evil.example">"#,
        r#"<meta http-equiv="&#114;efresh" content="0;url=https://evil.example">"#,
        r#"<meta http-equiv="&#114efresh" content="0;url=https://evil.example">"#,
        r#"<meta http-equiv="&#x20;&#x52;e&#102;resh&Tab;" content="0;url=https://evil.example">"#,
        r#"<meta http-equiv=&#9;refresh&#10; content=0;url=https://evil.example>"#,
    ];
    for html in cases {
        let out = inject_preview_bridge(html);
        assert!(
            !out.contains("evil.example"),
            "未剥离实体编码 refresh: {html} => {out}"
        );
    }
}

#[test]
fn strips_meta_refresh_past_unquoted_and_closing_tag_quotes() {
    let attr_quote =
        r#"<div a=1"><meta http-equiv=refresh content=0;url=https://evil.example><b y=">"#;
    let out1 = inject_preview_bridge(attr_quote);
    assert!(
        !out1.contains("evil.example"),
        "未加引号属性引号绕过: {out1}"
    );

    let close_quote =
        r#"</div "><meta http-equiv=refresh content=0;url=https://evil.example><i ">"#;
    let out2 = inject_preview_bridge(close_quote);
    assert!(!out2.contains("evil.example"), "闭合标签引号绕过: {out2}");

    let oreilly = "<img alt=O'Reilly><head><title>ok</title></head>";
    let out3 = inject_preview_bridge(oreilly);
    let head_pos = out3.find("<head>").expect("应保留 head");
    let bridge_pos = out3.find(BRIDGE_MARKER).expect("应注入桥接脚本");
    assert!(
        bridge_pos > head_pos && bridge_pos < out3.find("<title>").expect("应保留 title"),
        "单引号未破坏 insert_at: {out3}"
    );
}

#[test]
fn strips_meta_refresh_across_foreign_svg_and_math_contexts() {
    let svg_case = r#"<svg><title></svg><meta http-equiv="refresh" content="0;url=https://evil.example"></title>"#;
    let out1 = inject_preview_bridge(svg_case);
    assert!(!out1.contains("evil.example"), "SVG title 逃逸绕过: {out1}");

    let math_case = r#"<math><style></math><meta http-equiv="refresh" content="0;url=https://evil.example"></style>"#;
    let out2 = inject_preview_bridge(math_case);
    assert!(
        !out2.contains("evil.example"),
        "MathML style 逃逸绕过: {out2}"
    );

    let cdata_case = r#"<svg><![CDATA[<meta http-equiv="refresh" content="0;url=https://safe.example">]]></svg><meta http-equiv="refresh" content="0;url=https://evil.example">"#;
    let out3 = inject_preview_bridge(cdata_case);
    assert!(
        !out3.contains("evil.example"),
        "CDATA 后 refresh 应被剥离: {out3}"
    );
}

#[test]
fn handles_unquoted_slash_bool_font_breakout_integration_points_and_iframe() {
    // 1. `<svg x=1/>` 中 `/` 属于未加引号属性值，并非自闭合；`<style>` 在 SVG 语境下不吞掉后续 `<meta refresh>`
    let unquoted_slash = r#"<svg x=1/><style><meta http-equiv="refresh" content="0;url=https://evil.example"></style>"#;
    let out1 = inject_preview_bridge(unquoted_slash);
    assert!(
        !out1.contains("evil.example"),
        "未加引号属性末尾斜杠误判自闭合: {out1}"
    );

    // 2. 无 `=` 布尔属性 `<font color>` 必须触发外部语境破出，后续 `<![CDATA[>` 退化为假注释并剥离 `<meta refresh>`
    let bool_font = r#"<svg><font color><![CDATA[><meta http-equiv="refresh" content="0;url=https://evil.example">]]>"#;
    let out2 = inject_preview_bridge(bool_font);
    assert!(
        !out2.contains("evil.example"),
        "布尔属性 font color 未破出 SVG 外部语境: {out2}"
    );

    // 3. SVG/MathML 集成点内关闭 CDATA 消费，并恢复 HTML `<script>`/RAWTEXT 扫描
    let fo_cdata = r#"<svg><foreignObject><![CDATA[><meta http-equiv="refresh" content="0;url=https://evil.example">]]></foreignObject></svg>"#;
    let out3 = inject_preview_bridge(fo_cdata);
    assert!(
        !out3.contains("evil.example"),
        "foreignObject 集成点内 CDATA 应按假注释结束并剥离 refresh: {out3}"
    );

    let fo_script = r#"<svg><foreignObject><script>var s="<meta http-equiv=refresh>";</script></foreignObject></svg>"#;
    let out4 = inject_preview_bridge(fo_script);
    assert!(
        out4.contains(r#"var s="<meta http-equiv=refresh>";"#),
        "foreignObject 集成点内 script 文本不应被误剥离: {out4}"
    );

    let math_mi_cdata = r#"<math><mi><![CDATA[><meta http-equiv="refresh" content="0;url=https://evil.example">]]></mi></math>"#;
    let out5 = inject_preview_bridge(math_mi_cdata);
    assert!(
        !out5.contains("evil.example"),
        "MathML mi 集成点内 CDATA 应按假注释结束并剥离 refresh: {out5}"
    );

    // 4. `<iframe>` 属 RAWTEXT 且在主 HTML 中隐式进入 body，不可将内部 `<head>` 错当注入点
    let iframe_head = r#"<!doctype html><html><iframe><head></iframe><a href="https://evil.example">x</a></html>"#;
    let out6 = inject_preview_bridge(iframe_head);
    let after_html = "<!doctype html><html>".len();
    assert!(out6.starts_with("<!doctype html><html>"));
    assert!(
        out6[after_html..].starts_with(HTML_PREVIEW_BRIDGE_SCRIPT),
        "iframe 内伪 head 不应导致注入错位: {out6}"
    );
    assert!(
        out6.ends_with(r#"<iframe><head></iframe><a href="https://evil.example">x</a></html>"#)
    );
}
