//! 回环 CDP 代理的指令鉴权、人机锁拦截、URL 校验与会话映射追踪。

use std::collections::{HashMap, HashSet};

use serde_json::{Value, json};

use crate::workspace::web::WebPreviewManager;
use crate::workspace::web_control::{human_lock_error_response, is_cdp_write_method};
use crate::workspace::web_http::validate_cdp_navigate_url;

pub(super) const MAX_TRACKED_CDP_SESSIONS: usize = 256;
pub(super) const MAX_PENDING_CREATE_IDS: usize = 64;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum ResolvedTarget<'a> {
    Target(&'a str),
    BrowserGlobal,
    UnknownSession,
}

fn cdp_proxy_error(
    id: Option<&Value>,
    session_id: Option<&Value>,
    message: &str,
    reason: &str,
) -> Value {
    let mut err = json!({
        "id": id.cloned().unwrap_or(Value::Null),
        "error": {
            "code": -32000,
            "message": message,
            "data": { "reason": reason }
        }
    });
    if let Some(sid) = session_id {
        err["sessionId"] = sid.clone();
    }
    err
}

pub(super) enum UpstreamAction {
    Forward,
    Rewrite(Value),
    Drop,
}

fn is_forbidden_cdp_method(method: &str) -> bool {
    matches!(
        method,
        "Target.sendMessageToTarget"
            | "Target.setAutoAttach"
            | "Target.disposeBrowserContext"
            | "Browser.setDownloadBehavior"
    )
}

fn cdp_id_key(val: &Value) -> Option<String> {
    let id = val.get("id")?;
    if id.is_null() {
        return None;
    }
    serde_json::to_string(id).ok()
}

pub(super) async fn inspect_client_cdp_command(
    web: &WebPreviewManager,
    owner_id: &str,
    method: &str,
    val: &Value,
    page_target_id: &str,
    session_targets: &mut HashMap<String, String>,
    pending_create_ids: &mut HashSet<String>,
) -> Option<Value> {
    if is_forbidden_cdp_method(method) {
        return Some(cdp_proxy_error(
            val.get("id"),
            val.get("sessionId"),
            "安全限制：禁止调用危险或透传型浏览器 CDP 方法",
            "browser_method_denied",
        ));
    }
    let resolved = resolve_cdp_target_id(method, val, session_targets, page_target_id);
    if matches!(resolved, ResolvedTarget::UnknownSession) {
        return Some(cdp_proxy_error(
            val.get("id"),
            val.get("sessionId"),
            "安全限制：未知或未授权的 CDP 会话",
            "unauthorized_cdp_session",
        ));
    }
    if let ResolvedTarget::Target(tid) = resolved
        && !web.is_target_strictly_owned_by(tid, owner_id)
    {
        return Some(cdp_proxy_error(
            val.get("id"),
            val.get("sessionId"),
            "安全限制：无权操作其他会话的浏览器标签",
            "cross_session_denied",
        ));
    }
    if should_block_for_human_lock(web, owner_id, method, resolved).await {
        return Some(human_lock_error_response(
            val.get("id"),
            val.get("sessionId"),
        ));
    }
    if method == "Browser.close" {
        return Some(cdp_proxy_error(
            val.get("id"),
            val.get("sessionId"),
            "安全限制：禁止通过 CDP 代理直接关闭共享浏览器",
            "browser_method_denied",
        ));
    }
    if method == "Page.navigate" {
        let ok = val
            .pointer("/params/url")
            .and_then(Value::as_str)
            .is_some_and(|u| validate_cdp_navigate_url(u).is_ok());
        if !ok {
            return Some(cdp_proxy_error(
                val.get("id"),
                val.get("sessionId"),
                "安全限制：仅允许导航到 http:// 或 https:// 网址",
                "invalid_navigate_url",
            ));
        }
    }
    if method == "Target.attachToTarget" {
        if session_targets.len() >= MAX_TRACKED_CDP_SESSIONS {
            session_targets.retain(|_, tid| web.is_target_strictly_owned_by(tid, owner_id));
        }
        if session_targets.len() >= MAX_TRACKED_CDP_SESSIONS {
            return Some(cdp_proxy_error(
                val.get("id"),
                val.get("sessionId"),
                "已附着的 CDP 会话数达到上限",
                "cdp_session_limit",
            ));
        }
    }
    if method == "Target.createTarget" {
        if let Some(url) = val.pointer("/params/url").and_then(Value::as_str) {
            let trimmed = url.trim();
            if !trimmed.is_empty()
                && trimmed != "about:blank"
                && validate_cdp_navigate_url(trimmed).is_err()
            {
                return Some(cdp_proxy_error(
                    val.get("id"),
                    val.get("sessionId"),
                    "安全限制：仅允许打开 http://、https:// 或 about:blank 网址",
                    "invalid_navigate_url",
                ));
            }
        }
        if pending_create_ids.len() >= MAX_PENDING_CREATE_IDS {
            return Some(cdp_proxy_error(
                val.get("id"),
                val.get("sessionId"),
                "并发创建标签页请求过多，请稍后重试",
                "cdp_pending_create_limit",
            ));
        }
        web.enforce_ai_tab_quota(owner_id).await;
        if let Some(req_id) = cdp_id_key(val) {
            pending_create_ids.insert(req_id);
        }
    }
    None
}

pub(super) fn resolve_cdp_target_id<'a>(
    method: &str,
    val: &'a Value,
    session_targets: &'a HashMap<String, String>,
    page_target_id: &'a str,
) -> ResolvedTarget<'a> {
    if !page_target_id.is_empty() {
        return ResolvedTarget::Target(page_target_id);
    }
    if let Some(sid) = val.get("sessionId").and_then(Value::as_str) {
        return match session_targets.get(sid) {
            Some(tid) => ResolvedTarget::Target(tid.as_str()),
            None => ResolvedTarget::UnknownSession,
        };
    }
    if method.starts_with("Target.")
        && let Some(tid) = val.pointer("/params/targetId").and_then(Value::as_str)
        && !tid.is_empty()
    {
        return ResolvedTarget::Target(tid);
    }
    ResolvedTarget::BrowserGlobal
}

async fn should_block_for_human_lock(
    web: &WebPreviewManager,
    owner_id: &str,
    method: &str,
    resolved: ResolvedTarget<'_>,
) -> bool {
    if !is_cdp_write_method(method) {
        return false;
    }
    if web.is_human_locked(owner_id) {
        return true;
    }
    if !web.has_any_human_lock() {
        return false;
    }
    match resolved {
        ResolvedTarget::UnknownSession | ResolvedTarget::BrowserGlobal => true,
        ResolvedTarget::Target(tid) => {
            method == "Browser.close" || web.is_target_human_locked(tid).await
        }
    }
}

pub(super) fn filter_upstream_cdp_message(
    web: &WebPreviewManager,
    owner_id: &str,
    mut val: Value,
    session_targets: &mut HashMap<String, String>,
    pending_create_ids: &mut HashSet<String>,
) -> UpstreamAction {
    // 仅通过 Target.createTarget 响应中的 result.targetId 精确登记归属，禁止盲认领。
    if let Some(id_key) = cdp_id_key(&val)
        && pending_create_ids.remove(&id_key)
        && let Some(tid) = val.pointer("/result/targetId").and_then(Value::as_str)
        && !tid.is_empty()
    {
        web.record_ai_tab_owner(tid, owner_id);
    }

    // 过滤 Target.getTargets 响应中的 result.targetInfos，绝不泄露其他会话标签。
    if let Some(infos) = val
        .pointer_mut("/result/targetInfos")
        .and_then(Value::as_array_mut)
    {
        infos.retain(|info| {
            info.get("targetId")
                .and_then(Value::as_str)
                .is_some_and(|tid| {
                    !tid.is_empty() && web.is_target_strictly_owned_by(tid, owner_id)
                })
        });
        return UpstreamAction::Rewrite(val);
    }

    let Some(method) = val.get("method").and_then(Value::as_str) else {
        return UpstreamAction::Forward;
    };
    match method {
        "Target.targetCreated" | "Target.targetInfoChanged" => {
            let owned = val
                .pointer("/params/targetInfo/targetId")
                .and_then(Value::as_str)
                .is_some_and(|tid| {
                    !tid.is_empty() && web.is_target_strictly_owned_by(tid, owner_id)
                });
            if owned {
                UpstreamAction::Forward
            } else {
                UpstreamAction::Drop
            }
        }
        "Target.attachedToTarget" => {
            let Some(sid) = val.pointer("/params/sessionId").and_then(Value::as_str) else {
                return UpstreamAction::Drop;
            };
            let Some(tid) = val
                .pointer("/params/targetInfo/targetId")
                .and_then(Value::as_str)
            else {
                return UpstreamAction::Drop;
            };
            if sid.is_empty() || tid.is_empty() || !web.is_target_strictly_owned_by(tid, owner_id) {
                return UpstreamAction::Drop;
            }
            if session_targets.len() >= MAX_TRACKED_CDP_SESSIONS {
                session_targets.retain(|_, t| web.is_target_strictly_owned_by(t, owner_id));
            }
            if session_targets.len() < MAX_TRACKED_CDP_SESSIONS {
                session_targets.insert(sid.to_owned(), tid.to_owned());
                UpstreamAction::Forward
            } else {
                UpstreamAction::Drop
            }
        }
        "Target.detachedFromTarget" => {
            let tracked = val
                .pointer("/params/sessionId")
                .and_then(Value::as_str)
                .is_some_and(|sid| session_targets.remove(sid).is_some());
            if tracked {
                UpstreamAction::Forward
            } else {
                UpstreamAction::Drop
            }
        }
        "Target.targetDestroyed" => {
            let tid = val.pointer("/params/targetId").and_then(Value::as_str);
            if let Some(tid) = tid {
                session_targets.retain(|_, mapped| mapped != tid);
            }
            let owned = tid.is_some_and(|tid| {
                !tid.is_empty() && web.is_target_strictly_owned_by(tid, owner_id)
            });
            if owned {
                UpstreamAction::Forward
            } else {
                UpstreamAction::Drop
            }
        }
        _ => UpstreamAction::Forward,
    }
}
