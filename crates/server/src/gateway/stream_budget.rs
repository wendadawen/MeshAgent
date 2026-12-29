//! 出站数据队列的估算字节预算与背压写句柄（防慢消费 Link 并发拉取大历史占满内存）。

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex as StdMutex};

use mesh_protocol::{
    ErrorPayload, Event, EventEnvelope, ImageAttachment, QueuedMessage, Reply, RpcResult,
    ServerFrame,
};
use mesh_transport::Channel;
use tokio::sync::{Notify, OwnedSemaphorePermit, Semaphore, mpsc, oneshot};

use crate::gateway::stream_sync::send_frame;

const CONTROL_QUEUE_CAP: usize = 64;
const DATA_QUEUE_CAP: usize = 64;
/// 单条连接出站数据队列估算字节上限（32 MiB）；队列空时允许单个超预算帧直通以防死锁。
pub(super) const DATA_QUEUE_BYTE_BUDGET: usize = 32 * 1024 * 1024;

fn add_capped(total: &mut usize, delta: usize, cap: usize) -> bool {
    *total = total.saturating_add(delta).min(cap);
    *total >= cap
}

fn add_images(total: &mut usize, images: &[ImageAttachment], cap: usize) -> bool {
    images
        .iter()
        .any(|i| add_capped(total, 64 + i.name.len() + i.data_base64.len(), cap))
}

fn add_queue(total: &mut usize, queue: &[QueuedMessage], cap: usize) -> bool {
    queue
        .iter()
        .any(|m| add_capped(total, 96 + m.text.len(), cap) || add_images(total, &m.images, cap))
}

fn add_event(total: &mut usize, env: &EventEnvelope, cap: usize) -> bool {
    if add_capped(total, 96, cap) {
        return true;
    }
    match &env.event {
        Event::TextDelta { text } | Event::ThinkingDelta { text } => {
            add_capped(total, text.len(), cap)
        }
        Event::ToolStarted {
            input_summary,
            name,
            ..
        } => add_capped(total, name.len() + input_summary.len(), cap),
        Event::ToolFinished {
            output_summary,
            input_summary,
            ..
        } => add_capped(
            total,
            output_summary.len() + input_summary.as_ref().map_or(0, String::len),
            cap,
        ),
        Event::UserMessage { text, images } | Event::UserSteered { text, images, .. } => {
            add_capped(total, text.len(), cap) || add_images(total, images, cap)
        }
        Event::QueueUpdated { queue, .. } => add_queue(total, queue, cap),
        Event::SessionUpdated { session } => add_capped(
            total,
            256 + session.title.len() + session.pending_summary.as_ref().map_or(0, String::len),
            cap,
        ),
        _ => false,
    }
}

fn add_reply(total: &mut usize, reply: &Reply, cap: usize) -> bool {
    match reply {
        Reply::SessionDetail {
            events,
            queue,
            collab,
            pending_approvals,
            pending_questions,
            ..
        } => {
            add_capped(
                total,
                512 + collab.len() * 128
                    + pending_approvals.len() * 256
                    + pending_questions.len() * 256,
                cap,
            ) || add_queue(total, queue, cap)
                || events.iter().any(|env| add_event(total, env, cap))
        }
        Reply::SessionHistoryPage { events, .. } | Reply::CollabTurnEvents { events, .. } => {
            events.iter().any(|env| add_event(total, env, cap))
        }
        Reply::Sessions { sessions } => sessions.iter().any(|s| {
            add_capped(
                total,
                256 + s.title.len() + s.pending_summary.as_ref().map_or(0, String::len),
                cap,
            )
        }),
        Reply::SearchSessions { hits } => hits
            .iter()
            .any(|h| add_capped(total, 192 + h.snippet.len(), cap)),
        Reply::QueuedMessage { message } => {
            add_capped(total, 96 + message.text.len(), cap)
                || add_images(total, &message.images, cap)
        }
        Reply::WorkspaceFile(file) => add_capped(
            total,
            192 + file.content.len() + file.data_base64.as_ref().map_or(0, String::len),
            cap,
        ),
        Reply::FileChunk(chunk) => add_capped(total, 192 + chunk.data_base64.len(), cap),
        Reply::WorkspaceGitDiff { diff, .. } => add_capped(total, 192 + diff.len(), cap),
        Reply::WorkspaceGitCommit(detail) => add_capped(
            total,
            256 + detail.message.len() + detail.diff.len() + detail.files.len() * 96,
            cap,
        ),
        Reply::BgTaskLog { log, .. } => add_capped(total, 128 + log.len(), cap),
        Reply::ServerLog { content, path, .. } => {
            add_capped(total, 128 + path.len() + content.len(), cap)
        }
        Reply::WebRemoteSnapshot(snap) => add_capped(
            total,
            256 + snap.title.len() + snap.url.len() + snap.image_base64.len(),
            cap,
        ),
        _ => false,
    }
}

/// 判断是否属于可能返回数 MiB 负载的重型只读指令（按 Link 共享并发上限，防进队前峰值内存暴涨）。
pub(super) fn is_heavy_read_command(command: &mesh_protocol::Command) -> bool {
    matches!(
        command,
        mesh_protocol::Command::GetSession { .. }
            | mesh_protocol::Command::GetSessionHistory { .. }
            | mesh_protocol::Command::GetCollabTurnEvents { .. }
            | mesh_protocol::Command::WorkspaceReadFile { .. }
            | mesh_protocol::Command::WorkspaceReadFileChunk { .. }
            | mesh_protocol::Command::WorkspaceSearchFiles { .. }
            | mesh_protocol::Command::WorkspaceGitGraph { .. }
            | mesh_protocol::Command::WorkspaceGitDiff { .. }
            | mesh_protocol::Command::WorkspaceGitCommit { .. }
            | mesh_protocol::Command::WebRemoteSnapshot { .. }
            | mesh_protocol::Command::ReadServerLog { .. }
            | mesh_protocol::Command::BgTaskLog { .. }
    )
}

/// 快速估算单帧出站内存成本，上限钳制为 `cap`（至少为 1 字节）。
pub(super) fn estimate_frame_bytes(frame: &ServerFrame, cap: usize) -> usize {
    let cap = cap.max(1);
    let mut total = 64usize.min(cap);
    match frame {
        ServerFrame::Event { envelope } => {
            let _ = add_event(&mut total, envelope, cap);
        }
        ServerFrame::Response {
            result: RpcResult::Ok(reply),
            ..
        } => {
            let _ = add_reply(&mut total, reply, cap);
        }
        ServerFrame::Response {
            result: RpcResult::Err(err),
            ..
        } => {
            let _ = add_capped(&mut total, err.detail.len(), cap);
        }
        ServerFrame::Welcome { server, .. } => {
            let _ = add_capped(
                &mut total,
                server.name.len() + server.data_dir.len() + server.log_path.len(),
                cap,
            );
        }
        ServerFrame::Rejected { error } => {
            let _ = add_capped(&mut total, error.detail.len(), cap);
        }
        ServerFrame::HeartbeatAck { .. } | ServerFrame::StreamResync { .. } => {}
    }
    total.clamp(1, cap)
}

enum Terminal {
    Reject(ErrorPayload, oneshot::Sender<bool>),
    Abort,
}

type OutboundItem = (ServerFrame, Option<oneshot::Sender<bool>>);

/// RAII 预算许可：无论正常消费、发送失败还是 `select!` 取消，释放字节后必然唤醒等待者。
struct BudgetPermit {
    permit: Option<OwnedSemaphorePermit>,
    freed: Arc<Notify>,
}

impl BudgetPermit {
    fn new(permit: OwnedSemaphorePermit, freed: Arc<Notify>) -> Self {
        Self {
            permit: Some(permit),
            freed,
        }
    }
}

impl Drop for BudgetPermit {
    fn drop(&mut self) {
        drop(self.permit.take());
        self.freed.notify_waiters();
    }
}

pub(super) struct QueuedDataItem {
    pub(super) frame: ServerFrame,
    done: Option<oneshot::Sender<bool>>,
    budget: Option<BudgetPermit>,
}

pub(super) struct DataPermit<'a> {
    permit: mpsc::Permit<'a, QueuedDataItem>,
    budget: BudgetPermit,
}

impl DataPermit<'_> {
    pub(super) fn send(self, frame: ServerFrame) {
        self.permit.send(QueuedDataItem {
            frame,
            done: None,
            budget: Some(self.budget),
        });
    }
}

struct BudgetCloseGuard {
    budget: Arc<Semaphore>,
    freed: Arc<Notify>,
}

impl Drop for BudgetCloseGuard {
    fn drop(&mut self) {
        self.budget.close();
        self.freed.notify_waiters();
    }
}

struct WriterState {
    channel: Arc<dyn Channel>,
    control_rx: mpsc::Receiver<OutboundItem>,
    data_rx: mpsc::Receiver<QueuedDataItem>,
    data_budget: Arc<Semaphore>,
    data_freed: Arc<Notify>,
    heartbeat_ack: Arc<StdMutex<Option<i64>>>,
    heartbeat_notify: Arc<Notify>,
    terminal_rx: oneshot::Receiver<Terminal>,
}

/// 连接独占出站写句柄：控制通道优先、心跳合并为单槽、数据通道受条数与估算字节预算双重背压保护。
#[derive(Clone)]
pub(super) struct OutboundWriter {
    control_tx: mpsc::Sender<OutboundItem>,
    data_tx: mpsc::Sender<QueuedDataItem>,
    data_budget: Arc<Semaphore>,
    data_budget_cap: usize,
    data_freed: Arc<Notify>,
    data_blocked_bytes: Arc<AtomicUsize>,
    heartbeat_ack: Arc<StdMutex<Option<i64>>>,
    heartbeat_notify: Arc<Notify>,
    terminal_tx: Arc<StdMutex<Option<oneshot::Sender<Terminal>>>>,
}

pub(super) enum SendState {
    Sent,
    Full,
    Closed,
}

impl OutboundWriter {
    pub(super) fn spawn(channel: Arc<dyn Channel>) -> (Self, tokio::task::JoinHandle<()>) {
        Self::spawn_with_budget(channel, DATA_QUEUE_BYTE_BUDGET)
    }

    pub(super) fn spawn_with_budget(
        channel: Arc<dyn Channel>,
        byte_budget: usize,
    ) -> (Self, tokio::task::JoinHandle<()>) {
        let cap = byte_budget.max(1);
        let (control_tx, control_rx) = mpsc::channel(CONTROL_QUEUE_CAP);
        let (data_tx, data_rx) = mpsc::channel(DATA_QUEUE_CAP);
        let (terminal_tx, terminal_rx) = oneshot::channel();
        let data_budget = Arc::new(Semaphore::new(cap));
        let data_freed = Arc::new(Notify::new());
        let data_blocked_bytes = Arc::new(AtomicUsize::new(0));
        let heartbeat_ack = Arc::new(StdMutex::new(None));
        let heartbeat_notify = Arc::new(Notify::new());
        let handle = tokio::spawn(run_writer(WriterState {
            channel,
            control_rx,
            data_rx,
            data_budget: Arc::clone(&data_budget),
            data_freed: Arc::clone(&data_freed),
            heartbeat_ack: Arc::clone(&heartbeat_ack),
            heartbeat_notify: Arc::clone(&heartbeat_notify),
            terminal_rx,
        }));
        let writer = Self {
            control_tx,
            data_tx,
            data_budget,
            data_budget_cap: cap,
            data_freed,
            data_blocked_bytes,
            heartbeat_ack,
            heartbeat_notify,
            terminal_tx: Arc::new(StdMutex::new(Some(terminal_tx))),
        };
        (writer, handle)
    }

    #[cfg(test)]
    pub(super) fn replace_data_tx_for_test(&mut self, data_tx: mpsc::Sender<QueuedDataItem>) {
        self.data_tx = data_tx;
    }

    async fn acquire_budget(&self, frame: &ServerFrame) -> Option<BudgetPermit> {
        let cost = estimate_frame_bytes(frame, self.data_budget_cap) as u32;
        let permit = Arc::clone(&self.data_budget)
            .acquire_many_owned(cost)
            .await
            .ok()?;
        Some(BudgetPermit::new(permit, Arc::clone(&self.data_freed)))
    }

    pub(super) async fn send_and_wait(&self, control: bool, frame: ServerFrame) -> bool {
        let (done_tx, done_rx) = oneshot::channel();
        if control {
            return self.control_tx.send((frame, Some(done_tx))).await.is_ok()
                && done_rx.await.unwrap_or(false);
        }
        let Some(budget) = self.acquire_budget(&frame).await else {
            return false;
        };
        let item = QueuedDataItem {
            frame,
            done: Some(done_tx),
            budget: Some(budget),
        };
        self.data_tx.send(item).await.is_ok() && done_rx.await.unwrap_or(false)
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
        let Some(budget) = self.acquire_budget(&frame).await else {
            return false;
        };
        let item = QueuedDataItem {
            frame,
            done: None,
            budget: Some(budget),
        };
        self.data_tx.send(item).await.is_ok()
    }

    pub(super) fn try_send_control(&self, frame: ServerFrame) -> SendState {
        match self.control_tx.try_send((frame, None)) {
            Ok(()) => SendState::Sent,
            Err(mpsc::error::TrySendError::Full(_)) => SendState::Full,
            Err(mpsc::error::TrySendError::Closed(_)) => SendState::Closed,
        }
    }

    fn clear_blocked_if_satisfied(&self, satisfied_bytes: usize) {
        let mut cur = self.data_blocked_bytes.load(Ordering::Acquire);
        while cur > 0 && satisfied_bytes >= cur {
            let res = self.data_blocked_bytes.compare_exchange_weak(
                cur,
                0,
                Ordering::AcqRel,
                Ordering::Acquire,
            );
            match res {
                Ok(_) => break,
                Err(next) => cur = next,
            }
        }
    }

    pub(super) fn try_reserve_data(
        &self,
        estimated_bytes: usize,
    ) -> Result<DataPermit<'_>, mpsc::error::TrySendError<()>> {
        let permit = match self.data_tx.try_reserve() {
            Ok(permit) => permit,
            Err(mpsc::error::TrySendError::Full(_)) => {
                return Err(mpsc::error::TrySendError::Full(()));
            }
            Err(mpsc::error::TrySendError::Closed(_)) => {
                return Err(mpsc::error::TrySendError::Closed(()));
            }
        };
        let cost = estimated_bytes.clamp(1, self.data_budget_cap) as u32;
        match Arc::clone(&self.data_budget).try_acquire_many_owned(cost) {
            Ok(raw_permit) => {
                // 仅在本次放行字节数不小于已记录阻塞水位时清零，防止小帧冲掉大帧背压导致主循环自旋。
                self.clear_blocked_if_satisfied(cost as usize);
                let budget = BudgetPermit::new(raw_permit, Arc::clone(&self.data_freed));
                Ok(DataPermit { permit, budget })
            }
            Err(tokio::sync::TryAcquireError::NoPermits) => {
                // 单调取大，防止小帧失败把主循环大帧阻塞水位覆写为小值。
                self.data_blocked_bytes
                    .fetch_max(cost as usize, Ordering::AcqRel);
                Err(mpsc::error::TrySendError::Full(()))
            }
            Err(tokio::sync::TryAcquireError::Closed) => Err(mpsc::error::TrySendError::Closed(())),
        }
    }

    pub(super) fn try_send_data(&self, frame: ServerFrame) -> SendState {
        let cost = estimate_frame_bytes(&frame, self.data_budget_cap);
        match self.try_reserve_data(cost) {
            Ok(permit) => {
                permit.send(frame);
                SendState::Sent
            }
            Err(mpsc::error::TrySendError::Full(())) => SendState::Full,
            Err(mpsc::error::TrySendError::Closed(())) => SendState::Closed,
        }
    }

    pub(super) fn has_data_capacity(&self) -> bool {
        let needed = self
            .data_blocked_bytes
            .load(Ordering::Acquire)
            .clamp(1, self.data_budget_cap);
        self.data_tx.capacity() > 0 && self.data_budget.available_permits() >= needed
    }

    pub(super) async fn wait_data_capacity(&self) -> bool {
        if self.data_tx.reserve().await.is_err() {
            return false;
        }
        loop {
            let notified = self.data_freed.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();
            if self.data_budget.is_closed() || self.data_tx.is_closed() {
                return false;
            }
            let needed = self
                .data_blocked_bytes
                .load(Ordering::Acquire)
                .clamp(1, self.data_budget_cap);
            let available = self.data_budget.available_permits();
            if available >= needed {
                self.clear_blocked_if_satisfied(available);
                return true;
            }
            notified.await;
        }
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

fn handle_hb_turn(
    ts: i64,
    w: &mut WriterState,
    prefer_data: &mut bool,
) -> (
    ServerFrame,
    Option<oneshot::Sender<bool>>,
    Option<BudgetPermit>,
) {
    let refill = |hb: &StdMutex<Option<i64>>| {
        let mut slot = crate::util::lock_unpoisoned(hb);
        if slot.is_none() {
            *slot = Some(ts);
        }
    };
    if let Ok((f, d)) = w.control_rx.try_recv() {
        refill(&w.heartbeat_ack);
        (f, d, None)
    } else if *prefer_data && let Ok(item) = w.data_rx.try_recv() {
        refill(&w.heartbeat_ack);
        *prefer_data = false;
        (item.frame, item.done, item.budget)
    } else {
        *prefer_data = true;
        (ServerFrame::HeartbeatAck { ts }, None, None)
    }
}

async fn reject_terminal(channel: &dyn Channel, error: ErrorPayload, done: oneshot::Sender<bool>) {
    let ok = send_frame(channel, ServerFrame::Rejected { error }).await;
    let _ = done.send(ok);
}

async fn run_writer(mut w: WriterState) {
    let _budget_guard = BudgetCloseGuard {
        budget: Arc::clone(&w.data_budget),
        freed: Arc::clone(&w.data_freed),
    };
    let (mut terminal_closed, mut control_closed, mut data_closed, mut prefer_data) =
        (false, false, false, false);
    loop {
        let pending_hb = crate::util::lock_unpoisoned(&w.heartbeat_ack).take();
        let (frame, done, budget) = if let Some(ts) = pending_hb {
            if !terminal_closed {
                match w.terminal_rx.try_recv() {
                    Ok(Terminal::Reject(error, done)) => {
                        reject_terminal(w.channel.as_ref(), error, done).await;
                        break;
                    }
                    Ok(Terminal::Abort) => break,
                    Err(oneshot::error::TryRecvError::Empty) => {}
                    Err(oneshot::error::TryRecvError::Closed) => terminal_closed = true,
                }
            }
            handle_hb_turn(ts, &mut w, &mut prefer_data)
        } else {
            if control_closed && data_closed {
                break;
            }
            let notified = w.heartbeat_notify.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();
            tokio::select! {
                biased;
                term = &mut w.terminal_rx, if !terminal_closed => match term {
                    Ok(Terminal::Reject(error, done)) => {
                        reject_terminal(w.channel.as_ref(), error, done).await;
                        break;
                    }
                    Ok(Terminal::Abort) => break,
                    Err(_) => { terminal_closed = true; continue; }
                },
                item = w.control_rx.recv(), if !control_closed => match item {
                    Some((f, d)) => (f, d, None),
                    None => { control_closed = true; continue; }
                },
                _ = notified => continue,
                item = w.data_rx.recv(), if !data_closed => match item {
                    Some(item) => { prefer_data = false; (item.frame, item.done, item.budget) }
                    None => { data_closed = true; continue; }
                },
            }
        };
        let ok = send_frame(w.channel.as_ref(), frame).await;
        if let Some(done) = done {
            let _ = done.send(ok);
        }
        // `BudgetPermit::drop` 先释放信号量许可再 `notify_waiters()`。
        drop(budget);
        if !ok {
            let _ = w.channel.close().await;
            break;
        }
    }
}

#[cfg(test)]
#[path = "stream_budget_tests.rs"]
mod tests;
