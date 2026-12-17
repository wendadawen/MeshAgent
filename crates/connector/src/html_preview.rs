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
        let bytes = html.into_bytes();
        if bytes.len() > MAX_HTML_BYTES {
            return Err("HTML 预览内容超过安全大小上限".into());
        }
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
        assert_eq!(
            store.get(&format!("/{}", handle.id)).as_deref(),
            Some(b"<h1>ok</h1>".as_slice())
        );
        store.revoke(&handle.id);
        assert!(store.get(&handle.id).is_none());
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
