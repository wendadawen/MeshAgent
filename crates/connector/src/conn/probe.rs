//! 后台并行替代建连（唤醒竞速与中继→局域网探优回切）及平滑连接切换工具。

use std::sync::Arc;
use std::time::Duration;

use mesh_protocol::{
    ClientFrame, ErrorCode, ErrorPayload, PROTOCOL_VERSION, RpcResult, ServerFrame,
};
use mesh_transport::Dialer;
use tokio::sync::watch;
use tokio::task::{JoinHandle, JoinSet};
use tokio::time::{Instant, MissedTickBehavior, interval_at};

use crate::frames::FrameSlots;
use crate::traits::{ConnectorError, HubConfig};

use super::beat::{reap_abandoned, send_rpc};
use super::io::{ConnIo, Incoming, IncomingItem, Pending};
use super::routes::{DialError, dial_candidates, dial_lan_candidates};
use super::session::LiveView;
use super::{SessionEnd, until_cancelled};

/// 后台完成建连与 `Hello → Welcome` 握手后的就绪连接。
pub(super) struct ReadyConn {
    pub(super) io: ConnIo,
    pub(super) view: LiveView,
    /// 若首次同步或 Hub 重建导致本地游标高于服务端最新序号，携带需对齐的目标序号。
    pub(super) aligned_last_seq: Option<u64>,
}

/// 后台替代连接失败原因。
pub(super) enum ReplacementErr {
    /// 明确的硬拒绝（仅全路由竞速替换时传播；局域网探优不因陈旧内网节点杀掉健康中继）。
    Rejected(ErrorPayload),
    /// 瞬态失败或取消，静默丢弃并保持现有连接。
    Transient(String),
}

/// 后台建连任务句柄：析构时立即通知取消并 abort，确保零任务与 socket 泄漏。
pub(super) struct ReplacementTask {
    cancel_tx: watch::Sender<bool>,
    handle: JoinHandle<Result<ReadyConn, ReplacementErr>>,
}

impl Drop for ReplacementTask {
    fn drop(&mut self) {
        let _ = self.cancel_tx.send(true);
        self.handle.abort();
    }
}

pub(super) struct ReplacementArgs {
    pub(super) dialer: Arc<dyn Dialer>,
    pub(super) config: HubConfig,
    pub(super) frames: Arc<FrameSlots>,
    pub(super) since_seq: Option<u64>,
    pub(super) timeout: Duration,
    pub(super) lan_only: bool,
}

pub(super) fn spawn_replacement(args: ReplacementArgs) -> ReplacementTask {
    let (cancel_tx, cancel_rx) = watch::channel(false);
    let handle = tokio::spawn(async move { dial_and_handshake(args, cancel_rx).await });
    ReplacementTask { cancel_tx, handle }
}

/// 供 `tokio::select!` 复用的等待辅助；无任务时永久挂起。
pub(super) async fn wait_replacement(
    slot: &mut Option<ReplacementTask>,
) -> Result<ReadyConn, ReplacementErr> {
    match slot.as_mut() {
        Some(task) => match (&mut task.handle).await {
            Ok(res) => {
                *slot = None;
                res
            }
            Err(_) => {
                *slot = None;
                Err(ReplacementErr::Transient("替代建连任务已中止".into()))
            }
        },
        None => std::future::pending().await,
    }
}

async fn dial_and_handshake(
    args: ReplacementArgs,
    mut cancel_rx: watch::Receiver<bool>,
) -> Result<ReadyConn, ReplacementErr> {
    let dial_res = if args.lan_only {
        dial_lan_candidates(&args.dialer, &args.config, args.timeout, Some(&cancel_rx)).await
    } else {
        dial_candidates(&args.dialer, &args.config, args.timeout, Some(&cancel_rx)).await
    };
    let (channel, via) = dial_res.map_err(|err| match err {
        DialError::KeyMismatch(detail) if !args.lan_only => {
            ReplacementErr::Rejected(ErrorPayload::new(ErrorCode::HubKeyMismatch, detail))
        }
        DialError::KeyMismatch(detail) => ReplacementErr::Transient(detail),
        DialError::Transient(detail) => ReplacementErr::Transient(detail),
        DialError::Cancelled => ReplacementErr::Transient("已取消".into()),
        DialError::NoEndpoints => ReplacementErr::Transient("无可用候选地址".into()),
    })?;

    let mut io = ConnIo::start(
        channel,
        Arc::clone(&args.frames),
        args.config.hub_id.clone(),
    );
    let hello = ClientFrame::Hello {
        protocol_version: PROTOCOL_VERSION,
        token: args.config.token.clone(),
        since_seq: args.since_seq,
    };
    let sent_at = Instant::now();
    let deadline = sent_at + args.timeout;
    if let Err(SessionEnd::Lost(msg)) = send_rpc(&io.outgoing, &hello, deadline) {
        io.abort_tasks();
        return Err(ReplacementErr::Transient(msg));
    }

    let res = tokio::select! {
        biased;
        _ = until_cancelled(&mut cancel_rx) => Err(ReplacementErr::Transient("已取消".into())),
        _ = tokio::time::sleep_until(deadline) => Err(ReplacementErr::Transient("握手超时".into())),
        incoming = io.incoming.recv() => match incoming {
            Some(Ok(IncomingItem { kind: Incoming::Wire(frame), .. })) => match *frame {
                ServerFrame::Welcome {
                    server,
                    latest_seq,
                    link,
                    ..
                } => {
                    let aligned_last_seq = args
                        .since_seq
                        .is_none_or(|seq| seq > latest_seq)
                        .then_some(latest_seq);
                    let latency_ms =
                        Some(u64::try_from(sent_at.elapsed().as_millis()).unwrap_or(u64::MAX));
                    Ok(LiveView {
                        server,
                        latest_seq,
                        latency_ms,
                        via,
                        link,
                    })
                    .map(|view| (view, aligned_last_seq))
                }
                ServerFrame::Rejected { error } => {
                    if args.lan_only {
                        Err(ReplacementErr::Transient(error.detail))
                    } else {
                        match SessionEnd::from_rejection(error) {
                            SessionEnd::Rejected(err) => Err(ReplacementErr::Rejected(err)),
                            SessionEnd::Lost(msg) => Err(ReplacementErr::Transient(msg)),
                            SessionEnd::Cancelled | SessionEnd::Rewake => {
                                Err(ReplacementErr::Transient("握手被中断".into()))
                            }
                        }
                    }
                }
                _ => Err(ReplacementErr::Transient("握手响应无效".into())),
            },
            Some(Ok(IncomingItem { kind: Incoming::Preview(_), .. })) => Err(ReplacementErr::Transient("握手响应无效".into())),
            Some(Err(SessionEnd::Lost(msg))) => Err(ReplacementErr::Transient(msg)),
            Some(Err(SessionEnd::Rejected(err))) if !args.lan_only => {
                Err(ReplacementErr::Rejected(err))
            }
            Some(Err(_)) => Err(ReplacementErr::Transient("握手被中断".into())),
            None => Err(ReplacementErr::Transient("读通道已关闭".into())),
        },
    };

    match res {
        Ok((view, aligned_last_seq)) => Ok(ReadyConn {
            io,
            view,
            aligned_last_seq,
        }),
        Err(err) => {
            io.abort_tasks();
            Err(err)
        }
    }
}

/// 半开旧连接被替代连接接管：立刻停用帧槽权限并中止旧 IO 避免阻塞 1s close，结算旧在途 RPC 并释放帧槽。
pub(super) fn retire_dead_conn(
    mut old_io: ConnIo,
    old_pending: Pending,
    frames: &FrameSlots,
    hub_id: &str,
) {
    old_io.deactivate_frames();
    old_io.abort_tasks();
    for (id, waiter) in old_pending {
        frames.reject(hub_id, id);
        let _ = waiter
            .reply_tx
            .send(Err(ConnectorError::Disconnected(hub_id.to_owned())));
    }
}

/// 健康的旧连接被新连接接管：立即停用其帧槽写入权限；若无在途 RPC 立即后台优雅关闭；
/// 若仍有在途 RPC，则有界排空旧连接 `ServerFrame::Response` 并定期回收已超时放弃的等待者，绝不触碰 `FrameSlots` 帧票据。
pub(super) fn spawn_drain_healthy_conn(
    drain_tasks: &mut JoinSet<()>,
    mut old_io: ConnIo,
    mut old_pending: Pending,
    frames: Arc<FrameSlots>,
    hub_id: String,
    drain_timeout: Duration,
) {
    old_io.deactivate_frames();
    reap_abandoned(&mut old_pending, &frames, &hub_id);
    if old_pending.is_empty() {
        drain_tasks.spawn(async move {
            old_io
                .shutdown(&SessionEnd::Cancelled, Pending::new(), &hub_id)
                .await;
        });
        return;
    }

    drain_tasks.spawn(async move {
        let now = Instant::now();
        let deadline = now + drain_timeout;
        let reap_step = drain_timeout
            .min(Duration::from_millis(200))
            .max(Duration::from_millis(20));
        let mut reap_ticker = interval_at(now + reap_step, reap_step);
        reap_ticker.set_missed_tick_behavior(MissedTickBehavior::Delay);
        while !old_pending.is_empty() {
            tokio::select! {
                biased;
                _ = tokio::time::sleep_until(deadline) => break,
                _ = reap_ticker.tick() => {
                    reap_abandoned(&mut old_pending, &frames, &hub_id);
                }
                incoming = old_io.incoming.recv() => match incoming {
                    // 旧连接已停用帧槽写入，排空期仅转发在途 RPC 响应，严禁释放/干扰新连接帧票据。
                    Some(Ok(IncomingItem { kind: Incoming::Preview(_), .. })) => {}
                    Some(Ok(IncomingItem { kind: Incoming::Wire(frame), .. })) => {
                        if let ServerFrame::Response { id, result } = *frame
                            && let Some(waiter) = old_pending.remove(&id)
                        {
                            let mapped = match result {
                                RpcResult::Ok(reply) => Ok(*reply),
                                RpcResult::Err(err) => Err(ConnectorError::Remote(err)),
                            };
                            let failed = mapped.is_err();
                            if waiter.reply_tx.send(mapped).is_err() || failed {
                                frames.reject(&hub_id, id);
                            }
                        }
                    }
                    Some(Err(_)) | None => break,
                },
            }
        }
        reap_abandoned(&mut old_pending, &frames, &hub_id);
        let end = if old_pending.is_empty() {
            SessionEnd::Cancelled
        } else {
            for id in old_pending.keys() {
                frames.reject(&hub_id, *id);
            }
            SessionEnd::Lost("旧连接排空超时".into())
        };
        old_io.shutdown(&end, old_pending, &hub_id).await;
    });
}
