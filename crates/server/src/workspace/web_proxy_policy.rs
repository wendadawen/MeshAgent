//! 回环 CDP 代理的方法白名单/黑名单、请求 ID 规范、会话状态追踪与下载目录隔离策略。

use std::collections::{HashMap, HashSet, VecDeque};
use std::path::{Path, PathBuf};

use serde_json::{Value, json};

use crate::fs_util::ensure_real_dir;

pub(in crate::workspace::web_proxy) const MAX_TRACKED_CDP_SESSIONS: usize = 256;
pub(in crate::workspace::web_proxy) const MAX_PENDING_CREATE_IDS: usize = 64;
const MAX_DEFERRED_CREATE_EVENTS: usize = 64;
const INTERNAL_ID_BASE: i64 = -1_000_000_000;
const INTERNAL_ID_MIN: i64 = -2_000_000_000;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(in crate::workspace::web_proxy) enum ResolvedTarget<'a> {
    Target(&'a str),
    BrowserGlobal,
    UnknownSession,
}

/// 单条 CDP WebSocket 连接的鉴权与会话路由状态。
pub(in crate::workspace::web_proxy) struct ProxyGuardState {
    pub(in crate::workspace::web_proxy) session_targets: HashMap<String, String>,
    pub(in crate::workspace::web_proxy) pending_create_ids: HashSet<(String, String)>,
    pub(super) deferred_create_events: VecDeque<(String, Value)>,
    internal_request_ids: HashSet<i64>,
    internal_request_order: VecDeque<i64>,
    next_internal_id: i64,
}

impl ProxyGuardState {
    pub(in crate::workspace::web_proxy) fn new() -> Self {
        Self {
            session_targets: HashMap::new(),
            pending_create_ids: HashSet::new(),
            deferred_create_events: VecDeque::new(),
            internal_request_ids: HashSet::new(),
            internal_request_order: VecDeque::new(),
            next_internal_id: INTERNAL_ID_BASE,
        }
    }

    pub(super) fn alloc_internal_id(&mut self) -> i64 {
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

    pub(super) fn take_internal_id(&mut self, id: i64) -> bool {
        if self.internal_request_ids.remove(&id) {
            self.internal_request_order.retain(|&entry| entry != id);
            true
        } else {
            false
        }
    }
}

pub(in crate::workspace::web_proxy) enum UpstreamAction {
    Forward,
    Rewrite(Value),
    /// 顺序向客户端回放多条消息（如新建标签页的挂起附着事件 + createTarget 响应）并按需补发上游控制帧。
    ForwardMany {
        to_client: Vec<Value>,
        to_upstream: Vec<Value>,
    },
    Drop,
    /// 丢弃上游事件，并由代理向上游 Chrome 补发内部控制指令（如释放在途调试器挂起并解绑他会话）。
    DropAndSendUpstream(Vec<Value>),
}

/// 在浏览器级与页面级连接均永久禁止的危险/越权 CDP 方法。
pub(super) const FORBIDDEN_METHODS: &[&str] = &[
    "Target.exposeDevToolsProtocol",
    "Target.sendMessageToTarget",
    "Target.attachToBrowserTarget",
    "Target.createBrowserContext",
    "Target.disposeBrowserContext",
    "Page.setDownloadBehavior",
    "Network.getAllCookies",
    "Network.getCookies",
    "Network.setCookie",
    "Network.setCookies",
    "Network.deleteCookies",
    "Network.clearBrowserCookies",
    "Network.clearBrowserCache",
    "Network.loadNetworkResource",
    "Browser.close",
    "Browser.crash",
    "Browser.crashGpuProcess",
    "Browser.grantPermissions",
    "Browser.setPermission",
    "Browser.getWindowForTarget",
    "Browser.setWindowBounds",
];

/// `BrowserGlobal` 域默认拒绝白名单：仅放行 `@playwright/mcp` 必需且受代理约束的方法。
/// 注：`Target.getTargetInfo` 仅在省略或置空 `targetId`（查询浏览器自身信息）时落入 `BrowserGlobal`；
/// 携带非空 `targetId` 时仍由 `resolve_cdp_target_id` 路由为 `Target(tid)` 并执行严格跨会话归属校验。
const BROWSER_GLOBAL_METHODS: &[&str] = &[
    "Browser.getVersion",
    "Browser.setDownloadBehavior",
    "Target.setAutoAttach",
    "Target.setDiscoverTargets",
    "Target.getTargets",
    "Target.getTargetInfo",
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

pub(super) fn is_globally_forbidden_method(method: &str) -> bool {
    method.starts_with("Storage.")
        || method.starts_with("Fetch.")
        || method.starts_with("IO.")
        || FORBIDDEN_METHODS.contains(&method)
}

pub(super) fn is_browser_global_allowed_method(method: &str) -> bool {
    BROWSER_GLOBAL_METHODS.contains(&method)
}

pub(super) fn is_target_scoped_method(method: &str) -> bool {
    TARGET_SCOPED_METHODS.contains(&method)
}

/// 以 `(sessionId, id)` 复合键索引请求响应，防止 flattened 模式下页内响应误删根连接 `pending_create_ids`。
pub(super) fn cdp_id_key(val: &Value) -> Option<(String, String)> {
    let id = val.get("id").filter(|v| !v.is_null())?;
    let sid = val.get("sessionId").and_then(Value::as_str).unwrap_or("");
    Some((sid.to_owned(), serde_json::to_string(id).ok()?))
}

pub(super) fn has_top_level_session_id(val: &Value) -> bool {
    val.get("sessionId").is_some_and(|v| !v.is_null())
}

/// 负值 `id` 区间保留给代理内部代发控制帧，禁止客户端使用以防碰撞吞响应。
pub(super) fn is_reserved_client_id(val: &Value) -> bool {
    let Some(id) = val.get("id") else {
        return false;
    };
    id.as_i64().is_some_and(|n| n < 0) || id.as_f64().is_some_and(|n| n < 0.0)
}

/// 为指定 `owner_id` 派生并校验私有下载子目录 `<data_dir>/browser-output/<sha256_prefix_16>`。
pub(super) fn owner_download_subdir(
    data_dir: &Path,
    owner_id: &str,
) -> Result<PathBuf, &'static str> {
    if owner_id.trim().is_empty() {
        return Err("安全限制：缺少会话归属信息，拒绝设置浏览器下载目录");
    }
    ensure_real_dir(data_dir, false).map_err(|_| "安全限制：浏览器数据目录无效")?;
    let output_dir = data_dir.join("browser-output");
    ensure_real_dir(&output_dir, true).map_err(|_| "安全限制：浏览器下载输出目录无效")?;
    let canonical_root =
        std::fs::canonicalize(&output_dir).map_err(|_| "安全限制：无法解析浏览器下载输出目录")?;
    let digest = crate::util::sha256_hex(owner_id.as_bytes());
    let owner_dir = canonical_root.join(&digest[..16]);
    ensure_real_dir(&owner_dir, true).map_err(|_| "安全限制：会话下载子目录无效")?;
    let canonical_owner =
        std::fs::canonicalize(&owner_dir).map_err(|_| "安全限制：无法解析会话下载子目录")?;
    if !canonical_owner.starts_with(&canonical_root) {
        return Err("安全限制：会话下载目录越界");
    }
    Ok(canonical_owner)
}

/// 校验并收口 `Browser.setDownloadBehavior` 参数：
/// - 禁止指定非空 `browserContextId`；
/// - 将 `"default"` 统一改写为 `"deny"` 并移除 `downloadPath`，防止重置回宿主机默认下载目录；
/// - 将 `"allow"`/`"allowAndName"` 的 `downloadPath` 固定收口至按 `owner_id` 派生的私有子目录。
pub(super) fn sanitize_download_behavior(
    data_dir: &Path,
    owner_id: &str,
    val: &mut Value,
) -> Result<(), &'static str> {
    let Some(params) = val.get_mut("params").and_then(Value::as_object_mut) else {
        return Err("安全限制：Browser.setDownloadBehavior 缺少合法参数对象");
    };
    if params.get("browserContextId").is_some_and(|v| !v.is_null()) {
        return Err("安全限制：Browser.setDownloadBehavior 禁止指定 browserContextId");
    }
    params.remove("browserContextId");
    let Some(behavior) = params.get("behavior").and_then(Value::as_str) else {
        return Err("安全限制：Browser.setDownloadBehavior 缺少 behavior 参数");
    };
    match behavior {
        "deny" | "default" => {
            params.insert("behavior".to_owned(), Value::String("deny".to_owned()));
            params.remove("downloadPath");
            Ok(())
        }
        "allow" | "allowAndName" => {
            let safe_path = owner_download_subdir(data_dir, owner_id)?;
            params.insert(
                "downloadPath".to_owned(),
                Value::String(safe_path.to_string_lossy().into_owned()),
            );
            Ok(())
        }
        _ => Err("安全限制：不支持的浏览器下载行为"),
    }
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

pub(in crate::workspace::web_proxy) fn resolve_cdp_target_id<'a>(
    method: &str,
    val: &'a Value,
    session_targets: &'a HashMap<String, String>,
    page_target_id: &'a str,
) -> ResolvedTarget<'a> {
    if !page_target_id.is_empty() {
        return ResolvedTarget::Target(page_target_id);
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
        && let Some(tid_val) = val.pointer("/params/targetId").filter(|v| !v.is_null())
    {
        return match tid_val.as_str() {
            Some("") => ResolvedTarget::BrowserGlobal,
            Some(tid) => ResolvedTarget::Target(tid),
            None => ResolvedTarget::UnknownSession,
        };
    }
    ResolvedTarget::BrowserGlobal
}

/// 丢弃 `Target.attachedToTarget`：只要 `sessionId` 非空即无条件回发 `Target.detachFromTarget` 释放上游附着会话，
/// 若同时处于调试暂停态则先补发 `Runtime.runIfWaitingForDebugger` 防止目标页挂死。
pub(super) fn drop_attached_target(
    val: &Value,
    sid: &str,
    guard: &mut ProxyGuardState,
) -> UpstreamAction {
    if sid.is_empty() {
        return UpstreamAction::Drop;
    }
    let mut cmds = Vec::with_capacity(2);
    if val
        .pointer("/params/waitingForDebugger")
        .and_then(Value::as_bool)
        == Some(true)
    {
        let run_id = guard.alloc_internal_id();
        cmds.push(json!({
            "id": run_id,
            "sessionId": sid,
            "method": "Runtime.runIfWaitingForDebugger",
            "params": {}
        }));
    }
    let detach_id = guard.alloc_internal_id();
    cmds.push(json!({
        "id": detach_id,
        "method": "Target.detachFromTarget",
        "params": { "sessionId": sid }
    }));
    UpstreamAction::DropAndSendUpstream(cmds)
}

pub(super) fn collect_drop_cmds(ev: &Value, guard: &mut ProxyGuardState, out: &mut Vec<Value>) {
    if ev.get("method").and_then(Value::as_str) == Some("Target.attachedToTarget")
        && let Some(sid) = ev
            .pointer("/params/sessionId")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
        && let UpstreamAction::DropAndSendUpstream(cmds) = drop_attached_target(ev, sid, guard)
    {
        out.extend(cmds);
    }
}

/// `Target.createTarget` 在途期间暂存未认领页级事件（Chrome 会在响应前先推 `Target.attachedToTarget`），
/// 直到响应确认 `targetId` 后仅回放本会话创建的标签事件，避免竞态丢事件或跨会话泄漏。
pub(super) fn maybe_defer_create_event(
    guard: &mut ProxyGuardState,
    val: Value,
) -> Option<UpstreamAction> {
    if guard.pending_create_ids.is_empty() || val.get("sessionId").is_some() {
        return None;
    }
    let tid = val
        .pointer("/params/targetInfo/targetId")
        .and_then(Value::as_str)
        .filter(|t| !t.is_empty())?;
    if val
        .pointer("/params/targetInfo/type")
        .and_then(Value::as_str)
        .is_some_and(|t| t != "page")
    {
        return None;
    }
    let mut to_upstream = Vec::new();
    while guard.deferred_create_events.len() >= MAX_DEFERRED_CREATE_EVENTS {
        if let Some((_, evicted)) = guard.deferred_create_events.pop_front() {
            collect_drop_cmds(&evicted, guard, &mut to_upstream);
        }
    }
    guard
        .deferred_create_events
        .push_back((tid.to_owned(), val));
    Some(if to_upstream.is_empty() {
        UpstreamAction::Drop
    } else {
        UpstreamAction::DropAndSendUpstream(to_upstream)
    })
}
