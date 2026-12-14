//! 配对撤销、断线补齐与帧发送辅助。

use std::collections::HashMap;
use std::sync::{Arc, Mutex as StdMutex};

use mesh_protocol::{ErrorCode, ErrorPayload, Event, EventEnvelope, RpcResult, ServerFrame};
use mesh_transport::Channel;
use tokio::sync::{broadcast, mpsc, oneshot};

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

/// 单连接级子会话归属缓存：全局流仅推送子会话的状态、审批、提问与协作进度，
/// 不广播其海量正文与工具输出（展开子轮次本就走 `get_collab_turn_events` 按需拉取），
/// 从根源消除多子代理并发时把移动/中继通道灌满并堵死心跳的队头阻塞。
#[derive(Default)]
pub(super) struct ChildSessionCache {
    entries: HashMap<String, bool>,
}

impl ChildSessionCache {
    pub(super) async fn should_skip_for_link(
        &mut self,
        state: &AppState,
        envelope: &EventEnvelope,
    ) -> bool {
        if let Event::SessionUpdated { session } = &envelope.event {
            self.record(&session.id, session.parent_id.is_some());
            return false;
        }
        if !is_heavy_session_body_event(&envelope.event) {
            return false;
        }
        let Some(sid) = envelope.session_id.as_deref() else {
            return false;
        };
        if let Some(&is_child) = self.entries.get(sid) {
            return is_child;
        }
        let is_child = state
            .sessions
            .get_session(sid)
            .await
            .ok()
            .is_some_and(|session| session.parent_id.is_some());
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

fn encode_frame(frame: ServerFrame, budget: usize) -> serde_json::Result<Option<Vec<u8>>> {
    fit_frame(frame, budget, true)
}

/// 零大缓冲区分配检查单条事件是否可在预算内下发给 Link。
fn event_within_budget(envelope: EventEnvelope, budget: usize) -> bool {
    fit_frame(ServerFrame::Event { envelope }, budget, false).is_ok_and(|out| out.is_some())
}

/// 仅超大事件允许跳过并推进游标；真实传输失败仍需断开连接。
async fn send_frame(channel: &dyn Channel, frame: ServerFrame) -> bool {
    match encode_frame(frame, FRAME_BUDGET) {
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

/// 连接独占出站写句柄：高优先级控制通道严格优先于数据通道，避免撤销时中途 Drop 写操作置毒底层通道。
#[derive(Clone)]
pub(super) struct OutboundWriter {
    control_tx: mpsc::Sender<OutboundItem>,
    data_tx: mpsc::Sender<OutboundItem>,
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
        let handle = tokio::spawn(run_writer(channel, control_rx, data_rx, terminal_rx));
        let writer = Self {
            control_tx,
            data_tx,
            terminal_tx: Arc::new(StdMutex::new(Some(terminal_tx))),
        };
        (writer, handle)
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

    pub(super) fn try_send_control(&self, frame: ServerFrame) -> bool {
        !matches!(
            self.control_tx.try_send((frame, None)),
            Err(mpsc::error::TrySendError::Closed(_))
        )
    }

    pub(super) async fn send_data(&self, frame: ServerFrame) -> bool {
        self.data_tx.send((frame, None)).await.is_ok()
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
    mut terminal_rx: oneshot::Receiver<Terminal>,
) {
    let mut terminal_closed = false;
    loop {
        let (frame, done) = tokio::select! {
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
            Some(item) = data_rx.recv() => item,
            else => break,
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
    let mut before_seq = match raw_latest_seq {
        0 => return Ok(0),
        raw if raw < i64::MAX as u64 => Some(raw + 1),
        _ => None,
    };
    loop {
        let page = state
            .store
            .list_recent_events(before_seq, VISIBLE_SEQ_SCAN_PAGE)
            .await?;
        let Some(lowest) = page.last().map(|env| env.seq) else {
            return Ok(0);
        };
        for envelope in page {
            let seq = envelope.seq;
            if !child_cache.should_skip_for_link(state, &envelope).await
                && event_within_budget(envelope, budget)
            {
                return Ok(seq);
            }
        }
        if lowest <= 1 {
            return Ok(0);
        }
        before_seq = Some(lowest);
    }
}

/// 单批次交错补齐（每步最多 `CATCHUP_CHUNK_LIMIT` 条），不阻塞入站心跳、紧急指令与撤销。
pub(super) async fn catch_up_step(
    writer: &OutboundWriter,
    state: &AppState,
    child_cache: &mut ChildSessionCache,
    cursor: u64,
) -> (u64, bool, bool) {
    let batch = match state
        .store
        .list_events_since(cursor, CATCHUP_CHUNK_LIMIT)
        .await
    {
        Ok(batch) => batch,
        Err(err) => {
            tracing::warn!("补齐事件失败，断开连接以待客户端续传: {err}");
            return (cursor, false, true);
        }
    };
    // 查询期间仍可被心跳或控制事件抢占。首帧入队后不再 await，防止取消时丢失游标。
    let mut next_cursor = cursor;
    let exhausted = (batch.len() as u32) < CATCHUP_CHUNK_LIMIT;
    let mut ready = Vec::with_capacity(batch.len());
    for envelope in batch {
        let seq = envelope.seq;
        if !child_cache.should_skip_for_link(state, &envelope).await {
            ready.push((next_cursor, envelope));
        }
        next_cursor = seq;
    }
    for (before, envelope) in ready {
        match writer.try_send_data(ServerFrame::Event { envelope }) {
            SendState::Sent => {}
            SendState::Full => return (before, true, false),
            SendState::Closed => return (before, false, true),
        }
    }
    (next_cursor, true, exhausted)
}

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

#[cfg(test)]
mod tests {
    use super::*;
    use mesh_protocol::{EventEnvelope, ImageAttachment, QueuedMessage};

    fn mk_env(seq: u64, sid: Option<&str>, event: Event) -> EventEnvelope {
        EventEnvelope {
            seq,
            ts: 1,
            session_id: sid.map(str::to_owned),
            event,
        }
    }

    #[test]
    fn oversized_queue_response_and_events_follow_frame_budget() {
        let img = ImageAttachment {
            name: "图.png".into(),
            mime_type: "image/png".into(),
            data_base64: "a".repeat(1024),
        };
        let msg = QueuedMessage {
            id: "q".into(),
            text: "正文".into(),
            queued_at: 2,
            images: vec![img],
        };
        let ev_frame = |event| ServerFrame::Event {
            envelope: mk_env(47, None, event),
        };
        let bytes = encode_frame(ev_frame(Event::QueueUpdated { queue: vec![msg] }), 512)
            .unwrap()
            .unwrap();
        let ServerFrame::Event { envelope } = serde_json::from_slice(&bytes).unwrap() else {
            unreachable!()
        };
        let Event::QueueUpdated { queue } = envelope.event else {
            unreachable!()
        };
        assert_eq!(envelope.seq, 47);
        assert!(queue[0].images[0].name == "图.png" && queue[0].images[0].data_base64.is_empty());
        assert!(
            encode_frame(ev_frame(Event::BgTasksChanged), 1)
                .unwrap()
                .is_none()
        );

        let resp = ServerFrame::Response {
            id: 92,
            result: RpcResult::Err(ErrorPayload::new(ErrorCode::Storage, "\0".repeat(128))),
        };
        let bytes = encode_frame(resp, 256).unwrap().unwrap();
        let decoded: ServerFrame = serde_json::from_slice(&bytes).unwrap();
        assert!(
            matches!(decoded, ServerFrame::Response { id: 92, result: RpcResult::Err(e) } if e.code == ErrorCode::Workspace && e.detail == "响应内容超过单帧传输上限")
        );
    }

    #[tokio::test]
    async fn child_session_heavy_body_events_are_skipped_while_control_and_top_level_pass() {
        use crate::gateway::tests::{new_test_child, new_test_session, test_app_state};

        let (_dir, state) = test_app_state().await.unwrap();
        let parent = new_test_session(&state).await;
        let child = new_test_child(&state, &parent.id).await;
        let mut cache = ChildSessionCache::default();
        let delta = |t: &str| Event::TextDelta { text: t.into() };
        let tool = Event::ToolFinished {
            call_id: "c1".into(),
            ok: true,
            output_summary: "big".into(),
            input_summary: None,
        };
        let done = Event::TurnFinished {
            turn_id: "t1".into(),
            ok: true,
            interrupted: false,
            error: None,
            duration_ms: 10,
            wait_ms: 0,
            model: None,
            provider: None,
            usage: None,
        };
        let c_hi = mk_env(1, Some(&child.id), delta("hi"));
        let c_tool = mk_env(1, Some(&child.id), tool);
        let c_done = mk_env(1, Some(&child.id), done);
        let p_ok = mk_env(1, Some(&parent.id), delta("ok"));
        assert!(cache.should_skip_for_link(&state, &c_hi).await);
        assert!(cache.should_skip_for_link(&state, &c_tool).await);
        assert!(!cache.should_skip_for_link(&state, &c_done).await);
        assert!(!cache.should_skip_for_link(&state, &p_ok).await);

        let s = &state.store;
        let vis = s.append_event(Some(&parent.id), delta("ok")).await.unwrap();
        let _ = s.append_event(Some(&child.id), delta("h")).await.unwrap();
        let big = delta(&"x".repeat(512));
        let huge = s.append_event(Some(&parent.id), big).await.unwrap();
        let got = visible_latest_seq_with_budget(&state, &mut cache, huge.seq, 256)
            .await
            .unwrap();
        assert_eq!(got, vis.seq);
    }

    #[tokio::test]
    async fn ephemeral_forwarder_and_lagged_control_channel_recover_owned_failures() {
        let frames = WebFrames::default();
        let screen = mk_env(
            0,
            Some("s1"),
            Event::WebScreencastFrame {
                tab_id: "o".into(),
                target_url: String::new(),
                title: String::new(),
                image_base64: "s".into(),
                width: 800,
                height: 600,
            },
        );
        assert!(control_events(&frames, Ok(screen)).is_empty());
        let (tx, mut rx) = broadcast::channel(1);
        let tgt = Event::WebTargetsChanged {
            owner_id: "s1".into(),
            active_target_id: Some("t1".into()),
        };
        let _ = tx.send(mk_env(0, Some("s1"), tgt));
        let out = control_events(&frames, rx.recv().await);
        assert!(
            matches!(out.as_slice(), [e] if matches!(e.event, Event::WebTargetsChanged { .. }))
        );
        let fail = mk_env(
            0,
            Some("s1"),
            Event::WebPreviewFailed {
                tab_id: "tab".into(),
                detail: "断开".into(),
            },
        );
        frames.remember_failure("tab".into(), fail.clone());
        let _ = (tx.send(fail.clone()), tx.send(fail.clone()));
        let lagged = rx.recv().await;
        assert!(matches!(
            lagged,
            Err(broadcast::error::RecvError::Lagged(1))
        ));
        assert!(control_events(&WebFrames::default(), lagged.clone()).is_empty());
        let rec = control_events(&frames, lagged);
        assert!(matches!(rec.as_slice(), [e] if matches!(e.event, Event::WebPreviewFailed { .. })));
        assert!(!frames.forward_control(&rec[0], |_| false));
        assert_eq!(frames.failures(None).len(), 1);
        assert!(frames.forward_control(&rec[0], |_| true));
        assert!(control_events(&frames, Ok(rx.try_recv().unwrap())).is_empty());
        frames.remember_failure("tab".into(), fail.clone());
        assert_eq!(control_events(&frames, Ok(fail.clone())).len(), 1);
        assert!(frames.forward_control(&fail, |_| true));
        assert!(frames.failures(None).is_empty());
    }
}
