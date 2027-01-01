//! 桌面端后台静默预下载协调器：不长时间持有 `core.operation` 锁，并支持手动操作立即接管与共享进度。

use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use mesh_updater::{UpdateStateDto, UpdaterConfig, is_same_version};
use tokio::sync::watch;

use super::ui_hot::{PendingDesktopRelease, download_pending_release, verify_pending_cached};
use super::{PendingDesktopUpdate, UpdaterManager};

struct ActivePrefetch {
    id: u64,
    version: String,
    kind: mesh_updater::UpdateKind,
    percent: AtomicU64,
    /// 前台 `install_manual` 接管后置为 `true`，回调开始实时向 UI 上报 `Downloading`。
    foreground: AtomicBool,
    cancel_tx: watch::Sender<bool>,
    done_rx: watch::Receiver<Option<Result<PathBuf, String>>>,
}

impl ActivePrefetch {
    fn matches(&self, release: &PendingDesktopRelease) -> bool {
        self.kind == release.update_kind() && is_same_version(&self.version, release.version())
    }
}

#[derive(Default)]
pub(super) struct PrefetchSlot {
    next_id: AtomicU64,
    active: Mutex<Option<Arc<ActivePrefetch>>>,
}

pub(super) enum AdoptedOutcome {
    Ready(PathBuf),
    Cancelled,
    Failed(String),
}

pub(super) struct AdoptedPrefetch {
    pub(super) percent: u64,
    done_rx: watch::Receiver<Option<Result<PathBuf, String>>>,
    cancel_rx: watch::Receiver<bool>,
}

impl AdoptedPrefetch {
    /// 等待正在进行的共享预下载收敛，避免重复下载整包或报忙失败。
    pub(super) async fn wait(mut self) -> AdoptedOutcome {
        let result = loop {
            if let Some(done) = self.done_rx.borrow().clone() {
                break done;
            }
            if self.done_rx.changed().await.is_err() {
                return if *self.cancel_rx.borrow() {
                    AdoptedOutcome::Cancelled
                } else {
                    AdoptedOutcome::Failed("后台预下载任务已中断".into())
                };
            }
        };
        if *self.cancel_rx.borrow() {
            return AdoptedOutcome::Cancelled;
        }
        match result {
            Ok(path) => AdoptedOutcome::Ready(path),
            Err(err) => AdoptedOutcome::Failed(err),
        }
    }
}

impl PrefetchSlot {
    pub(super) fn is_downloading(&self, release: &PendingDesktopRelease) -> bool {
        self.active
            .lock()
            .ok()
            .and_then(|guard| guard.as_ref().map(|p| p.matches(release)))
            .unwrap_or(false)
    }

    pub(super) fn cancel_all(&self) {
        if let Ok(mut guard) = self.active.lock()
            && let Some(prev) = guard.take()
        {
            let _ = prev.cancel_tx.send(true);
        }
    }

    pub(super) fn cancel_if_different(&self, release: &PendingDesktopRelease) {
        if let Ok(mut guard) = self.active.lock()
            && guard.as_ref().is_some_and(|p| !p.matches(release))
            && let Some(prev) = guard.take()
        {
            let _ = prev.cancel_tx.send(true);
        }
    }

    /// 若后台预下载正拉取同一版本，则切换为前台接管模式并共享进度与最终结果。
    pub(super) fn try_adopt(&self, release: &PendingDesktopRelease) -> Option<AdoptedPrefetch> {
        let guard = self.active.lock().ok()?;
        let entry = guard.as_ref()?;
        if !entry.matches(release) {
            return None;
        }
        entry.foreground.store(true, Ordering::Release);
        Some(AdoptedPrefetch {
            percent: entry.percent.load(Ordering::Acquire),
            done_rx: entry.done_rx.clone(),
            cancel_rx: entry.cancel_tx.subscribe(),
        })
    }

    fn clear_if_id(&self, id: u64) {
        if let Ok(mut guard) = self.active.lock()
            && guard.as_ref().is_some_and(|p| p.id == id)
        {
            guard.take();
        }
    }

    #[cfg(test)]
    pub(super) fn insert_for_test(
        &self,
        version: &str,
        percent: u64,
    ) -> watch::Sender<Option<Result<PathBuf, String>>> {
        let id = self.next_id.fetch_add(1, Ordering::Relaxed) + 1;
        let (cancel_tx, _cancel_rx) = watch::channel(false);
        let (done_tx, done_rx) = watch::channel(None);
        if let Ok(mut guard) = self.active.lock() {
            *guard = Some(Arc::new(ActivePrefetch {
                id,
                version: version.to_owned(),
                kind: mesh_updater::UpdateKind::Native,
                percent: AtomicU64::new(percent),
                foreground: AtomicBool::new(false),
                cancel_tx,
                done_rx,
            }));
        }
        done_tx
    }

    /// 在无 `core.operation` 锁的状态下启动后台预下载；若同版本已在途则直接复用。
    pub(super) fn spawn_background(
        mgr: Arc<UpdaterManager>,
        release: PendingDesktopRelease,
        cfg: UpdaterConfig,
    ) {
        let version = release.version().to_owned();
        let update_kind = Some(release.update_kind());
        let native_ver = mgr.config.app_version.clone();
        let current = mgr.effective_version();
        let (entry, mut cancel_rx, done_tx) = {
            let Ok(mut guard) = mgr.prefetch.active.lock() else {
                return;
            };
            if guard.as_ref().is_some_and(|p| p.matches(&release)) {
                return;
            }
            if let Some(prev) = guard.take() {
                let _ = prev.cancel_tx.send(true);
            }
            let id = mgr.prefetch.next_id.fetch_add(1, Ordering::Relaxed) + 1;
            let (cancel_tx, cancel_rx) = watch::channel(false);
            let (done_tx, done_rx) = watch::channel(None);
            let entry = Arc::new(ActivePrefetch {
                id,
                version: version.clone(),
                kind: release.update_kind(),
                percent: AtomicU64::new(0),
                foreground: AtomicBool::new(false),
                cancel_tx,
                done_rx,
            });
            *guard = Some(Arc::clone(&entry));
            (entry, cancel_rx, done_tx)
        };

        tokio::spawn(async move {
            let mut cancelled = false;
            let download_mgr = Arc::clone(&mgr);
            let download_entry = Arc::clone(&entry);
            let download_ver = version.clone();
            let download_cur = current.clone();
            let cache_dir = download_mgr.cache_dir();
            let res = tokio::select! {
                biased;
                _ = cancel_rx.changed() => {
                    cancelled = true;
                    Err("后台预下载已取消".into())
                }
                res = download_pending_release(
                    &release,
                    &native_ver,
                    &current,
                    &cfg,
                    &cache_dir,
                    |pct| {
                        download_entry.percent.store(pct, Ordering::Release);
                        if download_entry.foreground.load(Ordering::Acquire) {
                            download_mgr.publish(UpdateStateDto::Downloading {
                                current: download_cur.clone(),
                                version: download_ver.clone(),
                                percent: pct,
                                update_kind,
                            });
                        }
                    },
                ) => res,
            };

            // 先摘除槽位并广播完成结果，再尝试非阻塞更新状态，杜绝与持有 operation 锁的接管方死锁。
            mgr.prefetch.clear_if_id(entry.id);
            let _ = done_tx.send(Some(res.clone()));
            if !cancelled && !entry.foreground.load(Ordering::Acquire) {
                mgr.finalize_background_prefetch(&entry, res);
            }
        });
    }
}

impl UpdaterManager {
    pub(super) async fn ensure_verified_archive(
        &self,
        current: &str,
        pending: &mut PendingDesktopUpdate,
        cfg: &UpdaterConfig,
    ) -> Result<PathBuf, String> {
        let version = pending.release.version().to_owned();
        let update_kind = Some(pending.release.update_kind());
        let cache_dir = self.cache_dir();
        if let Some(cached) = pending.cached_path.as_ref()
            && verify_pending_cached(&pending.release, cached, &cache_dir).await
        {
            return Ok(cached.clone());
        }
        // 若后台预下载正在拉取同一版本，直接前台接管并共享进度，避免重复下载整包。
        self.prefetch.cancel_if_different(&pending.release);
        if let Some(adopted) = self.prefetch.try_adopt(&pending.release) {
            self.publish(UpdateStateDto::Downloading {
                current: current.to_owned(),
                version: version.clone(),
                percent: adopted.percent,
                update_kind,
            });
            match adopted.wait().await {
                AdoptedOutcome::Ready(path) => {
                    pending.cached_path = Some(path.clone());
                    return Ok(path);
                }
                AdoptedOutcome::Failed(err) => return Err(err),
                AdoptedOutcome::Cancelled => {}
            }
        }
        self.publish(UpdateStateDto::Downloading {
            current: current.to_owned(),
            version: version.clone(),
            percent: 0,
            update_kind,
        });
        let path = download_pending_release(
            &pending.release,
            &self.config.app_version,
            current,
            cfg,
            &cache_dir,
            |percent| {
                self.publish(UpdateStateDto::Downloading {
                    current: current.to_owned(),
                    version: version.clone(),
                    percent,
                    update_kind,
                });
            },
        )
        .await?;
        pending.cached_path = Some(path.clone());
        Ok(path)
    }

    fn finalize_background_prefetch(
        &self,
        entry: &ActivePrefetch,
        result: Result<PathBuf, String>,
    ) {
        let Some(_guard) = self.core.try_lock_operation() else {
            return;
        };
        match result {
            Ok(path) => {
                let mut updated = None;
                self.core.with_pending(|p| {
                    if let Some(item) = p
                        && entry.matches(&item.release)
                    {
                        updated = Some((
                            item.release.clone(),
                            item.release.notes(),
                            item.release.protocol_version(),
                            Some(item.release.update_kind()),
                        ));
                    }
                });
                let Some((release, notes, protocol_version, update_kind)) = updated else {
                    return;
                };
                self.core.set_pending(Some(PendingDesktopUpdate {
                    release,
                    cached_path: Some(path),
                }));
                let current = self.effective_version();
                let _ = self.publish_if(
                    |cur| {
                        matches!(
                            cur,
                            Some(
                                UpdateStateDto::Idle { .. }
                                    | UpdateStateDto::Available { .. }
                                    | UpdateStateDto::UpToDate { .. }
                            ) | None
                        )
                    },
                    UpdateStateDto::Ready {
                        current,
                        version: entry.version.clone(),
                        notes,
                        protocol_version,
                        update_kind,
                    },
                );
            }
            Err(err) => {
                tracing::debug!(error = %err, "后台预下载更新失败，保留可更新提示");
            }
        }
    }
}
