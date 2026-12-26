//! 后台并行替代建连（唤醒竞速与中继→局域网探优回切）及平滑连接切换工具。

use std::collections::HashMap;
use std::sync::{Arc, Mutex as StdMutex, PoisonError};
use std::time::Duration;

use mesh_protocol::{ErrorCode, ErrorPayload, Reply, RpcResult, ServerFrame};
use mesh_transport::Dialer;
use tokio::sync::watch;
use tokio::task::{JoinHandle, JoinSet};
use tokio::time::{Instant, MissedTickBehavior, interval_at};

use crate::frames::FrameSlots;
use crate::traits::{ConnectionState, ConnectorError, HubConfig};

use super::SessionEnd;
use super::io::{ConnIo, Incoming, IncomingItem, Pending, reap_abandoned, settle_rpc_response};
use super::routes::{DialError, dial_candidates, dial_lan_candidates};
use super::session::{LiveView, handshake_conn_io};

/// 后台完成建连与 `Hello → Welcome` 握手后的就绪连接。
pub(super) struct ReadyConn {
    pub(super) io: ConnIo,
    pub(super) view: LiveView,
    /// 若首次同步或 Hub 重建导致本地游标高于服务端最新序号，携带需对齐的目标序号。
    pub(super) aligned_last_seq: Option<u64>,
    /// 发起替代建连时观测到的 `hub_names` 修订号，防止切链期旧 `Welcome` 覆写期间完成的改名。
    pub(super) base_name_rev: Option<u64>,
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
    pub(super) base_name_rev: Option<u64>,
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
        DialError::Transient(detail) | DialError::Timeout(detail) => {
            ReplacementErr::Transient(detail)
        }
        DialError::Cancelled => ReplacementErr::Transient("已取消".into()),
        DialError::NoEndpoints => ReplacementErr::Transient("无可用候选地址".into()),
    })?;

    let mut io = ConnIo::start(
        channel,
        Arc::clone(&args.frames),
        args.config.hub_id.clone(),
    );
    match handshake_conn_io(
        &mut io,
        args.config.token,
        args.since_seq,
        via,
        args.timeout,
        &mut cancel_rx,
    )
    .await
    {
        Ok((mut view, aligned_last_seq, rtt_ms)) => {
            view.latency_ms = Some(rtt_ms);
            Ok(ReadyConn {
                io,
                view,
                aligned_last_seq,
                base_name_rev: args.base_name_rev,
            })
        }
        Err(end) => {
            io.abort_tasks();
            Err(match end {
                SessionEnd::Rejected(err) if !args.lan_only => ReplacementErr::Rejected(err),
                SessionEnd::Rejected(err) => ReplacementErr::Transient(err.detail),
                SessionEnd::Lost(msg) => ReplacementErr::Transient(msg),
                SessionEnd::Cancelled | SessionEnd::Rewake | SessionEnd::FallbackRelay => {
                    ReplacementErr::Transient("已取消".into())
                }
            })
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

/// 排空旧健康连接所需的最小共享上下文，用于在旧连接返回 `Reply::HubSettings` 时同步最新 Hub 名称。
pub(super) struct DrainContext {
    pub(super) frames: Arc<FrameSlots>,
    pub(super) hub_names: Arc<StdMutex<HashMap<String, (u64, String)>>>,
    pub(super) active_gens: Arc<StdMutex<HashMap<String, u64>>>,
    pub(super) state_tx: watch::Sender<(ConnectionState, u64)>,
    pub(super) conn_gen: u64,
    /// 发起替代建连或切链前观测到的 `hub_names` 修订号，防止排空旧连接滞后响应回滚新名。
    pub(super) base_name_rev: Option<u64>,
    pub(super) hub_id: String,
}

/// 健康的旧连接被新连接接管：立即停用其帧槽写入权限；若无在途 RPC 立即后台优雅关闭；
/// 若仍有在途 RPC，则有界排空旧连接 `ServerFrame::Response` 并定期回收已超时放弃的等待者，绝不触碰 `FrameSlots` 帧票据。
pub(super) fn spawn_drain_healthy_conn(
    drain_tasks: &mut JoinSet<()>,
    mut old_io: ConnIo,
    mut old_pending: Pending,
    ctx: DrainContext,
    drain_timeout: Duration,
) {
    old_io.deactivate_frames();
    reap_abandoned(&mut old_pending, &ctx.frames, &ctx.hub_id);
    if old_pending.is_empty() {
        drain_tasks.spawn(async move {
            old_io
                .shutdown(&SessionEnd::Cancelled, Pending::new(), &ctx.hub_id)
                .await;
        });
        return;
    }

    let mut base_name_rev = ctx.base_name_rev;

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
                    reap_abandoned(&mut old_pending, &ctx.frames, &ctx.hub_id);
                }
                incoming = old_io.incoming.recv() => match incoming {
                    // 旧连接已停用帧槽写入，排空期仅转发在途 RPC 响应，严禁释放/干扰新连接帧票据。
                    Some(Ok(IncomingItem { kind: Incoming::Preview(_), .. })) => {}
                    Some(Ok(IncomingItem { kind: Incoming::Wire(frame), .. })) => {
                        if let ServerFrame::Response { id, result } = *frame {
                            if let RpcResult::Ok(ref reply) = result
                                && let Reply::HubSettings(ref settings) = **reply
                            {
                                sync_drained_settings_name(
                                    &ctx,
                                    &settings.name,
                                    &mut base_name_rev,
                                );
                            }
                            settle_rpc_response(&mut old_pending, &ctx.frames, &ctx.hub_id, id, result);
                        }
                    }
                    Some(Err(_)) | None => break,
                },
            }
        }
        reap_abandoned(&mut old_pending, &ctx.frames, &ctx.hub_id);
        let end = if old_pending.is_empty() {
            SessionEnd::Cancelled
        } else {
            for id in old_pending.keys() {
                ctx.frames.reject(&ctx.hub_id, *id);
            }
            SessionEnd::Lost("旧连接排空超时".into())
        };
        old_io.shutdown(&end, old_pending, &ctx.hub_id).await;
    });
}

fn sync_drained_settings_name(ctx: &DrainContext, raw_name: &str, base_name_rev: &mut Option<u64>) {
    let trimmed = raw_name.trim();
    if trimmed.is_empty() {
        return;
    }
    // 锁序严格固定为 `active_gens -> hub_names`，消除代际校验与名称写入间的 TOCTOU。
    let gens = ctx
        .active_gens
        .lock()
        .unwrap_or_else(PoisonError::into_inner);
    if gens.get(&ctx.hub_id).copied() != Some(ctx.conn_gen) {
        return;
    }
    let mut names = ctx.hub_names.lock().unwrap_or_else(PoisonError::into_inner);
    // 切链后若新连接已完成改名推进修订号，排空旧连接滞后返回的 HubSettings 严禁铸造更高修订号回滚新名。
    if names.get(&ctx.hub_id).map(|(rev, _)| *rev) != *base_name_rev {
        return;
    }
    let rev = crate::store::next_name_rev();
    names.insert(ctx.hub_id.clone(), (rev, trimmed.to_owned()));
    *base_name_rev = Some(rev);
    drop(names);
    drop(gens);
    ctx.state_tx.send_modify(|(state, _)| {
        if let ConnectionState::Connected { server, .. } = state {
            server.name = trimmed.to_owned();
        }
    });
}

#[cfg(test)]
#[path = "probe_tests.rs"]
mod tests;
