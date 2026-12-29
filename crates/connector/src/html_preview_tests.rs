use super::*;

#[test]
fn register_get_and_revoke_roundtrip() {
    let store = HtmlPreviewStore::new();
    let handle = store.register("<h1>ok</h1>".into()).expect("register");
    assert!(handle.url.ends_with(&format!("/{}", handle.id)));
    let raw = store.get(&format!("/{}", handle.id)).expect("stored html");
    let text = std::str::from_utf8(&raw).expect("utf8");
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

    // 越过 `<?xml ...?>` 伪注释与无空白 `<!DOCTYPEhtml>`，保持标准模式不退回 Quirks Mode。
    let xml_doc = r#"<?xml version="1.0" encoding="utf-8"?><!DOCTYPEhtml><p>std</p>"#;
    let out_xml = inject_preview_bridge(xml_doc);
    let after_xml_dt = r#"<?xml version="1.0" encoding="utf-8"?><!DOCTYPEhtml>"#.len();
    assert!(out_xml.starts_with(r#"<?xml version="1.0" encoding="utf-8"?><!DOCTYPEhtml>"#));
    assert!(out_xml[after_xml_dt..].starts_with(HTML_PREVIEW_BRIDGE_SCRIPT));
    assert!(out_xml.ends_with("<p>std</p>"));

    let xml_with_head =
        r#"<?xml version="1.0"?><!DOCTYPE html><html><head></head><body>x</body></html>"#;
    let out_xml_head = inject_preview_bridge(xml_with_head);
    let after_xml_head = r#"<?xml version="1.0"?><!DOCTYPE html><html><head>"#.len();
    assert!(out_xml_head.starts_with(r#"<?xml version="1.0"?><!DOCTYPE html><html><head>"#));
    assert!(out_xml_head[after_xml_head..].starts_with(HTML_PREVIEW_BRIDGE_SCRIPT));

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
fn match_open_tag_uses_html5_attr_state_machine_for_unquoted_and_name_quotes() {
    // 无引号属性值内的单引号不得开启引号态吞掉后续 <script>
    let unquoted_head = "<head x=1'><script>window.open('https://evil.example');</script></head>";
    let out_head = inject_preview_bridge(unquoted_head);
    let after_head = "<head x=1'>".len();
    assert!(out_head.starts_with("<head x=1'>"));
    assert!(out_head[after_head..].starts_with(HTML_PREVIEW_BRIDGE_SCRIPT));
    assert!(out_head.ends_with("<script>window.open('https://evil.example');</script></head>"));

    // <html> 无引号属性值内的撇号不得与正文 <script> 字符串配对导致桥接注入错位
    let bob_html = "<html title=Bob's><head></head><script>const s='a>b';</script>";
    let out_bob = inject_preview_bridge(bob_html);
    let after_bob_head = "<html title=Bob's><head>".len();
    assert!(out_bob.starts_with("<html title=Bob's><head>"));
    assert!(out_bob[after_bob_head..].starts_with(HTML_PREVIEW_BRIDGE_SCRIPT));
    assert!(out_bob.ends_with("</head><script>const s='a>b';</script>"));

    // 属性名内引号不开引号，仅 `=` 后（允许 ASCII 空白）引号才开启引号态保护 `>`
    let mixed = r#"<head a'b="c>d" data-z = '1>2'>body</head>"#;
    let out_mixed = inject_preview_bridge(mixed);
    let after_mixed = r#"<head a'b="c>d" data-z = '1>2'>"#.len();
    assert!(out_mixed.starts_with(r#"<head a'b="c>d" data-z = '1>2'>"#));
    assert!(out_mixed[after_mixed..].starts_with(HTML_PREVIEW_BRIDGE_SCRIPT));
    assert!(out_mixed.ends_with("body</head>"));
}

#[test]
fn bridge_script_and_csp_block_http_ssrf_shadow_dom_escape_and_dead_hash_branch() {
    assert!(HTML_PREVIEW_CSP.contains("script-src 'unsafe-inline';"));
    assert!(!HTML_PREVIEW_CSP.contains("'unsafe-eval'"));
    assert!(HTML_PREVIEW_CSP.contains("style-src 'unsafe-inline' blob: data:;"));
    assert!(HTML_PREVIEW_CSP.contains("font-src data: blob:;"));
    assert!(HTML_PREVIEW_CSP.contains("img-src data: blob:;"));
    assert!(HTML_PREVIEW_CSP.contains("media-src data: blob:;"));
    assert!(HTML_PREVIEW_CSP.contains("connect-src data: blob:;"));
    let before_ancestors = HTML_PREVIEW_CSP
        .split("frame-ancestors")
        .next()
        .expect("frame-ancestors");
    assert!(
        !before_ancestors.contains("http:") && !before_ancestors.contains("https:"),
        "资源指令禁止放行明文 http: 或通配 https: 以防外传与 SSRF"
    );
    assert!(HTML_PREVIEW_CSP.contains("worker-src blob:"));
    assert!(HTML_PREVIEW_CSP.contains("child-src 'none'"));
    assert!(HTML_PREVIEW_CSP.contains("form-action 'none'"));
    assert!(HTML_PREVIEW_CSP.contains("base-uri 'none'"));
    assert!(HTML_PREVIEW_CSP.contains("object-src 'none'"));
    assert!(!HTML_PREVIEW_CSP.contains("frame-ancestors 'self'"));
    assert!(HTML_PREVIEW_CSP.contains(
        "frame-ancestors meshagent://app tauri://localhost http://tauri.localhost https://tauri.localhost"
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
    assert!(HTML_PREVIEW_BRIDGE_SCRIPT.contains("mesh-preview-local-link"));
    assert!(HTML_PREVIEW_BRIDGE_SCRIPT.contains("mesh-preview-blocked-link"));
    assert!(HTML_PREVIEW_BRIDGE_SCRIPT.contains("isSameOriginAnchor"));
    assert!(HTML_PREVIEW_BRIDGE_SCRIPT.contains(r"\u200b-\u200f"));
    assert!(HTML_PREVIEW_BRIDGE_SCRIPT.contains(r#"if(e.isTrusted&&EXT.test(raw))"#));
    assert!(HTML_PREVIEW_BRIDGE_SCRIPT.contains("e.isTrusted"));
    assert!(HTML_PREVIEW_BRIDGE_SCRIPT.contains("composedPath"));
    assert!(HTML_PREVIEW_BRIDGE_SCRIPT.contains("closest(\"a,area\")"));
    assert!(HTML_PREVIEW_BRIDGE_SCRIPT.contains("xlink:href"));
    assert!(HTML_PREVIEW_BRIDGE_SCRIPT.contains("charAt(0)===\"#\""));
    assert!(HTML_PREVIEW_BRIDGE_SCRIPT.contains("if(isSameOriginAnchor(rawAttr))return;"));
    assert!(!HTML_PREVIEW_BRIDGE_SCRIPT.contains("if(isSameOriginAnchor(raw))"));
    assert!(HTML_PREVIEW_BRIDGE_SCRIPT.contains("if(!d)return;"));
    assert!(
        HTML_PREVIEW_BRIDGE_SCRIPT
            .contains(r#"window.addEventListener("click",interceptNav,true);"#)
    );
    assert!(HTML_PREVIEW_BRIDGE_SCRIPT.contains(
        r#"window.addEventListener("auxclick",function(e){if(e.button===1)interceptNav(e);},true);"#
    ));
    assert!(HTML_PREVIEW_BRIDGE_SCRIPT.contains(
        "Object.defineProperty(window,\"open\",{value:openGuard,writable:false,configurable:false})"
    ));
    assert!(!HTML_PREVIEW_BRIDGE_SCRIPT.contains("replaceState"));
    assert!(!HTML_PREVIEW_BRIDGE_SCRIPT.contains("mesh-theme"));
    assert!(HTML_PREVIEW_BRIDGE_SCRIPT.contains("HAS_HIDDEN.test(rawAttr)"));
    assert!(HTML_PREVIEW_BRIDGE_SCRIPT.contains("!HAS_HIDDEN.test(rawAttr)&&EXT.test(raw)"));
    assert!(HTML_PREVIEW_BRIDGE_SCRIPT.contains("mesh-preview-shortcut"));
    assert!(
        HTML_PREVIEW_BRIDGE_SCRIPT.contains("function forwardShortcut(e){if(!e.isTrusted)return;")
    );
    assert!(HTML_PREVIEW_BRIDGE_SCRIPT.contains("syncContrast"));
    assert!(HTML_PREVIEW_BRIDGE_SCRIPT.contains("data-mesh-keep-light"));
    assert!(HTML_PREVIEW_BRIDGE_SCRIPT.contains("syncMedia"));
    assert!(HTML_PREVIEW_BRIDGE_SCRIPT.contains("mesh-preview-init-port"));
    assert!(HTML_PREVIEW_BRIDGE_SCRIPT.contains("if(port)return;handleHostMsg(d);"));
    assert!(HTML_PREVIEW_BRIDGE_SCRIPT.contains("m.type!==\"mesh-preview-local-link\""));
    assert!(HTML_PREVIEW_BRIDGE_SCRIPT.contains("mesh-preview-theme"));
    assert!(HTML_PREVIEW_BRIDGE_SCRIPT.contains("mesh-preview-restore-scroll"));
}

#[test]
fn bridge_script_ignores_window_messages_after_message_port_init() {
    let script_start = HTML_PREVIEW_BRIDGE_SCRIPT
        .find("<script data-mesh-preview-bridge>")
        .expect("script start")
        + "<script data-mesh-preview-bridge>".len();
    let script_end = HTML_PREVIEW_BRIDGE_SCRIPT
        .rfind("</script>")
        .expect("script end");
    let bridge_js = &HTML_PREVIEW_BRIDGE_SCRIPT[script_start..script_end];

    let harness = r#"
const assert = require("node:assert/strict");
const vm = require("node:vm");
const code = process.env.BRIDGE_JS;
const listeners = {};
const attrs = new Map();
const docEl = {
  style: {},
  scrollHeight: 200,
  setAttribute(k, v) { attrs.set(k, v); },
  getAttribute(k) { return attrs.get(k); },
  hasAttribute(k) { return attrs.has(k); },
  removeAttribute(k) { attrs.delete(k); },
};
const parent = { postMessage() {} };
const win = {
  parent,
  scrollX: 0,
  scrollY: 0,
  addEventListener(type, fn) { (listeners[type] ||= []).push(fn); },
  requestAnimationFrame(fn) { fn(); return 1; },
  scrollTo() {},
};
const ctx = vm.createContext({
  window: win,
  document: { readyState: "complete", styleSheets: [], documentElement: docEl, body: null, baseURI: "meshpreview://localhost/1" },
  location: { href: "meshpreview://localhost/1" },
  getComputedStyle() { return { backgroundColor: "", color: "" }; },
  URL,
});
vm.runInContext(code, ctx);
const dispatch = (e) => { for (const fn of listeners.message || []) fn(e); };
const port = { onmessage: null, postMessage() {} };

// 握手前允许 window message 初始化主题。
dispatch({ source: parent, data: { type: "mesh-preview-theme", theme: "light" } });
assert.equal(attrs.get("data-theme"), "light");

// 建立 MessagePort 后，普通 window message 必须被静默忽略，仅 port.onmessage 生效。
dispatch({ source: parent, data: { type: "mesh-preview-init-port", theme: "dark" }, ports: [port] });
assert.equal(attrs.get("data-theme"), "dark");
assert.equal(typeof port.onmessage, "function");

dispatch({ source: parent, data: { type: "mesh-preview-theme", theme: "light" } });
assert.equal(attrs.get("data-theme"), "dark", "握手后 window message 不得生效");

port.onmessage({ data: { type: "mesh-preview-theme", theme: "light" } });
assert.equal(attrs.get("data-theme"), "light", "port 消息应正常生效");
"#;

    let output = std::process::Command::new("node")
        .args(["-e", harness])
        .env("BRIDGE_JS", bridge_js)
        .output()
        .expect("运行 node 验证桥接脚本");
    assert!(
        output.status.success(),
        "node 验证失败: stdout={} stderr={}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
}

#[test]
fn build_http_preview_response_enforces_methods_headers_and_url_extraction() {
    let store = HtmlPreviewStore::new();
    let handle = store.register("<h1>ok</h1>".into()).expect("register");

    let denied = build_http_preview_response(&store, "POST", &handle.url);
    assert_eq!(denied.status, 405);
    assert_eq!(denied.csp, Some(HTML_PREVIEW_CSP));
    assert_eq!(denied.body, b"Method Not Allowed");

    // 小写 HTTP 方法必须拒绝（405）。
    let lower_get = build_http_preview_response(&store, "get", &handle.url);
    assert_eq!(lower_get.status, 405);
    let lower_head = build_http_preview_response(&store, "head", &handle.url);
    assert_eq!(lower_head.status, 405);

    let missing = build_http_preview_response(&store, "GET", "/deadbeef");
    assert_eq!(missing.status, 404);
    assert_eq!(missing.csp, Some(HTML_PREVIEW_CSP));

    // 严禁忽略 Host/Port/Userinfo/Scheme 或接受多前导斜杠路径。
    for bad_url in [
        format!("meshpreview://evil.example/{}", handle.id),
        format!("meshpreview://localhost:9000/{}", handle.id),
        format!("meshpreview://user:pass@localhost/{}", handle.id),
        format!("http://evil.example/{}", handle.id),
        format!("https://meshpreview.localhost/{}", handle.id),
        format!("meshpreview://localhost////{}", handle.id),
        format!("////{}", handle.id),
        format!("//{}", handle.id),
        handle.id.clone(),
    ] {
        let resp = build_http_preview_response(&store, "GET", &bad_url);
        assert_eq!(resp.status, 404, "应拒绝非法预览请求 {bad_url}");
        assert_eq!(resp.csp, Some(HTML_PREVIEW_CSP));
    }

    // Android Tauri 默认协议形式仍应被接受。
    let android_url = format!("http://meshpreview.localhost/{}", handle.id);
    assert_eq!(
        build_http_preview_response(&store, "GET", &android_url).status,
        200
    );
    // 桌面 Electron 全平台（含 Windows）与 iOS Tauri 使用 meshpreview://localhost/<id>；仅 Android 用 http://meshpreview.localhost/<id>。
    assert_eq!(
        preview_url_for_platform(&handle.id, false),
        format!("meshpreview://localhost/{}", handle.id)
    );
    assert_eq!(
        preview_url_for_platform(&handle.id, true),
        format!("http://meshpreview.localhost/{}", handle.id)
    );
    #[cfg(target_os = "android")]
    assert_eq!(handle.url, android_url);
    #[cfg(not(target_os = "android"))]
    assert_eq!(handle.url, format!("meshpreview://localhost/{}", handle.id));

    let full_url = format!("{}?v=1#section-1", handle.url);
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
fn evicts_true_lru_respects_total_bytes_cap_and_rejects_invalid_or_oversize() {
    let store = HtmlPreviewStore::new();
    let mut handles = Vec::new();
    for i in 0..MAX_ENTRIES {
        handles.push(store.register(format!("<p>{i}</p>")).expect("register"));
    }
    // 命中第 0 条将其提升到队尾，再写入新条目时应淘汰第 1 条而非第 0 条。
    let hit = store.get(&handles[0].id).expect("hit");
    let hit_again = store.get(&handles[0].id).expect("hit again");
    assert!(Arc::ptr_eq(&hit, &hit_again));
    let newest = store.register("<p>newest</p>".into()).expect("register");
    assert!(store.get(&handles[0].id).is_some(), "LRU 命中项应保留");
    assert!(store.get(&handles[1].id).is_none(), "最久未用项应被淘汰");
    assert!(store.get(&newest.id).is_some());

    // 全局总字节上限（32 MiB）：连续写入 4 份 9 MiB 文档时自动淘汰最旧项，总量不越界。
    let byte_store = HtmlPreviewStore::new();
    let chunk = "x".repeat(9 * 1024 * 1024);
    let mut big = Vec::new();
    for _ in 0..4 {
        big.push(byte_store.register(chunk.clone()).expect("register 9MiB"));
    }
    assert!(
        byte_store.get(&big[0].id).is_none(),
        "超出 32 MiB 总上限应淘汰最旧项"
    );
    assert!(byte_store.get(&big[1].id).is_some());
    assert!(byte_store.get(&big[2].id).is_some());
    assert!(byte_store.get(&big[3].id).is_some());
    byte_store.revoke(&big[3].id);
    assert!(byte_store.get(&big[3].id).is_none());

    assert_eq!(parse_preview_id(""), None);
    assert_eq!(parse_preview_id("/../etc/passwd"), None);
    assert_eq!(parse_preview_id("/abc/def"), None);
    assert_eq!(parse_preview_id("/1-DEADBEEF"), None);
    assert_eq!(parse_preview_id("//1-deadbeef"), None);
    assert_eq!(parse_preview_id("////1-deadbeef"), None);
    assert_eq!(parse_preview_id("/1-deadbeef"), Some("1-deadbeef"));
    assert_eq!(parse_preview_id("1-deadbeef"), Some("1-deadbeef"));

    let huge = "a".repeat(MAX_HTML_BYTES + 1);
    assert!(store.register(huge).is_err());

    // 精确 10 MiB 文档在注入桥接脚本后超限也必须拒绝。
    let exact_limit = "a".repeat(MAX_HTML_BYTES);
    assert!(store.register(exact_limit).is_err());

    // 前置 <!bogus> 伪注释必须跳过，桥接脚本须插在 <!DOCTYPE html> 之后。
    let bogus = "<!bogus><!DOCTYPE html><html><head></head><body>ok</body></html>";
    let injected_bogus = inject_preview_bridge(bogus);
    let dt_pos = injected_bogus.find("<!DOCTYPE html>").expect("doctype");
    let bridge_pos = injected_bogus.find(BRIDGE_MARKER).expect("bridge");
    assert!(bridge_pos > dt_pos, "桥接脚本不得插在 <!DOCTYPE html> 之前");

    // clear() 彻底清空条目并归零字节配额。
    let h1 = store.register("<p>1</p>".into()).expect("h1");
    let h2 = store.register("<p>2</p>".into()).expect("h2");
    store.clear();
    assert!(store.get(&h1.id).is_none());
    assert!(store.get(&h2.id).is_none());
    assert_eq!(store.inner.lock().unwrap().total_bytes, 0);
    let h3 = store.register("<p>3</p>".into()).expect("h3");
    assert!(store.get(&h3.id).is_some());
}
