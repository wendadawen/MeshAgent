//! 回环 CDP 代理的指令鉴权、URL/重定向头/下载目录校验与会话映射追踪。

use std::borrow::Cow;
use std::collections::VecDeque;

use serde_json::Value;

use crate::workspace::web::WebPreviewManager;
use crate::workspace::web_control::cdp_error_response;
use crate::workspace::web_dialog::validate_absolute_file_input_paths;
use crate::workspace::web_http::parse_cdp_navigate_url;

#[path = "web_proxy_policy.rs"]
mod policy;
pub use policy::UpstreamAction;
pub(super) use policy::{
    MAX_PENDING_CREATE_IDS, MAX_TRACKED_CDP_SESSIONS, ProxyGuardState, ResolvedTarget,
    resolve_cdp_target_id,
};
use policy::{
    cdp_id_key, collect_drop_cmds, drop_attached_target, extract_browser_context_id,
    extract_file_input_paths, has_top_level_session_id, is_browser_global_allowed_method,
    is_globally_forbidden_method, is_page_allowed_method, is_reserved_client_id,
    is_target_scoped_method, json_str, maybe_defer_create_event, sanitize_download_behavior,
};

type DenyErr = (&'static str, Cow<'static, str>);
const BAD_MSG: &str = "invalid_cdp_message";
const BAD_URL: &str = "invalid_navigate_url";
const DENY_METHOD: &str = "browser_method_denied";
const DENY_SESS: &str = "unauthorized_cdp_session";
const DENY_CROSS: &str = "cross_session_denied";

fn fail(reason: &'static str, msg: &'static str) -> Result<(), DenyErr> {
    Err((reason, Cow::Borrowed(msg)))
}

fn map_fail(reason: &'static str, res: Result<(), &'static str>) -> Result<(), DenyErr> {
    res.map_err(|m| (reason, Cow::Borrowed(m)))
}

pub(super) async fn inspect_client_cdp_command(
    web: &WebPreviewManager,
    owner_id: &str,
    method: &str,
    val: &mut Value,
    page_target_id: &str,
    guard: &mut ProxyGuardState,
) -> Option<Value> {
    check_client_cdp_command(web, owner_id, method, val, page_target_id, guard)
        .await
        .err()
        .map(|(reason, msg)| cdp_error_response(val.get("id"), val.get("sessionId"), &msg, reason))
}

async fn check_client_cdp_command(
    web: &WebPreviewManager,
    owner_id: &str,
    method: &str,
    val: &mut Value,
    page_target_id: &str,
    guard: &mut ProxyGuardState,
) -> Result<(), DenyErr> {
    // 0. 拒绝客户端保留负值 id 或与在途追踪请求冲突的重复 id。
    if is_reserved_client_id(val) {
        return fail(BAD_MSG, "安全限制：CDP 请求 id 禁止使用保留负值区间");
    }
    if let Some(id_key) = cdp_id_key(val)
        && guard.has_pending_request_id(&id_key)
    {
        return fail(BAD_MSG, "安全限制：CDP 请求 id 与在途请求冲突，禁止复用");
    }

    // 1. 页面级 WS 硬边界：禁止顶层 sessionId 多路复用与任意 Target.*/Browser.* 调用。
    if !page_target_id.is_empty() {
        if has_top_level_session_id(val) {
            return fail(DENY_SESS, "安全限制：页面级连接禁止 sessionId 多路复用");
        }
        if method.starts_with("Target.") || method.starts_with("Browser.") {
            return fail(DENY_METHOD, "安全限制：页面级连接禁止调用 Target/Browser");
        }
    }

    // 2. 目标解析与跨会话归属校验。
    let (is_browser_global, resolved_tid) =
        match resolve_cdp_target_id(method, val, &guard.session_targets, page_target_id) {
            ResolvedTarget::UnknownSession => return fail(DENY_SESS, "安全限制：未授权 CDP 会话"),
            ResolvedTarget::BrowserGlobal => (true, None),
            ResolvedTarget::Target(tid) => (false, Some(tid.to_owned())),
        };
    if let Some(tid) = resolved_tid.as_deref() {
        if !web.is_target_strictly_owned_by(tid, owner_id) {
            return fail(DENY_CROSS, "安全限制：无权操作其他会话的浏览器标签");
        }
        guard.track_known_target(tid);
    }

    // 3. 全局危险方法/域封堵，以及页面 WS、flattened 会话与 BrowserGlobal 统一默认拒绝策略。
    if is_globally_forbidden_method(method) {
        return fail(DENY_METHOD, "安全限制：禁止调用危险或跨会话 CDP 方法");
    }
    if !page_target_id.is_empty() || has_top_level_session_id(val) {
        if !is_page_allowed_method(method, page_target_id.is_empty()) {
            return fail(DENY_METHOD, "安全限制：页级会话禁止调用非白名单 CDP 方法");
        }
    } else if (is_browser_global && !is_browser_global_allowed_method(method))
        || (!is_browser_global && !is_target_scoped_method(method))
    {
        return fail(DENY_METHOD, "安全限制：浏览器级连接仅允许白名单受控方法");
    }

    // 4. `browserContextId` 归属隔离校验。
    match extract_browser_context_id(method, val) {
        Err(msg) => return fail(BAD_MSG, msg),
        Ok(Some(ctx_id)) if !web.is_browser_context_owned_by(ctx_id, owner_id) => {
            return fail(DENY_CROSS, "安全限制：无权操作其他会话的浏览器上下文");
        }
        Ok(_) => {}
    }

    // 5. 逐方法参数校验、改写与配额登记。
    match method {
        "Target.setAutoAttach" => {
            if val.pointer("/params/flatten").and_then(Value::as_bool) != Some(true) {
                return fail(DENY_METHOD, "安全限制：setAutoAttach 仅允许 flatten=true");
            }
            if is_browser_global
                && let Some(params) = val.get_mut("params").and_then(Value::as_object_mut)
            {
                params.insert("waitForDebuggerOnStart".to_owned(), Value::Bool(false));
            }
        }
        "Browser.setDownloadBehavior" | "Page.setDownloadBehavior" => {
            let dir = web.data_dir().to_path_buf();
            let owner = owner_id.to_owned();
            let mut cloned = val.clone();
            let sanitized = tokio::task::spawn_blocking(move || {
                sanitize_download_behavior(&dir, &owner, &mut cloned).map(|()| cloned)
            })
            .await
            .map_err(|_| (DENY_METHOD, Cow::Borrowed("安全限制：校验下载目录失败")))?;
            *val = sanitized.map_err(|m| (DENY_METHOD, Cow::Borrowed(m)))?;
        }
        "DOM.setFileInputFiles" => {
            let raw_files =
                extract_file_input_paths(val).map_err(|m| (BAD_MSG, Cow::Borrowed(m)))?;
            if !raw_files.is_empty() {
                let (dir, owner) = (web.data_dir().to_path_buf(), owner_id.to_owned());
                let safe_files = tokio::task::spawn_blocking(move || {
                    validate_absolute_file_input_paths(&dir, &owner, &raw_files)
                })
                .await
                .map_err(|_| (DENY_METHOD, Cow::Borrowed("安全限制：校验上传文件路径失败")))?
                .map_err(|e| (DENY_METHOD, Cow::Owned(e.to_string())))?;
                if let Some(params) = val.get_mut("params").and_then(Value::as_object_mut) {
                    params.insert(
                        "files".to_owned(),
                        Value::Array(safe_files.into_iter().map(Value::String).collect()),
                    );
                }
            }
        }
        "Page.navigate" | "Fetch.continueRequest" | "Network.loadNetworkResource" => {
            let ports = collect_blocked_ports(web, guard);
            map_fail(
                BAD_URL,
                rewrite_checked_url(val, &ports, method != "Page.navigate", false),
            )?;
        }
        "Fetch.fulfillRequest" | "Fetch.continueResponse" => {
            let ports = collect_blocked_ports(web, guard);
            map_fail(BAD_URL, validate_fetch_response_headers(val, &ports))?;
        }
        "Target.attachToTarget" => {
            if val.pointer("/params/flatten").and_then(Value::as_bool) != Some(true) {
                return fail(DENY_METHOD, "安全限制：attachToTarget 仅允许 flatten=true");
            }
            if guard.session_targets.len() >= MAX_TRACKED_CDP_SESSIONS {
                guard.prune_unowned_sessions(web, owner_id);
            }
            if guard.session_targets.len() >= MAX_TRACKED_CDP_SESSIONS {
                return fail("cdp_session_limit", "已附着的 CDP 会话数达到上限");
            }
        }
        "Target.createBrowserContext" => {
            let Some(req_id) = cdp_id_key(val) else {
                return fail(BAD_MSG, "安全限制：createBrowserContext 缺少请求 id");
            };
            if guard.pending_create_context_ids.len() >= MAX_PENDING_CREATE_IDS {
                return fail("cdp_pending_create_limit", "并发创建上下文请求过多");
            }
            guard.pending_create_context_ids.insert(req_id);
        }
        "Target.disposeBrowserContext" => {
            if let Some(req_id) = cdp_id_key(val)
                && let Some(ctx_id) = json_str(val, "/params/browserContextId")
                && guard.pending_dispose_context_ids.len() < MAX_PENDING_CREATE_IDS
            {
                guard
                    .pending_dispose_context_ids
                    .insert(req_id, ctx_id.to_owned());
            }
        }
        "Target.createTarget" => {
            let Some(req_id) = cdp_id_key(val) else {
                return fail(BAD_MSG, "安全限制：createTarget 缺少请求 id");
            };
            let ports = collect_blocked_ports(web, guard);
            map_fail(BAD_URL, rewrite_checked_url(val, &ports, true, true))?;
            if guard.pending_create_ids.len() >= MAX_PENDING_CREATE_IDS {
                return fail("cdp_pending_create_limit", "并发创建标签页请求过多");
            }
            web.enforce_ai_tab_quota(owner_id).await;
            guard.pending_create_ids.insert(req_id);
        }
        _ => {}
    }
    Ok(())
}

fn collect_blocked_ports(web: &WebPreviewManager, guard: &ProxyGuardState) -> Vec<u16> {
    let mut ports = web.blocked_loopback_ports();
    for &port in &guard.blocked_ports {
        if port > 0 && !ports.contains(&port) {
            ports.push(port);
        }
    }
    ports
}

fn rewrite_checked_url(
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

/// 校验 `Fetch.fulfillRequest` / `Fetch.continueResponse` 响应头中的 `Location` / `Refresh` 重定向目标，阻断 SSRF 与 CRLF 走私。
fn validate_fetch_response_headers(val: &Value, blocked_ports: &[u16]) -> Result<(), &'static str> {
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

fn extract_refresh_url(raw: &str) -> Option<&str> {
    let mut s = raw.trim_ascii_start();
    if s.as_bytes()
        .first()
        .is_some_and(|b| b.is_ascii_digit() || *b == b'.')
    {
        s = &s[s
            .find(|c: char| c == ';' || c == ',' || c.is_ascii_whitespace())
            .unwrap_or(s.len())..];
    }
    s = s.trim_ascii_start();
    if let Some(rest) = s.strip_prefix(';').or_else(|| s.strip_prefix(',')) {
        s = rest.trim_ascii_start();
    }
    if s.len() >= 3
        && s[..3].eq_ignore_ascii_case("url")
        && let Some(rest) = s[3..].trim_ascii_start().strip_prefix('=')
    {
        s = rest.trim_ascii_start();
    }
    if let Some(q) = s.bytes().next().filter(|&b| b == b'\'' || b == b'"') {
        s = s[1..].split(q as char).next().unwrap_or(&s[1..]);
    }
    let target = s.trim();
    (!target.is_empty()).then_some(target)
}

fn is_owned_tid(web: &WebPreviewManager, owner_id: &str, tid: Option<&str>) -> bool {
    tid.is_some_and(|t| !t.is_empty() && web.is_target_strictly_owned_by(t, owner_id))
}

fn ensure_owned_or_inherited(web: &WebPreviewManager, owner_id: &str, info: &Value) -> bool {
    let Some(tid) = json_str(info, "/targetId") else {
        return false;
    };
    web.is_target_strictly_owned_by(tid, owner_id)
        || json_str(info, "/openerId")
            .is_some_and(|op| web.try_inherit_tab_owner(tid, op, owner_id))
        || json_str(info, "/browserContextId")
            .is_some_and(|ctx| web.try_inherit_tab_owner_by_context(tid, ctx, owner_id))
}

pub(super) fn filter_upstream_cdp_message(
    web: &WebPreviewManager,
    owner_id: &str,
    mut val: Value,
    guard: &mut ProxyGuardState,
) -> UpstreamAction {
    if val.get("method").is_none() {
        if val
            .get("id")
            .and_then(Value::as_i64)
            .is_some_and(|id| guard.take_internal_id(id))
        {
            return UpstreamAction::Drop;
        }
        if let Some(id_key) = cdp_id_key(&val) {
            if guard.pending_create_ids.remove(&id_key) {
                return handle_create_target_response(web, owner_id, val, guard);
            }
            if guard.pending_create_context_ids.remove(&id_key) {
                if let Some(ctx_id) = json_str(&val, "/result/browserContextId") {
                    web.record_browser_context_owner(ctx_id, owner_id);
                }
                return UpstreamAction::Forward;
            }
            if let Some(ctx_id) = guard.pending_dispose_context_ids.remove(&id_key) {
                if val.get("error").is_none() {
                    web.remove_browser_context(&ctx_id);
                }
                return UpstreamAction::Forward;
            }
        }
    }
    if let Some(infos) = val
        .pointer_mut("/result/targetInfos")
        .and_then(Value::as_array_mut)
    {
        infos.retain(|info| {
            let tid = json_str(info, "/targetId");
            let owned = is_owned_tid(web, owner_id, tid);
            if owned && let Some(t) = tid {
                guard.track_known_target(t);
            }
            owned
        });
        return UpstreamAction::Rewrite(val);
    }
    if let Some(ctxs) = val
        .pointer_mut("/result/browserContextIds")
        .and_then(Value::as_array_mut)
    {
        ctxs.retain(|c| {
            c.as_str()
                .is_some_and(|id| web.is_browser_context_owned_by(id, owner_id))
        });
        return UpstreamAction::Rewrite(val);
    }
    if let Some(top_sid) = val.get("sessionId").and_then(Value::as_str)
        && !guard.is_authorized_top_session_for_event(top_sid, &val)
    {
        return UpstreamAction::Drop;
    }
    let Some(method) = val.get("method").and_then(Value::as_str) else {
        return UpstreamAction::Forward;
    };
    match method {
        "Target.targetCreated" | "Target.targetInfoChanged" => {
            let info = val.pointer("/params/targetInfo");
            let tid = info.and_then(|i| json_str(i, "/targetId"));
            let owned = if method == "Target.targetCreated" {
                info.is_some_and(|i| ensure_owned_or_inherited(web, owner_id, i))
            } else {
                is_owned_tid(web, owner_id, tid)
            };
            if owned {
                if let Some(t) = tid {
                    guard.track_known_target(t);
                }
                UpstreamAction::Forward
            } else {
                maybe_defer_create_event(guard, val).unwrap_or(UpstreamAction::Drop)
            }
        }
        "Target.attachedToTarget" => filter_attached_to_target(web, owner_id, &val, guard, true),
        "Target.detachedFromTarget" => {
            let top_sid = val.get("sessionId").and_then(Value::as_str);
            let Some(sid) = json_str(&val, "/params/sessionId") else {
                return UpstreamAction::Drop;
            };
            if guard.take_detached_session(top_sid, sid) {
                UpstreamAction::Forward
            } else {
                if top_sid.is_none() && !guard.pending_create_ids.is_empty() {
                    guard.deferred_detached.insert(sid.to_owned(), ());
                }
                UpstreamAction::Drop
            }
        }
        "Target.targetDestroyed" => {
            let tid = json_str(&val, "/params/targetId");
            let was_known = tid.is_some_and(|t| {
                let had = guard.mark_destroyed_target_sessions(t);
                guard.known_targets.remove(t).is_some() || had
            });
            if was_known || is_owned_tid(web, owner_id, tid) {
                UpstreamAction::Forward
            } else {
                if !guard.pending_create_ids.is_empty()
                    && let Some(t) = tid
                {
                    guard.deferred_destroyed.insert(t.to_owned(), val);
                }
                UpstreamAction::Drop
            }
        }
        _ => UpstreamAction::Forward,
    }
}

fn handle_create_target_response(
    web: &WebPreviewManager,
    owner_id: &str,
    val: Value,
    guard: &mut ProxyGuardState,
) -> UpstreamAction {
    let created_tid = json_str(&val, "/result/targetId").map(str::to_owned);
    let destroyed_ev = created_tid
        .as_deref()
        .and_then(|tid| guard.deferred_destroyed.remove(tid));
    let target_alive = destroyed_ev.is_none();
    if target_alive && let Some(tid) = created_tid.as_deref() {
        web.record_ai_tab_owner(tid, owner_id);
        guard.track_known_target(tid);
    }
    let mut to_client = Vec::new();
    let mut to_upstream = Vec::new();
    let mut remaining = VecDeque::new();
    let drain_all = guard.pending_create_ids.is_empty();
    while let Some((tid, ev)) = guard.deferred_create_events.pop_front() {
        if created_tid.as_deref() == Some(tid.as_str()) {
            let ev_sid = json_str(&ev, "/params/sessionId");
            if !target_alive {
                if let Some(sid) = ev_sid {
                    guard.deferred_detached.remove(sid);
                }
                continue;
            }
            match ev.get("method").and_then(Value::as_str) {
                Some("Target.attachedToTarget")
                    if !ev_sid.is_some_and(|s| guard.deferred_detached.remove(s).is_some()) =>
                {
                    match filter_attached_to_target(web, owner_id, &ev, guard, false) {
                        UpstreamAction::Forward => to_client.push(ev),
                        UpstreamAction::DropAndSendUpstream(cmds) => to_upstream.extend(cmds),
                        _ => {}
                    }
                }
                Some("Target.targetCreated" | "Target.targetInfoChanged") => to_client.push(ev),
                _ => {}
            }
        } else if drain_all {
            if !guard.is_deferred_dead(&tid, &ev) {
                collect_drop_cmds(&ev, guard, &mut to_upstream);
            }
        } else {
            remaining.push_back((tid, ev));
        }
    }
    guard.deferred_create_events = remaining;
    if drain_all {
        guard.deferred_destroyed.clear();
        guard.deferred_detached.clear();
    }
    if to_client.is_empty() && to_upstream.is_empty() && destroyed_ev.is_none() {
        return UpstreamAction::Forward;
    }
    to_client.push(val);
    to_client.extend(destroyed_ev);
    UpstreamAction::ForwardMany {
        to_client,
        to_upstream,
    }
}

fn filter_attached_to_target(
    web: &WebPreviewManager,
    owner_id: &str,
    val: &Value,
    guard: &mut ProxyGuardState,
    allow_defer: bool,
) -> UpstreamAction {
    let Some(sid) = json_str(val, "/params/sessionId") else {
        return UpstreamAction::Drop;
    };
    let (Some(info), Some(tid)) = (
        val.pointer("/params/targetInfo"),
        json_str(val, "/params/targetInfo/targetId"),
    ) else {
        return drop_attached_target(val, sid, guard);
    };
    let target_type = info.get("type").and_then(Value::as_str).unwrap_or("");
    let parent_sid = val.get("sessionId").and_then(Value::as_str);
    let mapped_tid = if let Some(parent) = parent_sid
        && matches!(target_type, "iframe" | "worker")
        && let Some(parent_tid) = guard.session_targets.get(parent)
        && web.is_target_strictly_owned_by(parent_tid, owner_id)
    {
        parent_tid.clone()
    } else if ensure_owned_or_inherited(web, owner_id, info) {
        tid.to_owned()
    } else if allow_defer && let Some(deferred) = maybe_defer_create_event(guard, val.clone()) {
        return deferred;
    } else {
        return drop_attached_target(val, sid, guard);
    };
    if guard.session_targets.len() >= MAX_TRACKED_CDP_SESSIONS {
        guard.prune_unowned_sessions(web, owner_id);
    }
    if guard.session_targets.len() < MAX_TRACKED_CDP_SESSIONS {
        guard.track_known_target(&mapped_tid);
        guard.track_known_target(tid);
        guard.record_attached_session(sid, mapped_tid, parent_sid);
        UpstreamAction::Forward
    } else {
        drop_attached_target(val, sid, guard)
    }
}

#[cfg(test)]
#[path = "web_proxy_guard_tests.rs"]
mod guard_tests;

#[cfg(test)]
#[path = "web_proxy_guard_r2_tests.rs"]
mod guard_r2_tests;
