//! 多源并行测速竞速下载：同时拉起全部候选源（内置镜像 / 系统代理 / 官方直连），
//! 率先达到目标吞吐阈值或窗口内字节最多的源直接接管已建立的 HTTP 响应流继续写盘，
//! 其余慢源即刻断开释放，实现零重复握手、零浪费字节与慢镜像自动绕过。

#![deny(clippy::large_futures)]

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use reqwest::{Client, Response};
use tokio::sync::{mpsc, oneshot};
use tokio::time::Instant;
use url::Url;

use crate::download::{
    DownloadVerifier, PartFileGuard, StreamPartSpec, finish_open_download_to_part,
    stream_download_to_part_with_policy, validate_response_head,
};
use crate::http::DOWNLOAD_READ_TIMEOUT;
use crate::util::sync_parent_dir;

/// 单个候选源在竞速期率先攒满 1 MiB 即直接胜出（避免 CDN 极小首包突发误判，同时把总瞬时内存控制在 ≤ 4 MiB）。
pub(crate) const RACE_WIN_BYTES: usize = 1024 * 1024;
/// 收到全网首个有效载荷字节后的横向测速窗口：期满仍无源攒满 1 MiB 时，直接选择已接收字节最多的源。
pub(crate) const RACE_WINDOW: Duration = Duration::from_millis(2_500);
/// 仍有备用源时的持续低速熔断宽限期、滚动统计窗口与最低速率下限（64 KiB/s）。
pub(crate) const LOW_SPEED_GRACE: Duration = Duration::from_secs(6);
pub(crate) const LOW_SPEED_WINDOW: Duration = Duration::from_secs(10);
pub(crate) const MIN_SUSTAINED_BPS: u64 = 64 * 1024;

/// 参与并行测速的单条候选下载源。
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

/// 仍有备用源时的持续低速熔断策略（最后一个兜底源不启用，确保极慢网络仍可下完）。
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

/// 竞速胜出并已打开的下载流：携带竞速期已收字节与原 HTTP 连接，直接续传零浪费。
pub(crate) struct OpenDownload {
    pub(crate) idx: usize,
    pub(crate) total: u64,
    pub(crate) buffered: Vec<u8>,
    pub(crate) remaining: Option<Response>,
}

/// 并行测速结果：包含胜出流，以及按竞速吞吐量降序排列的未硬失败备用源索引。
pub(crate) struct RaceResult {
    pub(crate) winner: OpenDownload,
    pub(crate) backup_indices: Vec<usize>,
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
    win_bytes: usize,
    received: Arc<AtomicUsize>,
    cmd_rx: mpsc::Receiver<RaceCmd>,
    evt_tx: mpsc::Sender<RaceEvent>,
}

async fn run_racer(mut ctx: RacerCtx) {
    let resp = tokio::select! {
        biased;
        _ = ctx.cmd_rx.recv() => return,
        res = ctx.client.get(ctx.url.clone()).send() => match res {
            Ok(resp) => resp,
            Err(err) => {
                let _ = ctx.evt_tx.send(RaceEvent::Failed(ctx.idx, format!("下载请求失败: {err}"))).await;
                return;
            }
        }
    };
    let (mut resp, total) = match validate_response_head(resp, ctx.spec) {
        Ok(ok) => ok,
        Err(err) => {
            let _ = ctx.evt_tx.send(RaceEvent::Failed(ctx.idx, err)).await;
            return;
        }
    };
    let max_allowed = ctx.spec.expected_size.unwrap_or(ctx.spec.max_bytes);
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
                Ok(Some(chunk)) => {
                    let next_len = (buf.len() as u64).saturating_add(chunk.len() as u64);
                    if next_len > max_allowed {
                        let msg = if let Some(expected) = ctx.spec.expected_size {
                            format!("安装包大小超出签名清单预期（预期 {expected} 字节）")
                        } else {
                            "安装包超出安全大小上限".into()
                        };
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
                    if let Some(expected) = ctx.spec.expected_size
                        && buf.len() as u64 != expected
                    {
                        let _ = ctx.evt_tx.send(RaceEvent::Failed(
                            ctx.idx,
                            format!("安装包下载不完整（预期 {expected} 字节，实际 {} 字节）", buf.len()),
                        )).await;
                        return;
                    }
                    reached_eof = true;
                    let _ = ctx.evt_tx.send(RaceEvent::Ready(ctx.idx)).await;
                    break;
                }
                Err(err) => {
                    let _ = ctx.evt_tx.send(RaceEvent::Failed(ctx.idx, format!("读取安装包数据失败: {err}"))).await;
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

fn ranked_backups(winner_idx: usize, failed: &[bool], received: &[Arc<AtomicUsize>]) -> Vec<usize> {
    let mut backups: Vec<usize> = (0..failed.len())
        .filter(|&i| i != winner_idx && !failed[i])
        .collect();
    backups.sort_by(|&a, &b| {
        received[b]
            .load(Ordering::Acquire)
            .cmp(&received[a].load(Ordering::Acquire))
            .then_with(|| a.cmp(&b))
    });
    backups
}

async fn try_promote(
    idx: usize,
    cleanup: &mut RaceCleanup,
    failed: &[bool],
    received: &[Arc<AtomicUsize>],
) -> Option<RaceResult> {
    let tx = cleanup.cmd_txs.get_mut(idx)?.take()?;
    let (reply_tx, reply_rx) = oneshot::channel();
    if tx.send(RaceCmd::Promote(reply_tx)).await.is_err() {
        return None;
    }
    let winner = reply_rx.await.ok()?;
    cleanup.cancel_all();
    let backup_indices = ranked_backups(idx, failed, received);
    Some(RaceResult {
        winner,
        backup_indices,
    })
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

/// 并行拉起全部候选下载源并择优选出最快连接，返回已打开流及按吞吐量降序的备用源列表。
pub(crate) async fn race_download_candidates(
    candidates: &[DownloadCandidate],
    spec: StreamPartSpec,
    cfg: RaceConfig,
) -> Result<RaceResult, String> {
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
                    if let Some(res) = try_promote(idx, &mut cleanup, &failed, &received).await {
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
                    if let Some(res) = try_promote(best_idx, &mut cleanup, &failed, &received).await {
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
                    "下载速率持续过低（{} KiB/s），自动切换备用源",
                    self.window_bytes / 1024 / elapsed.as_secs().max(1)
                ));
            }
            self.window_start = now;
            self.window_bytes = 0;
        }
        Ok(())
    }
}

/// 并行测速与低速熔断配置打包参数（避免触发 `too_many_arguments`）。
#[derive(Clone, Copy)]
pub(crate) struct RaceDownloadOpts {
    pub(crate) part: StreamPartSpec,
    pub(crate) race: RaceConfig,
    pub(crate) low_speed: Option<LowSpeedPolicy>,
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

    fn reset(&mut self) {
        self.last = None;
    }
}

/// 对已构造好的候选源执行「多源并行测速竞速 → 胜出流零浪费续传 → 异常/低速自动按速序回落」并原子落盘。
pub(crate) async fn stream_download_candidates_verified<MkPart, F>(
    candidates: &[DownloadCandidate],
    final_path: &Path,
    opts: RaceDownloadOpts,
    verifier: DownloadVerifier<'_>,
    mut make_part_path: MkPart,
    on_progress: F,
) -> Result<PathBuf, String>
where
    MkPart: FnMut() -> PathBuf,
    F: FnMut(u64),
{
    if candidates.is_empty() {
        return Err("没有可用的更新下载源".into());
    }
    let mut progress = ProgressDedupe::new(on_progress);

    let mut fallback_indices: Vec<usize> = (0..candidates.len()).collect();
    let mut last_error = String::from("下载安装包失败");

    if candidates.len() >= 2 {
        progress.emit(0);
        match race_download_candidates(candidates, opts.part, opts.race).await {
            Ok(RaceResult {
                winner,
                backup_indices,
            }) => {
                let winner_url = &candidates[winner.idx].url;
                tracing::info!(
                    url = %winner_url,
                    buffered_bytes = winner.buffered.len(),
                    backups = backup_indices.len(),
                    "更新并行测速胜出，锁定最快下载源"
                );
                let part_path = make_part_path();
                let mut part_guard = PartFileGuard::new(part_path.clone());
                let policy = (!backup_indices.is_empty())
                    .then_some(opts.low_speed)
                    .flatten();
                let mut emit = |pct| progress.emit(pct);
                match finish_open_download_to_part(
                    winner, &part_path, opts.part, verifier, policy, &mut emit,
                )
                .await
                {
                    Ok(()) => {
                        part_guard.disarm();
                        commit_part(&part_path, final_path).await?;
                        progress.emit(100);
                        return Ok(final_path.to_path_buf());
                    }
                    Err(err) => {
                        let _ = tokio::fs::remove_file(&part_path).await;
                        part_guard.disarm();
                        tracing::warn!(
                            url = %winner_url,
                            error = %err,
                            "测速胜出源续传或校验失败，按吞吐排序切换备用源"
                        );
                        last_error = err;
                        fallback_indices = backup_indices;
                    }
                }
            }
            Err(err) => return Err(err),
        }
    }

    for (pos, &idx) in fallback_indices.iter().enumerate() {
        let cand = &candidates[idx];
        let has_more = pos + 1 < fallback_indices.len();
        let policy = has_more.then_some(opts.low_speed).flatten();
        let part_path = make_part_path();
        let mut part_guard = PartFileGuard::new(part_path.clone());
        progress.reset();
        progress.emit(0);
        let mut emit = |pct| progress.emit(pct);
        match stream_download_to_part_with_policy(
            &cand.client,
            &cand.url,
            &part_path,
            opts.part,
            verifier,
            policy,
            &mut emit,
        )
        .await
        {
            Ok(()) => {
                part_guard.disarm();
                commit_part(&part_path, final_path).await?;
                progress.emit(100);
                return Ok(final_path.to_path_buf());
            }
            Err(err) => {
                let _ = tokio::fs::remove_file(&part_path).await;
                part_guard.disarm();
                tracing::warn!(url = %cand.url, error = %err, "更新包下载或校验失败，切换下一个源");
                last_error = err;
            }
        }
    }
    Err(last_error)
}

#[cfg(test)]
#[path = "download_race_tests.rs"]
mod tests;
