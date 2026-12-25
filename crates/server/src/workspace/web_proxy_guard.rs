//! 回环 CDP 代理的指令鉴权、URL/下载目录校验与会话映射追踪。

use std::collections::VecDeque;

use serde_json::Value;

use crate::workspace::web::WebPreviewManager;
use crate::workspace::web_control::cdp_error_response;
use crate::workspace::web_dialog::validate_absolute_file_input_paths;

#[path = "web_proxy_policy.rs"]
mod policy;
pub(super) use policy::{
    MAX_PENDING_CREATE_IDS, MAX_TRACKED_CDP_SESSIONS, ProxyGuardState, ResolvedTarget,
    UpstreamAction, resolve_cdp_target_id,
};
use policy::{
    cdp_id_key, collect_blocked_ports, collect_drop_cmds, drop_attached_target,
    extract_browser_context_id, extract_file_input_paths, has_top_level_session_id,
    is_browser_global_allowed_method, is_globally_forbidden_method, is_page_forbidden_method,
    is_reserved_client_id, maybe_defer_create_event, rewrite_checked_url,
    sanitize_download_behavior,
};

pub(super) async fn inspect_client_cdp_command(
    web: &WebPreviewManager,
    owner_id: &str,
    method: &str,
    val: &mut Value,
    page_target_id: &str,
    guard: &mut ProxyGuardState,
) -> Option<Value> {
    let deny = |val: &Value, msg: &str, reason: &str| {
        Some(cdp_error_response(
            val.get("id"),
            val.get("sessionId"),
            msg,
            reason,
        ))
    };

    // 0. 拒绝客户端使用保留负值请求 id，防止与代理内部控制帧碰撞。
    if is_reserved_client_id(val) {
        return deny(
            val,
            "安全限制：CDP 请求 id 禁止使用保留负值区间",
            "invalid_cdp_message",
        );
    }

    // 1. 页面级 WS 硬边界：禁止顶层 sessionId 多路复用与任意 Target.*/Browser.* 调用。
    if !page_target_id.is_empty() {
        if has_top_level_session_id(val) {
            return deny(
                val,
                "安全限制：页面级 CDP 连接禁止使用 sessionId 多路复用",
                "unauthorized_cdp_session",
            );
        }
        if method.starts_with("Target.") || method.starts_with("Browser.") {
            return deny(
                val,
                "安全限制：页面级 CDP 连接禁止调用 Target/Browser 域方法",
                "browser_method_denied",
            );
        }
    }

    // 2. 目标解析与跨会话归属校验。
    let (is_browser_global, resolved_tid) =
        match resolve_cdp_target_id(method, val, &guard.session_targets, page_target_id) {
            ResolvedTarget::UnknownSession => {
                return deny(
                    val,
                    "安全限制：未知或未授权的 CDP 会话",
                    "unauthorized_cdp_session",
                );
            }
            ResolvedTarget::BrowserGlobal => (true, None),
            ResolvedTarget::Target(tid) => (false, Some(tid.to_owned())),
        };
    if let Some(tid) = resolved_tid.as_deref() {
        if !web.is_target_strictly_owned_by(tid, owner_id) {
            return deny(
                val,
                "安全限制：无权操作其他会话的浏览器标签",
                "cross_session_denied",
            );
        }
        guard.track_known_target(tid);
    }

    // 3. 全局危险方法封堵、页级 Cookie 封堵、flattened 页会话约束与 BrowserGlobal 默认拒绝白名单。
    if is_globally_forbidden_method(method) {
        return deny(
            val,
            "安全限制：禁止调用危险或跨会话 CDP 方法",
            "browser_method_denied",
        );
    }
    if !is_browser_global && is_page_forbidden_method(method) {
        return deny(
            val,
            "安全限制：页级会话禁止调用全量 Cookie 或已废弃的请求拦截改写方法",
            "browser_method_denied",
        );
    }
    if page_target_id.is_empty() && has_top_level_session_id(val) {
        if method.starts_with("Browser.")
            || (method.starts_with("Target.") && method != "Target.setAutoAttach")
        {
            return deny(
                val,
                "安全限制：页内多路复用会话禁止调用该 Target/Browser 方法",
                "browser_method_denied",
            );
        }
    } else if is_browser_global && !is_browser_global_allowed_method(method) {
        return deny(
            val,
            "安全限制：浏览器级连接仅允许白名单内的受控 CDP 方法",
            "browser_method_denied",
        );
    }

    // 4. `browserContextId` 归属隔离校验：跨会话操作隔离上下文一律拒绝。
    match extract_browser_context_id(method, val) {
        Err(msg) => return deny(val, msg, "invalid_cdp_message"),
        Ok(Some(ctx_id)) if !web.is_browser_context_owned_by(ctx_id, owner_id) => {
            return deny(
                val,
                "安全限制：无权操作其他会话的浏览器上下文",
                "cross_session_denied",
            );
        }
        Ok(_) => {}
    }

    // 5. 逐方法参数校验、改写与配额登记。
    match method {
        "Target.setAutoAttach" => {
            if val.pointer("/params/flatten").and_then(Value::as_bool) != Some(true) {
                return deny(
                    val,
                    "安全限制：Target.setAutoAttach 仅允许 flatten=true 模式",
                    "browser_method_denied",
                );
            }
            // BrowserGlobal 级强制关闭 waitForDebuggerOnStart，避免跨会话暂停/提前唤醒新页。
            if is_browser_global
                && let Some(params) = val.get_mut("params").and_then(Value::as_object_mut)
            {
                params.insert("waitForDebuggerOnStart".to_owned(), Value::Bool(false));
            }
        }
        "Browser.setDownloadBehavior" | "Page.setDownloadBehavior" => {
            let data_dir = web.data_dir().to_path_buf();
            let owner = owner_id.to_owned();
            let mut cloned = val.clone();
            let sanitized = tokio::task::spawn_blocking(move || {
                sanitize_download_behavior(&data_dir, &owner, &mut cloned).map(|()| cloned)
            })
            .await;
            match sanitized {
                Ok(Ok(updated)) => *val = updated,
                Ok(Err(msg)) => return deny(val, msg, "browser_method_denied"),
                Err(_) => return deny(val, "安全限制：校验下载目录失败", "browser_method_denied"),
            }
        }
        "DOM.setFileInputFiles" => {
            let raw_files = match extract_file_input_paths(val) {
                Ok(files) => files,
                Err(msg) => return deny(val, msg, "invalid_cdp_message"),
            };
            if !raw_files.is_empty() {
                let data_dir = web.data_dir().to_path_buf();
                let owner = owner_id.to_owned();
                let validated = tokio::task::spawn_blocking(move || {
                    validate_absolute_file_input_paths(&data_dir, &owner, &raw_files)
                })
                .await;
                let safe_files = match validated {
                    Ok(Ok(files)) => files,
                    Ok(Err(err)) => return deny(val, &err.to_string(), "browser_method_denied"),
                    Err(_) => {
                        return deny(
                            val,
                            "安全限制：校验上传文件路径失败",
                            "browser_method_denied",
                        );
                    }
                };
                if let Some(params) = val.get_mut("params").and_then(Value::as_object_mut) {
                    params.insert(
                        "files".to_owned(),
                        Value::Array(safe_files.into_iter().map(Value::String).collect()),
                    );
                }
            }
        }
        "Page.navigate" => {
            let blocked_ports = collect_blocked_ports(web, guard);
            if let Err(msg) = rewrite_checked_url(val, &blocked_ports, false, false) {
                return deny(val, msg, "invalid_navigate_url");
            }
        }
        "Fetch.continueRequest" => {
            let blocked_ports = collect_blocked_ports(web, guard);
            if let Err(msg) = rewrite_checked_url(val, &blocked_ports, true, false) {
                return deny(val, msg, "invalid_navigate_url");
            }
        }
        "Target.attachToTarget" => {
            if val.pointer("/params/flatten").and_then(Value::as_bool) != Some(true) {
                return deny(
                    val,
                    "安全限制：Target.attachToTarget 仅允许 flatten=true 模式",
                    "browser_method_denied",
                );
            }
            if guard.session_targets.len() >= MAX_TRACKED_CDP_SESSIONS {
                guard
                    .session_targets
                    .retain(|_, tid| web.is_target_strictly_owned_by(tid, owner_id));
            }
            if guard.session_targets.len() >= MAX_TRACKED_CDP_SESSIONS {
                return deny(val, "已附着的 CDP 会话数达到上限", "cdp_session_limit");
            }
        }
        "Target.createBrowserContext" => {
            let Some(req_id) = cdp_id_key(val) else {
                return deny(
                    val,
                    "安全限制：Target.createBrowserContext 必须携带非空请求 id",
                    "invalid_cdp_message",
                );
            };
            if guard.pending_create_context_ids.len() >= MAX_PENDING_CREATE_IDS {
                return deny(
                    val,
                    "并发创建浏览器上下文请求过多，请稍后重试",
                    "cdp_pending_create_limit",
                );
            }
            guard.pending_create_context_ids.insert(req_id);
        }
        "Target.disposeBrowserContext" => {
            if let Some(req_id) = cdp_id_key(val)
                && let Some(ctx_id) = val
                    .pointer("/params/browserContextId")
                    .and_then(Value::as_str)
                && guard.pending_dispose_context_ids.len() < MAX_PENDING_CREATE_IDS
            {
                guard
                    .pending_dispose_context_ids
                    .insert(req_id, ctx_id.to_owned());
            }
        }
        "Target.createTarget" => {
            let Some(req_id) = cdp_id_key(val) else {
                return deny(
                    val,
                    "安全限制：Target.createTarget 必须携带非空请求 id",
                    "invalid_cdp_message",
                );
            };
            let blocked_ports = collect_blocked_ports(web, guard);
            if let Err(msg) = rewrite_checked_url(val, &blocked_ports, true, true) {
                return deny(val, msg, "invalid_navigate_url");
            }
            if guard.pending_create_ids.len() >= MAX_PENDING_CREATE_IDS {
                return deny(
                    val,
                    "并发创建标签页请求过多，请稍后重试",
                    "cdp_pending_create_limit",
                );
            }
            web.enforce_ai_tab_quota(owner_id).await;
            guard.pending_create_ids.insert(req_id);
        }
        _ => {}
    }
    None
}

fn forward_if(allow: bool) -> UpstreamAction {
    if allow {
        UpstreamAction::Forward
    } else {
        UpstreamAction::Drop
    }
}

fn is_owned_tid(web: &WebPreviewManager, owner_id: &str, tid: Option<&str>) -> bool {
    tid.is_some_and(|t| !t.is_empty() && web.is_target_strictly_owned_by(t, owner_id))
}

fn ensure_owned_or_inherited(web: &WebPreviewManager, owner_id: &str, target_info: &Value) -> bool {
    let Some(tid) = target_info
        .get("targetId")
        .and_then(Value::as_str)
        .filter(|t| !t.is_empty())
    else {
        return false;
    };
    web.is_target_strictly_owned_by(tid, owner_id)
        || target_info
            .get("openerId")
            .and_then(Value::as_str)
            .is_some_and(|opener| web.try_inherit_tab_owner(tid, opener, owner_id))
        || target_info
            .get("browserContextId")
            .and_then(Value::as_str)
            .is_some_and(|ctx_id| web.try_inherit_tab_owner_by_context(tid, ctx_id, owner_id))
}

pub(super) fn filter_upstream_cdp_message(
    web: &WebPreviewManager,
    owner_id: &str,
    mut val: Value,
    guard: &mut ProxyGuardState,
) -> UpstreamAction {
    // 吞掉代理内部代发控制帧（如 Runtime.runIfWaitingForDebugger / Target.detachFromTarget）的响应。
    if val.get("method").is_none()
        && let Some(id) = val.get("id").and_then(Value::as_i64)
        && guard.take_internal_id(id)
    {
        return UpstreamAction::Drop;
    }
    // 仅通过根连接的响应登记新标签页与隔离浏览器上下文归属。
    if val.get("method").is_none()
        && let Some(id_key) = cdp_id_key(&val)
    {
        if guard.pending_create_ids.remove(&id_key) {
            return handle_create_target_response(web, owner_id, val, guard);
        }
        if guard.pending_create_context_ids.remove(&id_key) {
            if let Some(ctx_id) = val
                .pointer("/result/browserContextId")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
            {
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
    // 过滤 Target.getTargets 响应中的 result.targetInfos，绝不泄露其他会话标签，并登记本连接已知目标。
    if let Some(infos) = val
        .pointer_mut("/result/targetInfos")
        .and_then(Value::as_array_mut)
    {
        infos.retain(|info| {
            let tid = info.get("targetId").and_then(Value::as_str);
            let owned = is_owned_tid(web, owner_id, tid);
            if owned && let Some(t) = tid {
                guard.track_known_target(t);
            }
            owned
        });
        return UpstreamAction::Rewrite(val);
    }
    // 过滤 Target.getBrowserContexts 响应中的 result.browserContextIds，仅暴露本会话拥有的隔离上下文。
    if let Some(ctxs) = val
        .pointer_mut("/result/browserContextIds")
        .and_then(Value::as_array_mut)
    {
        ctxs.retain(|cid| {
            cid.as_str()
                .is_some_and(|id| web.is_browser_context_owned_by(id, owner_id))
        });
        return UpstreamAction::Rewrite(val);
    }
    // 丢弃携带未知顶层 sessionId 的上游事件/响应，杜绝未授权会话事件泄漏（放行刚销毁父会话的解绑收尾通知）。
    if let Some(top_sid) = val.get("sessionId").and_then(Value::as_str) {
        let allowed_sid = guard.session_targets.contains_key(top_sid)
            || (val.get("method").and_then(Value::as_str) == Some("Target.detachedFromTarget")
                && guard.has_pending_detach_sid(top_sid));
        if !allowed_sid {
            return UpstreamAction::Drop;
        }
    }
    let Some(method) = val.get("method").and_then(Value::as_str) else {
        return UpstreamAction::Forward;
    };
    match method {
        "Target.targetCreated" => {
            if let Some(info) = val.pointer("/params/targetInfo")
                && ensure_owned_or_inherited(web, owner_id, info)
            {
                if let Some(tid) = info.get("targetId").and_then(Value::as_str) {
                    guard.track_known_target(tid);
                }
                UpstreamAction::Forward
            } else {
                maybe_defer_create_event(guard, val).unwrap_or(UpstreamAction::Drop)
            }
        }
        "Target.targetInfoChanged" => {
            let tid = val
                .pointer("/params/targetInfo/targetId")
                .and_then(Value::as_str);
            if is_owned_tid(web, owner_id, tid) {
                if let Some(t) = tid {
                    guard.track_known_target(t);
                }
                UpstreamAction::Forward
            } else {
                maybe_defer_create_event(guard, val).unwrap_or(UpstreamAction::Drop)
            }
        }
        "Target.attachedToTarget" => filter_attached_to_target(web, owner_id, &val, guard, true),
        "Target.detachedFromTarget" => forward_if(
            val.pointer("/params/sessionId")
                .and_then(Value::as_str)
                .is_some_and(|sid| {
                    guard.session_targets.remove(sid).is_some()
                        || guard.take_pending_detach_sid(sid)
                }),
        ),
        "Target.targetDestroyed" => {
            let tid = val.pointer("/params/targetId").and_then(Value::as_str);
            let was_known = tid.is_some_and(|t| {
                let had_sessions = guard.mark_destroyed_target_sessions(t);
                guard.remove_known_target(t) || had_sessions
            });
            forward_if(was_known || is_owned_tid(web, owner_id, tid))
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
    let created_tid = val
        .pointer("/result/targetId")
        .and_then(Value::as_str)
        .filter(|t| !t.is_empty())
        .map(str::to_owned);
    if let Some(tid) = created_tid.as_deref() {
        web.record_ai_tab_owner(tid, owner_id);
        guard.track_known_target(tid);
    }
    if guard.deferred_create_events.is_empty() {
        return UpstreamAction::Forward;
    }
    let mut to_client = Vec::new();
    let mut to_upstream = Vec::new();
    let mut remaining = VecDeque::new();
    let drain_all = guard.pending_create_ids.is_empty();
    while let Some((tid, ev)) = guard.deferred_create_events.pop_front() {
        if created_tid.as_deref() == Some(tid.as_str()) {
            match ev.get("method").and_then(Value::as_str) {
                Some("Target.attachedToTarget") => {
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
            collect_drop_cmds(&ev, guard, &mut to_upstream);
        } else {
            remaining.push_back((tid, ev));
        }
    }
    guard.deferred_create_events = remaining;
    if to_client.is_empty() && to_upstream.is_empty() {
        return UpstreamAction::Forward;
    }
    to_client.push(val);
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
    let Some(sid) = val
        .pointer("/params/sessionId")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
    else {
        return UpstreamAction::Drop;
    };
    let Some(info) = val.pointer("/params/targetInfo") else {
        return drop_attached_target(val, sid, guard);
    };
    let Some(tid) = info
        .get("targetId")
        .and_then(Value::as_str)
        .filter(|t| !t.is_empty())
    else {
        return drop_attached_target(val, sid, guard);
    };
    let target_type = info.get("type").and_then(Value::as_str).unwrap_or("");
    // 严格白名单：仅允许自有父页附着同页 iframe/worker，阻断共享 service_worker/shared_worker/tab 等。
    let mapped_tid = if let Some(parent_sid) = val.get("sessionId").and_then(Value::as_str)
        && matches!(target_type, "iframe" | "worker")
        && let Some(parent_tid) = guard.session_targets.get(parent_sid)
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
        guard
            .session_targets
            .retain(|_, t| web.is_target_strictly_owned_by(t, owner_id));
    }
    if guard.session_targets.len() < MAX_TRACKED_CDP_SESSIONS {
        guard.track_known_target(&mapped_tid);
        guard.track_known_target(tid);
        guard.session_targets.insert(sid.to_owned(), mapped_tid);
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
