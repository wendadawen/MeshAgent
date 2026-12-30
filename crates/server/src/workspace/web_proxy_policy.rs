//! 回环 CDP 代理的方法白名单、请求 ID 规范、会话/目标/上下文追踪与下载目录隔离策略。
//!
//! 隔离边界：标签页、显式 `Target.createBrowserContext` 与 `browser-output/<hash16>/` 按 `owner_id` 严格隔离；
//! 共享持久化 `browser-profile` 默认上下文面向同一 Hub 用户在 Web 面板与 `@playwright/mcp` `connectOverCDP()` 间互通登录态。

use std::borrow::Borrow;
use std::collections::{HashMap, HashSet, VecDeque};
use std::hash::Hash;
use std::path::Path;

use serde_json::{Value, json};

use crate::workspace::external_files::strip_verbatim_prefix;
use crate::workspace::web::WebPreviewManager;
use crate::workspace::web_upload::{owner_download_subdir, resolve_owner_download_path};

pub(in crate::workspace::web_proxy) const MAX_TRACKED_CDP_SESSIONS: usize = 256;
pub(in crate::workspace::web_proxy) const MAX_PENDING_CREATE_IDS: usize = 64;
const MAX_KNOWN_TARGETS: usize = 512;
const MAX_DEFERRED_CREATE_EVENTS: usize = 64;
const MAX_DEFERRED_DESTROYED: usize = 1024;
const MAX_DEFERRED_DESTROYED_IDS: usize = 8192;
const INTERNAL_ID_BASE: i64 = -1_000_000_000;
const INTERNAL_ID_MIN: i64 = -2_000_000_000;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(in crate::workspace::web_proxy) enum ResolvedTarget<'a> {
    Target(&'a str),
    BrowserGlobal,
    UnknownSession,
}

/// 有界 FIFO 映射表：达到容量上限时淘汰最早插入项，防止单连接长期运行无限增长。
pub(super) struct BoundedMap<K, V> {
    cap: usize,
    pub(super) map: HashMap<K, V>,
    order: VecDeque<K>,
}

impl<K: Eq + Hash + Clone, V> BoundedMap<K, V> {
    pub(super) fn new(cap: usize) -> Self {
        Self {
            cap,
            map: HashMap::new(),
            order: VecDeque::new(),
        }
    }

    pub(super) fn insert(&mut self, key: K, val: V) {
        if let Some(slot) = self.map.get_mut(&key) {
            *slot = val;
            return;
        }
        while self.order.len() >= self.cap {
            if let Some(oldest) = self.order.pop_front() {
                self.map.remove(&oldest);
            }
        }
        self.order.push_back(key.clone());
        self.map.insert(key, val);
    }

    pub(super) fn remove<Q: ?Sized + Eq + Hash>(&mut self, key: &Q) -> Option<V>
    where
        K: Borrow<Q>,
    {
        let val = self.map.remove(key)?;
        self.order.retain(|e| e.borrow() != key);
        Some(val)
    }

    pub(super) fn clear(&mut self) {
        self.map.clear();
        self.order.clear();
    }
}

/// 单条 CDP WebSocket 连接的鉴权与会话路由状态。
pub(in crate::workspace::web_proxy) struct ProxyGuardState {
    pub(in crate::workspace::web_proxy) session_targets: HashMap<String, String>,
    pub(in crate::workspace::web_proxy) pending_create_ids: HashSet<(String, String)>,
    pub(super) pending_create_context_ids: HashSet<(String, String)>,
    pub(super) pending_dispose_context_ids: HashMap<(String, String), String>,
    pub(super) deferred_create_events: VecDeque<(String, Value)>,
    pub(super) deferred_destroyed: BoundedMap<String, Value>,
    pub(super) deferred_destroyed_ids: HashSet<String>,
    pub(super) deferred_detached: BoundedMap<String, ()>,
    pub(super) blocked_ports: Vec<u16>,
    session_parents: HashMap<String, String>,
    pub(super) known_targets: BoundedMap<String, ()>,
    pending_detach_sids: BoundedMap<String, Option<String>>,
    internal_request_ids: BoundedMap<i64, ()>,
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
            deferred_destroyed: BoundedMap::new(MAX_DEFERRED_DESTROYED),
            deferred_destroyed_ids: HashSet::new(),
            deferred_detached: BoundedMap::new(MAX_DEFERRED_CREATE_EVENTS),
            blocked_ports: blocked_ports.iter().copied().filter(|&p| p > 0).collect(),
            session_parents: HashMap::new(),
            known_targets: BoundedMap::new(MAX_KNOWN_TARGETS),
            pending_detach_sids: BoundedMap::new(MAX_TRACKED_CDP_SESSIONS),
            internal_request_ids: BoundedMap::new(MAX_TRACKED_CDP_SESSIONS),
            next_internal_id: INTERNAL_ID_BASE,
        };
        if !page_target_id.is_empty() {
            state.track_known_target(page_target_id);
        }
        state
    }

    pub(super) fn has_pending_request_id(&self, key: &(String, String)) -> bool {
        self.pending_create_ids.contains(key)
            || self.pending_create_context_ids.contains(key)
            || self.pending_dispose_context_ids.contains_key(key)
    }

    pub(super) fn track_known_target(&mut self, tid: &str) {
        if !tid.is_empty() {
            self.known_targets.insert(tid.to_owned(), ());
        }
    }

    pub(super) fn record_attached_session(
        &mut self,
        sid: &str,
        mapped_tid: String,
        parent_sid: Option<&str>,
    ) {
        self.session_targets.insert(sid.to_owned(), mapped_tid);
        if let Some(parent) = parent_sid.filter(|s| !s.is_empty()) {
            self.session_parents
                .insert(sid.to_owned(), parent.to_owned());
        } else {
            self.session_parents.remove(sid);
        }
    }

    pub(super) fn prune_unowned_sessions(&mut self, web: &WebPreviewManager, owner_id: &str) {
        self.session_targets
            .retain(|_, tid| web.is_target_owned(tid, owner_id));
        self.session_parents
            .retain(|sid, _| self.session_targets.contains_key(sid));
    }

    /// 销毁目标时回收其全部附着会话并保留父子关系，防止父级先解绑时误吞子 OOPIF/worker 解绑事件。
    pub(super) fn mark_destroyed_target_sessions(&mut self, tid: &str) -> bool {
        let evicted: Vec<String> = self
            .session_targets
            .iter()
            .filter(|(_, mapped)| mapped.as_str() == tid)
            .map(|(sid, _)| sid.clone())
            .collect();
        for sid in &evicted {
            self.session_targets.remove(sid);
            let parent = self.session_parents.remove(sid);
            self.pending_detach_sids.insert(sid.clone(), parent);
        }
        !evicted.is_empty()
    }

    fn matches_child_parent(&self, parent: &str, child: &str) -> (bool, bool) {
        let active = self.session_targets.contains_key(child)
            && self.session_parents.get(child).map(String::as_str) == Some(parent);
        let pending = self
            .pending_detach_sids
            .map
            .get(child)
            .and_then(|p| p.as_deref())
            == Some(parent);
        (active, pending)
    }

    /// 校验带顶层 `sessionId` 的上游事件是否放行（允许已销毁父会话下待收尾的子级 detach）。
    pub(super) fn is_authorized_top_session_for_event(&self, top_sid: &str, val: &Value) -> bool {
        if self.session_targets.contains_key(top_sid) {
            return true;
        }
        if val.get("method").and_then(Value::as_str) != Some("Target.detachedFromTarget") {
            return false;
        }
        val.pointer("/params/sessionId")
            .and_then(Value::as_str)
            .is_some_and(|child| {
                let (active, pending) = self.matches_child_parent(top_sid, child);
                active || pending
            })
    }

    /// 精确消费单个解绑会话：仅移除匹配的 `sid`，不影响同一父目标下其他未到达的子级 detach。
    pub(super) fn take_detached_session(&mut self, top_sid: Option<&str>, sid: &str) -> bool {
        if let Some(parent) = top_sid {
            let (active, pending) = self.matches_child_parent(parent, sid);
            if active {
                self.session_targets.remove(sid);
                self.session_parents.remove(sid);
                return true;
            }
            return pending && self.pending_detach_sids.remove(sid).is_some();
        }
        if self.session_targets.remove(sid).is_some() {
            self.session_parents.remove(sid);
            return true;
        }
        self.pending_detach_sids.remove(sid).is_some()
    }

    pub(super) fn record_deferred_destroyed(&mut self, tid: &str, ev: Value) {
        if self.deferred_destroyed_ids.len() < MAX_DEFERRED_DESTROYED_IDS {
            self.deferred_destroyed_ids.insert(tid.to_owned());
        }
        self.deferred_destroyed.insert(tid.to_owned(), ev);
    }

    pub(super) fn take_deferred_destroyed(&mut self, tid: &str) -> (bool, Option<Value>) {
        let was_dead = self.deferred_destroyed_ids.remove(tid);
        let ev = self.deferred_destroyed.remove(tid);
        (was_dead || ev.is_some(), ev)
    }

    pub(super) fn clear_deferred_destroyed(&mut self) {
        self.deferred_destroyed.clear();
        self.deferred_destroyed_ids.clear();
    }

    pub(super) fn is_deferred_dead(&self, tid: &str, ev: &Value) -> bool {
        self.deferred_destroyed_ids.contains(tid)
            || self.deferred_destroyed.map.contains_key(tid)
            || ev
                .pointer("/params/sessionId")
                .and_then(Value::as_str)
                .is_some_and(|sid| self.deferred_detached.map.contains_key(sid))
    }

    pub(super) fn alloc_internal_id(&mut self) -> i64 {
        let id = self.next_internal_id;
        self.next_internal_id = if id <= INTERNAL_ID_MIN {
            INTERNAL_ID_BASE
        } else {
            id - 1
        };
        self.internal_request_ids.insert(id, ());
        id
    }

    pub(super) fn take_internal_id(&mut self, id: i64) -> bool {
        self.internal_request_ids.remove(&id).is_some()
    }
}

pub enum UpstreamAction {
    Forward,
    Rewrite(Value),
    ForwardMany {
        to_client: Vec<Value>,
        to_upstream: Vec<Value>,
    },
    Drop,
    DropAndSendUpstream(Vec<Value>),
}

/// 严禁在任何连接（含页面 WS 与 flattened 会话）调用的危险或跨会话方法。
pub(super) const FORBIDDEN_METHODS: &[&str] = &[
    "Target.exposeDevToolsProtocol",
    "Target.sendMessageToTarget",
    "Target.attachToBrowserTarget",
    "Browser.close",
    "Browser.crash",
    "Browser.crashGpuProcess",
    "Page.setDownloadBehavior",
];

/// 页级会话（直连页面 WS 与 flattened 会话）禁止调用的跨上下文 Cookie、缓存清除与已废弃请求改写方法。
pub(super) const PAGE_FORBIDDEN_METHODS: &[&str] = &[
    "Network.getAllCookies",
    "Network.setCookie",
    "Network.setCookies",
    "Network.deleteCookies",
    "Network.clearBrowserCookies",
    "Network.clearBrowserCache",
    "Network.continueInterceptedRequest",
    "Storage.getCookies",
    "Storage.setCookies",
    "Storage.clearCookies",
    "Storage.clearDataForOrigin",
    "Storage.clearDataForStorageKey",
];

/// 全局禁止的危险/宿主机级/跨会话 CDP 域（浏览器级、页面 WS 与 flattened 会话均阻断）。
const FORBIDDEN_DOMAINS: &str = "Extensions Tethering Tracing SystemInfo PWA FileSystem Memory \
    BackgroundService Autofill Cast DeviceAccess BluetoothEmulation FedCm HeadlessExperimental";

/// `BrowserGlobal` 域默认拒绝白名单。
const BROWSER_GLOBAL_ALLOWED_METHODS: &str = "Target.setAutoAttach Target.setDiscoverTargets \
    Target.getTargets Target.getTargetInfo Target.createTarget Target.createBrowserContext \
    Target.disposeBrowserContext Target.getBrowserContexts Browser.getVersion \
    Browser.setDownloadBehavior Browser.cancelDownload Browser.grantPermissions \
    Browser.resetPermissions Browser.setPermission Storage.getCookies Storage.setCookies \
    Storage.clearCookies";

/// 页面级 WS 与 flattened 页会话统一允许的受控页面调试域白名单。
const PAGE_ALLOWED_DOMAINS: &str = "Accessibility Animation Audits CSS CacheStorage Console DOM \
    DOMDebugger DOMSnapshot DOMStorage Debugger Emulation Fetch HeapProfiler IO IndexedDB Input \
    Inspector LayerTree Log Media Network Overlay Page Performance Profiler Runtime Security \
    WebAudio";

const TARGET_SCOPED_METHODS: &str = "Target.attachToTarget Target.detachFromTarget \
    Target.closeTarget Target.activateTarget Target.getTargetInfo";

fn list_contains(space_sep: &str, needle: &str) -> bool {
    space_sep
        .split_ascii_whitespace()
        .any(|item| item == needle)
}

pub(super) fn is_globally_forbidden_method(method: &str) -> bool {
    FORBIDDEN_METHODS.contains(&method)
        || method
            .split_once('.')
            .is_some_and(|(d, _)| list_contains(FORBIDDEN_DOMAINS, d))
}

pub(super) fn is_page_allowed_method(method: &str, allow_flattened_auto_attach: bool) -> bool {
    if is_globally_forbidden_method(method) || PAGE_FORBIDDEN_METHODS.contains(&method) {
        return false;
    }
    if allow_flattened_auto_attach && method == "Target.setAutoAttach" {
        return true;
    }
    method
        .split_once('.')
        .is_some_and(|(d, cmd)| !cmd.is_empty() && list_contains(PAGE_ALLOWED_DOMAINS, d))
}

pub(super) fn is_browser_global_allowed_method(method: &str) -> bool {
    list_contains(BROWSER_GLOBAL_ALLOWED_METHODS, method)
}

pub(super) fn is_target_scoped_method(method: &str) -> bool {
    list_contains(TARGET_SCOPED_METHODS, method)
}

pub(super) use super::redirect::{
    cdp_id_key, has_top_level_session_id, is_reserved_client_id, json_str,
};

pub(super) fn validate_download_behavior_kind(val: &Value) -> Result<&str, &'static str> {
    let params = val
        .get("params")
        .and_then(Value::as_object)
        .ok_or("setDownloadBehavior 缺少合法参数对象")?;
    let behavior = params
        .get("behavior")
        .and_then(Value::as_str)
        .ok_or("setDownloadBehavior 缺少 behavior 参数")?;
    match behavior {
        "deny" | "default" | "allow" | "allowAndName" => Ok(behavior),
        _ => Err("不支持的浏览器下载行为"),
    }
}

pub(super) fn sanitize_download_behavior(
    data_dir: &Path,
    owner_id: &str,
    val: &mut Value,
) -> Result<(), &'static str> {
    let behavior = validate_download_behavior_kind(val)?.to_owned();
    let params = val
        .get_mut("params")
        .and_then(Value::as_object_mut)
        .ok_or("setDownloadBehavior 缺少合法参数对象")?;
    match behavior.as_str() {
        "deny" | "default" => Ok(()),
        "allow" | "allowAndName" => {
            let explicit = match params.get("downloadPath") {
                None | Some(Value::Null) => None,
                Some(Value::String(raw)) if raw.is_empty() => None,
                Some(Value::String(raw)) if raw.trim().is_empty() => {
                    return Err("安全限制：downloadPath 不能仅包含空白字符");
                }
                Some(Value::String(raw)) => Some(raw.clone()),
                Some(_) => return Err("安全限制：downloadPath 参数类型无效"),
            };
            let safe_path = match explicit {
                None => owner_download_subdir(data_dir, owner_id)?,
                Some(raw) => resolve_owner_download_path(data_dir, owner_id, &raw)?,
            };
            // 强制将 "allow" 重写为 "allowAndName"，禁止保留不受控原始文件名或点文件直写宿主机。
            params.insert(
                "behavior".to_owned(),
                Value::String("allowAndName".to_owned()),
            );
            params.insert(
                "downloadPath".to_owned(),
                Value::String(strip_verbatim_prefix(&safe_path.to_string_lossy())),
            );
            Ok(())
        }
        _ => Err("不支持的浏览器下载行为"),
    }
}

pub(super) fn extract_browser_context_id<'a>(
    method: &str,
    val: &'a Value,
) -> Result<Option<&'a str>, &'static str> {
    let raw = val.pointer("/params/browserContextId");
    if method == "Target.disposeBrowserContext" {
        return raw
            .and_then(Value::as_str)
            .filter(|s| !s.trim().is_empty())
            .map(Some)
            .ok_or("安全限制：该方法必须携带有效的非空 browserContextId");
    }
    let Some(ctx_val) = raw else {
        return Ok(None);
    };
    ctx_val
        .as_str()
        .filter(|s| !s.trim().is_empty())
        .map(Some)
        .ok_or("安全限制：browserContextId 必须为非空字符串")
}

pub(super) fn validate_create_context_params(val: &Value) -> Result<(), &'static str> {
    match val.get("params") {
        None | Some(Value::Null) => Ok(()),
        Some(Value::Object(map))
            if map
                .iter()
                .all(|(k, v)| k == "disposeOnDetach" && v.is_boolean()) =>
        {
            Ok(())
        }
        Some(Value::Object(_)) => {
            Err("安全限制：createBrowserContext 仅允许可选布尔字段 disposeOnDetach")
        }
        Some(_) => Err("安全限制：createBrowserContext 的 params 必须为对象或 null"),
    }
}

pub(super) fn extract_file_input_paths(val: &Value) -> Result<Vec<String>, &'static str> {
    let arr = val
        .pointer("/params/files")
        .and_then(Value::as_array)
        .ok_or("DOM.setFileInputFiles 缺少有效的 files 数组参数")?;
    arr.iter()
        .map(|i| {
            i.as_str()
                .map(str::to_owned)
                .ok_or("DOM.setFileInputFiles 的 files 元素必须为字符串")
        })
        .collect()
}

fn lookup_session<'a>(sessions: &'a HashMap<String, String>, sid: &str) -> ResolvedTarget<'a> {
    sessions
        .get(sid)
        .map_or(ResolvedTarget::UnknownSession, |t| {
            ResolvedTarget::Target(t)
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
            .map_or(ResolvedTarget::UnknownSession, |s| {
                lookup_session(session_targets, s)
            });
    }
    if method == "Target.detachFromTarget" {
        if let Some(sid) = json_str(val, "/params/sessionId") {
            return lookup_session(session_targets, sid);
        }
        return json_str(val, "/params/targetId")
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

/// 丢弃 `Target.attachedToTarget`：无条件回发 `Target.detachFromTarget`，若处于调试暂停态则先释放。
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
        cmds.push(json!({
            "id": guard.alloc_internal_id(), "sessionId": sid,
            "method": "Runtime.runIfWaitingForDebugger", "params": {}
        }));
    }
    let mut detach = json!({
        "id": guard.alloc_internal_id(), "method": "Target.detachFromTarget",
        "params": { "sessionId": sid }
    });
    if let Some(parent) = json_str(val, "/sessionId") {
        detach["sessionId"] = Value::String(parent.to_owned());
    }
    cmds.push(detach);
    UpstreamAction::DropAndSendUpstream(cmds)
}

pub(super) fn collect_drop_cmds(ev: &Value, guard: &mut ProxyGuardState, out: &mut Vec<Value>) {
    if ev.get("method").and_then(Value::as_str) == Some("Target.attachedToTarget")
        && let Some(sid) = json_str(ev, "/params/sessionId")
        && let UpstreamAction::DropAndSendUpstream(cmds) = drop_attached_target(ev, sid, guard)
    {
        out.extend(cmds);
    }
}

pub(super) fn maybe_defer_create_event(
    guard: &mut ProxyGuardState,
    val: Value,
) -> Option<UpstreamAction> {
    if guard.pending_create_ids.is_empty() || val.get("sessionId").is_some() {
        return None;
    }
    let tid = json_str(&val, "/params/targetInfo/targetId")?;
    if val
        .pointer("/params/targetInfo/type")
        .and_then(Value::as_str)
        .is_some_and(|t| t != "page")
    {
        return None;
    }
    let mut to_upstream = Vec::new();
    while guard.deferred_create_events.len() >= MAX_DEFERRED_CREATE_EVENTS {
        if let Some((evicted_tid, evicted)) = guard.deferred_create_events.pop_front()
            && !guard.is_deferred_dead(&evicted_tid, &evicted)
        {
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
