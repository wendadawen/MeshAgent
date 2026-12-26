//! 配对撤销、断线补齐与帧发送辅助。

use std::collections::HashMap;
use std::sync::{Arc, Mutex as StdMutex};

use mesh_protocol::{ErrorPayload, Event, EventEnvelope, ServerFrame};
use mesh_transport::Channel;
use tokio::sync::{broadcast, mpsc, oneshot, watch};

use crate::gateway::AppState;
use crate::gateway::auth::{AuthService, Principal};
use crate::sessions::SessionError;
use crate::storage::StoreError;
use crate::workspace::WebFrames;

/// 交错补齐单步批量上限，确保大积压重连期间及时让出给入站心跳、紧急指令与撤销。
const CATCHUP_CHUNK_LIMIT: u32 = 16;
const VISIBLE_SEQ_SCAN_PAGE: u32 = 64;
const MAX_VISIBLE_SEQ_SCAN_PAGES: usize = 32;
const CHILD_CACHE_CAP: usize = 512;
const CONTROL_QUEUE_CAP: usize = 64;
const DATA_QUEUE_CAP: usize = 64;

#[path = "frame_fit.rs"]
mod frame_fit;
use frame_fit::{FRAME_BUDGET, fit_frame, send_frame};

/// 精确可见水位查询结果：区分“精确可见序号”“尾部超单帧上限父事件”与“扫描页耗尽”。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum VisibleLatest {
    Seq(u64),
    Oversized(u64),
    Exhausted,
}

/// 单连接级子会话归属 LRU 缓存：全局流仅推送子会话的状态、审批、提问与协作进度，不广播其海量正文与工具输出。
#[derive(Default)]
pub(super) struct ChildSessionCache {
    entries: HashMap<String, (bool, u64)>,
    tick: u64,
}

impl ChildSessionCache {
    pub(super) async fn should_skip_for_link(
        &mut self,
        state: &AppState,
        envelope: &EventEnvelope,
    ) -> Result<bool, SessionError> {
        if let Event::SessionUpdated { session } = &envelope.event {
            self.record(&session.id, session.parent_id.is_some());
            return Ok(false);
        }
        let Some(sid) = envelope.session_id.as_deref() else {
            return Ok(false);
        };
        if !is_heavy_session_body_event(&envelope.event) {
            return Ok(false);
        }
        self.is_child(state, sid).await
    }

    async fn is_child(&mut self, state: &AppState, sid: &str) -> Result<bool, SessionError> {
        if let Some((is_child, last_used)) = self.entries.get_mut(sid) {
            self.tick = self.tick.wrapping_add(1);
            *last_used = self.tick;
            return Ok(*is_child);
        }
        match state.sessions.get_session(sid).await {
            Ok(session) => {
                let is_child = session.parent_id.is_some();
                self.record(sid, is_child);
                Ok(is_child)
            }
            // 会话不存在时不写入缓存且按可见处理（绝不误杀正文），瞬态存储报错则显式上抛由调用方退回补齐/断连。
            Err(SessionError::NotFound(_)) => Ok(false),
            Err(err) => Err(err),
        }
    }

    fn record(&mut self, sid: &str, is_child: bool) {
        self.tick = self.tick.wrapping_add(1);
        if let Some(entry) = self.entries.get_mut(sid) {
            *entry = (is_child, self.tick);
            return;
        }
        if self.entries.len() >= CHILD_CACHE_CAP
            && let Some(lru_key) = self
                .entries
                .iter()
                .min_by_key(|(_, (_, used))| *used)
                .map(|(k, _)| k.clone())
        {
            self.entries.remove(&lru_key);
        }
        self.entries.insert(sid.to_owned(), (is_child, self.tick));
    }
}

/// 高频正文与工具流水（非聚焦会话按 `StreamFilter` 跳过，切回后由 `get_session` 一次补齐）。
/// 保留 `UserMessage` / `UserSteered` 等低频控制事件，保证队列消费与缓存失效信号零遗漏。
pub(super) fn is_stream_body_event(event: &Event) -> bool {
    matches!(
        event,
        Event::TextDelta { .. }
            | Event::ThinkingDelta { .. }
            | Event::StreamRollback { .. }
            | Event::ToolStarted { .. }
            | Event::ToolFinished { .. }
    )
}

/// 属于子会话高吞吐正文/工具流水，仅在按需展开子轮次时从数据库回放，不占全局实时通道。
pub(super) fn is_heavy_session_body_event(event: &Event) -> bool {
    is_stream_body_event(event)
        || matches!(event, Event::UserMessage { .. } | Event::UserSteered { .. })
}

/// 实况帧与弹窗/下拉/文件选择器等网页交互事件只走连接私有 `WebFrames` 通道，
/// 全局 `ephemeral_tx` 即使意外收到也一律丢弃，杜绝跨连接错推；失败通知只取快照，广播滞后时补齐。
pub(super) fn control_events(
    frames: &WebFrames,
    event: Result<EventEnvelope, broadcast::error::RecvError>,
) -> Vec<EventEnvelope> {
    match event {
        Ok(envelope) => match &envelope.event {
            Event::WebScreencastFrame { .. }
            | Event::WebDialogOpening { .. }
            | Event::WebSelectMenu { .. }
            | Event::WebFileChooser { .. } => Vec::new(),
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
        *crate::util::lock_unpoisoned(&self.heartbeat_ack) = Some(ts);
        self.heartbeat_notify.notify_one();
        true
    }

    pub(super) async fn send_control(&self, frame: ServerFrame) -> bool {
        self.control_tx.send((frame, None)).await.is_ok()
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
        crate::util::lock_unpoisoned(&self.terminal_tx).take()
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
        let pending_hb = crate::util::lock_unpoisoned(&heartbeat_ack).take();
        let (frame, done) = if let Some(ts) = pending_hb {
            if !terminal_closed {
                match terminal_rx.try_recv() {
                    Ok(Terminal::Reject(error, done)) => {
                        let ok =
                            send_frame(channel.as_ref(), ServerFrame::Rejected { error }).await;
                        let _ = done.send(ok);
                        break;
                    }
                    Ok(Terminal::Abort) => break,
                    Err(oneshot::error::TryRecvError::Empty) => {}
                    Err(oneshot::error::TryRecvError::Closed) => {
                        terminal_closed = true;
                    }
                }
            }
            // 控制帧优先于心跳与数据帧，防止持续心跳 + 数据队列满载饿死 InterruptSession/StopHub/RateLimited 回包。
            if let Ok(item) = control_rx.try_recv() {
                let mut slot = crate::util::lock_unpoisoned(&heartbeat_ack);
                if slot.is_none() {
                    *slot = Some(ts);
                }
                item
            } else if prefer_data && let Ok(item) = data_rx.try_recv() {
                // 心跳与数据轮流让出，防止连续心跳饿死响应与事件帧；回填仅在槽仍空时放回，绝不覆盖更新的探活时间戳。
                let mut slot = crate::util::lock_unpoisoned(&heartbeat_ack);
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

/// 从 `raw_latest_seq` 倒序跳过对 Link 不可见的子会话正文（SQL 层直接过滤）与超预算帧，算出精确可见水位。
pub(super) async fn visible_latest_seq(
    state: &AppState,
    child_cache: &mut ChildSessionCache,
    raw_latest_seq: u64,
) -> Result<VisibleLatest, StoreError> {
    visible_latest_seq_with_budget(state, child_cache, raw_latest_seq, FRAME_BUDGET).await
}

async fn visible_latest_seq_with_budget(
    state: &AppState,
    child_cache: &mut ChildSessionCache,
    raw_latest_seq: u64,
    budget: usize,
) -> Result<VisibleLatest, StoreError> {
    let mut through = raw_latest_seq;
    for _ in 0..MAX_VISIBLE_SEQ_SCAN_PAGES {
        if through == 0 {
            return Ok(VisibleLatest::Seq(0));
        }
        let page = state
            .store
            .recent_visible_event_seqs(through, VISIBLE_SEQ_SCAN_PAGE)
            .await?;
        let Some(&lowest) = page.last() else {
            return Ok(VisibleLatest::Seq(0));
        };
        through = lowest.saturating_sub(1);
        for seq in page {
            let before = (seq < i64::MAX as u64).then_some(seq + 1);
            let Some(envelope) = state.store.list_recent_events(before, 1).await?.pop() else {
                return Ok(VisibleLatest::Seq(0));
            };
            if envelope.seq != seq {
                continue;
            }
            let skip = child_cache
                .should_skip_for_link(state, &envelope)
                .await
                .map_err(|err| StoreError::Query(err.to_string()))?;
            if skip {
                continue;
            }
            // 可见父事件超出单帧上限时绝不静默跳回旧序号，显式返回 `Oversized(seq)` 触发 `StreamResync`。
            return Ok(
                if fit_frame(ServerFrame::Event { envelope }, budget, false)
                    .is_ok_and(|out| out.is_some())
                {
                    VisibleLatest::Seq(seq)
                } else {
                    VisibleLatest::Oversized(seq)
                },
            );
        }
    }
    Ok(if through == 0 {
        VisibleLatest::Seq(0)
    } else {
        VisibleLatest::Exhausted
    })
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

#[derive(serde::Deserialize)]
struct RequestHeader<'a> {
    frame: std::borrow::Cow<'a, str>,
    id: u64,
}

#[derive(serde::Deserialize)]
struct RequestCommandHeader<'a> {
    #[serde(default)]
    command: Option<CommandTag<'a>>,
}

#[derive(serde::Deserialize)]
struct CommandTag<'a> {
    #[serde(rename = "type")]
    kind: Option<std::borrow::Cow<'a, str>>,
}

/// 轻量提取请求帧的 `id`（不分配 `serde_json::Value` 树，且不对 > 64 KiB 帧直接失明断开连接）。
pub(super) fn request_id(bytes: &[u8]) -> Option<u64> {
    let header: RequestHeader<'_> = serde_json::from_slice(bytes).ok()?;
    (header.frame == "request").then_some(header.id)
}

/// 区分已知指令的参数错误（`InvalidInput`）与未知指令/已退役字段（`Unsupported`）。
pub(super) fn classify_decode_error(
    bytes: &[u8],
    err_msg: &str,
) -> (mesh_protocol::ErrorCode, &'static str) {
    if err_msg.contains("unknown variant") || err_msg.contains("unknown field") {
        return (mesh_protocol::ErrorCode::Unsupported, "不支持的指令格式");
    }
    let Ok(header) = serde_json::from_slice::<RequestCommandHeader<'_>>(bytes) else {
        return (mesh_protocol::ErrorCode::Unsupported, "不支持的指令格式");
    };
    let Some(kind) = header.command.and_then(|cmd| cmd.kind) else {
        return (mesh_protocol::ErrorCode::Unsupported, "不支持的指令格式");
    };
    // 复用协议枚举自身反序列化校验 tag 是否已知，保持单一真源。
    let probe = serde_json::json!({ "type": kind.as_ref() });
    match serde_json::from_value::<mesh_protocol::Command>(probe) {
        Ok(_) => (mesh_protocol::ErrorCode::InvalidInput, "指令参数无效"),
        Err(err) if err.to_string().contains("unknown variant") => {
            (mesh_protocol::ErrorCode::Unsupported, "不支持的指令格式")
        }
        Err(_) => (mesh_protocol::ErrorCode::InvalidInput, "指令参数无效"),
    }
}

#[cfg(test)]
#[path = "stream_sync_tests.rs"]
mod tests;
