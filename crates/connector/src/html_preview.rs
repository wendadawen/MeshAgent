//! 本地 HTML 安全沙箱预览临时存储（桌面端与移动端共用）。
//!
//! 通过 Tauri 独立自定义协议 `meshpreview://` 提供响应，避免 `blob:` iframe 继承主窗口的严格 CSP
//! 导致单文件 HTML 报表中的内联 `<script>` 被静默拦截；同时附带独立断网沙箱 CSP，主窗口安全边界零降级。

use std::collections::hash_map::RandomState;
use std::collections::{HashMap, VecDeque};
use std::hash::{BuildHasher, Hasher};
use std::sync::Mutex;
use std::sync::atomic::{AtomicU64, Ordering};

use serde::Serialize;

/// Tauri 自定义协议名（macOS/Linux 为 `meshpreview://localhost/<id>`，Windows/Android 为 `http://meshpreview.localhost/<id>`）。
pub const HTML_PREVIEW_SCHEME: &str = "meshpreview";

/// 预览文档专用断网安全策略：允许自包含 HTML 的内联脚本/样式与内嵌资源，严格禁止联网、子帧、Worker、表单与插件。
pub const HTML_PREVIEW_CSP: &str = "default-src 'none'; script-src 'unsafe-inline' 'unsafe-eval' blob: data:; style-src 'unsafe-inline' blob: data:; img-src data: blob:; font-src data: blob:; media-src data: blob:; connect-src 'none'; child-src 'none'; worker-src 'none'; form-action 'none'; base-uri 'none'; object-src 'none'; frame-ancestors 'self'";

const MAX_ENTRIES: usize = 16;
const MAX_HTML_BYTES: usize = 10 * 1024 * 1024;
#[cfg(test)]
const BRIDGE_MARKER: &str = "data-mesh-preview-bridge";

/// 注入到 `meshpreview://` 沙箱 HTML 文档内的轻量桥接脚本：
/// - 同步主应用深浅色 `data-theme` 与 `color-scheme`（零特异性 `:where(...)` 不覆盖文档自有背景）
/// - 上报并恢复滚动位置，配合宿主双缓冲零白屏热重载
/// - 白名单拦截导航（仅放行 `#` 页内锚点；`http://`/`https://` 交宿主确认；其余全部含 `//`、`<area>`、SVG `xlink:href` 彻底阻断）
pub const HTML_PREVIEW_BRIDGE_SCRIPT: &str = concat!(
    r##"<style data-mesh-preview-theme>:where(html[data-theme="dark"]){color-scheme:dark;background:#141518;color:#e4e4e7}:where(html[data-theme="light"]){color-scheme:light}</style>"##,
    r##"<script data-mesh-preview-bridge>(function(){"use strict";"##,
    r##"var p=window.parent,raf=0,lastX=-1,lastY=-1;"##,
    r##"var EXT=/^https?:\/\//i;"##,
    r##"function clean(v){return String(v||"").replace(/[\u0000-\u001f\u007f]/g,"").trim();}"##,
    r##"function applyTheme(t){if(t!=="dark"&&t!=="light")return;var d=document.documentElement;d.setAttribute("data-theme",t);d.style.colorScheme=t;}"##,
    r##"function post(m){try{if(p&&p!==window)p.postMessage(m,"*");}catch(_){}}"##,
    r##"function reportScroll(){raf=0;var x=window.scrollX||0,y=window.scrollY||0;if(x===lastX&&y===lastY)return;lastX=x;lastY=y;post({type:"mesh-preview-scroll",x:x,y:y});}"##,
    r##"window.addEventListener("scroll",function(){if(!raf)raf=window.requestAnimationFrame(reportScroll);},{passive:true});"##,
    r##"window.addEventListener("message",function(e){if(e.source!==p)return;var d=e.data;if(!d||typeof d!=="object")return;"##,
    r##"if(d.type==="mesh-preview-theme"){applyTheme(d.theme);}"##,
    r##"else if(d.type==="mesh-preview-restore-scroll"){var x=Number(d.x),y=Number(d.y);if(isFinite(x)&&isFinite(y)){try{window.scrollTo({left:x,top:y,behavior:"auto"});}catch(_){window.scrollTo(x,y);}window.requestAnimationFrame(function(){try{window.scrollTo({left:x,top:y,behavior:"auto"});}catch(_){window.scrollTo(x,y);}lastX=window.scrollX||0;lastY=window.scrollY||0;post({type:"mesh-preview-scroll-restored"});});}}"##,
    r##"});"##,
    r##"function readHref(el){var v=el.getAttribute("href");if(v!==null)return v;v=el.getAttribute("xlink:href");if(v!==null)return v;return typeof el.getAttributeNS==="function"?el.getAttributeNS("http://www.w3.org/1999/xlink","href"):null;}"##,
    r##"document.addEventListener("click",function(e){var el=e.target;if(el&&el.nodeType!==1)el=el.parentElement;if(!el||typeof el.closest!=="function")return;var a=el.closest("a,area");if(!a)return;var rawAttr=readHref(a);if(rawAttr===null)return;var raw=clean(rawAttr);if(raw.charAt(0)==="#")return;e.preventDefault();e.stopPropagation();if(EXT.test(raw)){post({type:"mesh-preview-external-link",href:raw});}else{post({type:"mesh-preview-blocked-link",href:raw});}},true);"##,
    r##"try{window.open=function(url){var raw=clean(url);if(EXT.test(raw)){post({type:"mesh-preview-external-link",href:raw});}else{post({type:"mesh-preview-blocked-link",href:raw});}return null;};}catch(_){}"##,
    r##"try{var h=location.hash||"";var m=h.match(/^#mesh-theme=(dark|light)$/);if(m){applyTheme(m[1]);}}catch(_){}"##,
    r##"})();</script>"##,
);

/// 将轻量预览桥接脚本注入 HTML 文档（调用方保证仅注册注入一次；严格跳过注释、原始文本标签与属性值，保留开头 `<!doctype ...>`）。
pub fn inject_preview_bridge(html: &str) -> String {
    let insert_at = find_bridge_insert_pos(html);
    let mut out = String::with_capacity(html.len() + HTML_PREVIEW_BRIDGE_SCRIPT.len());
    out.push_str(&html[..insert_at]);
    out.push_str(HTML_PREVIEW_BRIDGE_SCRIPT);
    out.push_str(&html[insert_at..]);
    out
}

/// 最小 HTML 词法扫描：定位首个真实 `<head(?:\s|>)` 起始标签之后（回落到 `<!doctype ...>` 之后或文档开头）。
fn find_bridge_insert_pos(html: &str) -> usize {
    let b = html.as_bytes();
    let mut i = 0;
    let mut doctype_end: Option<usize> = None;

    while i < b.len() {
        let Some(rel_lt) = b[i..].iter().position(|&c| c == b'<') else {
            break;
        };
        i += rel_lt;

        if b[i..].starts_with(b"<!--") {
            match find_subslice(&b[i + 4..], b"-->") {
                Some(rel) => {
                    i += 4 + rel + 3;
                    continue;
                }
                None => break,
            }
        }
        if b[i..].starts_with(b"<![CDATA[") {
            match find_subslice(&b[i + 9..], b"]]>") {
                Some(rel) => {
                    i += 9 + rel + 3;
                    continue;
                }
                None => break,
            }
        }
        if starts_with_ignore_ascii_case(&b[i..], b"<!doctype")
            && b.get(i + 9)
                .is_none_or(|c| c.is_ascii_whitespace() || *c == b'>')
        {
            match find_tag_end(b, i + 9) {
                Some(end_gt) => {
                    if doctype_end.is_none() {
                        doctype_end = Some(end_gt + 1);
                    }
                    i = end_gt + 1;
                    continue;
                }
                None => break,
            }
        }
        if matches!(b.get(i + 1), Some(b'!' | b'?')) {
            match find_tag_end(b, i + 2) {
                Some(end_gt) => {
                    i = end_gt + 1;
                    continue;
                }
                None => break,
            }
        }
        if b.get(i + 1) == Some(&b'/') {
            match find_tag_end(b, i + 2) {
                Some(end_gt) => {
                    i = end_gt + 1;
                    continue;
                }
                None => break,
            }
        }

        let name_start = i + 1;
        if !b.get(name_start).is_some_and(u8::is_ascii_alphabetic) {
            i += 1;
            continue;
        }
        let mut name_end = name_start + 1;
        while name_end < b.len()
            && !matches!(
                b[name_end],
                b'>' | b'/' | b' ' | b'\t' | b'\n' | b'\r' | b'\x0c'
            )
        {
            name_end += 1;
        }
        let Some(tag_end) = find_tag_end(b, name_end) else {
            break;
        };
        let tag_name = &b[name_start..name_end];
        let boundary_ok = b
            .get(name_end)
            .is_some_and(|c| *c == b'>' || c.is_ascii_whitespace());

        if tag_name.eq_ignore_ascii_case(b"head") && boundary_ok {
            return tag_end + 1;
        }
        if tag_name.eq_ignore_ascii_case(b"body") && boundary_ok {
            break;
        }
        i = tag_end + 1;
        if tag_name.eq_ignore_ascii_case(b"script") {
            i = skip_raw_text(b, i, b"script");
        } else if tag_name.eq_ignore_ascii_case(b"style") {
            i = skip_raw_text(b, i, b"style");
        } else if tag_name.eq_ignore_ascii_case(b"textarea") {
            i = skip_raw_text(b, i, b"textarea");
        } else if tag_name.eq_ignore_ascii_case(b"title") {
            i = skip_raw_text(b, i, b"title");
        }
    }

    doctype_end.unwrap_or(0)
}

fn find_tag_end(bytes: &[u8], mut i: usize) -> Option<usize> {
    let mut quote: Option<u8> = None;
    while i < bytes.len() {
        let c = bytes[i];
        match quote {
            Some(q) if c == q => quote = None,
            Some(_) => {}
            None if c == b'"' || c == b'\'' => quote = Some(c),
            None if c == b'>' => return Some(i),
            None => {}
        }
        i += 1;
    }
    None
}

fn skip_raw_text(bytes: &[u8], mut i: usize, close_name: &[u8]) -> usize {
    while i < bytes.len() {
        let Some(rel_lt) = bytes[i..].iter().position(|&c| c == b'<') else {
            return bytes.len();
        };
        i += rel_lt;
        if bytes.get(i + 1) == Some(&b'/') {
            let start = i + 2;
            let end = start + close_name.len();
            if end <= bytes.len()
                && bytes[start..end].eq_ignore_ascii_case(close_name)
                && bytes
                    .get(end)
                    .is_some_and(|c| *c == b'>' || *c == b'/' || c.is_ascii_whitespace())
            {
                return find_tag_end(bytes, end).map_or(bytes.len(), |gt| gt + 1);
            }
        }
        i += 1;
    }
    bytes.len()
}

fn find_subslice(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    haystack.windows(needle.len()).position(|w| w == needle)
}

fn starts_with_ignore_ascii_case(bytes: &[u8], prefix: &[u8]) -> bool {
    bytes.len() >= prefix.len() && bytes[..prefix.len()].eq_ignore_ascii_case(prefix)
}

/// 注册成功后的预览句柄。
#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct HtmlPreviewHandle {
    pub id: String,
    pub url: String,
}

#[derive(Default)]
struct Inner {
    entries: HashMap<String, Vec<u8>>,
    order: VecDeque<String>,
}

/// 有界内存 LRU 存储，承载当前打开的 HTML 预览文档，支持主动注销与自动淘汰。
pub struct HtmlPreviewStore {
    inner: Mutex<Inner>,
    seq: AtomicU64,
    salt: u64,
}

impl Default for HtmlPreviewStore {
    fn default() -> Self {
        Self::new()
    }
}

impl HtmlPreviewStore {
    pub fn new() -> Self {
        let mut hasher = RandomState::new().build_hasher();
        hasher.write_u32(std::process::id());
        let salt = hasher.finish();
        Self {
            inner: Mutex::new(Inner::default()),
            seq: AtomicU64::new(1),
            salt,
        }
    }

    /// 登记一份 HTML 文档并返回当前平台对应的隔离预览 URL。
    pub fn register(&self, html: String) -> Result<HtmlPreviewHandle, String> {
        if html.len() > MAX_HTML_BYTES {
            return Err("HTML 预览内容超过安全大小上限".into());
        }
        let bytes = inject_preview_bridge(&html).into_bytes();
        let n = self.seq.fetch_add(1, Ordering::Relaxed);
        let mut hasher = RandomState::new().build_hasher();
        hasher.write_u64(self.salt);
        hasher.write_u64(n);
        let id = format!("{n:x}-{:016x}", hasher.finish());
        let url = preview_url_for_id(&id);

        let mut guard = self
            .inner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        guard.entries.insert(id.clone(), bytes);
        guard.order.push_back(id.clone());
        while guard.order.len() > MAX_ENTRIES {
            if let Some(oldest) = guard.order.pop_front() {
                guard.entries.remove(&oldest);
            }
        }
        Ok(HtmlPreviewHandle { id, url })
    }

    /// 按预览令牌读取 UTF-8 字节（未命中返回 `None`）。
    pub fn get(&self, id: &str) -> Option<Vec<u8>> {
        let valid = parse_preview_id(id)?;
        let guard = self
            .inner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        guard.entries.get(valid).cloned()
    }

    /// 注销不再使用的预览文档，立即释放内存。
    pub fn revoke(&self, id: &str) {
        let Some(valid) = parse_preview_id(id) else {
            return;
        };
        let mut guard = self
            .inner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if guard.entries.remove(valid).is_some() {
            guard.order.retain(|item| item != valid);
        }
    }
}

/// 从请求路径提取合法预览令牌（仅允许小写十六进制与连字符，防止路径穿越或畸形输入）。
pub fn parse_preview_id(raw_path: &str) -> Option<&str> {
    let trimmed = raw_path.trim_start_matches('/');
    if trimmed.is_empty() || trimmed.len() > 64 {
        return None;
    }
    trimmed
        .bytes()
        .all(|b| b.is_ascii_hexdigit() || b == b'-')
        .then_some(trimmed)
}

/// 生成与 Tauri 平台规则一致的自定义协议 URL。
pub fn preview_url_for_id(id: &str) -> String {
    if cfg!(windows) || cfg!(target_os = "android") {
        format!("http://{HTML_PREVIEW_SCHEME}.localhost/{id}")
    } else {
        format!("{HTML_PREVIEW_SCHEME}://localhost/{id}")
    }
}

#[cfg(test)]
mod tests {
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
        let with_head = r#"<!DOCTYPE html><html><HEAD data-x="a>b"><title>T</title></HEAD><body>hi</body></html>"#;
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
    fn bridge_script_and_csp_enforce_offline_sandbox_and_link_whitelist() {
        assert!(HTML_PREVIEW_CSP.contains("connect-src 'none'"));
        assert!(HTML_PREVIEW_CSP.contains("child-src 'none'"));
        assert!(HTML_PREVIEW_CSP.contains("worker-src 'none'"));
        assert!(HTML_PREVIEW_CSP.contains("form-action 'none'"));
        assert!(HTML_PREVIEW_CSP.contains("base-uri 'none'"));
        assert!(HTML_PREVIEW_CSP.contains("object-src 'none'"));
        assert!(HTML_PREVIEW_CSP.contains("frame-ancestors 'self'"));
        assert!(HTML_PREVIEW_BRIDGE_SCRIPT.contains("mesh-preview-external-link"));
        assert!(HTML_PREVIEW_BRIDGE_SCRIPT.contains("mesh-preview-blocked-link"));
        assert!(HTML_PREVIEW_BRIDGE_SCRIPT.contains("closest(\"a,area\")"));
        assert!(HTML_PREVIEW_BRIDGE_SCRIPT.contains("xlink:href"));
        assert!(HTML_PREVIEW_BRIDGE_SCRIPT.contains("charAt(0)===\"#\""));
        assert!(!HTML_PREVIEW_BRIDGE_SCRIPT.contains("replaceState"));
        assert!(HTML_PREVIEW_BRIDGE_SCRIPT.contains("mesh-preview-theme"));
        assert!(HTML_PREVIEW_BRIDGE_SCRIPT.contains("mesh-preview-restore-scroll"));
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
}
