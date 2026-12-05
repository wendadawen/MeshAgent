//! 单主机长连接：局域网优先、强心跳、退避重连与 `since_seq` 续传。

mod session;

use std::time::Duration;

use mesh_protocol::{Command, Reply};
use mesh_transport::Transport;
use tokio::sync::{broadcast, mpsc, oneshot, watch};
use tokio::task::JoinHandle;

use crate::traits::{ConnectionState, ConnectorError, HostConfig, HostEvent};

/// 默认心跳发送间隔。超过该间隔仍未收到回包则视为假死。
pub const HEARTBEAT_INTERVAL: Duration = Duration::from_secs(10);
/// 默认单次 RPC 请求超时时间。
pub const REQUEST_TIMEOUT: Duration = Duration::from_secs(30);

/// 可注入的时序参数。生产环境走默认值，测试可缩短等待。
#[derive(Debug, Clone, Copy)]
pub(crate) struct LinkTiming {
    pub heartbeat_interval: Duration,
    pub heartbeat_timeout: Duration,
    pub request_timeout: Duration,
    pub handshake_timeout: Duration,
    pub connect_wait: Duration,
    pub backoff_initial: Duration,
    pub backoff_max: Duration,
}

impl Default for LinkTiming {
    fn default() -> Self {
        Self {
            heartbeat_interval: HEARTBEAT_INTERVAL,
            heartbeat_timeout: HEARTBEAT_INTERVAL,
            request_timeout: REQUEST_TIMEOUT,
            handshake_timeout: Duration::from_secs(10),
            connect_wait: Duration::from_secs(5),
            backoff_initial: Duration::from_millis(200),
            backoff_max: Duration::from_secs(5),
        }
    }
}

/// 等待中的一条 RPC。
pub(crate) struct PendingRpc {
    pub command: Command,
    pub reply_tx: oneshot::Sender<Result<Reply, ConnectorError>>,
}

pub(crate) struct LinkArgs {
    pub config: HostConfig,
    pub transport: std::sync::Arc<dyn Transport>,
    pub events_tx: broadcast::Sender<HostEvent>,
    pub timing: LinkTiming,
}

enum SessionEnd {
    Cancelled,
    Auth(String),
    Lost(String),
}

struct LinkMachine {
    args: LinkArgs,
    state_tx: watch::Sender<ConnectionState>,
    rpc_rx: mpsc::Receiver<PendingRpc>,
    cancel_rx: watch::Receiver<bool>,
    /// 已确认的最大事件序号。首次握手前为 0，且 `synced == false`。
    last_seq: u64,
    /// 是否已经完成过一次 Welcome 或收到过事件。未同步时 Hello 不带 `since_seq`。
    synced: bool,
    attempt: u32,
    backoff: Duration,
}

pub(crate) fn spawn_link(
    args: LinkArgs,
    state_tx: watch::Sender<ConnectionState>,
    rpc_rx: mpsc::Receiver<PendingRpc>,
    cancel_rx: watch::Receiver<bool>,
) -> JoinHandle<()> {
    let backoff = args.timing.backoff_initial;
    tokio::spawn(async move {
        let mut machine = LinkMachine {
            args,
            state_tx,
            rpc_rx,
            cancel_rx,
            last_seq: 0,
            synced: false,
            attempt: 0,
            backoff,
        };
        machine.run().await;
    })
}

impl LinkMachine {
    async fn run(&mut self) {
        loop {
            if *self.cancel_rx.borrow() {
                break;
            }
            if self.attempt == 0 {
                self.publish(ConnectionState::Connecting);
            }
            match self.run_session().await {
                SessionEnd::Cancelled => break,
                SessionEnd::Auth(message) => {
                    tracing::debug!(host = %self.args.config.host_id, %message, "鉴权失败，停止重连");
                    break;
                }
                SessionEnd::Lost(message) => {
                    self.attempt = self.attempt.saturating_add(1);
                    self.publish(ConnectionState::Reconnecting {
                        attempt: self.attempt,
                        last_error: message,
                    });
                    if self.wait_backoff().await.is_err() {
                        break;
                    }
                    self.backoff = grow_backoff(self.backoff, self.args.timing.backoff_max);
                }
            }
        }
        self.publish(ConnectionState::Disconnected);
        self.fail_queued();
    }

    fn publish(&self, state: ConnectionState) {
        let _ = self.state_tx.send(state.clone());
        let _ = self.args.events_tx.send(HostEvent::StateChanged {
            host_id: self.args.config.host_id.clone(),
            state,
        });
    }

    fn fail_queued(&mut self) {
        let host_id = self.args.config.host_id.clone();
        while let Ok(rpc) = self.rpc_rx.try_recv() {
            let _ = rpc
                .reply_tx
                .send(Err(ConnectorError::Disconnected(host_id.clone())));
        }
    }

    async fn wait_backoff(&self) -> Result<(), ()> {
        let mut cancel_rx = self.cancel_rx.clone();
        tokio::select! {
            biased;
            _ = until_cancelled(&mut cancel_rx) => Err(()),
            _ = tokio::time::sleep(self.backoff) => Ok(()),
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
