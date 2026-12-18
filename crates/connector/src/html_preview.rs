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

/// 预览文档专用断网安全策略：允许自包含 HTML 的内联脚本/样式与内嵌资源，严格禁止联网、表单与插件。
pub const HTML_PREVIEW_CSP: &str = "default-src 'none'; script-src 'unsafe-inline' 'unsafe-eval' blob: data:; style-src 'unsafe-inline' blob: data:; img-src data: blob:; font-src data: blob:; media-src data: blob:; connect-src 'none'; form-action 'none'; base-uri 'none'; object-src 'none'";

const MAX_ENTRIES: usize = 16;
const MAX_HTML_BYTES: usize = 10 * 1024 * 1024;
const BRIDGE_MARKER: &str = "data-mesh-preview-bridge";

/// 注入到 `meshpreview://` 沙箱 HTML 文档内的轻量桥接脚本：
/// - 同步主应用深浅色 `data-theme` 与 `color-scheme`（零特异性 `:where(...)` 不覆盖文档自有背景）
/// - 上报并恢复滚动位置，配合宿主双缓冲零白屏热重载
/// - 拦截外链（`http:`/`https:` 交宿主确认）与危险协议（`javascript:`/`vbscript:`/`data:`/`blob:` 彻底阻断）
pub const HTML_PREVIEW_BRIDGE_SCRIPT: &str = concat!(
    r##"<style data-mesh-preview-theme>:where(html[data-theme="dark"]){color-scheme:dark;background:#141518;color:#e4e4e7}:where(html[data-theme="light"]){color-scheme:light}</style>"##,
    r##"<script data-mesh-preview-bridge>(function(){"use strict";"##,
    r##"var p=window.parent,raf=0,lastX=-1,lastY=-1;"##,
    r##"var DANGER=/^(javascript|vbscript|data|blob):/i;"##,
    r##"var EXT=/^https?:/i;"##,
    r##"function clean(v){return String(v||"").replace(/[\u0000-\u001f\u007f]/g,"").trim();}"##,
    r##"function applyTheme(t){if(t!=="dark"&&t!=="light")return;var d=document.documentElement;d.setAttribute("data-theme",t);d.style.colorScheme=t;}"##,
    r##"function post(m){try{if(p&&p!==window)p.postMessage(m,"*");}catch(_){}}"##,
    r##"function reportScroll(){raf=0;var x=window.scrollX||0,y=window.scrollY||0;if(x===lastX&&y===lastY)return;lastX=x;lastY=y;post({type:"mesh-preview-scroll",x:x,y:y});}"##,
    r##"window.addEventListener("scroll",function(){if(!raf)raf=window.requestAnimationFrame(reportScroll);},{passive:true});"##,
    r##"window.addEventListener("message",function(e){if(e.source!==p)return;var d=e.data;if(!d||typeof d!=="object")return;"##,
    r##"if(d.type==="mesh-preview-theme"){applyTheme(d.theme);}"##,
    r##"else if(d.type==="mesh-preview-restore-scroll"){var x=Number(d.x),y=Number(d.y);if(isFinite(x)&&isFinite(y)){try{window.scrollTo({left:x,top:y,behavior:"auto"});}catch(_){window.scrollTo(x,y);}window.requestAnimationFrame(function(){try{window.scrollTo({left:x,top:y,behavior:"auto"});}catch(_){window.scrollTo(x,y);}lastX=window.scrollX||0;lastY=window.scrollY||0;post({type:"mesh-preview-scroll-restored"});});}}"##,
    r##"});"##,
    r##"document.addEventListener("click",function(e){var t=e.target;if(!t||typeof t.closest!=="function")return;var a=t.closest("a[href]");if(!a)return;var raw=clean(a.getAttribute("href"));if(!raw||raw.charAt(0)==="#")return;if(DANGER.test(raw)){e.preventDefault();e.stopPropagation();post({type:"mesh-preview-blocked-link",href:raw});return;}if(EXT.test(raw)){e.preventDefault();e.stopPropagation();post({type:"mesh-preview-external-link",href:raw});}},true);"##,
    r##"try{var origOpen=window.open;window.open=function(url){var raw=clean(url);if(DANGER.test(raw)){post({type:"mesh-preview-blocked-link",href:raw});return null;}if(EXT.test(raw)){post({type:"mesh-preview-external-link",href:raw});return null;}if(typeof origOpen==="function")return origOpen.apply(window,arguments);return null;};}catch(_){}"##,
    r##"try{var h=location.hash||"";var m=h.match(/^#mesh-theme=(dark|light)$/);if(m){applyTheme(m[1]);if(history&&history.replaceState)history.replaceState(null,"",location.pathname+location.search);}}catch(_){}"##,
    r##"})();</script>"##,
);

/// 将轻量预览桥接脚本幂等地注入 HTML 文档（严格保留开头的 `<!doctype ...>` 避免触发怪异模式）。
pub fn inject_preview_bridge(html: &str) -> String {
    if html.contains(BRIDGE_MARKER) {
        return html.to_string();
    }
    let lower = html.to_ascii_lowercase();
    if let Some(pos) = lower.find("</head>") {
        let mut out = String::with_capacity(html.len() + HTML_PREVIEW_BRIDGE_SCRIPT.len());
        out.push_str(&html[..pos]);
        out.push_str(HTML_PREVIEW_BRIDGE_SCRIPT);
        out.push_str(&html[pos..]);
        return out;
    }
    if let Some(pos) = lower.find("<head")
        && let Some(end_rel) = lower[pos..].find('>')
    {
        let insert_at = pos + end_rel + 1;
        let mut out = String::with_capacity(html.len() + HTML_PREVIEW_BRIDGE_SCRIPT.len());
        out.push_str(&html[..insert_at]);
        out.push_str(HTML_PREVIEW_BRIDGE_SCRIPT);
        out.push_str(&html[insert_at..]);
        return out;
    }
    if let Some(pos) = lower.find("<!doctype")
        && let Some(end_rel) = lower[pos..].find('>')
    {
        let insert_at = pos + end_rel + 1;
        let mut out = String::with_capacity(html.len() + HTML_PREVIEW_BRIDGE_SCRIPT.len());
        out.push_str(&html[..insert_at]);
        out.push_str(HTML_PREVIEW_BRIDGE_SCRIPT);
        out.push_str(&html[insert_at..]);
        return out;
    }
    let mut out = String::with_capacity(html.len() + HTML_PREVIEW_BRIDGE_SCRIPT.len());
    out.push_str(HTML_PREVIEW_BRIDGE_SCRIPT);
    out.push_str(html);
    out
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
    fn inject_bridge_preserves_doctype_and_head_and_is_idempotent() {
        let with_head = "<!DOCTYPE html><html><HEAD><title>T</title></HEAD><body>hi</body></html>";
        let injected = inject_preview_bridge(with_head);
        assert!(injected.starts_with("<!DOCTYPE html>"));
        let head_close = injected
            .to_ascii_lowercase()
            .find("</head>")
            .expect("head close");
        let marker_pos = injected.find(BRIDGE_MARKER).expect("marker");
        assert!(marker_pos < head_close);
        assert_eq!(inject_preview_bridge(&injected), injected);

        let doctype_only = "<!doctype html><h1>plain</h1>";
        let injected_plain = inject_preview_bridge(doctype_only);
        assert!(injected_plain.starts_with("<!doctype html>"));
        assert!(injected_plain.contains(BRIDGE_MARKER));
        assert!(injected_plain.ends_with("<h1>plain</h1>"));

        let fragment = "<p>中文报告 🚀</p>";
        let injected_frag = inject_preview_bridge(fragment);
        assert!(injected_frag.contains(BRIDGE_MARKER));
        assert!(injected_frag.ends_with("<p>中文报告 🚀</p>"));
    }

    #[test]
    fn bridge_script_and_csp_enforce_offline_sandbox_and_link_gate() {
        assert!(HTML_PREVIEW_CSP.contains("connect-src 'none'"));
        assert!(HTML_PREVIEW_CSP.contains("form-action 'none'"));
        assert!(HTML_PREVIEW_CSP.contains("base-uri 'none'"));
        assert!(HTML_PREVIEW_CSP.contains("object-src 'none'"));
        assert!(HTML_PREVIEW_BRIDGE_SCRIPT.contains("mesh-preview-external-link"));
        assert!(HTML_PREVIEW_BRIDGE_SCRIPT.contains("mesh-preview-blocked-link"));
        assert!(HTML_PREVIEW_BRIDGE_SCRIPT.contains("javascript|vbscript|data|blob"));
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
