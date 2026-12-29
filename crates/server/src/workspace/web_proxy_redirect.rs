//! CDP `Fetch.fulfillRequest` / `Fetch.continueResponse` 重定向响应头校验（`Location` / `Refresh`）。

use std::borrow::Cow;
use std::collections::HashMap;

use serde_json::Value;

use crate::workspace::web::WebPreviewManager;
use crate::workspace::web_http::parse_cdp_navigate_url;
use crate::workspace::web_quota::ReservationGen;

/// 校验 `Fetch.fulfillRequest` / `Fetch.continueResponse` 响应头中的 `Location` / `Refresh` 重定向目标，阻断 SSRF 与 CRLF 走私。
pub(super) fn validate_fetch_response_headers(
    val: &Value,
    blocked_ports: &[u16],
) -> Result<(), &'static str> {
    let Some(raw) = val
        .pointer("/params/responseHeaders")
        .filter(|v| !v.is_null())
    else {
        return Ok(());
    };
    let headers = raw.as_array().ok_or("安全限制：responseHeaders 格式无效")?;
    for item in headers {
        let (Some(name), Some(value)) = (
            item.get("name").and_then(Value::as_str),
            item.get("value").and_then(Value::as_str),
        ) else {
            return Err("安全限制：responseHeaders 缺少合法 name/value");
        };
        if [name, value]
            .iter()
            .any(|s| s.bytes().any(|b| matches!(b, b'\r' | b'\n' | 0)))
        {
            return Err("安全限制：响应头禁止包含换行或空字符");
        }
        let hdr = name.trim();
        if hdr.eq_ignore_ascii_case("location") {
            validate_redirect_url(value, blocked_ports)?;
        } else if hdr.eq_ignore_ascii_case("refresh")
            && let Some(target) = extract_refresh_url(value)
        {
            validate_redirect_url(target, blocked_ports)?;
        }
    }
    Ok(())
}

fn validate_redirect_url(raw: &str, blocked_ports: &[u16]) -> Result<(), &'static str> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Ok(());
    }
    if trimmed.bytes().any(|b| b <= 0x20 || b == 0x7f) {
        return Err("重定向目标地址包含非法空白或控制字符");
    }
    let b = trimmed.as_bytes();
    let candidate =
        if b[0] == b'\\' || (b[0] == b'/' && b.get(1).is_some_and(|&c| c == b'/' || c == b'\\')) {
            Cow::Owned(format!(
                "http://{}",
                trimmed.trim_start_matches(['/', '\\'])
            ))
        } else if matches!(b[0], b'/' | b'?' | b'#')
            || trimmed.starts_with("./")
            || trimmed.starts_with("../")
        {
            return Ok(());
        } else {
            Cow::Borrowed(trimmed)
        };
    parse_cdp_navigate_url(&candidate, blocked_ports)
        .map(|_| ())
        .map_err(|_| "重定向目标地址无效或命中协议/SSRF 安全限制")
}

/// 字节安全解析 HTTP `Refresh` 头中的跳转 URL：
/// - 绝不对任意 UTF-8 文本做裸字节切片（防止 `0;a中` 触发 panic）；
/// - 兼容前导 `+`/`-`、连续分隔符 `;`/`,` 与前置参数（如 `+0;url=...`、`0; ;url=...`、`0;foo=1;url=...`）。
pub(super) fn extract_refresh_url(raw: &str) -> Option<&str> {
    let mut s = raw.trim_ascii_start();
    if let Some(after_sign) = s.strip_prefix(['+', '-']) {
        s = after_sign;
    }
    if s.as_bytes()
        .first()
        .is_some_and(|b| b.is_ascii_digit() || *b == b'.')
    {
        let end = s
            .find(|c: char| c == ';' || c == ',' || c.is_ascii_whitespace())
            .unwrap_or(s.len());
        s = &s[end..];
    }
    s = s.trim_ascii_start();
    let mut first_param: Option<&str> = None;
    for raw_part in s.split([';', ',']) {
        let part = raw_part.trim_ascii_start();
        if part.is_empty() {
            continue;
        }
        if part
            .as_bytes()
            .get(..3)
            .is_some_and(|head| head.eq_ignore_ascii_case(b"url"))
            && let Some(rest) = part[3..].trim_ascii_start().strip_prefix('=')
        {
            let target = strip_optional_quotes(rest.trim_ascii_start());
            return (!target.is_empty()).then_some(target);
        }
        if first_param.is_none() {
            first_param = Some(part);
        }
    }
    let target = strip_optional_quotes(first_param?);
    (!target.is_empty()).then_some(target)
}

fn strip_optional_quotes(raw: &str) -> &str {
    let s = if let Some(rest) = raw.strip_prefix('\'') {
        rest.split('\'').next().unwrap_or(rest)
    } else if let Some(rest) = raw.strip_prefix('"') {
        rest.split('"').next().unwrap_or(rest)
    } else {
        raw
    };
    s.trim()
}

/// 以 `(sessionId, id)` 复合键索引请求响应（仅规范化 IEEE-754 安全整数范围 `[-(2^53-1), 2^53-1]`），
/// 严格对齐 JS `Number.isSafeInteger`，避免舍入失配导致 ID 碰撞或预占泄漏。
pub(super) fn cdp_id_key(val: &Value) -> Option<(String, String)> {
    const MAX_SAFE_F64_INT: f64 = 9_007_199_254_740_991.0; // 2^53 - 1
    let id = val.get("id").filter(|v| !v.is_null())?;
    let sid = val.get("sessionId").and_then(Value::as_str).unwrap_or("");
    let norm = if let Some(n) = id.as_u64().filter(|&n| n <= MAX_SAFE_CDP_ID) {
        n.to_string()
    } else if let Some(n) = id.as_i64().filter(|&n| n.unsigned_abs() <= MAX_SAFE_CDP_ID) {
        n.to_string()
    } else if let Some(f) = id.as_f64()
        && f.is_finite()
        && f.fract() == 0.0
        && (-MAX_SAFE_F64_INT..=MAX_SAFE_F64_INT).contains(&f)
    {
        (f as i64).to_string()
    } else {
        return None;
    };
    Some((sid.to_owned(), norm))
}

pub(super) fn json_str<'a>(val: &'a Value, ptr: &str) -> Option<&'a str> {
    val.pointer(ptr)
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
}

pub(super) fn has_top_level_session_id(val: &Value) -> bool {
    val.get("sessionId").is_some_and(|v| !v.is_null())
}

/// IEEE-754 双精度安全最大非负整数（`2^53 - 1 = 9_007_199_254_740_991`），严格对齐 JS `Number.isSafeInteger`。
pub(super) const MAX_SAFE_CDP_ID: u64 = (1u64 << 53) - 1;

/// 校验客户端 CDP 请求 `id`：若存在则必须为 `0..=(2^53 - 1)` 的 JSON 整数（拒绝负数、小数、`>= 2^53` 与非整数类型）。
pub(super) fn is_valid_client_cdp_id(val: &Value) -> bool {
    match val.get("id") {
        None => true,
        Some(id) => id.as_u64().is_some_and(|n| n <= MAX_SAFE_CDP_ID),
    }
}

pub(super) fn is_reserved_client_id(val: &Value) -> bool {
    val.get("id").is_some_and(|id| {
        id.as_i64().is_some_and(|n| n < 0) || id.as_f64().is_some_and(|n| n < 0.0)
    })
}

pub(super) fn rewrite_checked_url(
    val: &mut Value,
    blocked_ports: &[u16],
    allow_missing_or_null: bool,
    allow_empty_as_blank: bool,
) -> Result<(), &'static str> {
    let Some(url_val) = val.pointer("/params/url").filter(|v| !v.is_null()) else {
        return if allow_missing_or_null {
            Ok(())
        } else {
            Err("导航地址无效（仅支持 http://、https:// 与 about:blank）")
        };
    };
    let trimmed = url_val
        .as_str()
        .ok_or("导航地址无效（仅支持 http://、https:// 与 about:blank）")?
        .trim();
    if allow_empty_as_blank && (trimmed.is_empty() || trimmed.eq_ignore_ascii_case("about:blank")) {
        return Ok(());
    }
    let safe = parse_cdp_navigate_url(trimmed, blocked_ports)
        .map_err(|_| "导航地址无效或命中协议/SSRF 安全限制")?;
    if let Some(params) = val.get_mut("params").and_then(Value::as_object_mut) {
        params.insert("url".to_owned(), Value::String(safe));
    }
    Ok(())
}

/// 单条 CDP 连接的指令鉴权与上游事件过滤状态句柄（`Drop` 自动回收未完成预占，防止调用方漏释泄漏）。
pub struct CdpGuardSession {
    page_target_id: String,
    state: super::ProxyGuardState,
    reservations: PendingReservations,
    attached_owner: Option<(WebPreviewManager, String)>,
}

impl Drop for CdpGuardSession {
    fn drop(&mut self) {
        if let Some((ref web, ref owner_id)) = self.attached_owner {
            self.reservations.release_all(web, owner_id);
        }
    }
}

impl CdpGuardSession {
    pub fn new(page_target_id: &str, blocked_ports: &[u16]) -> Self {
        Self {
            page_target_id: page_target_id.to_owned(),
            state: super::ProxyGuardState::for_connection(page_target_id, blocked_ports),
            reservations: PendingReservations::default(),
            attached_owner: None,
        }
    }

    pub async fn inspect_client_command(
        &mut self,
        web: &WebPreviewManager,
        owner_id: &str,
        val: &mut Value,
    ) -> Option<Value> {
        let method = val.get("method").and_then(Value::as_str)?.to_owned();
        if self.attached_owner.is_none() {
            self.attached_owner = Some((web.clone(), owner_id.to_owned()));
        }
        super::inspect_client_cdp_command_with_res(
            web,
            owner_id,
            &method,
            val,
            &self.page_target_id,
            &mut self.state,
            &mut self.reservations,
        )
        .await
    }

    pub fn release_pending(&mut self, web: &WebPreviewManager, owner_id: &str) {
        self.reservations.release_all(web, owner_id);
    }

    pub fn filter_upstream(
        &mut self,
        web: &WebPreviewManager,
        owner_id: &str,
        val: Value,
    ) -> super::UpstreamAction {
        super::filter_upstream_cdp_message_with_res(
            web,
            owner_id,
            val,
            &mut self.state,
            &mut self.reservations,
        )
    }

    pub fn has_session(&self, sid: &str) -> bool {
        self.state.session_targets.contains_key(sid)
    }
}

/// 单条连接持有的在途配额预占双维度代际表（保证释放与原子收尾严格绑定发起时的代际号）。
#[derive(Default)]
pub(in crate::workspace::web_proxy) struct PendingReservations {
    create_tabs: HashMap<(String, String), ReservationGen>,
    create_contexts: HashMap<(String, String), ReservationGen>,
}

impl PendingReservations {
    pub(super) fn record_tab(&mut self, key: (String, String), generation: ReservationGen) {
        self.create_tabs.insert(key, generation);
    }
    pub(super) fn take_tab(&mut self, key: &(String, String)) -> Option<ReservationGen> {
        self.create_tabs.remove(key)
    }
    pub(super) fn record_context(&mut self, key: (String, String), generation: ReservationGen) {
        self.create_contexts.insert(key, generation);
    }
    pub(super) fn take_context(&mut self, key: &(String, String)) -> Option<ReservationGen> {
        self.create_contexts.remove(key)
    }
    pub(in crate::workspace::web_proxy) fn release_all(
        &mut self,
        web: &WebPreviewManager,
        owner_id: &str,
    ) {
        for (_, generation) in self.create_tabs.drain() {
            web.release_owner_quota(owner_id, generation);
        }
        for (_, generation) in self.create_contexts.drain() {
            web.release_pending_browser_context(generation);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn client_cdp_id_requires_safe_unsigned_integer() {
        assert!(is_valid_client_cdp_id(&json!({"method": "Page.enable"})));
        assert!(is_valid_client_cdp_id(&json!({"id": 0, "method": "x"})));
        assert!(is_valid_client_cdp_id(
            &json!({"id": MAX_SAFE_CDP_ID, "method": "x"})
        ));
        assert_eq!(MAX_SAFE_CDP_ID, 9_007_199_254_740_991);
        for bad in [
            json!({"id": 1u64 << 53, "method": "x"}),
            json!({"id": MAX_SAFE_CDP_ID + 2, "method": "x"}),
            json!({"id": -1, "method": "x"}),
            json!({"id": 1.0, "method": "x"}),
            json!({"id": 1.5, "method": "x"}),
            json!({"id": "1", "method": "x"}),
            json!({"id": null, "method": "x"}),
            json!({"id": true, "method": "x"}),
            json!({"id": [], "method": "x"}),
            json!({"id": {}, "method": "x"}),
        ] {
            assert!(!is_valid_client_cdp_id(&bad), "必须拒绝非法 id: {bad}");
        }
        assert!(cdp_id_key(&json!({"id": 1u64 << 53})).is_none());
        assert_eq!(
            cdp_id_key(&json!({"id": MAX_SAFE_CDP_ID})),
            Some((String::new(), "9007199254740991".to_owned()))
        );
    }

    #[test]
    fn pending_reservations_release_all_on_cleanup() {
        let dir = std::env::temp_dir().join(format!("mesh-res-drop-{}", uuid::Uuid::new_v4()));
        let web = WebPreviewManager::new(dir.clone());
        let mut res = PendingReservations::default();
        let mut gens = Vec::new();
        for _ in 0..256 {
            gens.push(web.try_reserve_browser_context("sess-a").expect("reserve"));
        }
        assert!(web.try_reserve_browser_context("sess-a").is_none());
        for (i, g) in gens.into_iter().enumerate() {
            res.record_context((String::new(), i.to_string()), g);
        }
        res.release_all(&web, "sess-a");
        let again = web.try_reserve_browser_context("sess-a").expect("released");
        web.release_pending_browser_context(again);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
