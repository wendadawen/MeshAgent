//! 回环 CDP 代理的指令鉴权、人机锁拦截、URL/下载目录校验与会话映射追踪。

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};

use serde_json::{Value, json};

use crate::workspace::private_fs::ensure_real_dir;
use crate::workspace::web::WebPreviewManager;
use crate::workspace::web_control::{human_lock_error_response, is_cdp_write_method};
use crate::workspace::web_http::validate_cdp_navigate_url;

pub(super) const MAX_TRACKED_CDP_SESSIONS: usize = 256;
pub(super) const MAX_PENDING_CREATE_IDS: usize = 64;
const INTERNAL_ID_BASE: i64 = 2_000_000_000;
const INTERNAL_ID_MAX: i64 = 2_147_000_000;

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
    next_internal_id: i64,
}

impl ProxyGuardState {
    pub(super) fn new() -> Self {
        Self {
            session_targets: HashMap::new(),
            pending_create_ids: HashSet::new(),
            internal_request_ids: HashSet::new(),
            next_internal_id: INTERNAL_ID_BASE,
        }
    }

    fn alloc_internal_id(&mut self) -> i64 {
        let id = self.next_internal_id;
        self.next_internal_id = if self.next_internal_id >= INTERNAL_ID_MAX {
            INTERNAL_ID_BASE
        } else {
            self.next_internal_id + 1
        };
        if self.internal_request_ids.len() >= MAX_TRACKED_CDP_SESSIONS {
            self.internal_request_ids.clear();
        }
        self.internal_request_ids.insert(id);
        id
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

/// 在浏览器级与页面级连接均永久禁止的危险/越权 CDP 方法。
const FORBIDDEN_METHODS: &[&str] = &[
    "Target.exposeDevToolsProtocol",
    "Target.sendMessageToTarget",
    "Target.attachToBrowserTarget",
    "Target.createBrowserContext",
    "Target.disposeBrowserContext",
    "Page.setDownloadBehavior",
    "Network.getAllCookies",
    "Browser.close",
    "Browser.crash",
    "Browser.crashGpuProcess",
    "Browser.grantPermissions",
    "Browser.setPermission",
    "Browser.getWindowForTarget",
    "Browser.setWindowBounds",
];

/// `BrowserGlobal` 域默认拒绝白名单：仅放行 `@playwright/mcp` 必需且受代理约束的方法。
const BROWSER_GLOBAL_METHODS: &[&str] = &[
    "Browser.getVersion",
    "Browser.setDownloadBehavior",
    "Target.setAutoAttach",
    "Target.setDiscoverTargets",
    "Target.getTargets",
    "Target.createTarget",
];

/// 浏览器级 WS 上需要携带目标标识并核验归属的 `Target.*` 白名单。
const TARGET_SCOPED_METHODS: &[&str] = &[
    "Target.attachToTarget",
    "Target.detachFromTarget",
    "Target.closeTarget",
    "Target.activateTarget",
    "Target.getTargetInfo",
];

fn is_globally_forbidden_method(method: &str) -> bool {
    method.starts_with("Storage.") || FORBIDDEN_METHODS.contains(&method)
}

fn is_browser_global_allowed_method(method: &str) -> bool {
    BROWSER_GLOBAL_METHODS.contains(&method)
}

fn is_target_scoped_method(method: &str) -> bool {
    TARGET_SCOPED_METHODS.contains(&method)
}

/// 以 `(sessionId, id)` 复合键索引请求响应，防止 flattened 模式下页内响应误删根连接 `pending_create_ids`。
fn cdp_id_key(val: &Value) -> Option<(String, String)> {
    let id = val.get("id").filter(|v| !v.is_null())?;
    let sid = val.get("sessionId").and_then(Value::as_str).unwrap_or("");
    Some((sid.to_owned(), serde_json::to_string(id).ok()?))
}

fn has_top_level_session_id(val: &Value) -> bool {
    val.get("sessionId").is_some_and(|v| !v.is_null())
}

/// 校验并收口 `Browser.setDownloadBehavior` 参数，强制将下载目录约束在 Hub 私有 `<data_dir>/browser-output` 内。
fn sanitize_download_behavior(data_dir: &Path, val: &mut Value) -> Result<(), &'static str> {
    let Some(params) = val.get_mut("params").and_then(Value::as_object_mut) else {
        return Err("安全限制：Browser.setDownloadBehavior 缺少合法参数对象");
    };
    let Some(behavior) = params.get("behavior").and_then(Value::as_str) else {
        return Err("安全限制：Browser.setDownloadBehavior 缺少 behavior 参数");
    };
    match behavior {
        "deny" | "default" => {
            params.remove("downloadPath");
            Ok(())
        }
        "allow" | "allowAndName" => {
            ensure_real_dir(data_dir, false).map_err(|_| "安全限制：浏览器数据目录无效")?;
            let output_dir = data_dir.join("browser-output");
            ensure_real_dir(&output_dir, true).map_err(|_| "安全限制：浏览器下载输出目录无效")?;
            let canonical_root = std::fs::canonicalize(&output_dir)
                .map_err(|_| "安全限制：无法解析浏览器下载输出目录")?;
            let safe_path = params
                .get("downloadPath")
                .and_then(Value::as_str)
                .filter(|raw| !raw.trim().is_empty())
                .and_then(|raw| validate_sub_download_dir(&canonical_root, Path::new(raw)))
                .unwrap_or(canonical_root);
            params.insert(
                "downloadPath".to_owned(),
                Value::String(safe_path.to_string_lossy().into_owned()),
            );
            Ok(())
        }
        _ => Err("安全限制：不支持的浏览器下载行为"),
    }
}

fn validate_sub_download_dir(canonical_root: &Path, candidate: &Path) -> Option<PathBuf> {
    let meta = std::fs::symlink_metadata(candidate).ok()?;
    if meta.file_type().is_symlink() || !meta.is_dir() {
        return None;
    }
    let resolved = std::fs::canonicalize(candidate).ok()?;
    resolved.starts_with(canonical_root).then_some(resolved)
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
        "Target.setAutoAttach"
            if val.pointer("/params/flatten").and_then(Value::as_bool) != Some(true) =>
        {
            return deny(
                val,
                "安全限制：Target.setAutoAttach 仅允许 flatten=true 模式",
                "browser_method_denied",
            );
        }
        "Browser.setDownloadBehavior" => {
            let data_dir = web.data_dir().to_path_buf();
            let mut cloned = val.clone();
            let sanitized = tokio::task::spawn_blocking(move || {
                sanitize_download_behavior(&data_dir, &mut cloned).map(|()| cloned)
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
            if let Some(req_id) = cdp_id_key(val) {
                guard.pending_create_ids.insert(req_id);
            }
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
        ResolvedTarget::UnknownSession | ResolvedTarget::BrowserGlobal => true,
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

pub(super) fn filter_upstream_cdp_message(
    web: &WebPreviewManager,
    owner_id: &str,
    mut val: Value,
    guard: &mut ProxyGuardState,
) -> UpstreamAction {
    // 吞掉代理内部代发控制帧（如 Runtime.runIfWaitingForDebugger / Target.detachFromTarget）的响应。
    if val.get("method").is_none()
        && let Some(id) = val.get("id").and_then(Value::as_i64)
        && guard.internal_request_ids.remove(&id)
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
        return UpstreamAction::Drop;
    };
    let Some(tid) = info
        .get("targetId")
        .and_then(Value::as_str)
        .filter(|t| !t.is_empty())
    else {
        return UpstreamAction::Drop;
    };
    let target_type = info.get("type").and_then(Value::as_str).unwrap_or("");
    let mapped_tid = if let Some(parent_sid) = val.get("sessionId").and_then(Value::as_str)
        && target_type != "page"
        && let Some(parent_tid) = guard.session_targets.get(parent_sid)
        && web.is_target_strictly_owned_by(parent_tid, owner_id)
    {
        parent_tid.clone()
    } else if ensure_owned_or_inherited(web, owner_id, info) {
        tid.to_owned()
    } else {
        // 非本会话目标被 autoAttach 命中：若处于 waitingForDebugger 必须立即释放再解绑，防止挂死他会话新页。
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
        return UpstreamAction::Drop;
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
        UpstreamAction::Drop
    }
}
