//! 单条 Hub 长连接：局域网优先、强心跳、退避重连与 `since_seq` 续传。

pub(crate) mod pair;
mod routes;
mod session;

use std::collections::HashMap;
use std::sync::{Arc, Mutex as StdMutex};
use std::time::Duration;

use mesh_protocol::{Command, ErrorPayload, Reply};
use mesh_transport::Transport;
use tokio::sync::{Notify, broadcast, mpsc, oneshot, watch};
use tokio::task::JoinHandle;

use crate::traits::{ConnectionState, ConnectorError, HubConfig, HubEvent};

/// 默认桌面端心跳发送间隔。超过超时仍无下行帧则视为假死。
pub(crate) const HEARTBEAT_INTERVAL: Duration = Duration::from_secs(15);
/// 默认单次 RPC 请求超时时间。
pub(crate) const REQUEST_TIMEOUT: Duration = Duration::from_secs(30);

/// 客户端运行形态预设：将桌面端与移动端的心跳/超时策略收敛为单一抽象，避免向外暴露零散时序参数。
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum ConnectionProfile {
    /// 桌面端（低延迟局域网/宽带常驻）。
    #[default]
    Desktop,
    /// 移动端（适配后台 Doze 与蜂窝/Wi-Fi 抖动，同时保持在 WSS 中继 25s 与 NAT 超时窗口内）。
    Mobile,
}

/// 可注入的时序参数。生产环境由 `ConnectionProfile` 生成，测试可缩短等待。
#[derive(Debug, Clone, Copy)]
pub(crate) struct ConnTiming {
    pub heartbeat_interval: Duration,
    pub heartbeat_timeout: Duration,
    pub request_timeout: Duration,
    pub handshake_timeout: Duration,
    pub connect_wait: Duration,
    pub backoff_initial: Duration,
    pub backoff_max: Duration,
}

impl ConnTiming {
    pub(crate) fn for_profile(profile: ConnectionProfile) -> Self {
        match profile {
            ConnectionProfile::Desktop => Self::default(),
            ConnectionProfile::Mobile => Self {
                heartbeat_interval: Duration::from_secs(20),
                heartbeat_timeout: Duration::from_secs(25),
                ..Self::default()
            },
        }
    }
}

impl Default for ConnTiming {
    fn default() -> Self {
        Self {
            heartbeat_interval: HEARTBEAT_INTERVAL,
            heartbeat_timeout: HEARTBEAT_INTERVAL,
            request_timeout: REQUEST_TIMEOUT,
            handshake_timeout: Duration::from_secs(10),
            connect_wait: Duration::from_secs(14),
            backoff_initial: Duration::from_millis(200),
            backoff_max: Duration::from_secs(5),
        }
    }
}

/// 等待中的 RPC 只允许发给接单时的连接。
pub(crate) struct PendingRpc {
    pub session_epoch: u64,
    pub command: Command,
    pub reply_tx: oneshot::Sender<Result<Reply, ConnectorError>>,
}

pub(crate) struct ConnArgs {
    /// 连接池内部键与对外事件 `hub_id`（正常连接与 `config.hub_id` 相同；配对探测为临时键）。
    pub slot_id: String,
    pub config: HubConfig,
    pub transport: Arc<dyn Transport>,
    pub events_tx: broadcast::Sender<HubEvent>,
    pub cursors: Arc<StdMutex<HashMap<String, (u64, bool)>>>,
    pub active_gens: Arc<StdMutex<HashMap<String, u64>>>,
    pub conn_gen: u64,
    pub wake: Arc<Notify>,
    pub initial_seq: u64,
    pub initial_synced: bool,
    pub timing: ConnTiming,
}

enum SessionEnd {
    Cancelled,
    /// Hub 拒绝本连接（凭证失效、协议版本不一致等），不再重连。
    Rejected(ErrorPayload),
    /// 连接意外中断，退避后重连（原因只记日志）。
    Lost(String),
}

struct ConnMachine {
    args: ConnArgs,
    state_tx: watch::Sender<(ConnectionState, u64)>,
    rpc_rx: mpsc::Receiver<PendingRpc>,
    cancel_rx: watch::Receiver<bool>,
    /// 已确认的最大事件序号。首次握手前为 0，且 `synced == false`。
    last_seq: u64,
    /// 是否已经完成过一次 Welcome 或收到过事件。未同步时 Hello 不带 `since_seq`。
    synced: bool,
    attempt: u32,
    backoff: Duration,
    /// 握手成功后递增，和连接状态一起发布。
    session_seq: u64,
}

pub(crate) fn spawn_conn(
    args: ConnArgs,
    state_tx: watch::Sender<(ConnectionState, u64)>,
    rpc_rx: mpsc::Receiver<PendingRpc>,
    cancel_rx: watch::Receiver<bool>,
) -> JoinHandle<()> {
    let backoff = args.timing.backoff_initial;
    let last_seq = args.initial_seq;
    let synced = args.initial_synced;
    tokio::spawn(async move {
        let mut machine = ConnMachine {
            args,
            state_tx,
            rpc_rx,
            cancel_rx,
            last_seq,
            synced,
            attempt: 0,
            backoff,
            session_seq: 0,
        };
        machine.run().await;
    })
}

impl ConnMachine {
    async fn run(&mut self) {
        let mut reason = None;
        loop {
            if *self.cancel_rx.borrow() {
                break;
            }
            if self.attempt == 0 {
                self.publish(ConnectionState::Connecting);
            }
            match self.run_session().await {
                SessionEnd::Cancelled => break,
                SessionEnd::Rejected(error) => {
                    tracing::debug!(hub = %self.args.config.hub_id, %error, "Hub 拒绝连接，停止重连");
                    reason = Some(error);
                    break;
                }
                SessionEnd::Lost(message) => {
                    tracing::debug!(hub = %self.args.config.hub_id, %message, "连接中断，准备重连");
                    // 断线瞬间立即清空待发队列，杜绝旧连接周期的写指令跨越重连幽灵执行。
                    self.fail_queued();
                    self.attempt = self.attempt.saturating_add(1);
                    self.publish(ConnectionState::Reconnecting {
                        attempt: self.attempt,
                    });
                    if self.wait_backoff().await.is_err() {
                        break;
                    }
                    self.backoff = grow_backoff(self.backoff, self.args.timing.backoff_max);
                }
            }
        }
        self.publish(ConnectionState::Disconnected { reason });
        self.fail_queued();
    }

    fn save_cursor(&self) {
        if let Ok(mut map) = self.args.cursors.lock() {
            map.insert(self.args.slot_id.clone(), (self.last_seq, self.synced));
        }
    }

    fn publish(&self, state: ConnectionState) {
        let is_current = self
            .args
            .active_gens
            .lock()
            .map(|m| m.get(&self.args.slot_id).copied() == Some(self.args.conn_gen))
            .unwrap_or(true);
        if !is_current {
            return;
        }
        let _ = self.state_tx.send((state.clone(), self.session_seq));
        let _ = self.args.events_tx.send(HubEvent::StateChanged {
            hub_id: self.args.slot_id.clone(),
            state,
        });
    }

    fn fail_queued(&mut self) {
        let hub_id = self.args.slot_id.clone();
        while let Ok(rpc) = self.rpc_rx.try_recv() {
            let _ = rpc
                .reply_tx
                .send(Err(ConnectorError::Disconnected(hub_id.clone())));
        }
    }

    async fn wait_backoff(&mut self) -> Result<(), ()> {
        let mut cancel_rx = self.cancel_rx.clone();
        let sleep = tokio::time::sleep(self.backoff);
        tokio::pin!(sleep);
        loop {
            tokio::select! {
                biased;
                _ = until_cancelled(&mut cancel_rx) => return Err(()),
                rpc = self.rpc_rx.recv() => match rpc {
                    Some(rpc) => {
                        let _ = rpc
                            .reply_tx
                            .send(Err(ConnectorError::Disconnected(self.args.slot_id.clone())));
                    }
                    None => return Err(()),
                },
                _ = self.args.wake.notified() => return Ok(()),
                _ = &mut sleep => return Ok(()),
            }
        }
    }
}

async fn until_cancelled(cancel_rx: &mut watch::Receiver<bool>) {
    if *cancel_rx.borrow() {
        return;
    }
    let _ = cancel_rx.wait_for(|flag| *flag).await;
}

fn grow_backoff(current: Duration, max: Duration) -> Duration {
    match current.checked_mul(2) {
        Some(next) => next.min(max),
        None => max,
    }
}
