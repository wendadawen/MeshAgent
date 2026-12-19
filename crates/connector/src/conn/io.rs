//! 单条连接的异步读写任务管理：心跳优先通道、RPC 超时前跳过写入与异常断连即时止损。

use std::collections::HashMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use mesh_protocol::{Event, ServerFrame};
use mesh_transport::Channel;
use tokio::sync::{mpsc, oneshot};
use tokio::task::JoinHandle;
use tokio::time::Instant;

use crate::frames::FrameSlots;
use crate::traits::ConnectorError;

use super::SessionEnd;

/// 单连接最大同时在途 RPC 数量上限，防超时后堆积泄漏。
pub(super) const MAX_PENDING_RPCS: usize = 256;
/// 独立心跳通道容量：心跳只占少量槽位，永不被业务 RPC 队列堵死。
const HEARTBEAT_QUEUE_CAP: usize = 4;

pub(super) struct PendingWaiter {
    pub(super) reply_tx: oneshot::Sender<Result<mesh_protocol::Reply, ConnectorError>>,
    pub(super) submitted_at: Instant,
}

pub(super) type Pending = HashMap<u64, PendingWaiter>;

pub(super) enum Incoming {
    Wire(Box<ServerFrame>),
    Preview(u64),
}

pub(super) struct OutboundHeartbeat {
    pub(super) seq: u64,
    pub(super) payload: Vec<u8>,
}

pub(super) struct OutboundRpc {
    pub(super) payload: Vec<u8>,
    pub(super) deadline: Instant,
}

pub(super) struct ConnTasks {
    pub(super) reader: JoinHandle<()>,
    pub(super) writer: JoinHandle<()>,
}

impl Drop for ConnTasks {
    fn drop(&mut self) {
        self.reader.abort();
        self.writer.abort();
    }
}

pub(super) struct ConnIo {
    pub(super) incoming: mpsc::Receiver<Result<Incoming, SessionEnd>>,
    pub(super) heartbeat_tx: mpsc::Sender<OutboundHeartbeat>,
    pub(super) outgoing: mpsc::Sender<OutboundRpc>,
    pub(super) sent_hb_seq: Arc<AtomicU64>,
    pub(super) frame_gen: Arc<AtomicU64>,
    pub(super) tasks: Option<ConnTasks>,
}

impl ConnIo {
    pub(super) fn start(channel: Box<dyn Channel>, frames: Arc<FrameSlots>, hub: String) -> Self {
        let channel: Arc<dyn Channel> = Arc::from(channel);
        let reader_ch = Arc::clone(&channel);
        let writer_ch = channel;
        let (in_tx, incoming) = mpsc::channel(64);
        let (heartbeat_tx, mut hb_rx) = mpsc::channel::<OutboundHeartbeat>(HEARTBEAT_QUEUE_CAP);
        let (outgoing, mut out_rx) = mpsc::channel::<OutboundRpc>(MAX_PENDING_RPCS);
        let sent_hb_seq = Arc::new(AtomicU64::new(0));
        let sent_hb_writer = Arc::clone(&sent_hb_seq);
        // 新建连接在握手晋升前默认不具备写 FrameSlots 权限，杜绝未晋升或排空期旧连接污染画面槽。
        let frame_gen = Arc::new(AtomicU64::new(0));
        let frame_gen_reader = Arc::clone(&frame_gen);

        let reader = tokio::spawn(async move {
            loop {
                let item = match reader_ch.recv().await {
                    Ok(Some(bytes)) => {
                        let conn_gen = frame_gen_reader.load(Ordering::Acquire);
                        decode_server(&bytes).map(|frame| match frame {
                            ServerFrame::Event { envelope }
                                if matches!(envelope.event, Event::WebScreencastFrame { .. }) =>
                            {
                                frames
                                    .offer_for_conn(&hub, conn_gen, envelope)
                                    .map(Incoming::Preview)
                            }
                            frame => {
                                if let ServerFrame::Event { envelope } = &frame {
                                    match &envelope.event {
                                        Event::WebPreviewFailed { tab_id, .. } => {
                                            frames.detach_for_conn(&hub, conn_gen, tab_id)
                                        }
                                        Event::WebTargetsChanged { owner_id, .. } => {
                                            frames.invalidate_for_conn(&hub, conn_gen, owner_id)
                                        }
                                        _ => {}
                                    }
                                }
                                Some(Incoming::Wire(Box::new(frame)))
                            }
                        })
                    }
                    Ok(None) => Err(SessionEnd::Lost("连接已关闭".into())),
                    Err(err) => Err(SessionEnd::Lost(err.to_string())),
                };
                let Some(item) = item.transpose() else {
                    continue;
                };
                let stop = item.is_err();
                if in_tx.send(item).await.is_err() || stop {
                    break;
                }
            }
        });

        let writer = tokio::spawn(async move {
            let mut hb_closed = false;
            let mut out_closed = false;
            while !(hb_closed && out_closed) {
                let next = tokio::select! {
                    biased;
                    hb = hb_rx.recv(), if !hb_closed => match hb {
                        Some(item) => Some((item.payload, Some(item.seq))),
                        None => {
                            hb_closed = true;
                            None
                        }
                    },
                    rpc = out_rx.recv(), if !out_closed => match rpc {
                        Some(item) => {
                            // 调用方已超时放弃的 RPC 严禁在慢写解除后幽灵写出。
                            if Instant::now() >= item.deadline {
                                None
                            } else {
                                Some((item.payload, None))
                            }
                        }
                        None => {
                            out_closed = true;
                            None
                        }
                    },
                };
                let Some((payload, hb_seq)) = next else {
                    continue;
                };
                if writer_ch.send(payload).await.is_err() {
                    break;
                }
                if let Some(seq) = hb_seq {
                    sent_hb_writer.store(seq, Ordering::Release);
                }
            }
            let _ = writer_ch.close().await;
        });

        Self {
            incoming,
            heartbeat_tx,
            outgoing,
            sent_hb_seq,
            frame_gen,
            tasks: Some(ConnTasks { reader, writer }),
        }
    }

    pub(super) fn activate_frames(&self, conn_gen: u64) {
        self.frame_gen.store(conn_gen, Ordering::Release);
    }

    pub(super) fn deactivate_frames(&self) {
        self.frame_gen.store(0, Ordering::Release);
    }

    pub(super) fn sent_hb_seq(&self) -> u64 {
        self.sent_hb_seq.load(Ordering::Acquire)
    }

    /// 立即中止读写任务而不等待网络层 `close()` 超时（用于半开旧连接被替代连接接管）。
    pub(super) fn abort_tasks(&mut self) {
        if let Some(tasks) = self.tasks.take() {
            drop(tasks);
        }
    }

    pub(super) async fn shutdown(mut self, end: &SessionEnd, pending: Pending, hub_id: &str) {
        if let Some(mut tasks) = self.tasks.take() {
            // 仅主动关闭允许有界排空。异常退出先取消写任务并等待其析构，不能在报错后继续发送旧命令。
            if !matches!(end, SessionEnd::Cancelled) {
                tasks.writer.abort();
            }
            drop(self.heartbeat_tx);
            drop(self.outgoing);
            if tokio::time::timeout(Duration::from_secs(1), &mut tasks.writer)
                .await
                .is_err()
            {
                tasks.writer.abort();
                let _ = (&mut tasks.writer).await;
            }
            tasks.reader.abort();
            let _ = (&mut tasks.reader).await;
        }
        fail_pending(pending, hub_id);
    }
}

pub(super) fn fail_pending(pending: Pending, hub_id: &str) {
    for (_, waiter) in pending {
        let _ = waiter
            .reply_tx
            .send(Err(ConnectorError::Disconnected(hub_id.to_owned())));
    }
}

fn decode_server(bytes: &[u8]) -> Result<ServerFrame, SessionEnd> {
    serde_json::from_slice(bytes).map_err(|err| SessionEnd::Lost(format!("解码失败: {err}")))
}
