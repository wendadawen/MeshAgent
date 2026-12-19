//! 回环 CDP 代理的指令鉴权、人机锁拦截、URL/下载目录校验与会话映射追踪。

use std::collections::{HashMap, HashSet, VecDeque};

use serde_json::{Value, json};

use crate::workspace::web::WebPreviewManager;
use crate::workspace::web_control::{human_lock_error_response, is_cdp_write_method};
use crate::workspace::web_http::validate_cdp_navigate_url;

#[path = "web_proxy_policy.rs"]
mod policy;
use policy::{
    cdp_id_key, has_top_level_session_id, is_browser_global_allowed_method,
    is_globally_forbidden_method, is_owner_isolated_browser_global_method, is_reserved_client_id,
    is_target_scoped_method, sanitize_download_behavior,
};

pub(super) const MAX_TRACKED_CDP_SESSIONS: usize = 256;
pub(super) const MAX_PENDING_CREATE_IDS: usize = 64;
const INTERNAL_ID_BASE: i64 = -1_000_000_000;
const INTERNAL_ID_MIN: i64 = -2_000_000_000;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum ResolvedTarget<'a> {
    Target(&'a str),
    BrowserGlobal,
    UnknownSession,
}

/// 单条 CDP WebSocket 连接的鉴权与会话路由状态。
pub(super) struct ProxyGuardState {
    pub(super) session_targets: HashMap<String, String>,
    pub(super) pending_create_ids: HashSet<(String, String)>,
    internal_request_ids: HashSet<i64>,
    internal_request_order: VecDeque<i64>,
    next_internal_id: i64,
}

impl ProxyGuardState {
    pub(super) fn new() -> Self {
        Self {
            session_targets: HashMap::new(),
            pending_create_ids: HashSet::new(),
            internal_request_ids: HashSet::new(),
            internal_request_order: VecDeque::new(),
            next_internal_id: INTERNAL_ID_BASE,
        }
    }

    fn alloc_internal_id(&mut self) -> i64 {
        let id = self.next_internal_id;
        self.next_internal_id = if self.next_internal_id <= INTERNAL_ID_MIN {
            INTERNAL_ID_BASE
        } else {
            self.next_internal_id - 1
        };
        while self.internal_request_order.len() >= MAX_TRACKED_CDP_SESSIONS {
            if let Some(oldest) = self.internal_request_order.pop_front() {
                self.internal_request_ids.remove(&oldest);
            }
        }
        self.internal_request_order.push_back(id);
        self.internal_request_ids.insert(id);
        id
    }

    fn take_internal_id(&mut self, id: i64) -> bool {
        if self.internal_request_ids.remove(&id) {
            self.internal_request_order.retain(|&entry| entry != id);
            true
        } else {
            false
        }
    }
}

pub(super) fn cdp_proxy_error(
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
    /// 丢弃上游事件，并由代理向上游 Chrome 补发内部控制指令（如释放在途调试器挂起并解绑他会话）。
    DropAndSendUpstream(Vec<Value>),
}

pub(super) async fn inspect_client_cdp_command(
    web: &WebPreviewManager,
    owner_id: &str,
    method: &str,
    val: &mut Value,
    page_target_id: &str,
    guard: &mut ProxyGuardState,
) -> Option<Value> {
    let deny = |val: &Value, msg: &str, reason: &str| {
        Some(cdp_proxy_error(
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
    let resolved = resolve_cdp_target_id(method, val, &guard.session_targets, page_target_id);
    if matches!(resolved, ResolvedTarget::UnknownSession) {
        return deny(
            val,
            "安全限制：未知或未授权的 CDP 会话",
            "unauthorized_cdp_session",
        );
    }
    if let ResolvedTarget::Target(tid) = resolved
        && !web.is_target_strictly_owned_by(tid, owner_id)
    {
        return deny(
            val,
            "安全限制：无权操作其他会话的浏览器标签",
            "cross_session_denied",
        );
    }

    // 3. 人机控制权锁拦截（先于方法黑名单，保持锁态原因一致）。
    if should_block_for_human_lock(web, owner_id, method, resolved).await {
        return Some(human_lock_error_response(
            val.get("id"),
            val.get("sessionId"),
        ));
    }

    // 4. 全局危险方法封堵、flattened 页会话约束与 BrowserGlobal 默认拒绝白名单。
    if is_globally_forbidden_method(method) {
        return deny(
            val,
            "安全限制：禁止调用危险或跨会话 CDP 方法",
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
    } else if matches!(resolved, ResolvedTarget::BrowserGlobal)
        && !is_browser_global_allowed_method(method)
    {
        return deny(
            val,
            "安全限制：浏览器级连接仅允许白名单内的受控 CDP 方法",
            "browser_method_denied",
        );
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
            if matches!(resolved, ResolvedTarget::BrowserGlobal)
                && let Some(params) = val.get_mut("params").and_then(Value::as_object_mut)
            {
                params.insert("waitForDebuggerOnStart".to_owned(), Value::Bool(false));
            }
        }
        "Browser.setDownloadBehavior" => {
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
        "Page.navigate" => {
            let ok = val
                .pointer("/params/url")
                .and_then(Value::as_str)
                .is_some_and(|u| validate_cdp_navigate_url(u).is_ok());
            if !ok {
                return deny(
                    val,
                    "安全限制：仅允许导航到 http:// 或 https:// 网址",
                    "invalid_navigate_url",
                );
            }
        }
        "Target.attachToTarget" => {
            if val.pointer("/params/flatten").and_then(Value::as_bool) == Some(false) {
                return deny(
                    val,
                    "安全限制：禁止非 flattened 模式的 Target.attachToTarget",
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
        "Target.createTarget" => {
            let Some(req_id) = cdp_id_key(val) else {
                return deny(
                    val,
                    "安全限制：Target.createTarget 必须携带非空请求 id",
                    "invalid_cdp_message",
                );
            };
            if let Some(url) = val.pointer("/params/url").and_then(Value::as_str) {
                let trimmed = url.trim();
                if !trimmed.is_empty()
                    && trimmed != "about:blank"
                    && validate_cdp_navigate_url(trimmed).is_err()
                {
                    return deny(
                        val,
                        "安全限制：仅允许打开 http://、https:// 或 about:blank 网址",
                        "invalid_navigate_url",
                    );
                }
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

fn lookup_session<'a>(
    session_targets: &'a HashMap<String, String>,
    sid: &str,
) -> ResolvedTarget<'a> {
    session_targets
        .get(sid)
        .map_or(ResolvedTarget::UnknownSession, |tid| {
            ResolvedTarget::Target(tid.as_str())
        })
}

pub(super) fn resolve_cdp_target_id<'a>(
    method: &str,
    val: &'a Value,
    session_targets: &'a HashMap<String, String>,
    page_target_id: &'a str,
) -> ResolvedTarget<'a> {
    if !page_target_id.is_empty() {
        return if has_top_level_session_id(val) {
            ResolvedTarget::UnknownSession
        } else {
            ResolvedTarget::Target(page_target_id)
        };
    }
    if let Some(sid_val) = val.get("sessionId").filter(|v| !v.is_null()) {
        return sid_val
            .as_str()
            .map_or(ResolvedTarget::UnknownSession, |sid| {
                lookup_session(session_targets, sid)
            });
    }
    if method == "Target.detachFromTarget" {
        if let Some(sid) = val
            .pointer("/params/sessionId")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
        {
            return lookup_session(session_targets, sid);
        }
        return val
            .pointer("/params/targetId")
            .and_then(Value::as_str)
            .filter(|t| !t.is_empty())
            .map_or(ResolvedTarget::UnknownSession, ResolvedTarget::Target);
    }
    if is_target_scoped_method(method)
        && let Some(tid) = val
            .pointer("/params/targetId")
            .and_then(Value::as_str)
            .filter(|t| !t.is_empty())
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
        ResolvedTarget::UnknownSession => true,
        // 仅在他会话持锁时拦截影响全局状态的 BrowserGlobal 方法，放行按 owner_id 隔离的 Target.* 握手与开页。
        ResolvedTarget::BrowserGlobal => !is_owner_isolated_browser_global_method(method),
        ResolvedTarget::Target(tid) => {
            method == "Browser.close" || web.is_target_human_locked(tid).await
        }
    }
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
}

/// 丢弃 `Target.attachedToTarget`；若目标处于调试暂停态，补发释放与解绑指令防止永久挂死。
fn drop_attached_target(val: &Value, sid: &str, guard: &mut ProxyGuardState) -> UpstreamAction {
    if val
        .pointer("/params/waitingForDebugger")
        .and_then(Value::as_bool)
        == Some(true)
    {
        let run_id = guard.alloc_internal_id();
        let detach_id = guard.alloc_internal_id();
        return UpstreamAction::DropAndSendUpstream(vec![
            json!({"id": run_id, "sessionId": sid, "method": "Runtime.runIfWaitingForDebugger", "params": {}}),
            json!({"id": detach_id, "method": "Target.detachFromTarget", "params": {"sessionId": sid}}),
        ]);
    }
    UpstreamAction::Drop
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
    // 仅通过根连接的 Target.createTarget 响应登记归属，复合键避免被页内同 id 响应误删。
    if val.get("method").is_none()
        && let Some(id_key) = cdp_id_key(&val)
        && guard.pending_create_ids.remove(&id_key)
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
            is_owned_tid(web, owner_id, info.get("targetId").and_then(Value::as_str))
        });
        return UpstreamAction::Rewrite(val);
    }
    // 丢弃携带未知顶层 sessionId 的上游事件/响应，杜绝未授权会话事件泄漏。
    if let Some(top_sid) = val.get("sessionId").and_then(Value::as_str)
        && !guard.session_targets.contains_key(top_sid)
    {
        return UpstreamAction::Drop;
    }
    let Some(method) = val.get("method").and_then(Value::as_str) else {
        return UpstreamAction::Forward;
    };
    match method {
        "Target.targetCreated" => forward_if(
            val.pointer("/params/targetInfo")
                .is_some_and(|info| ensure_owned_or_inherited(web, owner_id, info)),
        ),
        "Target.targetInfoChanged" => forward_if(is_owned_tid(
            web,
            owner_id,
            val.pointer("/params/targetInfo/targetId")
                .and_then(Value::as_str),
        )),
        "Target.attachedToTarget" => filter_attached_to_target(web, owner_id, &val, guard),
        "Target.detachedFromTarget" => forward_if(
            val.pointer("/params/sessionId")
                .and_then(Value::as_str)
                .is_some_and(|sid| guard.session_targets.remove(sid).is_some()),
        ),
        "Target.targetDestroyed" => {
            let tid = val.pointer("/params/targetId").and_then(Value::as_str);
            if let Some(tid) = tid {
                guard.session_targets.retain(|_, mapped| mapped != tid);
            }
            forward_if(is_owned_tid(web, owner_id, tid))
        }
        _ => UpstreamAction::Forward,
    }
}

fn filter_attached_to_target(
    web: &WebPreviewManager,
    owner_id: &str,
    val: &Value,
    guard: &mut ProxyGuardState,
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
    } else {
        return drop_attached_target(val, sid, guard);
    };
    if guard.session_targets.len() >= MAX_TRACKED_CDP_SESSIONS {
        guard
            .session_targets
            .retain(|_, t| web.is_target_strictly_owned_by(t, owner_id));
    }
    if guard.session_targets.len() < MAX_TRACKED_CDP_SESSIONS {
        guard.session_targets.insert(sid.to_owned(), mapped_tid);
        UpstreamAction::Forward
    } else {
        drop_attached_target(val, sid, guard)
    }
}

#[cfg(test)]
#[path = "web_proxy_guard_tests.rs"]
mod guard_tests;
