//! 本地 HTML 安全沙箱预览临时存储（桌面端与移动端共用）。
//!
//! 通过 Tauri 独立自定义协议 `meshpreview://` 提供响应，避免 `blob:` iframe 继承主窗口的严格 CSP
//! 导致单文件 HTML 报表中的内联 `<script>` 与常规外部 CDN 资源被拦截；同时保持 iframe 独立隔离，主窗口安全边界零降级。

use std::collections::hash_map::RandomState;
use std::collections::{HashMap, VecDeque};
use std::hash::{BuildHasher, Hasher};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use serde::Serialize;

/// Tauri 自定义协议名（macOS/Linux 为 `meshpreview://localhost/<id>`，Windows/Android 为 `http://meshpreview.localhost/<id>`）。
pub const HTML_PREVIEW_SCHEME: &str = "meshpreview";

/// 预览文档专用隔离安全策略：仅允许内联脚本/样式与本地 `data:`/`blob:` 静态资源，
/// 彻底移除 `'unsafe-eval'`、脚本侧 `blob:`/`data:` 以及全部外域通配 `https:`/`http:`，
/// 阻断任意远端与内网外传/SSRF；`connect-src` 仅保留 `data: blob:` 供本地内嵌资源解码与 Blob Worker 通信（无网络出站）；
/// 仍严格禁止子帧、表单、插件、`<base>` 改写与跨宿主嵌入；配合 `sandbox="allow-scripts"` 彻底隔离主窗口与本地文件权限。
/// 按 W3C CSP3，`frame-ancestors` 仅放行 Electron 桌面端与 Tauri 移动端主窗口跨源宿主，避免 `'self'` 导致真实 WebView 拒载全部预览 iframe。
#[cfg(not(debug_assertions))]
const HTML_PREVIEW_CSP: &str = "default-src 'none'; script-src 'unsafe-inline'; style-src 'unsafe-inline' blob: data:; img-src data: blob:; font-src data: blob:; media-src data: blob:; connect-src data: blob:; worker-src blob:; child-src 'none'; form-action 'none'; base-uri 'none'; object-src 'none'; frame-ancestors meshagent://app tauri://localhost http://tauri.localhost https://tauri.localhost";
#[cfg(debug_assertions)]
const HTML_PREVIEW_CSP: &str = "default-src 'none'; script-src 'unsafe-inline'; style-src 'unsafe-inline' blob: data:; img-src data: blob:; font-src data: blob:; media-src data: blob:; connect-src data: blob:; worker-src blob:; child-src 'none'; form-action 'none'; base-uri 'none'; object-src 'none'; frame-ancestors meshagent://app tauri://localhost http://tauri.localhost https://tauri.localhost http://localhost:1420 http://127.0.0.1:1420";

const MAX_ENTRIES: usize = 16;
const MAX_HTML_BYTES: usize = 10 * 1024 * 1024;
const MAX_TOTAL_BYTES: usize = 32 * 1024 * 1024;
#[cfg(test)]
const BRIDGE_MARKER: &str = "data-mesh-preview-bridge";

/// 注入到 `meshpreview://` 沙箱 HTML 文档内的轻量桥接脚本：
/// - 同步主应用深浅色 `data-theme` 与 `color-scheme`（零特异性 `:where(...)` 不覆盖文档自有背景）
/// - 上报并恢复滚动位置，配合宿主双缓冲零白屏热重载
/// - 白名单拦截 `click` 与中键 `auxclick` 导航（放行 `#` 页内锚点；`http://`/`https://` 交宿主确认；受信任点击下的站内相对链接交宿主校验后跳转；其余协议/绝对路径/脚本伪造点击与 `window.open` 全部阻断）
/// - 以不可写不可配置的 `Object.defineProperty` 锁定 `window.open`
/// - 说明：预览 iframe 运行于 `sandbox="allow-scripts"` 不透明源，无法指定精确 `targetOrigin`，
///   因而使用 `postMessage(m, "*")`；但响应头强制 `frame-ancestors` 仅放行本应用 Tauri 宿主源，外泄面仅限于本应用宿主窗口。
const HTML_PREVIEW_BRIDGE_SCRIPT: &str = concat!(
    r##"<style data-mesh-preview-theme>:where(html[data-theme="dark"]){color-scheme:dark;background:#141518;color:#e4e4e7}:where(html[data-theme="light"]){color-scheme:light}</style>"##,
    r##"<script data-mesh-preview-bridge>(function(){"use strict";"##,
    r##"var p=window.parent,raf=0,lastX=-1,lastY=-1;"##,
    r##"var EXT=/^https?:\/\//i;"##,
    r##"var BAD_LOCAL=/^(?:[a-z][a-z0-9+.-]*:|[/\\~])/i;"##,
    r##"function clean(v){return String(v||"").replace(/[\u0000-\u001f\u007f-\u009f\u00ad\u061c\u200b-\u200f\u2028-\u202f\u2060-\u206f\ufeff]/g,"").trim();}"##,
    r##"function isSameOriginAnchor(raw){return raw.charAt(0)==="#"&&raw.indexOf("\n")<0&&raw.indexOf("\r")<0;}"##,
    r##"function applyTheme(t){if(t!=="dark"&&t!=="light")return;var d=document.documentElement;if(!d)return;d.setAttribute("data-theme",t);d.style.colorScheme=t;}"##,
    r##"function post(m){try{if(p&&p!==window)p.postMessage(m,"*");}catch(_){}}"##,
    r##"function reportScroll(){raf=0;var x=window.scrollX||0,y=window.scrollY||0;if(x===lastX&&y===lastY)return;lastX=x;lastY=y;post({type:"mesh-preview-scroll",x:x,y:y});}"##,
    r##"window.addEventListener("scroll",function(){if(!raf)raf=window.requestAnimationFrame(reportScroll);},{passive:true});"##,
    r##"window.addEventListener("message",function(e){if(e.source!==p)return;var d=e.data;if(!d||typeof d!=="object")return;"##,
    r##"if(d.type==="mesh-preview-theme"){applyTheme(d.theme);}"##,
    r##"else if(d.type==="mesh-preview-restore-scroll"){var x=Number(d.x),y=Number(d.y);if(isFinite(x)&&isFinite(y)){try{window.scrollTo({left:x,top:y,behavior:"auto"});}catch(_){window.scrollTo(x,y);}window.requestAnimationFrame(function(){try{window.scrollTo({left:x,top:y,behavior:"auto"});}catch(_){window.scrollTo(x,y);}lastX=window.scrollX||0;lastY=window.scrollY||0;post({type:"mesh-preview-scroll-restored"});});}}"##,
    r##"});"##,
    r##"function readHref(el){var v=el.getAttribute("href");if(v!==null)return v;v=el.getAttribute("xlink:href");if(v!==null)return v;return typeof el.getAttributeNS==="function"?el.getAttributeNS("http://www.w3.org/1999/xlink","href"):null;}"##,
    r##"function isNav(n){if(!n||n.nodeType!==1)return false;var t=String(n.localName||n.tagName||"").toLowerCase();return t==="a"||t==="area";}"##,
    r##"function findLink(e){if(typeof e.composedPath==="function"){var path=e.composedPath();for(var i=0;i<path.length;i++){if(isNav(path[i])&&readHref(path[i])!==null)return path[i];}}var el=e.target;if(el&&el.nodeType!==1)el=el.parentElement;return el&&typeof el.closest==="function"?el.closest("a,area"):null;}"##,
    r##"function interceptNav(e){var a=findLink(e);if(!a)return;var rawAttr=readHref(a);if(rawAttr===null)return;var raw=clean(rawAttr);if(isSameOriginAnchor(raw))return;if(!raw){e.preventDefault();return;}e.preventDefault();e.stopPropagation();if(e.isTrusted&&EXT.test(raw)){post({type:"mesh-preview-external-link",href:raw});}else if(e.isTrusted&&!BAD_LOCAL.test(raw)){post({type:"mesh-preview-local-link",href:raw});}else{post({type:"mesh-preview-blocked-link",href:raw});}}"##,
    r##"window.addEventListener("click",interceptNav,true);"##,
    r##"window.addEventListener("auxclick",function(e){if(e.button===1)interceptNav(e);},true);"##,
    r##"var openGuard=function(url){var raw=clean(url);if(EXT.test(raw)){post({type:"mesh-preview-external-link",href:raw});}else{post({type:"mesh-preview-blocked-link",href:raw});}return null;};"##,
    r##"try{Object.defineProperty(window,"open",{value:openGuard,writable:false,configurable:false});}catch(_){try{window.open=openGuard;}catch(__){}}"##,
    r##"})();</script>"##,
);

/// 跨端共用的 `meshpreview://` 协议响应纯数据描述（桌面端与移动端直接映射为 `tauri::http::Response`）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HtmlPreviewResponse {
    pub status: u16,
    pub content_type: &'static str,
    pub csp: Option<&'static str>,
    pub cache_control: Option<&'static str>,
    pub x_content_type_options: Option<&'static str>,
    pub body: Vec<u8>,
}

/// 按 HTTP 方法与请求路径/URL 构造统一的 `meshpreview://` 响应（桌面端与移动端共用单一真源）。
pub fn build_http_preview_response(
    store: &HtmlPreviewStore,
    method: &str,
    path_or_url: &str,
) -> HtmlPreviewResponse {
    let is_get = method == "GET";
    let is_head = method == "HEAD";
    if !is_get && !is_head {
        return HtmlPreviewResponse {
            status: 405,
            content_type: "text/plain; charset=utf-8",
            csp: Some(HTML_PREVIEW_CSP),
            cache_control: Some("no-store"),
            x_content_type_options: Some("nosniff"),
            body: b"Method Not Allowed".to_vec(),
        };
    }
    let Some(bytes) = extract_preview_path(path_or_url).and_then(|path| store.get(path)) else {
        return HtmlPreviewResponse {
            status: 404,
            content_type: "text/plain; charset=utf-8",
            csp: Some(HTML_PREVIEW_CSP),
            cache_control: Some("no-store"),
            x_content_type_options: Some("nosniff"),
            body: b"Preview Not Found".to_vec(),
        };
    };
    HtmlPreviewResponse {
        status: 200,
        content_type: "text/html; charset=utf-8",
        csp: Some(HTML_PREVIEW_CSP),
        cache_control: Some("no-store"),
        x_content_type_options: Some("nosniff"),
        body: if is_head {
            Vec::new()
        } else {
            bytes.as_ref().clone()
        },
    }
}

fn extract_preview_path(raw: &str) -> Option<&str> {
    let without_frag = raw.split('#').next().unwrap_or(raw);
    let without_query = without_frag.split('?').next().unwrap_or(without_frag);
    if let Some((scheme, after_scheme)) = without_query.split_once("://") {
        let (authority, _) = after_scheme.split_once('/')?;
        if authority.contains('@') || authority.contains('\\') {
            return None;
        }
        let valid_origin = (scheme.eq_ignore_ascii_case(HTML_PREVIEW_SCHEME)
            && authority.eq_ignore_ascii_case("localhost"))
            || (scheme.eq_ignore_ascii_case("http")
                && authority.eq_ignore_ascii_case("meshpreview.localhost"));
        if !valid_origin {
            return None;
        }
        return Some(&after_scheme[authority.len()..]);
    }
    if !without_query.starts_with('/') {
        return None;
    }
    Some(without_query)
}

/// 将轻量预览桥接脚本注入 HTML 文档头部。
///
/// 仅扫描文档最前缀的 BOM、空白/注释、`<!doctype ...>`、`<html ...>` 与 `<head ...>`，
/// 既保留标准模式与 `<html>` 属性，又天然免疫正文、注释与 `<script>` 内的伪标签干扰；
/// 外部导航拦截由宿主 Tauri CSP 的 `frame-src` 与 `HTML_PREVIEW_CSP` 响应头原生兜底。
fn inject_preview_bridge(html: &str) -> String {
    let insert_at = find_bridge_insert_pos(html);
    let mut out = String::with_capacity(html.len() + HTML_PREVIEW_BRIDGE_SCRIPT.len());
    out.push_str(&html[..insert_at]);
    out.push_str(HTML_PREVIEW_BRIDGE_SCRIPT);
    out.push_str(&html[insert_at..]);
    out
}

fn find_bridge_insert_pos(html: &str) -> usize {
    let bytes = html.as_bytes();
    let mut pos = if bytes.starts_with(&[0xEF, 0xBB, 0xBF]) {
        3
    } else {
        0
    };
    let mut insert_at = pos;

    pos = skip_ws_and_comments(bytes, pos);
    if let Some(after) = match_doctype(bytes, pos) {
        insert_at = after;
        pos = skip_ws_and_comments(bytes, after);
    }
    if let Some(after) = match_open_tag(bytes, pos, b"html") {
        insert_at = after;
        pos = skip_ws_and_comments(bytes, after);
    }
    if let Some(after) = match_open_tag(bytes, pos, b"head") {
        insert_at = after;
    }
    insert_at
}

fn is_html_ws(b: u8) -> bool {
    matches!(b, b' ' | b'\t' | b'\n' | b'\r' | b'\x0c')
}

fn skip_ws_and_comments(bytes: &[u8], mut pos: usize) -> usize {
    loop {
        while pos < bytes.len() && is_html_ws(bytes[pos]) {
            pos += 1;
        }
        // HTML5 将 `<?xml ...?>` 等处理指令按伪注释解析，跳过至首个 `>` 以保留后续标准模式 `<!DOCTYPE>`。
        if bytes[pos..].starts_with(b"<?") {
            if let Some(gt) = bytes[pos + 2..].iter().position(|&b| b == b'>') {
                pos += 2 + gt + 1;
                continue;
            }
            return bytes.len();
        }
        if !bytes[pos..].starts_with(b"<!--") {
            // HTML5 将既非 `<!--` 也非 `<!doctype` 的 `<!...>` 视为 bogus comment，跳过以防破坏标准模式。
            if bytes[pos..].starts_with(b"<!") && match_doctype(bytes, pos).is_none() {
                if let Some(gt) = bytes[pos + 2..].iter().position(|&b| b == b'>') {
                    pos += 2 + gt + 1;
                    continue;
                }
                return bytes.len();
            }
            return pos;
        }
        let body = pos + 4;
        if bytes[body..].starts_with(b">") {
            pos = body + 1;
        } else if bytes[body..].starts_with(b"->") {
            pos = body + 2;
        } else if let Some(end) = find_comment_end(bytes, body) {
            pos = end;
        } else {
            return bytes.len();
        }
    }
}

fn find_comment_end(bytes: &[u8], mut i: usize) -> Option<usize> {
    while i + 2 < bytes.len() {
        if bytes[i..].starts_with(b"-->") {
            return Some(i + 3);
        }
        if bytes[i..].starts_with(b"--!>") {
            return Some(i + 4);
        }
        i += 1;
    }
    None
}

fn match_doctype(bytes: &[u8], pos: usize) -> Option<usize> {
    let rest = bytes.get(pos..)?;
    if rest.len() < 9 || !rest[..9].eq_ignore_ascii_case(b"<!doctype") {
        return None;
    }
    // HTML5 tokenizer 在消费 `<!doctype` 后无论是否带空白（如 `<!DOCTYPEhtml>`）均进入 DOCTYPE 状态。
    let gt = rest.iter().position(|&b| b == b'>')?;
    Some(pos + gt + 1)
}

#[derive(Clone, Copy)]
enum AttrState {
    BeforeName,
    Name,
    AfterName,
    BeforeValue,
    Quoted(u8),
    Unquoted,
}

/// 最小 HTML5 起始标签属性状态机：仅在 `beforeValue`（`=` + 可选空白后）遇到引号才进入引号态，
/// 属性名与无引号属性值内的 `"`/`'` 绝不开引号，防止恶意未引号单引号把后续 `<script>` 吞进标签跳过桥接注入。
fn match_open_tag(bytes: &[u8], pos: usize, name: &[u8]) -> Option<usize> {
    let rest = bytes.get(pos..)?;
    if rest.first().copied() != Some(b'<') || rest.len() <= name.len() + 1 {
        return None;
    }
    if !rest[1..1 + name.len()].eq_ignore_ascii_case(name) {
        return None;
    }
    let boundary = rest[1 + name.len()];
    if boundary == b'>' {
        return Some(pos + 2 + name.len());
    }
    if !is_html_ws(boundary) && boundary != b'/' {
        return None;
    }
    let mut i = pos + 1 + name.len();
    let mut state = AttrState::BeforeName;
    while i < bytes.len() {
        let b = bytes[i];
        match state {
            AttrState::BeforeName => match b {
                b'>' => return Some(i + 1),
                b if is_html_ws(b) || b == b'/' => {}
                _ => state = AttrState::Name,
            },
            AttrState::Name => match b {
                b'>' => return Some(i + 1),
                b if is_html_ws(b) => state = AttrState::AfterName,
                b'/' => state = AttrState::BeforeName,
                b'=' => state = AttrState::BeforeValue,
                _ => {}
            },
            AttrState::AfterName => match b {
                b'>' => return Some(i + 1),
                b if is_html_ws(b) => {}
                b'/' => state = AttrState::BeforeName,
                b'=' => state = AttrState::BeforeValue,
                _ => state = AttrState::Name,
            },
            AttrState::BeforeValue => match b {
                b'>' => return Some(i + 1),
                b if is_html_ws(b) => {}
                b'"' | b'\'' => state = AttrState::Quoted(b),
                _ => state = AttrState::Unquoted,
            },
            AttrState::Quoted(q) => {
                if b == q {
                    state = AttrState::BeforeName;
                }
            }
            AttrState::Unquoted => match b {
                b'>' => return Some(i + 1),
                b if is_html_ws(b) => state = AttrState::BeforeName,
                _ => {}
            },
        }
        i += 1;
    }
    None
}

/// 注册成功后的预览句柄。
#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct HtmlPreviewHandle {
    pub id: String,
    pub url: String,
}

#[derive(Default)]
struct Inner {
    entries: HashMap<String, Arc<Vec<u8>>>,
    order: VecDeque<String>,
    total_bytes: usize,
}

/// 有界内存 LRU 存储，承载当前打开的 HTML 预览文档，支持主动注销与按条目数/总字节双上限淘汰。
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
        let injected = inject_preview_bridge(&html).into_bytes();
        if injected.len() > MAX_HTML_BYTES {
            return Err("HTML 预览内容（含沙箱桥接脚本）超过安全大小上限".into());
        }
        let bytes = Arc::new(injected);
        let entry_len = bytes.len();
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
        if let Some(old) = guard.entries.insert(id.clone(), bytes) {
            guard.total_bytes = guard.total_bytes.saturating_sub(old.len());
            guard.order.retain(|item| item != &id);
        }
        guard.total_bytes = guard.total_bytes.saturating_add(entry_len);
        guard.order.push_back(id.clone());
        while guard.order.len() > MAX_ENTRIES
            || (guard.total_bytes > MAX_TOTAL_BYTES && guard.order.len() > 1)
        {
            let Some(oldest) = guard.order.pop_front() else {
                break;
            };
            if let Some(removed) = guard.entries.remove(&oldest) {
                guard.total_bytes = guard.total_bytes.saturating_sub(removed.len());
            }
        }
        Ok(HtmlPreviewHandle { id, url })
    }

    /// 按预览令牌零拷贝读取 UTF-8 字节视图并将命中键移至队尾维护真 LRU（未命中返回 `None`）。
    fn get(&self, id: &str) -> Option<Arc<Vec<u8>>> {
        let valid = parse_preview_id(id)?;
        let mut guard = self
            .inner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let bytes = Arc::clone(guard.entries.get(valid)?);
        if let Some(pos) = guard.order.iter().position(|item| item == valid)
            && let Some(key) = guard.order.remove(pos)
        {
            guard.order.push_back(key);
        }
        Some(bytes)
    }

    /// 注销不再使用的预览文档，立即释放内存与全局字节配额。
    pub fn revoke(&self, id: &str) {
        let Some(valid) = parse_preview_id(id) else {
            return;
        };
        let mut guard = self
            .inner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(removed) = guard.entries.remove(valid) {
            guard.total_bytes = guard.total_bytes.saturating_sub(removed.len());
            guard.order.retain(|item| item != valid);
        }
    }
}

/// 从请求路径提取合法预览令牌（最多剥离单个前导 `/`，仅允许小写十六进制与连字符）。
fn parse_preview_id(raw_path: &str) -> Option<&str> {
    let trimmed = raw_path.strip_prefix('/').unwrap_or(raw_path);
    if trimmed.is_empty() || trimmed.len() > 64 {
        return None;
    }
    trimmed
        .bytes()
        .all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f' | b'-'))
        .then_some(trimmed)
}

/// 生成与 Tauri 平台规则一致的自定义协议 URL。
fn preview_url_for_id(id: &str) -> String {
    if cfg!(windows) || cfg!(target_os = "android") {
        format!("http://{HTML_PREVIEW_SCHEME}.localhost/{id}")
    } else {
        format!("{HTML_PREVIEW_SCHEME}://localhost/{id}")
    }
}

#[cfg(test)]
#[path = "html_preview_tests.rs"]
mod tests;
