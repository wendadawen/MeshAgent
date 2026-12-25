//! 回环 CDP 代理的方法白名单、请求 ID 规范、会话/目标/上下文追踪与下载目录隔离策略。
//!
//! 隔离边界：标签页、显式 `Target.createBrowserContext` 与 `browser-output/<hash16>/` 按 `owner_id` 严格隔离；
//! 共享持久化 `browser-profile` 默认上下文面向同一 Hub 用户在 Web 面板与 `@playwright/mcp` `connectOverCDP()` 间互通登录态。

use std::collections::{HashMap, HashSet, VecDeque};
use std::path::{Path, PathBuf};

use serde_json::{Value, json};

use crate::workspace::external_files::{
    expand_tilde_path, is_absolute_path_str, strip_verbatim_prefix,
};
use crate::workspace::web::WebPreviewManager;
use crate::workspace::web_dialog::{check_path_allowed_for_owner, owner_download_subdir};
use crate::workspace::web_http::parse_cdp_navigate_url;

pub(in crate::workspace::web_proxy) const MAX_TRACKED_CDP_SESSIONS: usize = 256;
pub(in crate::workspace::web_proxy) const MAX_PENDING_CREATE_IDS: usize = 64;
const MAX_KNOWN_TARGETS: usize = 512;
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
    pub(super) pending_create_context_ids: HashSet<(String, String)>,
    pub(super) pending_dispose_context_ids: HashMap<(String, String), String>,
    pub(super) deferred_create_events: VecDeque<(String, Value)>,
    pub(super) blocked_ports: Vec<u16>,
    known_targets: HashSet<String>,
    known_targets_order: VecDeque<String>,
    pending_detach_sids: HashSet<String>,
    pending_detach_sids_order: VecDeque<String>,
    internal_request_ids: HashSet<i64>,
    internal_request_order: VecDeque<i64>,
    next_internal_id: i64,
}

impl ProxyGuardState {
    #[cfg(test)]
    pub(in crate::workspace::web_proxy) fn new() -> Self {
        Self::for_connection("", &[])
    }

    #[cfg(test)]
    pub(super) fn with_blocked_ports(mut self, ports: &[u16]) -> Self {
        self.blocked_ports = ports.iter().copied().filter(|&p| p > 0).collect();
        self
    }

    pub(in crate::workspace::web_proxy) fn for_connection(
        page_target_id: &str,
        blocked_ports: &[u16],
    ) -> Self {
        let mut state = Self {
            session_targets: HashMap::new(),
            pending_create_ids: HashSet::new(),
            pending_create_context_ids: HashSet::new(),
            pending_dispose_context_ids: HashMap::new(),
            deferred_create_events: VecDeque::new(),
            blocked_ports: blocked_ports.iter().copied().filter(|&p| p > 0).collect(),
            known_targets: HashSet::new(),
            known_targets_order: VecDeque::new(),
            pending_detach_sids: HashSet::new(),
            pending_detach_sids_order: VecDeque::new(),
            internal_request_ids: HashSet::new(),
            internal_request_order: VecDeque::new(),
            next_internal_id: INTERNAL_ID_BASE,
        };
        if !page_target_id.is_empty() {
            state.track_known_target(page_target_id);
        }
        state
    }

    pub(super) fn track_known_target(&mut self, tid: &str) {
        if tid.is_empty() || self.known_targets.contains(tid) {
            return;
        }
        while self.known_targets_order.len() >= MAX_KNOWN_TARGETS {
            if let Some(oldest) = self.known_targets_order.pop_front() {
                self.known_targets.remove(&oldest);
            }
        }
        let owned = tid.to_owned();
        self.known_targets_order.push_back(owned.clone());
        self.known_targets.insert(owned);
    }

    pub(super) fn remove_known_target(&mut self, tid: &str) -> bool {
        if self.known_targets.remove(tid) {
            self.known_targets_order.retain(|entry| entry != tid);
            true
        } else {
            false
        }
    }

    /// 销毁目标时回收其全部附着会话，并将已回收 `sessionId` 暂存，防止晚到的 `Target.detachedFromTarget` 被静默吞掉。
    pub(super) fn mark_destroyed_target_sessions(&mut self, tid: &str) -> bool {
        let evicted: Vec<String> = self
            .session_targets
            .iter()
            .filter(|(_, mapped)| mapped.as_str() == tid)
            .map(|(sid, _)| sid.clone())
            .collect();
        if evicted.is_empty() {
            return false;
        }
        for sid in evicted {
            self.session_targets.remove(&sid);
            if self.pending_detach_sids.insert(sid.clone()) {
                while self.pending_detach_sids_order.len() >= MAX_TRACKED_CDP_SESSIONS {
                    if let Some(oldest) = self.pending_detach_sids_order.pop_front() {
                        self.pending_detach_sids.remove(&oldest);
                    }
                }
                self.pending_detach_sids_order.push_back(sid);
            }
        }
        true
    }

    pub(super) fn take_pending_detach_sid(&mut self, sid: &str) -> bool {
        if self.pending_detach_sids.remove(sid) {
            self.pending_detach_sids_order.retain(|entry| entry != sid);
            true
        } else {
            false
        }
    }

    pub(super) fn has_pending_detach_sid(&self, sid: &str) -> bool {
        self.pending_detach_sids.contains(sid)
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

/// 仅禁止会直接杀死共享浏览器进程或绕过会话标签隔离的方法；页内常规调试接口由页面级连接放行。
pub(super) const FORBIDDEN_METHODS: &[&str] = &[
    "Target.exposeDevToolsProtocol",
    "Target.sendMessageToTarget",
    "Target.attachToBrowserTarget",
    "Browser.close",
    "Browser.crash",
    "Browser.crashGpuProcess",
];

/// `BrowserGlobal` 域默认拒绝白名单：仅放行受控的目标发现/建页、隔离上下文、版本查询、下载/权限与 Cookie 管理方法。
/// 注：`Target.getTargetInfo` 仅在省略或置空 `targetId`（查询浏览器自身信息）时落入 `BrowserGlobal`；
/// 携带非空 `targetId` 时仍由 `resolve_cdp_target_id` 路由为 `Target(tid)` 并执行严格跨会话归属校验。
const BROWSER_GLOBAL_ALLOWED_METHODS: &[&str] = &[
    "Target.setAutoAttach",
    "Target.setDiscoverTargets",
    "Target.getTargets",
    "Target.getTargetInfo",
    "Target.createTarget",
    "Target.createBrowserContext",
    "Target.disposeBrowserContext",
    "Target.getBrowserContexts",
    "Browser.getVersion",
    "Browser.setDownloadBehavior",
    "Browser.cancelDownload",
    "Browser.grantPermissions",
    "Browser.resetPermissions",
    "Browser.setPermission",
    "Storage.getCookies",
    "Storage.setCookies",
    "Storage.clearCookies",
];

/// 页级会话（非 BrowserGlobal）禁止直接调用的跨上下文/全量 Cookie 及已废弃可改写请求 URL 方法。
pub(super) const PAGE_FORBIDDEN_METHODS: &[&str] = &[
    "Network.getAllCookies",
    "Network.setCookie",
    "Network.setCookies",
    "Network.clearBrowserCookies",
    "Network.continueInterceptedRequest",
    "Storage.getCookies",
    "Storage.setCookies",
    "Storage.clearCookies",
];

/// 必须显式携带非空且归属当前会话 `browserContextId` 的浏览器级方法；
/// 其余方法省略 `browserContextId` 时使用共享 `browser-profile` 默认上下文，兼容 `@playwright/mcp` `connectOverCDP()`。
const CONTEXT_REQUIRED_METHODS: &[&str] = &["Target.disposeBrowserContext"];

/// 浏览器级 WS 上需要携带目标标识并核验归属的 `Target.*` 白名单。
const TARGET_SCOPED_METHODS: &[&str] = &[
    "Target.attachToTarget",
    "Target.detachFromTarget",
    "Target.closeTarget",
    "Target.activateTarget",
    "Target.getTargetInfo",
];

pub(super) fn is_globally_forbidden_method(method: &str) -> bool {
    FORBIDDEN_METHODS.contains(&method)
}

pub(super) fn is_page_forbidden_method(method: &str) -> bool {
    PAGE_FORBIDDEN_METHODS.contains(&method)
}

pub(super) fn is_browser_global_allowed_method(method: &str) -> bool {
    BROWSER_GLOBAL_ALLOWED_METHODS.contains(&method)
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

/// 规范化 `Browser.setDownloadBehavior` 与 `Page.setDownloadBehavior` 参数：
/// - `deny` / `default` 原样放行；
/// - `allow` / `allowAndName` 省略 `downloadPath` 时自动补齐按 `owner_id` 派生的私有下载目录；
/// - 显式指定 `downloadPath` 时仅拒全空白、保留首尾空格目录名，校验 `PathPolicy` 与 `browser-output` 归属并剥离 `\\?\`。
pub(super) fn sanitize_download_behavior(
    data_dir: &Path,
    owner_id: &str,
    val: &mut Value,
) -> Result<(), &'static str> {
    let Some(params) = val.get_mut("params").and_then(Value::as_object_mut) else {
        return Err("setDownloadBehavior 缺少合法参数对象");
    };
    let Some(behavior) = params.get("behavior").and_then(Value::as_str) else {
        return Err("setDownloadBehavior 缺少 behavior 参数");
    };
    match behavior {
        "deny" | "default" => Ok(()),
        "allow" | "allowAndName" => {
            let explicit = match params.get("downloadPath") {
                None | Some(Value::Null) => None,
                Some(Value::String(raw)) => {
                    if raw.is_empty() {
                        None
                    } else if raw.trim().is_empty() {
                        return Err("安全限制：downloadPath 不能仅包含空白字符");
                    } else {
                        Some(raw.clone())
                    }
                }
                Some(_) => return Err("安全限制：downloadPath 参数类型无效"),
            };
            let safe_path = match explicit {
                None => owner_download_subdir(data_dir, owner_id)?,
                Some(raw) => validate_explicit_download_path(data_dir, owner_id, &raw)?,
            };
            params.insert(
                "downloadPath".to_owned(),
                Value::String(strip_verbatim_prefix(&safe_path.to_string_lossy())),
            );
            Ok(())
        }
        _ => Err("不支持的浏览器下载行为"),
    }
}

/// 校验 `params.browserContextId`：
/// - `Target.disposeBrowserContext` 强制要求非空字符串；
/// - 其余方法省略 `browserContextId` 时走共享 `browser-profile` 默认上下文；
/// - 只要请求显式携带 `browserContextId` 字段，必须为非空白字符串并交由调用方校验归属。
pub(super) fn extract_browser_context_id<'a>(
    method: &str,
    val: &'a Value,
) -> Result<Option<&'a str>, &'static str> {
    let raw = val.pointer("/params/browserContextId");
    if CONTEXT_REQUIRED_METHODS.contains(&method) {
        return raw
            .and_then(Value::as_str)
            .filter(|s| !s.trim().is_empty())
            .map(Some)
            .ok_or("安全限制：该方法必须携带有效的非空 browserContextId");
    }
    let Some(ctx_val) = raw else {
        return Ok(None);
    };
    let Some(ctx_id) = ctx_val.as_str().filter(|s| !s.trim().is_empty()) else {
        return Err("安全限制：browserContextId 必须为非空字符串");
    };
    Ok(Some(ctx_id))
}

/// 解析 `DOM.setFileInputFiles` 的 `params.files` 字符串列表。
pub(super) fn extract_file_input_paths(val: &Value) -> Result<Vec<String>, &'static str> {
    let Some(arr) = val.pointer("/params/files").and_then(Value::as_array) else {
        return Err("DOM.setFileInputFiles 缺少有效的 files 数组参数");
    };
    let mut out = Vec::with_capacity(arr.len());
    for item in arr {
        let Some(path) = item.as_str() else {
            return Err("DOM.setFileInputFiles 的 files 元素必须为字符串");
        };
        out.push(path.to_owned());
    }
    Ok(out)
}

fn validate_explicit_download_path(
    data_dir: &Path,
    owner_id: &str,
    raw: &str,
) -> Result<PathBuf, &'static str> {
    if raw.bytes().any(|b| b == 0) || !is_absolute_path_str(raw) {
        return Err("安全限制：downloadPath 必须为有效的绝对路径");
    }
    let expanded = expand_tilde_path(raw).map_err(|_| "安全限制：无法解析下载目录路径")?;
    let resolved = check_path_allowed_for_owner(&expanded, data_dir, Some(owner_id), true)
        .map_err(
            |_| "安全限制：禁止将浏览器下载目录指向悬空符号链接、Hub 内部运行态或他会话输出路径",
        )?;
    if let Ok(meta) = std::fs::metadata(&resolved)
        && !meta.is_dir()
    {
        return Err("安全限制：downloadPath 不能指向已存在的非目录文件");
    }
    Ok(resolved)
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
    let mut detach = json!({
        "id": detach_id,
        "method": "Target.detachFromTarget",
        "params": { "sessionId": sid }
    });
    if let Some(parent_sid) = val
        .get("sessionId")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
    {
        detach["sessionId"] = Value::String(parent_sid.to_owned());
    }
    cmds.push(detach);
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

pub(super) fn collect_blocked_ports(web: &WebPreviewManager, guard: &ProxyGuardState) -> Vec<u16> {
    let mut ports = web.blocked_loopback_ports();
    for &port in &guard.blocked_ports {
        if port > 0 && !ports.contains(&port) {
            ports.push(port);
        }
    }
    ports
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
    let Some(raw_url) = url_val.as_str() else {
        return Err("导航地址无效（仅支持 http://、https:// 与 about:blank）");
    };
    let trimmed = raw_url.trim();
    if allow_empty_as_blank && (trimmed.is_empty() || trimmed.eq_ignore_ascii_case("about:blank")) {
        return Ok(());
    }
    let safe_url = parse_cdp_navigate_url(trimmed, blocked_ports)
        .map_err(|_| "导航地址无效或命中协议/SSRF 安全限制")?;
    if let Some(params) = val.get_mut("params").and_then(Value::as_object_mut) {
        params.insert("url".to_owned(), Value::String(safe_url));
    }
    Ok(())
}
