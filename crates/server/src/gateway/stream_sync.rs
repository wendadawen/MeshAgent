//! 配对撤销、断线补齐与帧发送辅助。

use std::collections::HashMap;
use std::sync::{Arc, Mutex as StdMutex};

use mesh_protocol::{
    ClientFrame, ErrorCode, ErrorPayload, Event, EventEnvelope, RpcResult, ServerFrame,
};
use mesh_transport::Channel;
use tokio::sync::{broadcast, mpsc, oneshot, watch};

use crate::gateway::AppState;
use crate::gateway::auth::{AuthService, Principal};
use crate::storage::StoreError;
use crate::workspace::web::WebFrames;

/// 交错补齐单步批量上限，确保大积压重连期间及时让出给入站心跳、紧急指令与撤销。
const CATCHUP_CHUNK_LIMIT: u32 = 16;
const VISIBLE_SEQ_SCAN_PAGE: u32 = 64;
const CHILD_CACHE_CAP: usize = 512;
const CONTROL_QUEUE_CAP: usize = 64;
const DATA_QUEUE_CAP: usize = 64;

#[path = "stream_filter.rs"]
mod stream_filter;
pub(super) use stream_filter::{
    CatchupBudget, FocusFilter, build_resync_events, is_stream_delta_event,
};

/// 单连接级子会话归属缓存与聚焦会话流控过滤器：
/// - 全局流仅推送子会话的状态、审批、提问与协作进度，不广播其海量正文与工具输出；
/// - 当 Link 显式设置聚焦会话或订阅集合时，过滤非聚焦顶层会话的高频流式正文增量。
#[derive(Default)]
pub(super) struct ChildSessionCache {
    entries: HashMap<String, bool>,
    focus: FocusFilter,
}

impl ChildSessionCache {
    #[cfg(test)]
    pub(super) fn set_focused(&mut self, session_id: Option<String>) {
        self.focus.set_focused(session_id);
    }

    #[cfg(test)]
    pub(super) fn set_subscribed(
        &mut self,
        session_ids: Option<std::collections::HashSet<String>>,
    ) {
        self.focus.set_subscribed(session_ids);
    }

    pub(super) async fn should_skip_for_link(
        &mut self,
        state: &AppState,
        envelope: &EventEnvelope,
    ) -> bool {
        if let Event::SessionUpdated { session } = &envelope.event {
            self.record(&session.id, session.parent_id.is_some());
            return false;
        }
        let Some(sid) = envelope.session_id.as_deref() else {
            return false;
        };
        if is_heavy_session_body_event(&envelope.event) && self.is_child(state, sid).await {
            return true;
        }
        self.focus.is_active()
            && is_stream_delta_event(&envelope.event)
            && !self.focus.allows_delta(sid)
    }

    async fn is_child(&mut self, state: &AppState, sid: &str) -> bool {
        if let Some(&is_child) = self.entries.get(sid) {
            return is_child;
        }
        let Ok(session) = state.sessions.get_session(sid).await else {
            // 存储瞬时报错不写入缓存，避免将子会话误标为顶层并持续泄露其海量正文事件。
            return false;
        };
        let is_child = session.parent_id.is_some();
        self.record(sid, is_child);
        is_child
    }

    fn record(&mut self, sid: &str, is_child: bool) {
        if self.entries.len() >= CHILD_CACHE_CAP && !self.entries.contains_key(sid) {
            self.entries.clear();
        }
        self.entries.insert(sid.to_owned(), is_child);
    }
}

/// 属于子会话高吞吐正文/工具流水，仅在按需展开子轮次时从数据库回放，不占全局实时通道。
pub(super) fn is_heavy_session_body_event(event: &Event) -> bool {
    matches!(
        event,
        Event::TextDelta { .. }
            | Event::ThinkingDelta { .. }
            | Event::StreamRollback { .. }
            | Event::ToolStarted { .. }
            | Event::ToolFinished { .. }
            | Event::UserMessage { .. }
            | Event::UserSteered { .. }
    )
}

/// 大帧只走连接私有槽。失败通知只取快照，待出站队列接收后确认；广播滞后时补齐。
pub(super) fn control_events(
    frames: &WebFrames,
    event: Result<EventEnvelope, broadcast::error::RecvError>,
) -> Vec<EventEnvelope> {
    match event {
        Ok(envelope) => match &envelope.event {
            Event::WebScreencastFrame { .. } => Vec::new(),
            Event::WebPreviewFailed { tab_id, .. } => frames.failures(Some(tab_id)),
            _ => vec![envelope],
        },
        Err(broadcast::error::RecvError::Lagged(skipped)) => {
            tracing::debug!(skipped, "瞬态控制通道滞后，补发已中断的网页流通知");
            frames.failures(None)
        }
        Err(broadcast::error::RecvError::Closed) => Vec::new(),
    }
}

/// 握手前告知对端拒绝原因并关闭连接（此时尚未启动并发出站写任务）。
pub(super) async fn reject(channel: &dyn Channel, error: ErrorPayload) {
    let _ = send_frame(channel, ServerFrame::Rejected { error }).await;
    let _ = channel.close().await;
}

// 与传输层 32 MiB 明文上限之间留出余量，序列化过程中即限制缓冲区增长。
const FRAME_BUDGET: usize = 32 * 1024 * 1024 - 64 * 1024;

struct FrameBuffer {
    bytes: Option<Vec<u8>>,
    len: usize,
    budget: usize,
}

impl std::io::Write for FrameBuffer {
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        if bytes.len() > self.budget - self.len {
            return Err(std::io::ErrorKind::FileTooLarge.into());
        }
        self.len += bytes.len();
        if let Some(buf) = &mut self.bytes {
            buf.extend_from_slice(bytes);
        }
        Ok(bytes.len())
    }
    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

fn fit_frame(
    mut frame: ServerFrame,
    budget: usize,
    keep_bytes: bool,
) -> serde_json::Result<Option<Vec<u8>>> {
    let mut buf = FrameBuffer {
        bytes: keep_bytes.then(Vec::new),
        len: 0,
        budget,
    };
    let mut retried = false;
    loop {
        match serde_json::to_writer(&mut buf, &frame) {
            Ok(()) => return Ok(Some(buf.bytes.unwrap_or_default())),
            Err(err) if err.io_error_kind() == Some(std::io::ErrorKind::FileTooLarge) => {
                match &mut frame {
                    ServerFrame::Event { envelope } => {
                        if !retried && let Event::QueueUpdated { queue } = &mut envelope.event {
                            for image in queue.iter_mut().flat_map(|msg| &mut msg.images) {
                                image.data_base64.clear();
                            }
                        } else {
                            if keep_bytes {
                                tracing::warn!(seq = envelope.seq, "跳过超过单帧传输上限的事件");
                            }
                            return Ok(None);
                        }
                    }
                    ServerFrame::Response { result, .. } if !retried => {
                        *result = RpcResult::Err(ErrorPayload::new(
                            ErrorCode::Workspace,
                            "响应内容超过单帧传输上限",
                        ));
                    }
                    _ => return Err(err),
                }
                retried = true;
                buf.len = 0;
                if let Some(bytes) = &mut buf.bytes {
                    bytes.clear();
                }
            }
            Err(err) => return Err(err),
        }
    }
}

/// 仅超大事件允许跳过并推进游标；真实传输失败仍需断开连接。
async fn send_frame(channel: &dyn Channel, frame: ServerFrame) -> bool {
    match fit_frame(frame, FRAME_BUDGET, true) {
        Ok(Some(bytes)) => channel.send(bytes).await.is_ok(),
        Ok(None) => true,
        Err(err) => {
            tracing::warn!("编码服务端帧失败: {err}");
            false
        }
    }
}

enum Terminal {
    Reject(ErrorPayload, oneshot::Sender<bool>),
    Abort,
}

type OutboundItem = (ServerFrame, Option<oneshot::Sender<bool>>);

/// 连接独占出站写句柄：控制通道优先但心跳过滤合并为单槽最新时间戳，杜绝心跳洪泛饿死数据帧。
#[derive(Clone)]
pub(super) struct OutboundWriter {
    control_tx: mpsc::Sender<OutboundItem>,
    data_tx: mpsc::Sender<OutboundItem>,
    frames_tx: watch::Sender<Option<Arc<WebFrames>>>,
    heartbeat_ack: Arc<StdMutex<Option<i64>>>,
    heartbeat_notify: Arc<tokio::sync::Notify>,
    terminal_tx: Arc<StdMutex<Option<oneshot::Sender<Terminal>>>>,
}

pub(super) enum SendState {
    Sent,
    Full,
    Closed,
}

impl OutboundWriter {
    pub(super) fn spawn(channel: Arc<dyn Channel>) -> (Self, tokio::task::JoinHandle<()>) {
        let (control_tx, control_rx) = mpsc::channel(CONTROL_QUEUE_CAP);
        let (data_tx, data_rx) = mpsc::channel(DATA_QUEUE_CAP);
        let (terminal_tx, terminal_rx) = oneshot::channel();
        let (frames_tx, frames_rx) = watch::channel(None);
        let heartbeat_ack = Arc::new(StdMutex::new(None));
        let heartbeat_notify = Arc::new(tokio::sync::Notify::new());
        let handle = tokio::spawn(run_writer(
            channel,
            control_rx,
            data_rx,
            Arc::clone(&heartbeat_ack),
            Arc::clone(&heartbeat_notify),
            terminal_rx,
            frames_rx,
        ));
        let writer = Self {
            control_tx,
            data_tx,
            frames_tx,
            heartbeat_ack,
            heartbeat_notify,
            terminal_tx: Arc::new(StdMutex::new(Some(terminal_tx))),
        };
        (writer, handle)
    }

    /// 仅在实时阶段开放画面槽；写任务空闲时才从槽里取最新帧，绝不挤占可靠数据队列。
    pub(super) fn set_frames(&self, frames: Option<Arc<WebFrames>>) {
        self.frames_tx.send_replace(frames);
    }

    pub(super) async fn send_and_wait(&self, control: bool, frame: ServerFrame) -> bool {
        let tx = if control {
            &self.control_tx
        } else {
            &self.data_tx
        };
        let (done_tx, done_rx) = oneshot::channel();
        tx.send((frame, Some(done_tx))).await.is_ok() && done_rx.await.unwrap_or(false)
    }

    /// 仅保留最新一次心跳响应时间戳，防止对端无节流刷心跳塞满控制队列饿死数据帧。
    pub(super) fn try_send_heartbeat_ack(&self, ts: i64) -> bool {
        if self.control_tx.is_closed() {
            return false;
        }
        *self.heartbeat_ack.lock().unwrap_or_else(|e| e.into_inner()) = Some(ts);
        self.heartbeat_notify.notify_one();
        true
    }

    pub(super) async fn send_data(&self, frame: ServerFrame) -> bool {
        self.data_tx.send((frame, None)).await.is_ok()
    }

    pub(super) fn try_send_control(&self, frame: ServerFrame) -> SendState {
        match self.control_tx.try_send((frame, None)) {
            Ok(()) => SendState::Sent,
            Err(mpsc::error::TrySendError::Full(_)) => SendState::Full,
            Err(mpsc::error::TrySendError::Closed(_)) => SendState::Closed,
        }
    }

    pub(super) fn try_send_data(&self, frame: ServerFrame) -> SendState {
        match self.data_tx.try_send((frame, None)) {
            Ok(()) => SendState::Sent,
            Err(mpsc::error::TrySendError::Full(_)) => SendState::Full,
            Err(mpsc::error::TrySendError::Closed(_)) => SendState::Closed,
        }
    }

    pub(super) fn has_data_capacity(&self) -> bool {
        self.data_tx.capacity() > 0
    }

    pub(super) async fn wait_data_capacity(&self) -> bool {
        self.data_tx.reserve().await.is_ok()
    }

    pub(super) async fn closed(&self) {
        self.control_tx.closed().await;
    }

    fn take_terminal(&self) -> Option<oneshot::Sender<Terminal>> {
        self.terminal_tx
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .take()
    }

    /// 以最高优先级插队写出 `Rejected` 后终止写任务，保证撤销通知不被在途写取消置毒。
    pub(super) async fn reject_and_close(&self, error: ErrorPayload) -> bool {
        let Some(tx) = self.take_terminal() else {
            return false;
        };
        let (done_tx, done_rx) = oneshot::channel();
        tx.send(Terminal::Reject(error, done_tx)).is_ok() && done_rx.await.unwrap_or(false)
    }

    pub(super) fn abort(&self) {
        if let Some(tx) = self.take_terminal() {
            let _ = tx.send(Terminal::Abort);
        }
    }
}

async fn run_writer(
    channel: Arc<dyn Channel>,
    mut control_rx: mpsc::Receiver<OutboundItem>,
    mut data_rx: mpsc::Receiver<OutboundItem>,
    heartbeat_ack: Arc<StdMutex<Option<i64>>>,
    heartbeat_notify: Arc<tokio::sync::Notify>,
    mut terminal_rx: oneshot::Receiver<Terminal>,
    mut frames_rx: watch::Receiver<Option<Arc<WebFrames>>>,
) {
    let mut frames: Option<Arc<WebFrames>> = None;
    let mut terminal_closed = false;
    let mut prefer_data = false;
    loop {
        let pending_hb = heartbeat_ack
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .take();
        let (frame, done) = if let Some(ts) = pending_hb {
            if let Ok(term) = terminal_rx.try_recv() {
                match term {
                    Terminal::Reject(error, done) => {
                        let ok =
                            send_frame(channel.as_ref(), ServerFrame::Rejected { error }).await;
                        let _ = done.send(ok);
                    }
                    Terminal::Abort => {}
                }
                break;
            }
            // 心跳与数据轮流让出，防止连续心跳饿死响应与事件帧；回填仅在槽仍空时放回，绝不覆盖更新的探活时间戳。
            if prefer_data && let Ok(item) = data_rx.try_recv() {
                let mut slot = heartbeat_ack.lock().unwrap_or_else(|e| e.into_inner());
                if slot.is_none() {
                    *slot = Some(ts);
                }
                prefer_data = false;
                item
            } else {
                prefer_data = true;
                (ServerFrame::HeartbeatAck { ts }, None)
            }
        } else {
            let notified = heartbeat_notify.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();
            tokio::select! {
                biased;
                term = &mut terminal_rx, if !terminal_closed => match term {
                    Ok(Terminal::Reject(error, done)) => {
                        let ok = send_frame(channel.as_ref(), ServerFrame::Rejected { error }).await;
                        let _ = done.send(ok);
                        break;
                    }
                    Ok(Terminal::Abort) => break,
                    Err(_) => {
                        terminal_closed = true;
                        continue;
                    }
                },
                Some(item) = control_rx.recv() => item,
                _ = notified => continue,
                Some(item) = data_rx.recv() => {
                    prefer_data = false;
                    item
                }
                changed = frames_rx.changed() => {
                    if changed.is_err() { break; }
                    frames = frames_rx.borrow_and_update().clone();
                    continue;
                }
                envelope = async {
                    match &frames {
                        Some(slots) => slots.recv().await,
                        None => std::future::pending().await,
                    }
                } => (ServerFrame::Event { envelope }, None),
            }
        };
        let ok = send_frame(channel.as_ref(), frame).await;
        if let Some(done) = done {
            let _ = done.send(ok);
        }
        if !ok {
            let _ = channel.close().await;
            break;
        }
    }
}

/// 从 `raw_latest_seq` 倒序跳过尾部对 Link 不可见的子会话正文事件与超预算帧，算出精确可见水位。
pub(super) async fn visible_latest_seq(
    state: &AppState,
    child_cache: &mut ChildSessionCache,
    raw_latest_seq: u64,
) -> Result<u64, StoreError> {
    visible_latest_seq_with_budget(state, child_cache, raw_latest_seq, FRAME_BUDGET).await
}

async fn visible_latest_seq_with_budget(
    state: &AppState,
    child_cache: &mut ChildSessionCache,
    raw_latest_seq: u64,
    budget: usize,
) -> Result<u64, StoreError> {
    let mut through = raw_latest_seq;
    while through > 0 {
        let page = state
            .store
            .recent_event_headers(through, VISIBLE_SEQ_SCAN_PAGE)
            .await?;
        let Some((lowest, _, _)) = page.last() else {
            break;
        };
        through = lowest.saturating_sub(1);
        for (seq, sid, kind) in page {
            // 先用轻量事件头过滤子会话的正文；只对可能可见的单件做兼容解码、附件恢复和预算校验。
            if matches!(
                kind.as_str(),
                "text_delta"
                    | "thinking_delta"
                    | "stream_rollback"
                    | "tool_started"
                    | "tool_finished"
                    | "user_message"
                    | "user_steered"
            ) && let Some(id) = sid
                && child_cache.is_child(state, &id).await
            {
                continue;
            }
            let before = (seq < i64::MAX as u64).then_some(seq + 1);
            let Some(envelope) = state.store.list_recent_events(before, 1).await?.pop() else {
                return Ok(0);
            };
            if envelope.seq == seq
                && !child_cache.should_skip_for_link(state, &envelope).await
                && fit_frame(ServerFrame::Event { envelope }, budget, false)
                    .is_ok_and(|out| out.is_some())
            {
                return Ok(seq);
            }
        }
    }
    Ok(0)
}

#[path = "catchup.rs"]
mod catchup;
pub(super) use catchup::CatchupPage;

/// 只关心本连接。广播滞后时以持久化记录为准，避免漏掉对本机的撤销。
pub(super) async fn wait_revoked(
    auth: &AuthService,
    principal: Option<&Principal>,
    mut rx: broadcast::Receiver<String>,
) {
    let Some(principal) = principal else {
        return std::future::pending().await;
    };
    loop {
        match rx.recv().await {
            Ok(id) if id == principal.link_id => return,
            Ok(_) => {}
            Err(broadcast::error::RecvError::Lagged(_)) => {
                if auth.link(&principal.link_id).await.is_err() {
                    return;
                }
            }
            Err(broadcast::error::RecvError::Closed) => return,
        }
    }
}

pub(super) async fn read_hello(
    channel: &dyn Channel,
) -> Result<(u16, Option<String>, Option<u64>), ErrorPayload> {
    let bytes = match tokio::time::timeout(std::time::Duration::from_secs(5), channel.recv()).await
    {
        Ok(Ok(Some(bytes))) => bytes,
        Ok(Ok(None)) | Ok(Err(_)) => return Err(ErrorCode::Disconnected.into()),
        Err(_) => return Err(ErrorCode::Timeout.into()),
    };
    if bytes.len() > 16 * 1024 {
        return Err(ErrorPayload::new(
            ErrorCode::ProtocolMismatch,
            "Hello 帧超出大小上限",
        ));
    }
    match serde_json::from_slice::<ClientFrame>(&bytes) {
        Ok(ClientFrame::Hello {
            protocol_version,
            token,
            since_seq,
        }) => Ok((protocol_version, token.filter(|v| !v.is_empty()), since_seq)),
        Ok(_) => Err(ErrorPayload::new(
            ErrorCode::ProtocolMismatch,
            "首帧不是 Hello",
        )),
        Err(err) => Err(ErrorPayload::new(
            ErrorCode::ProtocolMismatch,
            err.to_string(),
        )),
    }
}

#[derive(serde::Deserialize)]
struct RequestHeader<'a> {
    frame: &'a str,
    id: u64,
}

/// 轻量提取未知请求帧的 `id`（不分配 `serde_json::Value` 树，防止大帧二次解析放大）。
pub(super) fn request_id(bytes: &[u8]) -> Option<u64> {
    if bytes.len() > 64 * 1024 {
        return None;
    }
    let header: RequestHeader<'_> = serde_json::from_slice(bytes).ok()?;
    (header.frame == "request").then_some(header.id)
}

#[cfg(test)]
#[path = "stream_sync_tests.rs"]
mod tests;
