//! 多源并行测速竞速下载：同时拉起全部候选源（内置镜像 / 系统代理 / 官方直连），
//! 率先达到目标吞吐阈值或窗口内字节最多的源直接接管已建立的 HTTP 响应流继续写盘，其余慢源即刻断开；
//! 胜出源中断或持续低速时从已下位置重新竞速续传，进度不回退。

#![deny(clippy::large_futures)]

use std::collections::VecDeque;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use reqwest::Client;
use reqwest::header::RANGE;
use tokio::sync::{mpsc, oneshot};
use tokio::time::Instant;
use url::Url;

use crate::download_part::{
    DownloadVerifier, INTERRUPTED_MSG, OpenDownload, PartError, PartFileGuard, PartWriter,
    ResumePoint, StreamPartSpec, validate_response_head,
};
use crate::http::DOWNLOAD_READ_TIMEOUT;
use crate::util::sync_parent_dir;

/// 单个候选源在竞速期率先攒满 1 MiB 即直接胜出（避免 CDN 极小首包突发误判，同时把总瞬时内存控制在 ≤ 4 MiB）。
pub(crate) const RACE_WIN_BYTES: usize = 1024 * 1024;
/// 收到全网首个有效载荷字节后的横向测速窗口：期满仍无源攒满 1 MiB 时，直接选择已接收字节最多的源。
pub(crate) const RACE_WINDOW: Duration = Duration::from_millis(2_500);
/// 仍有备用源时的持续低速判定宽限期、滚动统计窗口与最低速率下限（256 KiB/s）。
pub(crate) const LOW_SPEED_GRACE: Duration = Duration::from_secs(6);
pub(crate) const LOW_SPEED_WINDOW: Duration = Duration::from_secs(10);
pub(crate) const MIN_SUSTAINED_BPS: u64 = 256 * 1024;
/// 单次下载最多因低速重新选源的次数，避免所有源都慢时反复重连。
const MAX_SLOW_SWITCHES: u32 = 3;
/// 已有进度时，允许连续多少次续传毫无进展（覆盖手机切网、短暂断网）及其间隔。
const MAX_IDLE_RETRIES: u32 = 4;
const IDLE_RETRY_DELAY: Duration = Duration::from_secs(3);

/// 参与并行测速的单条候选下载源。
#[derive(Clone)]
pub(crate) struct DownloadCandidate {
    pub(crate) url: Url,
    pub(crate) client: Client,
}

/// 并行测速窗口与阈值配置（生产用默认值，单测可注入小阈值实现零 sleep 确定性覆盖）。
#[derive(Clone, Copy, Debug)]
pub(crate) struct RaceConfig {
    pub(crate) win_bytes: usize,
    pub(crate) window: Duration,
    pub(crate) connect_wait: Duration,
}

impl Default for RaceConfig {
    fn default() -> Self {
        Self {
            win_bytes: RACE_WIN_BYTES,
            window: RACE_WINDOW,
            connect_wait: DOWNLOAD_READ_TIMEOUT,
        }
    }
}

/// 仍有备用源时的持续低速判定策略（唯一源不启用，确保极慢网络仍可下完）。
#[derive(Clone, Copy, Debug)]
pub(crate) struct LowSpeedPolicy {
    pub(crate) grace: Duration,
    pub(crate) window: Duration,
    pub(crate) min_bps: u64,
}

impl Default for LowSpeedPolicy {
    fn default() -> Self {
        Self {
            grace: LOW_SPEED_GRACE,
            window: LOW_SPEED_WINDOW,
            min_bps: MIN_SUSTAINED_BPS,
        }
    }
}

enum RaceCmd {
    Promote(oneshot::Sender<OpenDownload>),
}

enum RaceEvent {
    FirstByte,
    Ready(usize),
    Failed(usize, String),
}

struct RacerCtx {
    idx: usize,
    url: Url,
    client: Client,
    spec: StreamPartSpec,
    resume: ResumePoint,
    win_bytes: usize,
    received: Arc<AtomicUsize>,
    cmd_rx: mpsc::Receiver<RaceCmd>,
    evt_tx: mpsc::Sender<RaceEvent>,
}

async fn run_racer(mut ctx: RacerCtx) {
    let offset = ctx.resume.offset;
    let mut request = ctx.client.get(ctx.url.clone());
    if offset > 0 {
        request = request.header(RANGE, format!("bytes={offset}-"));
    }
    let mut resp = tokio::select! {
        biased;
        _ = ctx.cmd_rx.recv() => return,
        res = request.send() => match res {
            Ok(resp) => resp,
            Err(err) => {
                tracing::debug!(error = %err, "更新下载请求失败");
                let _ = ctx.evt_tx.send(RaceEvent::Failed(ctx.idx, INTERRUPTED_MSG.into())).await;
                return;
            }
        }
    };
    let head = match validate_response_head(&resp, ctx.spec, ctx.resume) {
        Ok(head) => head,
        Err(err) => {
            let _ = ctx.evt_tx.send(RaceEvent::Failed(ctx.idx, err)).await;
            return;
        }
    };
    let total = head.total;
    let mut skip = head.skip;
    let max_allowed = total.unwrap_or(ctx.spec.max_bytes).saturating_sub(offset);
    let mut buf = Vec::with_capacity(ctx.win_bytes.min(64 * 1024));
    let mut reached_eof = false;

    loop {
        tokio::select! {
            biased;
            cmd = ctx.cmd_rx.recv() => {
                if let Some(RaceCmd::Promote(reply)) = cmd {
                    let _ = reply.send(OpenDownload {
                        idx: ctx.idx,
                        total,
                        buffered: buf,
                        remaining: Some(resp),
                    });
                }
                return;
            }
            next = resp.chunk() => match next {
                Ok(Some(mut chunk)) => {
                    if skip > 0 {
                        let drop_len = usize::try_from(skip).unwrap_or(usize::MAX).min(chunk.len());
                        skip -= drop_len as u64;
                        chunk = chunk.split_off(drop_len);
                        if chunk.is_empty() {
                            continue;
                        }
                    }
                    let next_len = (buf.len() as u64).saturating_add(chunk.len() as u64);
                    if next_len > max_allowed {
                        let msg = "安装包大小超出签名清单预期".into();
                        let _ = ctx.evt_tx.send(RaceEvent::Failed(ctx.idx, msg)).await;
                        return;
                    }
                    let was_empty = buf.is_empty();
                    buf.extend_from_slice(&chunk);
                    ctx.received.store(buf.len(), Ordering::Release);
                    if was_empty && !buf.is_empty() {
                        let _ = ctx.evt_tx.send(RaceEvent::FirstByte).await;
                    }
                    if buf.len() >= ctx.win_bytes {
                        let _ = ctx.evt_tx.send(RaceEvent::Ready(ctx.idx)).await;
                        break;
                    }
                }
                Ok(None) => {
                    if buf.is_empty() {
                        let _ = ctx.evt_tx.send(RaceEvent::Failed(ctx.idx, "下载的安装包内容为空".into())).await;
                        return;
                    }
                    let got = offset + buf.len() as u64;
                    if let Some(expected) = total && got != expected {
                        let msg = format!("安装包下载不完整（预期 {expected} 字节，实际 {got} 字节）");
                        let _ = ctx.evt_tx.send(RaceEvent::Failed(ctx.idx, msg)).await;
                        return;
                    }
                    reached_eof = true;
                    let _ = ctx.evt_tx.send(RaceEvent::Ready(ctx.idx)).await;
                    break;
                }
                Err(err) => {
                    tracing::debug!(error = %err, "更新下载流中断");
                    let _ = ctx.evt_tx.send(RaceEvent::Failed(ctx.idx, INTERRUPTED_MSG.into())).await;
                    return;
                }
            }
        }
    }

    if let Some(RaceCmd::Promote(reply)) = ctx.cmd_rx.recv().await {
        let _ = reply.send(OpenDownload {
            idx: ctx.idx,
            total,
            buffered: buf,
            remaining: (!reached_eof).then_some(resp),
        });
    }
}

/// 销毁全部通道句柄以立即中止仍在运行的败者竞速任务并关闭其 TCP 连接。
struct RaceCleanup {
    cmd_txs: Vec<Option<mpsc::Sender<RaceCmd>>>,
}

impl RaceCleanup {
    fn cancel_all(&mut self) {
        for slot in &mut self.cmd_txs {
            *slot = None;
        }
    }
}

async fn try_promote(idx: usize, cleanup: &mut RaceCleanup) -> Option<OpenDownload> {
    let tx = cleanup.cmd_txs.get_mut(idx)?.take()?;
    let (reply_tx, reply_rx) = oneshot::channel();
    if tx.send(RaceCmd::Promote(reply_tx)).await.is_err() {
        return None;
    }
    let winner = reply_rx.await.ok()?;
    cleanup.cancel_all();
    Some(winner)
}

fn pick_best_received(failed: &[bool], received: &[Arc<AtomicUsize>]) -> Option<usize> {
    let mut best: Option<(usize, usize)> = None;
    for (idx, (&is_failed, counter)) in failed.iter().zip(received.iter()).enumerate() {
        if is_failed {
            continue;
        }
        let bytes = counter.load(Ordering::Acquire);
        if bytes == 0 {
            continue;
        }
        if best.is_none_or(|(_, best_bytes)| bytes > best_bytes) {
            best = Some((idx, bytes));
        }
    }
    best.map(|(idx, _)| idx)
}

/// 从续传位置并行拉起全部候选下载源，返回最快连接已打开的流。
pub(crate) async fn race_download_candidates(
    candidates: &[DownloadCandidate],
    spec: StreamPartSpec,
    resume: ResumePoint,
    cfg: RaceConfig,
) -> Result<OpenDownload, String> {
    let count = candidates.len();
    if count == 0 {
        return Err("没有可用的更新下载源".into());
    }
    let (evt_tx, mut evt_rx) = mpsc::channel(count.saturating_mul(4).max(8));
    let mut received = Vec::with_capacity(count);
    let mut cmd_txs = Vec::with_capacity(count);
    for (idx, cand) in candidates.iter().enumerate() {
        let (cmd_tx, cmd_rx) = mpsc::channel(1);
        let counter = Arc::new(AtomicUsize::new(0));
        received.push(Arc::clone(&counter));
        cmd_txs.push(Some(cmd_tx));
        tokio::spawn(run_racer(RacerCtx {
            idx,
            url: cand.url.clone(),
            client: cand.client.clone(),
            spec,
            resume,
            win_bytes: cfg.win_bytes,
            received: counter,
            cmd_rx,
            evt_tx: evt_tx.clone(),
        }));
    }
    drop(evt_tx);

    let mut cleanup = RaceCleanup { cmd_txs };
    let mut failed = vec![false; count];
    let mut alive = count;
    let mut last_error = String::from("下载安装包失败");
    let mut window_deadline: Option<Instant> = None;
    let connect_deadline = Instant::now() + cfg.connect_wait;

    loop {
        let timer_target = window_deadline.unwrap_or(connect_deadline);
        let in_window = window_deadline.is_some();
        tokio::select! {
            evt = evt_rx.recv() => match evt {
                Some(RaceEvent::FirstByte) => {
                    if window_deadline.is_none() {
                        window_deadline = Some(Instant::now() + cfg.window);
                    }
                }
                Some(RaceEvent::Ready(idx)) => {
                    if let Some(res) = try_promote(idx, &mut cleanup).await {
                        return Ok(res);
                    }
                    if !failed[idx] {
                        failed[idx] = true;
                        alive = alive.saturating_sub(1);
                    }
                    if alive == 0 {
                        return Err(last_error);
                    }
                }
                Some(RaceEvent::Failed(idx, err)) => {
                    if !failed[idx] {
                        failed[idx] = true;
                        cleanup.cmd_txs[idx] = None;
                        alive = alive.saturating_sub(1);
                        last_error = err;
                    }
                    if alive == 0 {
                        return Err(last_error);
                    }
                }
                None => return Err(last_error),
            },
            _ = tokio::time::sleep_until(timer_target) => {
                if !in_window {
                    cleanup.cancel_all();
                    return Err("下载响应头超时".into());
                }
                while let Some(best_idx) = pick_best_received(&failed, &received) {
                    if let Some(res) = try_promote(best_idx, &mut cleanup).await {
                        return Ok(res);
                    }
                    if !failed[best_idx] {
                        failed[best_idx] = true;
                        alive = alive.saturating_sub(1);
                    }
                }
                if alive == 0 {
                    return Err(last_error);
                }
                // 曾收到字节的源已全部在竞速末期报错，继续等待剩余存活源给出首包直至 connect_deadline。
                window_deadline = None;
            }
        }
    }
}

/// 滚动低速监测器：仅在仍有备用源时启用，避免镜像先突发首包后持续限速至龟爬。
pub(crate) struct LowSpeedWatch {
    policy: LowSpeedPolicy,
    started_at: Instant,
    window_start: Instant,
    window_bytes: u64,
}

impl LowSpeedWatch {
    pub(crate) fn new(policy: LowSpeedPolicy) -> Self {
        let now = Instant::now();
        Self {
            policy,
            started_at: now,
            window_start: now,
            window_bytes: 0,
        }
    }

    pub(crate) fn stall_timeout(&self) -> Duration {
        self.policy.window
    }

    pub(crate) fn record(&mut self, bytes: u64) -> Result<(), String> {
        self.record_at(bytes, Instant::now())
    }

    pub(crate) fn record_at(&mut self, bytes: u64, now: Instant) -> Result<(), String> {
        if now.saturating_duration_since(self.started_at) < self.policy.grace {
            self.window_start = now;
            self.window_bytes = 0;
            return Ok(());
        }
        self.window_bytes = self.window_bytes.saturating_add(bytes);
        let elapsed = now.saturating_duration_since(self.window_start);
        if elapsed >= self.policy.window {
            let min_bytes = (self.policy.min_bps as f64 * elapsed.as_secs_f64()) as u64;
            if self.window_bytes < min_bytes {
                return Err(format!(
                    "下载速率持续过低（{} KiB/s），重新选源",
                    self.window_bytes / 1024 / elapsed.as_secs().max(1)
                ));
            }
            self.window_start = now;
            self.window_bytes = 0;
        }
        Ok(())
    }
}

/// 竞速下载参数（单测可注入小阈值与零间隔）。
#[derive(Clone, Copy)]
pub(crate) struct RaceDownloadOpts {
    pub(crate) part: StreamPartSpec,
    pub(crate) race: RaceConfig,
    pub(crate) low_speed: LowSpeedPolicy,
    pub(crate) idle_retry_delay: Duration,
}

impl RaceDownloadOpts {
    pub(crate) fn new(part: StreamPartSpec) -> Self {
        Self {
            part,
            race: RaceConfig::default(),
            low_speed: LowSpeedPolicy::default(),
            idle_retry_delay: IDLE_RETRY_DELAY,
        }
    }
}

async fn commit_part(part_path: &Path, final_path: &Path) -> Result<(), String> {
    if let Err(err) = tokio::fs::rename(part_path, final_path).await {
        let _ = tokio::fs::remove_file(part_path).await;
        return Err(format!("落盘安装包失败: {err}"));
    }
    sync_parent_dir(final_path).await;
    Ok(())
}

struct ProgressDedupe<F> {
    last: Option<u64>,
    on_progress: F,
}

impl<F: FnMut(u64)> ProgressDedupe<F> {
    fn new(on_progress: F) -> Self {
        Self {
            last: None,
            on_progress,
        }
    }

    fn emit(&mut self, pct: u64) {
        if self.last != Some(pct) {
            self.last = Some(pct);
            (self.on_progress)(pct);
        }
    }
}

struct GroupError {
    error: PartError,
    /// 内容全部来自同一个源时记录该源，校验失败后可直接排除。
    sole_source: Option<usize>,
}

/// 在一组候选源之间反复「竞速 → 续传」直至收齐并通过整包校验。
async fn download_from_group<F: FnMut(u64)>(
    group: &[DownloadCandidate],
    writer: &mut PartWriter,
    opts: RaceDownloadOpts,
    deadline: Instant,
    verifier: DownloadVerifier<'_>,
    progress: &mut ProgressDedupe<F>,
) -> Result<(), GroupError> {
    let mut used = vec![false; group.len()];
    let mut idle_retries = 0;
    let mut slow_switches = 0;
    let error = loop {
        let before = writer.resume_point();
        let raced = race_download_candidates(group, opts.part, before, opts.race).await;
        let result = match raced {
            Ok(winner) => {
                let url = &group[winner.idx].url;
                used[winner.idx] = true;
                tracing::info!(%url, offset = before.offset, "更新并行测速胜出，锁定最快下载源");
                let policy = (group.len() > 1 && slow_switches < MAX_SLOW_SWITCHES)
                    .then_some(opts.low_speed);
                writer
                    .append(winner, deadline, policy, &mut |pct| progress.emit(pct))
                    .await
            }
            Err(err) => Err(PartError::Interrupted(err)),
        };
        let err = match result {
            Ok(()) => match writer.verify(verifier).await {
                Ok(()) => return Ok(()),
                Err(err) => break err,
            },
            Err(PartError::Slow(msg)) => {
                slow_switches += 1;
                msg
            }
            Err(PartError::Interrupted(msg)) => msg,
            Err(err) => break err,
        };
        let offset = writer.resume_point().offset;
        tracing::warn!(error = %err, offset, "更新下载中断，准备续传");
        if offset > before.offset {
            idle_retries = 0;
            continue;
        }
        idle_retries += 1;
        if offset == 0 || idle_retries > MAX_IDLE_RETRIES || Instant::now() >= deadline {
            break PartError::Interrupted(err);
        }
        tokio::time::sleep(opts.idle_retry_delay).await;
    };
    let mut sources = (0..used.len()).filter(|&i| used[i]);
    let sole_source = sources.next().filter(|_| sources.next().is_none());
    Err(GroupError { error, sole_source })
}

/// 对候选源执行「并行竞速 → 中断/低速续传 → 整包校验」并原子落盘；
/// 校验失败时清空分片，改为逐源单独下载，避免坏源内容混入后续尝试。
pub(crate) async fn stream_download_candidates_verified<F>(
    candidates: Vec<DownloadCandidate>,
    final_path: &Path,
    part_path: PathBuf,
    opts: RaceDownloadOpts,
    verifier: DownloadVerifier<'_>,
    on_progress: F,
) -> Result<PathBuf, String>
where
    F: FnMut(u64),
{
    let deadline = Instant::now() + opts.part.max_duration;
    let mut progress = ProgressDedupe::new(on_progress);
    let mut part_guard = PartFileGuard::new(part_path.clone());
    let mut writer = PartWriter::create(&part_path, opts.part).await?;
    let mut last_error = String::from("没有可用的更新下载源");
    let mut groups = VecDeque::from([candidates]);

    while let Some(group) = groups.pop_front() {
        progress.emit(0);
        let failed =
            match download_from_group(&group, &mut writer, opts, deadline, verifier, &mut progress)
                .await
            {
                Ok(()) => {
                    drop(writer);
                    part_guard.disarm();
                    commit_part(&part_path, final_path).await?;
                    progress.emit(100);
                    return Ok(final_path.to_path_buf());
                }
                Err(failed) => failed,
            };
        last_error = match failed.error {
            PartError::Fatal(err) => return Err(err),
            PartError::Corrupt(err) => {
                tracing::warn!(error = %err, "更新包校验失败，改为逐源单独重新下载");
                if group.len() > 1 {
                    groups.extend(
                        group
                            .into_iter()
                            .enumerate()
                            .filter(|(idx, _)| failed.sole_source != Some(*idx))
                            .map(|(_, cand)| vec![cand]),
                    );
                }
                err
            }
            PartError::Interrupted(err) | PartError::Slow(err) => err,
        };
        if !groups.is_empty() {
            writer.reset().await?;
        }
    }
    Err(last_error)
}

#[cfg(test)]
#[path = "download_race_tests.rs"]
mod tests;
