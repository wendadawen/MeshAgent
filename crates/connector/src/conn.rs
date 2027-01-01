//! 单条 Hub 长连接：局域网优先、强心跳、抖动退避重连、唤醒竞速替换、`since_seq` 续传与中继→局域网回切。

mod beat;
#[cfg(test)]
#[path = "conn/fix2_tests.rs"]
mod fix2_tests;
mod io;
pub(crate) mod pair;
mod probe;
mod routes;
mod session;
pub(crate) use session::verify_protocol_version;
mod steady;
mod switchback;
#[cfg(test)]
#[path = "conn/resilience_harness_tests.rs"]
pub(crate) mod test_harness;

use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex as StdMutex};
use std::time::Duration;

use mesh_protocol::{Command, ErrorPayload, Reply};
use mesh_transport::Dialer;
use mesh_transport::shared::jitter_backoff;
use tokio::sync::{mpsc, oneshot, watch};
use tokio::task::JoinHandle;
use tokio::time::Instant;

use crate::traits::{ConnectionState, ConnectorError, HubConfig, HubEvent};

use self::switchback::SwitchbackState;
pub(crate) use self::switchback::WakeSignal;

/// 默认桌面端心跳发送间隔。超过超时仍无下行帧则视为假死。
pub(crate) const HEARTBEAT_INTERVAL: Duration = Duration::from_secs(15);
/// 默认单次 RPC 请求超时时间。
pub(crate) const REQUEST_TIMEOUT: Duration = Duration::from_secs(30);
/// 连接在稳态持续存活达到该时长后才复位重连退避，消除握手后秒断引发的 200ms 重连风暴。
pub(crate) const MIN_HEALTHY_DURATION: Duration = Duration::from_secs(10);
/// 拨号/握手阶段响应切网唤醒的最小重拨间隔，防止短时间网络抖动导致重拨活锁。
pub(crate) const REWAKE_DEBOUNCE: Duration = Duration::from_millis(400);
/// 连续切网唤醒最多允许打断拨号/握手的次数，超限后放行当前拨号跑完，防止高频切网活锁。
pub(crate) const MAX_CONSECUTIVE_REWAKES: u8 = 2;
/// 切前台/切网唤醒探活后无下行帧即启动后台并行竞速替代连接的等待窗口。
pub(crate) const PROBE_RACE_DELAY: Duration = Duration::from_millis(250);
/// 有在途 RPC 且持续静默达到该时长时主动发起一次轻探活。
pub(crate) const INFLIGHT_SILENT_CHECK: Duration = Duration::from_secs(2);
/// 在途静默主动探活的最小间隔节流，防止长耗时请求期间形成探活风暴。
pub(crate) const INFLIGHT_PROBE_COOLDOWN: Duration = Duration::from_secs(5);
/// 重连退避上限（配合 ±25% 随机抖动，抑制断网恢复惊群与移动端后台耗电）。
pub(crate) const BACKOFF_MAX: Duration = Duration::from_secs(30);
/// 稳态中继→局域网探优基础周期。
pub(crate) const SWITCHBACK_INTERVAL: Duration = Duration::from_secs(60);
/// 成功回切局域网后的防乒乓冷却时长。
pub(crate) const SWITCHBACK_COOLDOWN: Duration = Duration::from_secs(5 * 60);
/// 连续探优失败时的最大退避上限。
pub(crate) const SWITCHBACK_BACKOFF_MAX: Duration = Duration::from_secs(30 * 60);
/// 局域网握手/稳态黑洞后的初始降级冷却时长（连续快速断连时按指数退避放大，期间优先走健康中继）。
pub(crate) const LAN_DEGRADE_COOLDOWN: Duration = Duration::from_secs(30);
/// 连续坏局域网降级冷却的最大退避上限（5 分钟）。
pub(crate) const LAN_DEGRADE_COOLDOWN_MAX: Duration = Duration::from_secs(5 * 60);
/// 局域网探优单次拨号与握手超时。
pub(crate) const SWITCHBACK_PROBE_TIMEOUT: Duration = Duration::from_secs(2);
/// 桌面端局域网直连优先窗口。
pub(crate) const LAN_HEAD_START_DESKTOP: Duration = Duration::from_millis(300);
/// 移动端局域网直连优先窗口（给 Android Wi-Fi 唤醒/ARP/TCP/Noise 留出余量，避免 300ms 被中继抢跑）。
pub(crate) const LAN_HEAD_START_MOBILE: Duration = Duration::from_millis(600);

/// 客户端运行形态预设：将桌面端与移动端的心跳/超时策略收敛为单一抽象，避免向外暴露零散时序参数。
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum ConnectionProfile {
    /// 桌面端（低延迟局域网/宽带常驻）。
    #[default]
    Desktop,
    /// 移动端（适配后台 Doze、运营商 NAT 老化与蜂窝/Wi-Fi 抖动，兼顾快探活与抗抖容错）。
    Mobile,
}

/// 可注入的时序参数。生产环境由 `ConnectionProfile` 生成，测试可缩短等待。
#[derive(Debug, Clone, Copy)]
pub(crate) struct ConnTiming {
    pub heartbeat_interval: Duration,
    pub heartbeat_timeout: Duration,
    pub probe_timeout: Duration,
    pub probe_race_delay: Duration,
    pub inflight_silent_check: Duration,
    pub inflight_probe_cooldown: Duration,
    pub request_timeout: Duration,
    pub handshake_timeout: Duration,
    pub connect_wait: Duration,
    pub backoff_initial: Duration,
    pub backoff_max: Duration,
    pub min_healthy_duration: Duration,
    pub rewake_debounce: Duration,
    pub switchback_interval: Duration,
    pub switchback_cooldown: Duration,
    pub switchback_backoff_max: Duration,
    pub switchback_probe_timeout: Duration,
    pub lan_degrade_cooldown: Duration,
    pub lan_head_start: Duration,
}

impl ConnTiming {
    pub(crate) fn for_profile(profile: ConnectionProfile) -> Self {
        match profile {
            ConnectionProfile::Desktop => Self::default(),
            ConnectionProfile::Mobile => Self {
                heartbeat_interval: Duration::from_secs(20),
                heartbeat_timeout: Duration::from_secs(25),
                probe_timeout: Duration::from_secs(10),
                probe_race_delay: Duration::from_millis(800),
                inflight_silent_check: Duration::from_secs(5),
                inflight_probe_cooldown: Duration::from_secs(10),
                handshake_timeout: Duration::from_secs(15),
                connect_wait: Duration::from_secs(18),
                lan_head_start: LAN_HEAD_START_MOBILE,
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
            probe_timeout: Duration::from_secs(4),
            probe_race_delay: PROBE_RACE_DELAY,
            inflight_silent_check: INFLIGHT_SILENT_CHECK,
            inflight_probe_cooldown: INFLIGHT_PROBE_COOLDOWN,
            request_timeout: REQUEST_TIMEOUT,
            handshake_timeout: Duration::from_secs(10),
            connect_wait: Duration::from_secs(14),
            backoff_initial: Duration::from_millis(200),
            backoff_max: BACKOFF_MAX,
            min_healthy_duration: MIN_HEALTHY_DURATION,
            rewake_debounce: REWAKE_DEBOUNCE,
            switchback_interval: SWITCHBACK_INTERVAL,
            switchback_cooldown: SWITCHBACK_COOLDOWN,
            switchback_backoff_max: SWITCHBACK_BACKOFF_MAX,
            switchback_probe_timeout: SWITCHBACK_PROBE_TIMEOUT,
            lan_degrade_cooldown: LAN_DEGRADE_COOLDOWN,
            lan_head_start: LAN_HEAD_START_DESKTOP,
        }
    }
}

/// 等待中的 RPC 只允许发给接单时的连接，且携带绝对截止时间防队列阻塞后幽灵写出。
pub(crate) struct PendingRpc {
    pub session_epoch: u64,
    pub command: Command,
    pub deadline: Instant,
    pub reply_tx: oneshot::Sender<Result<Reply, ConnectorError>>,
}

pub(crate) struct ConnArgs {
    pub config: HubConfig,
    pub dialer: Arc<dyn Dialer>,
    pub events_tx: crate::pool::EventBus,
    pub cursors: Arc<StdMutex<HashMap<String, u64>>>,
    pub active_gens: Arc<StdMutex<HashMap<String, u64>>>,
    pub hub_names: Arc<StdMutex<HashMap<String, (u64, String)>>>,
    pub hub_lan_urls: Arc<StdMutex<HashMap<String, Vec<String>>>>,
    pub conn_gen: u64,
    pub live_conn_gen: Arc<AtomicU64>,
    pub initial_cursor: Option<u64>,
    pub timing: ConnTiming,
}

#[derive(Debug)]
enum SessionEnd {
    Cancelled,
    /// 局域网握手后黑洞立刻切向健康中继（不累加退避、不污染切网唤醒防抖）。
    FallbackRelay,
    /// 拨号或握手期间收到切网/显式重连唤醒，立刻中止旧链路等待并重新拨号（不累加退避）。
    Rewake(bool),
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
    /// 双单调唤醒接收端，区分常规前台探活与真实操作系统切网。
    wake_rx: watch::Receiver<WakeSignal>,
    /// 已消费的真实操作系统切网计数。
    seen_net_seq: u64,
    /// 最近一次在拨号/握手期因切网唤醒中止旧链路的时间戳，用于防抖合并短时间风暴。
    last_rewake: Option<Instant>,
    /// 本轮重连内已连续通过 `Rewake` 中断拨号/握手的次数，防止高频切网永远无法完成握手。
    consecutive_rewakes: u8,
    /// 首次握手前没有游标，Some(0) 表示已经同步到空历史。
    cursor: Option<u64>,
    attempt: u32,
    backoff: Duration,
    /// 跨单次会话持久化的「中继 → 局域网」回切冷却与失败退避状态。
    switchback: SwitchbackState,
    /// 局域网握手/稳态黑洞后优先走中继的冷却截止时刻，防止坏 LAN 饿死健康中继。
    lan_degraded_until: Option<Instant>,
    /// 连续局域网快速失活次数（用于指数放大降级冷却，避免临界 Wi-Fi/热点下每 30s 乒乓跳切）。
    lan_degrade_failures: u32,
    /// 本轮握手/切链刚收到新的局域网地址，进入中继稳态后应立即发起一轮直连探优。
    lan_urls_updated: bool,
    /// 跨单次会话保留的旧健康连接排空任务集（仅在主动取消或拒绝退出时中止）。
    drain_tasks: tokio::task::JoinSet<()>,
    /// 握手成功后递增，和连接状态一起发布。
    session_seq: u64,
    live_conn_gen: u64,
    fallback_used: bool,
}

enum BackoffOutcome {
    Elapsed,
    Woke(bool),
    Cancelled,
}

pub(crate) fn spawn_conn(
    args: ConnArgs,
    state_tx: watch::Sender<(ConnectionState, u64)>,
    rpc_rx: mpsc::Receiver<PendingRpc>,
    cancel_rx: watch::Receiver<bool>,
    wake_rx: watch::Receiver<WakeSignal>,
) -> JoinHandle<()> {
    let backoff = args.timing.backoff_initial;
    let cursor = args.initial_cursor;
    let seen_net_seq = wake_rx.borrow().net_seq;
    tokio::spawn(async move {
        let mut machine = ConnMachine {
            args,
            state_tx,
            rpc_rx,
            cancel_rx,
            wake_rx,
            seen_net_seq,
            last_rewake: None,
            consecutive_rewakes: 0,
            cursor,
            attempt: 0,
            backoff,
            switchback: SwitchbackState::default(),
            lan_degraded_until: None,
            lan_degrade_failures: 0,
            lan_urls_updated: false,
            drain_tasks: tokio::task::JoinSet::new(),
            session_seq: 0,
            live_conn_gen: 0,
            fallback_used: false,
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
                SessionEnd::FallbackRelay => {
                    tracing::debug!(
                        hub = %self.args.config.hub_id,
                        "局域网握手异常，冷却局域网并立即回退健康中继"
                    );
                    self.fail_queued();
                }
                SessionEnd::Rewake(network_changed) => {
                    tracing::debug!(
                        hub = %self.args.config.hub_id,
                        consecutive_rewakes = self.consecutive_rewakes + 1,
                        network_changed,
                        "拨号或握手期间收到切网唤醒，立即中止旧链路并重新拨号"
                    );
                    self.fail_queued();
                    let now = Instant::now();
                    self.last_rewake = Some(now);
                    self.consecutive_rewakes = self.consecutive_rewakes.saturating_add(1);
                    self.fallback_used = false;
                    self.lan_degrade_failures = 0;
                    self.lan_degraded_until = None;
                    if network_changed {
                        self.switchback.on_network_changed(now);
                    } else {
                        self.switchback.on_wake(now);
                    }
                }
                SessionEnd::Rejected(error) => {
                    tracing::debug!(hub = %self.args.config.hub_id, %error, "Hub 拒绝连接，停止重连");
                    reason = Some(error);
                    break;
                }
                SessionEnd::Lost(message) => {
                    tracing::debug!(hub = %self.args.config.hub_id, %message, "连接中断，准备重连");
                    // 断线瞬间立即清空待发队列，杜绝旧连接周期的写指令跨越重连幽灵执行。
                    self.fail_queued();
                    self.consecutive_rewakes = 0;
                    self.attempt = self.attempt.saturating_add(1);
                    self.publish(ConnectionState::Reconnecting {
                        attempt: self.attempt,
                    });
                    match self.wait_backoff().await {
                        BackoffOutcome::Cancelled => break,
                        BackoffOutcome::Elapsed => {
                            self.fallback_used = false;
                            self.backoff = self
                                .backoff
                                .saturating_mul(2)
                                .min(self.args.timing.backoff_max);
                        }
                        BackoffOutcome::Woke(network_changed) => {
                            // 切网/前台唤醒立即清零退避并重置探优与局域网降级退避，立刻重连。
                            self.backoff = self.args.timing.backoff_initial;
                            self.last_rewake = None;
                            self.consecutive_rewakes = 0;
                            self.fallback_used = false;
                            self.lan_degrade_failures = 0;
                            self.lan_degraded_until = None;
                            let now = Instant::now();
                            if network_changed {
                                self.switchback.on_network_changed(now);
                            } else {
                                self.switchback.on_wake(now);
                            }
                        }
                    }
                }
            }
        }
        self.publish(ConnectionState::Disconnected { reason });
        self.drain_tasks.abort_all();
        while self.drain_tasks.join_next().await.is_some() {}
        self.fail_queued();
    }

    pub(super) fn bump_live_conn_gen(&mut self) {
        self.live_conn_gen = self
            .args
            .live_conn_gen
            .fetch_add(1, Ordering::Relaxed)
            .max(1);
    }

    fn hub_id(&self) -> &str {
        &self.args.config.hub_id
    }

    pub(super) fn is_current(&self) -> bool {
        let gens = self
            .args
            .active_gens
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        gens.get(self.hub_id()).copied() == Some(self.args.conn_gen)
    }

    fn set_cursor(&mut self, seq: u64) {
        let gens = self
            .args
            .active_gens
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if gens.get(self.hub_id()) == Some(&self.args.conn_gen) {
            self.cursor = Some(seq);
            self.args
                .cursors
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .insert(self.hub_id().to_owned(), seq);
        }
    }

    /// 锁序严格固定为 `active_gens -> hub_names`，消除代际校验与名称写入间的 TOCTOU。
    pub(super) fn record_hub_name(&self, name: &str) {
        let trimmed = name.trim();
        if trimmed.is_empty() {
            return;
        }
        let gens = self
            .args
            .active_gens
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if gens.get(self.hub_id()).copied() != Some(self.args.conn_gen) {
            return;
        }
        let mut map = self
            .args
            .hub_names
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if map
            .get(self.hub_id())
            .is_some_and(|(_, cur)| cur == trimmed)
        {
            return;
        }
        let rev = crate::store::next_name_rev();
        map.insert(self.hub_id().to_owned(), (rev, trimmed.to_owned()));
    }

    /// 仅当 `hub_names` 当前修订号仍等于 `expected_rev` 时才写入新名称（防切链旧 `Welcome` 覆写并发改名）。
    pub(super) fn record_hub_name_if_rev(&self, name: &str, expected_rev: Option<u64>) -> bool {
        let trimmed = name.trim();
        if trimmed.is_empty() {
            return false;
        }
        let gens = self
            .args
            .active_gens
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if gens.get(self.hub_id()).copied() != Some(self.args.conn_gen) {
            return false;
        }
        let mut map = self
            .args
            .hub_names
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if map.get(self.hub_id()).map(|(rev, _)| *rev) != expected_rev {
            return false;
        }
        // 名称未变化时保持原修订号，避免切链新 Welcome 误推进 rev 后吞掉旧连接更晚抵达的改名响应。
        if map
            .get(self.hub_id())
            .is_some_and(|(_, cur)| cur == trimmed)
        {
            return true;
        }
        let rev = crate::store::next_name_rev();
        map.insert(self.hub_id().to_owned(), (rev, trimmed.to_owned()));
        true
    }

    pub(super) fn current_hub_name(&self) -> Option<String> {
        self.args
            .hub_names
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .get(self.hub_id())
            .map(|(_, name)| name.clone())
    }

    /// 合并 Hub 实时上报或局域网发现的非回环地址，更新运行态配置并通知持久化工作线程落盘。
    /// 锁序严格固定为 `active_gens -> hub_lan_urls`。
    pub(super) fn record_hub_lan_urls(&mut self, fresh_remote: &[String]) -> bool {
        let Some(merged) =
            crate::store::merge_synced_lan_urls(&self.args.config.lan_urls, fresh_remote)
        else {
            return false;
        };
        let gens = self
            .args
            .active_gens
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if gens.get(self.hub_id()).copied() != Some(self.args.conn_gen) {
            return false;
        }
        self.args.config.lan_urls = merged.clone();
        self.lan_degraded_until = None;
        self.lan_degrade_failures = 0;
        self.lan_urls_updated = true;
        self.args
            .hub_lan_urls
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .insert(self.hub_id().to_owned(), merged);
        true
    }

    fn publish(&self, state: ConnectionState) {
        if !self.is_current() {
            return;
        }
        let _ = self.state_tx.send((state.clone(), self.session_seq));
        self.args.events_tx.send(
            self.args.conn_gen,
            HubEvent::StateChanged {
                hub_id: self.hub_id().to_owned(),
                state,
            },
        );
    }

    fn fail_queued(&mut self) {
        let hub_id = self.hub_id().to_owned();
        while let Ok(rpc) = self.rpc_rx.try_recv() {
            let _ = rpc
                .reply_tx
                .send(Err(ConnectorError::Disconnected(hub_id.clone())));
        }
    }

    async fn wait_backoff(&mut self) -> BackoffOutcome {
        let mut cancel_rx = self.cancel_rx.clone();
        let delay = jitter_backoff(self.backoff, self.args.timing.backoff_max);
        let sleep = tokio::time::sleep(delay);
        tokio::pin!(sleep);
        loop {
            tokio::select! {
                biased;
                _ = until_cancelled(&mut cancel_rx) => return BackoffOutcome::Cancelled,
                rpc = self.rpc_rx.recv() => match rpc {
                    Some(rpc) => {
                        let _ = rpc
                            .reply_tx
                            .send(Err(ConnectorError::Disconnected(self.hub_id().to_owned())));
                    }
                    None => return BackoffOutcome::Cancelled,
                },
                net = wait_wake(&mut self.wake_rx, self.seen_net_seq) => {
                    self.seen_net_seq = self.wake_rx.borrow().net_seq;
                    return BackoffOutcome::Woke(net);
                }
                Some(_) = self.drain_tasks.join_next(), if !self.drain_tasks.is_empty() => {}
                _ = &mut sleep => return BackoffOutcome::Elapsed,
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

/// 等待下一次单调唤醒并返回是否包含真实操作系统切网信号；通道关闭时挂起，由取消信号负责退出。
async fn wait_wake(wake_rx: &mut watch::Receiver<WakeSignal>, seen_net_seq: u64) -> bool {
    if wake_rx.changed().await.is_err() {
        std::future::pending::<()>().await;
    }
    let sig = *wake_rx.borrow_and_update();
    sig.net_seq != seen_net_seq
}

/// 等待拨号/握手阶段的切网重拨唤醒：首次切网立即触发，防抖窗口内的连发唤醒合并至窗口到期后触发。
async fn wait_rewake(
    wake_rx: &mut watch::Receiver<WakeSignal>,
    seen_net_seq: u64,
    ready_at: Option<Instant>,
) -> bool {
    if wake_rx.changed().await.is_err() {
        std::future::pending::<()>().await;
    }
    if let Some(until) = ready_at
        && Instant::now() < until
    {
        tokio::time::sleep_until(until).await;
    }
    let sig = *wake_rx.borrow_and_update();
    sig.net_seq != seen_net_seq
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mobile_and_desktop_profiles_use_fast_probe_and_balanced_heartbeats() {
        let mobile = ConnTiming::for_profile(ConnectionProfile::Mobile);
        assert_eq!(mobile.heartbeat_interval, Duration::from_secs(20));
        assert_eq!(mobile.heartbeat_timeout, Duration::from_secs(25));
        assert_eq!(mobile.probe_timeout, Duration::from_secs(10));
        assert_eq!(mobile.probe_race_delay, Duration::from_millis(800));
        assert_eq!(mobile.inflight_silent_check, Duration::from_secs(5));
        assert_eq!(mobile.inflight_probe_cooldown, Duration::from_secs(10));
        assert_eq!(mobile.handshake_timeout, Duration::from_secs(15));
        assert_eq!(mobile.connect_wait, Duration::from_secs(18));
        assert_eq!(mobile.backoff_max, Duration::from_secs(30));
        assert_eq!(mobile.lan_head_start, Duration::from_millis(600));

        let desktop = ConnTiming::for_profile(ConnectionProfile::Desktop);
        assert_eq!(desktop.heartbeat_interval, Duration::from_secs(15));
        assert_eq!(desktop.heartbeat_timeout, Duration::from_secs(15));
        assert_eq!(desktop.probe_timeout, Duration::from_secs(4));
        assert_eq!(desktop.probe_race_delay, Duration::from_millis(250));
        assert_eq!(desktop.inflight_silent_check, Duration::from_secs(2));
        assert_eq!(desktop.backoff_max, Duration::from_secs(30));
        assert_eq!(desktop.lan_head_start, Duration::from_millis(300));
    }
}
