//! 进程共享一份防休眠租约。最后一次释放有宽限期，意外退出时由同一个守卫重建。
use crate::util::lock_unpoisoned;
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Duration;
use tokio::task::JoinHandle;

// 等待子进程退出；丢弃等待任务时同时回收子进程。
type AwakeHandle = futures_util::future::BoxFuture<'static, ()>;
type AwakeSpawner = Arc<dyn Fn() -> Option<AwakeHandle> + Send + Sync>;

#[derive(Default)]
struct Inner {
    active: usize,
    held: Option<AwakeHandle>,
    worker: Option<JoinHandle<()>>,
    release: Option<JoinHandle<()>>,
}

impl Inner {
    fn cancel_release(&mut self) {
        if let Some(task) = self.release.take() {
            task.abort();
        }
    }
    fn stop(&mut self) {
        self.cancel_release();
        if let Some(task) = self.worker.take() {
            task.abort();
        }
        self.held = None;
    }
    fn current_worker(&self) -> bool {
        self.worker
            .as_ref()
            .is_some_and(|task| task.id() == tokio::task::id())
    }
}

pub struct KeepAwake {
    inner: Arc<Mutex<Inner>>,
    spawner: AwakeSpawner,
    grace: Duration,
    #[cfg(test)]
    spawn_settled: Arc<tokio::sync::Notify>,
}

pub struct KeepAwakeGuard {
    owner: Arc<KeepAwake>,
}

impl Drop for KeepAwakeGuard {
    fn drop(&mut self) {
        self.owner.release_one();
    }
}
impl Drop for KeepAwake {
    fn drop(&mut self) {
        lock_unpoisoned(&self.inner).stop();
    }
}

impl KeepAwake {
    fn with_spawner(spawner: AwakeSpawner, grace: Duration) -> Arc<Self> {
        Arc::new(Self {
            inner: Default::default(),
            spawner,
            grace,
            #[cfg(test)]
            spawn_settled: Default::default(),
        })
    }
    pub fn global() -> &'static Arc<Self> {
        static GLOBAL: OnceLock<Arc<KeepAwake>> = OnceLock::new();
        GLOBAL
            .get_or_init(|| Self::with_spawner(Arc::new(spawn_caffeinate), Duration::from_secs(60)))
    }
    pub fn acquire(self: &Arc<Self>) -> KeepAwakeGuard {
        let mut state = lock_unpoisoned(&self.inner);
        state.active += 1;
        state.cancel_release();
        if state.worker.as_ref().is_none_or(|task| task.is_finished()) {
            let inner = self.inner.clone();
            let spawner = self.spawner.clone();
            #[cfg(test)]
            let settled = self.spawn_settled.clone();
            state.worker = Some(tokio::spawn(async move {
                let mut delay = Duration::from_secs(1);
                loop {
                    let start = tokio::time::Instant::now();
                    let launch = spawner.clone();
                    let handle = tokio::task::spawn_blocking(move || launch())
                        .await
                        .ok()
                        .flatten();
                    {
                        let mut guard = lock_unpoisoned(&inner);
                        if !guard.current_worker() || guard.active == 0 {
                            return;
                        }
                        guard.held = handle;
                        #[cfg(test)]
                        settled.notify_waiters();
                    }
                    // 句柄归守卫所有，释放时可以同步中止等待，无需轮询进程。
                    std::future::poll_fn(|cx| {
                        let mut guard = lock_unpoisoned(&inner);
                        if !guard.current_worker() {
                            return std::task::Poll::Ready(());
                        }
                        match guard.held.as_mut() {
                            Some(handle) => handle.as_mut().poll(cx),
                            None => std::task::Poll::Ready(()),
                        }
                    })
                    .await;
                    {
                        let mut guard = lock_unpoisoned(&inner);
                        if !guard.current_worker() {
                            return;
                        }
                        guard.held = None;
                        if guard.active == 0 {
                            guard.worker = None;
                            return;
                        }
                    }
                    if start.elapsed() >= Duration::from_secs(60) {
                        delay = Duration::from_secs(1);
                    }
                    tokio::time::sleep(delay).await;
                    delay = (delay * 2).min(Duration::from_secs(30));
                }
            }));
        }
        KeepAwakeGuard {
            owner: self.clone(),
        }
    }

    pub fn flush_if_idle(&self) {
        let mut state = lock_unpoisoned(&self.inner);
        if state.active == 0 {
            state.stop();
        }
    }
    #[cfg(test)]
    pub(crate) fn active_count(&self) -> usize {
        lock_unpoisoned(&self.inner).active
    }
    #[cfg(test)]
    pub(crate) fn is_holding(&self) -> bool {
        lock_unpoisoned(&self.inner).held.is_some()
    }

    fn release_one(&self) {
        let mut state = lock_unpoisoned(&self.inner);
        state.active -= 1;
        if state.active > 0 {
            return;
        }
        if state.held.is_none() || self.grace.is_zero() {
            state.stop();
            return;
        }
        let deadline = tokio::time::Instant::now() + self.grace;
        let inner = self.inner.clone();
        state.release = Some(tokio::spawn(async move {
            tokio::time::sleep_until(deadline).await;
            let mut guard = lock_unpoisoned(&inner);
            if guard.active == 0
                && guard
                    .release
                    .as_ref()
                    .is_some_and(|task| task.id() == tokio::task::id())
            {
                guard.release = None;
                guard.stop();
            }
        }));
    }
}

#[cfg(all(target_os = "macos", not(test)))]
fn spawn_caffeinate() -> Option<AwakeHandle> {
    use std::process::Stdio;
    let mut child = tokio::process::Command::new("/usr/bin/caffeinate")
        .args(["-i", "-w", &std::process::id().to_string()])
        .kill_on_drop(true)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .map_err(|err| tracing::warn!(%err,"启动防休眠进程失败"))
        .ok()?;
    Some(Box::pin(async move {
        let result = child.wait().await;
        tracing::warn!(?result, "防休眠进程提前退出");
    }))
}
#[cfg(not(all(target_os = "macos", not(test))))]
fn spawn_caffeinate() -> Option<AwakeHandle> {
    Some(Box::pin(std::future::pending()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use tokio::sync::mpsc;

    struct MockHandle {
        exit: Arc<tokio::sync::Notify>,
        releases: Arc<AtomicUsize>,
        released_tx: mpsc::UnboundedSender<()>,
    }

    impl Drop for MockHandle {
        fn drop(&mut self) {
            self.releases.fetch_add(1, Ordering::SeqCst);
            let _ = self.released_tx.send(());
        }
    }

    struct MockKit {
        ka: Arc<KeepAwake>,
        spawns: Arc<AtomicUsize>,
        releases: Arc<AtomicUsize>,
        exit: Arc<tokio::sync::Notify>,
        released_rx: mpsc::UnboundedReceiver<()>,
    }

    fn mock_keep_awake(grace: Duration) -> MockKit {
        let spawns = Arc::new(AtomicUsize::new(0));
        let releases = Arc::new(AtomicUsize::new(0));
        let exit = Arc::new(tokio::sync::Notify::new());
        let (rtx, released_rx) = mpsc::unbounded_channel();
        let sp = Arc::clone(&spawns);
        let rl = Arc::clone(&releases);
        let al = exit.clone();
        let ka = KeepAwake::with_spawner(
            Arc::new(move || {
                sp.fetch_add(1, Ordering::SeqCst);
                let handle = MockHandle {
                    exit: al.clone(),
                    releases: Arc::clone(&rl),
                    released_tx: rtx.clone(),
                };
                Some(Box::pin(async move {
                    handle.exit.notified().await;
                    drop(handle);
                }))
            }),
            grace,
        );
        MockKit {
            ka,
            spawns,
            releases,
            exit,
            released_rx,
        }
    }

    async fn wait_holding(kit: &MockKit) {
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        loop {
            let mut settled = std::pin::pin!(kit.ka.spawn_settled.notified());
            settled.as_mut().enable();
            if kit.ka.is_holding() {
                break;
            }
            assert!(
                std::time::Instant::now() < deadline,
                "等待防休眠句柄生效超时"
            );
            settled.await;
        }
    }

    #[tokio::test(start_paused = true)]
    async fn zero_to_one_starts_and_grace_expiry_releases() {
        let mut kit = mock_keep_awake(Duration::from_secs(60));
        let g1 = kit.ka.acquire();
        let g2 = kit.ka.acquire();
        wait_holding(&kit).await;
        assert_eq!(kit.spawns.load(Ordering::SeqCst), 1);
        assert_eq!(kit.releases.load(Ordering::SeqCst), 0);
        assert_eq!(kit.ka.active_count(), 2);
        assert!(kit.ka.is_holding());

        drop(g1);
        assert_eq!(kit.ka.active_count(), 1);
        assert_eq!(kit.releases.load(Ordering::SeqCst), 0);

        drop(g2);
        assert_eq!(kit.ka.active_count(), 0);
        assert!(kit.ka.is_holding());
        assert_eq!(kit.releases.load(Ordering::SeqCst), 0);

        // 宽限期内尚未释放。
        tokio::time::advance(Duration::from_secs(59)).await;
        tokio::task::yield_now().await;
        assert_eq!(kit.releases.load(Ordering::SeqCst), 0);

        // 宽限到期自动在阻塞池释放。
        tokio::time::advance(Duration::from_secs(2)).await;
        assert!(kit.released_rx.recv().await.is_some());
        assert_eq!(kit.releases.load(Ordering::SeqCst), 1);
        assert!(!kit.ka.is_holding());
    }

    #[tokio::test(start_paused = true)]
    async fn reacquire_within_grace_cancels_release_without_respawn() {
        let mut kit = mock_keep_awake(Duration::from_secs(60));
        let g1 = kit.ka.acquire();
        wait_holding(&kit).await;
        assert_eq!(kit.spawns.load(Ordering::SeqCst), 1);
        drop(g1);

        tokio::time::advance(Duration::from_secs(30)).await;
        tokio::task::yield_now().await;
        assert_eq!(kit.releases.load(Ordering::SeqCst), 0);

        let g2 = kit.ka.acquire();
        assert_eq!(kit.spawns.load(Ordering::SeqCst), 1);
        assert!(kit.ka.is_holding());

        // 即使越过原先的到期时间也不释放。
        tokio::time::advance(Duration::from_secs(90)).await;
        tokio::task::yield_now().await;
        assert_eq!(kit.releases.load(Ordering::SeqCst), 0);
        assert!(kit.released_rx.try_recv().is_err());

        drop(g2);
        tokio::time::advance(Duration::from_secs(61)).await;
        assert!(kit.released_rx.recv().await.is_some());
        assert_eq!(kit.releases.load(Ordering::SeqCst), 1);
        assert!(!kit.ka.is_holding());
    }

    #[tokio::test(start_paused = true)]
    async fn dead_handle_restarts_without_another_acquire() {
        let mut kit = mock_keep_awake(Duration::from_secs(60));
        let g1 = kit.ka.acquire();
        wait_holding(&kit).await;
        assert_eq!(kit.spawns.load(Ordering::SeqCst), 1);

        // 模拟底层 caffeinate 子进程被外部杀死。
        kit.exit.notify_one();
        tokio::time::timeout(Duration::from_secs(30), async {
            while kit.spawns.load(Ordering::SeqCst) < 2 {
                kit.ka.spawn_settled.notified().await;
            }
        })
        .await
        .unwrap();
        let g2 = kit.ka.acquire();
        assert!(kit.released_rx.recv().await.is_some());
        wait_holding(&kit).await;
        assert_eq!(kit.spawns.load(Ordering::SeqCst), 2);
        assert_eq!(kit.releases.load(Ordering::SeqCst), 1);

        drop(g1);
        drop(g2);
        kit.ka.flush_if_idle();
        assert!(kit.released_rx.recv().await.is_some());
        assert_eq!(kit.releases.load(Ordering::SeqCst), 2);
    }

    #[tokio::test(start_paused = true)]
    async fn flush_if_idle_and_drop_reclaim_immediately() {
        let mut kit = mock_keep_awake(Duration::from_secs(60));
        let g = kit.ka.acquire();
        wait_holding(&kit).await;
        kit.ka.flush_if_idle();
        assert!(kit.ka.is_holding());
        assert_eq!(kit.releases.load(Ordering::SeqCst), 0);

        drop(g);
        kit.ka.flush_if_idle();
        assert!(!kit.ka.is_holding());
        assert!(kit.released_rx.recv().await.is_some());
        assert_eq!(kit.releases.load(Ordering::SeqCst), 1);

        // Drop 即使在宽限中也会立刻回收底层句柄。
        let mut kit2 = mock_keep_awake(Duration::from_secs(60));
        let g2 = kit2.ka.acquire();
        wait_holding(&kit2).await;
        drop(g2);
        assert_eq!(kit2.spawns.load(Ordering::SeqCst), 1);
        assert_eq!(kit2.releases.load(Ordering::SeqCst), 0);
        drop(kit2.ka);
        assert_eq!(kit2.releases.load(Ordering::SeqCst), 1);
        assert!(kit2.released_rx.try_recv().is_ok());
    }
}
