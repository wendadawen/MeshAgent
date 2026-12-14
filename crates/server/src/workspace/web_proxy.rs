//! 按根会话隔离的本机薄 CDP 代理：让每个会话的 `@playwright/mcp` 共享宿主机 Chrome 登录态，
//! 同时在 CDP 协议层物理隔离标签页（绝不看见或抢占其他会话页面）并向 UI 实时推送标签页变更。

use std::collections::{HashMap, HashSet};
use std::net::SocketAddr;
use std::path::Path;
use std::sync::{Arc, Mutex as StdMutex};
use std::time::{Duration, Instant};

use futures_util::{StreamExt, stream::SplitSink};
use mesh_protocol::ExternalMcpServer;
use serde_json::{Value, json};
use tokio::io::AsyncWriteExt;
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::{Notify, watch};
use tokio::time::timeout;
use tokio_tungstenite::tungstenite::{
    Message,
    handshake::server::{ErrorResponse, Request, Response},
    protocol::WebSocketConfig,
};
use tokio_tungstenite::{MaybeTlsStream, WebSocketStream};
use uuid::Uuid;

use crate::workspace::loopback_mcp::arm_shutdown;
use crate::workspace::traits::WorkspaceError;
use crate::workspace::web::{ProxyTargetDecision, WebPreviewManager};
use crate::workspace::web_stream::send_ws_timed as write;

#[path = "web_proxy_handshake.rs"]
mod handshake;
use handshake::{PrefixedStream, accept_loop, handle_conn};

const SYNTH_ID_BASE: u64 = 900_000_000;
const MAX_DEFERRED_EVENTS: usize = 256;
const NOTIFY_DEBOUNCE: Duration = Duration::from_millis(250);
const WRITE_TIMEOUT: Duration = Duration::from_secs(5);
const HTTP_READ_TIMEOUT: Duration = Duration::from_secs(5);
const MAX_HTTP_REQ_BYTES: usize = 8192;
const ERR_NOT_OWNED: &str = "target does not belong to this session";
const ERR_CLOSE: &str = "closing shared browser is not allowed";

#[derive(Default)]
struct TokenBook(HashMap<String, String>, HashMap<String, String>);

/// Hub 托管的按根会话分片 CDP 代理（零外部依赖，仅监听本机回环）。
pub struct WebCdpProxy {
    addr: SocketAddr,
    web: WebPreviewManager,
    tokens: StdMutex<TokenBook>,
    shutdown: Arc<Notify>,
}

impl WebCdpProxy {
    pub async fn start(web: WebPreviewManager) -> Result<Arc<Self>, WorkspaceError> {
        let listener = TcpListener::bind("127.0.0.1:0")
            .await
            .map_err(|e| WorkspaceError::Io(format!("绑定浏览器 CDP 代理端口失败: {e}")))?;
        let addr = listener
            .local_addr()
            .map_err(|e| WorkspaceError::Io(format!("读取浏览器 CDP 代理端口失败: {e}")))?;
        let shutdown = Arc::new(Notify::new());
        let proxy = Arc::new(Self {
            addr,
            web,
            tokens: StdMutex::default(),
            shutdown: Arc::clone(&shutdown),
        });
        let p = Arc::clone(&proxy);
        let stop = arm_shutdown(&shutdown);
        tokio::spawn(async move {
            // 接入循环退出后关闭发送端，同时取消所有握手、在途写入与存量转发。
            let (running, _) = watch::channel(());
            accept_loop(
                stop,
                || listener.accept(),
                |(stream, _)| {
                    let conn = handle_conn(Arc::clone(&p), stream);
                    let mut stop = running.subscribe();
                    tokio::spawn(async move {
                        tokio::select! { _ = stop.changed() => {}, _ = conn => {} }
                    });
                },
            )
            .await;
        });
        Ok(proxy)
    }

    pub fn shutdown_handle(&self) -> Arc<Notify> {
        Arc::clone(&self.shutdown)
    }

    /// 为指定根会话签发或复用专属回环 `--cdp-endpoint` 地址。
    pub fn endpoint_for_owner(&self, owner_id: &str) -> String {
        let mut book = self.tokens.lock().unwrap_or_else(|e| e.into_inner());
        let tok = book.0.get(owner_id).cloned().unwrap_or_else(|| {
            let tok = Uuid::new_v4().simple().to_string();
            book.0.insert(owner_id.to_owned(), tok.clone());
            book.1.insert(tok.clone(), owner_id.to_owned());
            tok
        });
        format!("http://127.0.0.1:{}/{tok}", self.addr.port())
    }

    /// 生成挂载给当前会话的专属 `browser` MCP 配置（父会话与子会话复用同一 `owner_id`）。
    pub fn mcp_for_owner(&self, owner_id: &str, data_dir: &Path) -> Option<ExternalMcpServer> {
        let command = std::env::current_exe().ok()?.to_string_lossy().into_owned();
        let data = data_dir.to_string_lossy();
        let ep = self.endpoint_for_owner(owner_id);
        let args = ["browser-mcp", "--data-dir", &data, "--cdp-endpoint", &ep]
            .map(str::to_owned)
            .into();
        Some(ExternalMcpServer {
            name: "browser".into(),
            command,
            args,
            env: Vec::new(),
        })
    }

    fn resolve_token(&self, token: &str) -> Option<String> {
        let book = self.tokens.lock().unwrap_or_else(|e| e.into_inner());
        book.1.get(token).cloned()
    }
}

async fn handle_http(proxy: Arc<WebCdpProxy>, mut stream: TcpStream, req: &str) {
    let path = req
        .lines()
        .next()
        .and_then(|l| l.split_whitespace().nth(1))
        .unwrap_or("");
    let (code, payload) = match split_token_path(path)
        .filter(|(_, r)| matches!(r.trim_end_matches('/'), "json/version" | "json/list" | "json"))
    {
        None => (404, json!({"error": "not found"})),
        Some((token, rest)) => match proxy.resolve_token(token) {
            None => (403, json!({"error": "forbidden"})),
            Some(owner_id) => match proxy.web.ensure_browser(&owner_id).await {
                Err(e) => (502, json!({"error": e.to_string()})),
                Ok(info) if rest.trim_end_matches('/') == "json/version" => {
                    match proxy.web.browser_version_json(info.port).await {
                        Err(e) => (502, json!({"error": e.to_string()})),
                        Ok(mut ver) => {
                            if let Some(p) = fstr(Some(&ver), "webSocketDebuggerUrl").and_then(extract_ws_path) {
                                ver["webSocketDebuggerUrl"] = Value::String(format!("ws://127.0.0.1:{}/{token}{p}", proxy.addr.port()));
                            }
                            (200, ver)
                        }
                    }
                }
                Ok(info) => (200, Value::Array(info.targets.into_iter().map(|t| {
                    json!({"id": t.id, "type": "page", "title": t.title, "url": t.url, "webSocketDebuggerUrl": t.ws_url})
                }).collect())),
            },
        },
    };
    let _ = timeout(WRITE_TIMEOUT, write_http_json(&mut stream, code, &payload)).await;
}

async fn handle_ws(proxy: Arc<WebCdpProxy>, stream: PrefixedStream) {
    let mut path = String::new();
    let mut cfg = WebSocketConfig::default();
    cfg.max_message_size = Some(16 << 20);
    cfg.max_frame_size = Some(16 << 20);
    let accept = tokio_tungstenite::accept_hdr_async_with_config(
        stream,
        |req: &Request, resp: Response| -> Result<Response, ErrorResponse> {
            path = req.uri().path().to_owned();
            Ok(resp)
        },
        Some(cfg),
    );
    if let Ok(Ok(client_ws)) = timeout(HTTP_READ_TIMEOUT, accept).await
        && let Some(owner_id) = split_token_path(&path).and_then(|(t, _)| proxy.resolve_token(t))
        && let Ok(info) = proxy.web.ensure_browser(&owner_id).await
        && let Ok(ver) = proxy.web.browser_version_json(info.port).await
        && let Some(real_ws) = fstr(Some(&ver), "webSocketDebuggerUrl")
        && let Ok(Ok((up_ws, _))) = timeout(
            HTTP_READ_TIMEOUT,
            tokio_tungstenite::connect_async_with_config(real_ws, Some(cfg), false),
        )
        .await
    {
        run_filtered_relay(proxy.web.clone(), owner_id, client_ws, up_ws).await;
    }
}

type ClientSink = SplitSink<WebSocketStream<PrefixedStream>, Message>;
type UpSink = SplitSink<WebSocketStream<MaybeTlsStream<TcpStream>>, Message>;

fn pstr<'a>(v: &'a Value, ptr: &str) -> &'a str {
    v.pointer(ptr).and_then(Value::as_str).unwrap_or("")
}

fn fstr<'a>(v: Option<&'a Value>, key: &str) -> Option<&'a str> {
    v.and_then(|o| o.get(key)).and_then(Value::as_str)
}

enum Pending {
    Create,
    Attach(String),
    GetTargets,
    Close(String),
}

struct Deferred(String, String, String);

#[derive(Default)]
struct RelayMaps {
    attached: HashMap<String, String>,
    pending: HashMap<u64, Pending>,
    known_non_page: HashSet<String>,
    deferred: Vec<Deferred>,
    last_notify: Option<Instant>,
}

struct RelayState {
    web: WebPreviewManager,
    owner_id: String,
    generation: u64,
    c_sink: ClientSink,
    u_sink: UpSink,
    maps: RelayMaps,
    synth_id: u64,
}

impl RelayState {
    fn creating(&self) -> bool {
        self.maps
            .pending
            .values()
            .any(|p| matches!(p, Pending::Create))
    }

    async fn send_err(&mut self, id: Option<u64>, msg: &str) -> bool {
        let Some(mid) = id else { return true };
        let body = json!({"id": mid, "error": {"code": -32000, "message": msg}}).to_string();
        write(&mut self.c_sink, Message::Text(body.into())).await
    }

    async fn is_owned(&self, tid: &str) -> bool {
        !tid.is_empty() && self.web.proxy_owner_of(tid).await.as_deref() == Some(&self.owner_id)
    }

    /// 返回 `Some(true)` 放行、`None` 暂存等待 `createTarget` 回执、`Some(false)` 拒绝。
    async fn classify(
        &mut self,
        ti: Option<&Value>,
        defer: bool,
        notify_all: bool,
    ) -> Option<bool> {
        use ProxyTargetDecision as D;
        let (ttype, tid) = (
            fstr(ti, "type").unwrap_or(""),
            fstr(ti, "targetId").unwrap_or(""),
        );
        let (op, frame, url) = (
            fstr(ti, "openerId"),
            fstr(ti, "openerFrameId"),
            fstr(ti, "url"),
        );
        match self
            .web
            .proxy_classify_target(&self.owner_id, ttype, tid, op, frame, url)
            .await
        {
            D::OwnedPage { claimed } => {
                if claimed || notify_all {
                    self.notify(Some(tid.to_owned()), claimed);
                }
                Some(true)
            }
            D::NonPage => {
                if !tid.is_empty() {
                    self.maps.known_non_page.insert(tid.to_owned());
                }
                Some(true)
            }
            D::UnownedPage if defer && self.creating() => None,
            D::UnownedPage | D::Reject => Some(false),
        }
    }

    async fn detach_unowned(&mut self, sid: &str, waiting: bool) -> bool {
        if sid.is_empty() {
            return true;
        }
        let msgs = [
            waiting.then(|| json!({"id": self.synth_id, "sessionId": sid, "method": "Runtime.runIfWaitingForDebugger"})),
            Some(json!({"id": self.synth_id + u64::from(waiting), "method": "Target.detachFromTarget", "params": {"sessionId": sid}})),
        ];
        self.synth_id += 1 + u64::from(waiting);
        for msg in msgs.into_iter().flatten() {
            if !write(&mut self.u_sink, Message::Text(msg.to_string().into())).await {
                return false;
            }
        }
        true
    }

    fn notify(&mut self, active: Option<String>, force: bool) {
        let now = Instant::now();
        let ready = self
            .maps
            .last_notify
            .is_none_or(|t| now.duration_since(t) >= NOTIFY_DEBOUNCE);
        if force || ready {
            self.maps.last_notify = Some(now);
            self.web.notify_targets_changed(&self.owner_id, active);
        }
    }

    fn defer(&mut self, allow: bool, tid: &str, sid: &str, known_only: bool, text: String) {
        if !allow || self.maps.deferred.len() >= MAX_DEFERRED_EVENTS {
            return;
        }
        let known = (!tid.is_empty() && self.maps.deferred.iter().any(|e| e.0 == tid))
            || (!sid.is_empty() && self.maps.deferred.iter().any(|e| e.1 == sid));
        if !known_only || (self.creating() && known) {
            self.maps
                .deferred
                .push(Deferred(tid.to_owned(), sid.to_owned(), text));
        }
    }

    async fn handle_client(&mut self, text: String) -> bool {
        let Ok(val) = serde_json::from_str::<Value>(&text) else {
            return write(&mut self.u_sink, Message::Text(text.into())).await;
        };
        let (id, sid) = (
            val.get("id").and_then(Value::as_u64),
            pstr(&val, "/sessionId"),
        );
        if !sid.is_empty() && !self.maps.attached.contains_key(sid) {
            return self.send_err(id, ERR_NOT_OWNED).await;
        }
        let pending = match pstr(&val, "/method") {
            "Browser.close" => return self.send_err(id, ERR_CLOSE).await,
            "Target.createTarget" => Some(Pending::Create),
            "Target.getTargets" => Some(Pending::GetTargets),
            m @ ("Target.closeTarget" | "Target.activateTarget") => {
                let tid = pstr(&val, "/params/targetId");
                if !self.is_owned(tid).await {
                    return self.send_err(id, ERR_NOT_OWNED).await;
                }
                if m == "Target.closeTarget" {
                    Some(Pending::Close(tid.to_owned()))
                } else {
                    self.notify(Some(tid.to_owned()), true);
                    None
                }
            }
            m @ ("Target.attachToTarget" | "Target.getTargetInfo") => {
                let opt = val.pointer("/params/targetId").and_then(Value::as_str);
                let tid = opt.unwrap_or("");
                if (m == "Target.attachToTarget" || opt.is_some())
                    && !self.is_owned(tid).await
                    && !self.maps.known_non_page.contains(tid)
                {
                    return self.send_err(id, ERR_NOT_OWNED).await;
                }
                (m == "Target.attachToTarget").then(|| Pending::Attach(tid.to_owned()))
            }
            "Page.navigate" => {
                if let Some(tid) = self.maps.attached.get(sid) {
                    self.notify(Some(tid.clone()), true);
                }
                None
            }
            _ => None,
        };
        if let (Some(id), Some(request)) = (id, pending) {
            self.maps.pending.insert(id, request);
        }
        write(&mut self.u_sink, Message::Text(text.into())).await
    }

    async fn handle_up_event(&mut self, val: Value, text: String, allow_defer: bool) -> bool {
        match pstr(&val, "/method") {
            m @ ("Target.attachedToTarget"
            | "Target.targetCreated"
            | "Target.targetInfoChanged") => {
                let is_attach = m == "Target.attachedToTarget";
                let sid = if is_attach {
                    pstr(&val, "/params/sessionId")
                } else {
                    ""
                }
                .to_owned();
                let waiting = is_attach
                    && val.pointer("/params/waitingForDebugger") == Some(&Value::Bool(true));
                let psid = pstr(&val, "/sessionId");
                if is_attach && !psid.is_empty() && !self.maps.attached.contains_key(psid) {
                    return self.detach_unowned(&sid, waiting).await;
                }
                let tid = pstr(&val, "/params/targetInfo/targetId").to_owned();
                let ti = val.pointer("/params/targetInfo");
                match self.classify(ti, allow_defer, !is_attach).await {
                    Some(true) if is_attach && !sid.is_empty() => {
                        self.maps.attached.insert(sid, tid);
                    }
                    Some(true) => {}
                    None if self.maps.deferred.len() < MAX_DEFERRED_EVENTS => {
                        self.defer(true, &tid, &sid, false, text);
                        return true;
                    }
                    None | Some(false) => {
                        return !is_attach || self.detach_unowned(&sid, waiting).await;
                    }
                }
            }
            "Target.targetDestroyed" => {
                let tid = pstr(&val, "/params/targetId").to_owned();
                if self.web.proxy_remove_target(&tid, &self.owner_id).await {
                    self.notify(None, true);
                } else if !self.maps.known_non_page.remove(&tid)
                    && !self.maps.attached.values().any(|id| id == &tid)
                {
                    self.defer(allow_defer, &tid, "", true, text);
                    return true;
                }
            }
            m => {
                let detach = m == "Target.detachedFromTarget";
                let ptr = if detach {
                    "/params/sessionId"
                } else {
                    "/sessionId"
                };
                let sid = pstr(&val, ptr).to_owned();
                let missing = !sid.is_empty()
                    && if detach {
                        self.maps.attached.remove(&sid).is_none()
                    } else {
                        !self.maps.attached.contains_key(&sid)
                    };
                if missing {
                    self.defer(allow_defer, "", &sid, true, text);
                    return true;
                }
            }
        }
        write(&mut self.c_sink, Message::Text(text.into())).await
    }

    async fn flush_deferred(&mut self, only: Option<&str>) -> bool {
        let queued = std::mem::take(&mut self.maps.deferred);
        let mut ready_sids = HashSet::new();
        for ev in queued {
            if let Some(target) = only {
                if ev.0 != target && (ev.1.is_empty() || !ready_sids.contains(&ev.1)) {
                    self.maps.deferred.push(ev);
                    continue;
                }
                if ev.0 == target && !ev.1.is_empty() {
                    ready_sids.insert(ev.1.clone());
                }
            }
            if let Ok(val) = serde_json::from_str(&ev.2)
                && !self.handle_up_event(val, ev.2, false).await
            {
                return false;
            }
        }
        true
    }

    async fn handle_up(&mut self, text: String) -> bool {
        let Ok(mut val) = serde_json::from_str::<Value>(&text) else {
            return write(&mut self.c_sink, Message::Text(text.into())).await;
        };
        if let Some(mid) = val.get("id").and_then(Value::as_u64) {
            if mid >= SYNTH_ID_BASE {
                return true;
            }
            match self.maps.pending.remove(&mid) {
                Some(Pending::Create) => {
                    let created = val.pointer("/result/targetId").and_then(Value::as_str);
                    if let Some(tid) = created
                        && self
                            .web
                            .proxy_commit_target(tid, &self.owner_id, self.generation)
                            .await
                    {
                        self.notify(Some(tid.to_owned()), true);
                    }
                    let more = self.creating();
                    if (!more || created.is_some())
                        && !self.flush_deferred(if more { created } else { None }).await
                    {
                        return false;
                    }
                }
                Some(Pending::Close(tid)) => {
                    if val.get("error").is_none()
                        && val.get("result").is_some_and(Value::is_object)
                        && val.pointer("/result/success") != Some(&Value::Bool(false))
                        && self.web.proxy_remove_target(&tid, &self.owner_id).await
                    {
                        self.notify(None, true);
                    }
                }
                Some(Pending::Attach(tid)) => {
                    let sid = pstr(&val, "/result/sessionId");
                    if !sid.is_empty() {
                        self.maps.attached.insert(sid.to_owned(), tid);
                    }
                }
                Some(Pending::GetTargets) => {
                    if let Some(arr) = val
                        .pointer_mut("/result/targetInfos")
                        .and_then(Value::as_array_mut)
                    {
                        let mut kept = Vec::with_capacity(arr.len());
                        for item in arr.drain(..) {
                            if self.classify(Some(&item), false, false).await == Some(true) {
                                kept.push(item);
                            }
                        }
                        *arr = kept;
                        return write(&mut self.c_sink, Message::Text(val.to_string().into()))
                            .await;
                    }
                }
                None => {}
            }
        }
        self.handle_up_event(val, text, true).await
    }
}

async fn run_filtered_relay(
    web: WebPreviewManager,
    owner_id: String,
    client_ws: WebSocketStream<PrefixedStream>,
    up_ws: WebSocketStream<MaybeTlsStream<TcpStream>>,
) {
    let ((c_sink, mut c_stream), (u_sink, mut u_stream)) = (client_ws.split(), up_ws.split());
    let mut st = RelayState {
        generation: web.owner_generation(&owner_id).await,
        web,
        owner_id,
        c_sink,
        u_sink,
        maps: RelayMaps::default(),
        synth_id: SYNTH_ID_BASE,
    };
    loop {
        tokio::select! {
            msg = c_stream.next() => match msg {
                Some(Ok(Message::Text(t))) => if !st.handle_client(t.to_string()).await { break; },
                Some(Ok(m)) if !m.is_close() => if !write(&mut st.u_sink, m).await { break; },
                _ => break,
            },
            msg = u_stream.next() => match msg {
                Some(Ok(Message::Text(t))) => if !st.handle_up(t.to_string()).await { break; },
                Some(Ok(m)) if !m.is_close() => if !write(&mut st.c_sink, m).await { break; },
                _ => break,
            },
        }
    }
}

fn split_token_path(raw: &str) -> Option<(&str, &str)> {
    let (token, rest) = raw
        .split('?')
        .next()?
        .trim_start_matches('/')
        .split_once('/')?;
    (!token.is_empty()).then_some((token, rest))
}

fn extract_ws_path(ws_url: &str) -> Option<&str> {
    let rest = ws_url
        .strip_prefix("ws://")
        .or_else(|| ws_url.strip_prefix("wss://"))?;
    Some(&rest[rest.find('/')?..])
}

async fn write_http_json(stream: &mut TcpStream, status: u16, body: &Value) -> std::io::Result<()> {
    let payload = serde_json::to_vec(body).unwrap_or_else(|_| b"{}".to_vec());
    let reason = [(200, "OK"), (403, "Forbidden"), (404, "Not Found")]
        .into_iter()
        .find_map(|(s, r)| (s == status).then_some(r))
        .unwrap_or("Bad Gateway");
    let head = format!(
        "HTTP/1.1 {status} {reason}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
        payload.len()
    );
    stream.write_all(head.as_bytes()).await?;
    stream.write_all(&payload).await?;
    stream.flush().await
}

#[cfg(test)]
#[path = "web_proxy_smoke.rs"]
mod smoke_tests;
