//! Mac Hub 轻量防休眠守卫：按活跃引用计数拉起/释放 `/usr/bin/caffeinate -i -w <hub_pid>`。
//!
//! 位于 `workspace` 底座，零跨层依赖；`sessions` 与 `bg_tasks` 各自持有 RAII 租约守卫：
//! - 活跃计数 `0 -> >0` 时立即启动防休眠锁（`-w <pid>` 确保 Hub 异常退出时系统自动回收，零泄漏）；
//! - 活跃计数归零后保留 60 秒释放宽限期，避免任务/回合衔接间隙机器进入休眠；
//! - 宽限期内再次进入活跃态则取消释放且不重启子进程；
//! - Hub 关闭或守卫析构时立即回收；非 macOS 平台平滑降级为 no-op。

use std::sync::{Arc, Mutex, OnceLock};
use std::time::Duration;

use tokio::task::JoinHandle;

/// 活跃计数归零后的默认释放宽限期（60 秒）。
pub const DEFAULT_RELEASE_GRACE: Duration = Duration::from_secs(60);

/// 单个底层系统防休眠句柄（释放时必须同步回收，避免僵尸进程）。
pub trait AwakeHandle: Send {
    fn release(self: Box<Self>);
}

/// 可注入的防休眠启动器（生产 macOS 使用 `/usr/bin/caffeinate`，单测注入 mock）。
pub type AwakeSpawner = Arc<dyn Fn() -> Option<Box<dyn AwakeHandle>> + Send + Sync>;

struct Inner {
    active: usize,
    held: Option<Box<dyn AwakeHandle>>,
    release_gen: u64,
    release_task: Option<JoinHandle<()>>,
}

/// 进程级轻量防休眠守卫。
pub struct KeepAwake {
    inner: Arc<Mutex<Inner>>,
    spawner: AwakeSpawner,
    grace: Duration,
}

/// 单项活跃工作（运行中会话或后台任务/定时器）持有的 RAII 租约守卫。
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
        let handle = {
            let mut state = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            state.release_gen = state.release_gen.wrapping_add(1);
            if let Some(task) = state.release_task.take() {
                task.abort();
            }
            state.held.take()
        };
        if let Some(h) = handle {
            h.release();
        }
    }
}

impl KeepAwake {
    /// 构造带自定义启动器与释放宽限期的守卫实例（便于单测确定性验证）。
    pub fn with_spawner(spawner: AwakeSpawner, grace: Duration) -> Arc<Self> {
        Arc::new(Self {
            inner: Arc::new(Mutex::new(Inner {
                active: 0,
                held: None,
                release_gen: 0,
                release_task: None,
            })),
            spawner,
            grace,
        })
    }

    /// 获取进程内全局共享的防休眠守卫单例。
    pub fn global() -> &'static Arc<Self> {
        static GLOBAL: OnceLock<Arc<KeepAwake>> = OnceLock::new();
        GLOBAL.get_or_init(|| Self::with_spawner(default_spawner(), DEFAULT_RELEASE_GRACE))
    }

    /// 获取一份活跃租约守卫；释放该守卫时自动递减计数。
    pub fn acquire(self: &Arc<Self>) -> KeepAwakeGuard {
        let mut state = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        state.active = state.active.saturating_add(1);
        state.release_gen = state.release_gen.wrapping_add(1);
        if let Some(task) = state.release_task.take() {
            task.abort();
        }
        if state.held.is_none() {
            state.held = (self.spawner)();
        }
        KeepAwakeGuard {
            owner: Arc::clone(self),
        }
    }

    /// 若当前无活跃租约，立即取消宽限期并释放底层防休眠句柄（供 Hub 停机收尾调用）。
    pub fn flush_if_idle(&self) {
        let handle = {
            let mut state = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            if state.active > 0 {
                return;
            }
            state.release_gen = state.release_gen.wrapping_add(1);
            if let Some(task) = state.release_task.take() {
                task.abort();
            }
            state.held.take()
        };
        if let Some(h) = handle {
            h.release();
        }
    }

    /// 当前活跃计数（用于诊断与单测断言）。
    #[cfg(test)]
    pub(crate) fn active_count(&self) -> usize {
        self.inner.lock().unwrap_or_else(|e| e.into_inner()).active
    }

    /// 当前是否持有底层防休眠锁（用于诊断与单测断言）。
    #[cfg(test)]
    pub(crate) fn is_holding(&self) -> bool {
        self.inner
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .held
            .is_some()
    }

    fn release_one(&self) {
        let immediate = {
            let mut state = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            state.active = state.active.saturating_sub(1);
            if state.active > 0 || state.held.is_none() {
                return;
            }
            state.release_gen = state.release_gen.wrapping_add(1);
            let release_gen = state.release_gen;
            if let Some(old) = state.release_task.take() {
                old.abort();
            }
            if self.grace.is_zero() {
                state.held.take()
            } else if let Ok(rt) = tokio::runtime::Handle::try_current() {
                let inner = Arc::clone(&self.inner);
                // 同步计算宽限截止时间，避免虚拟时钟或调度延迟导致倒计时延后。
                let deadline = tokio::time::Instant::now() + self.grace;
                state.release_task = Some(rt.spawn(async move {
                    tokio::time::sleep_until(deadline).await;
                    let handle = {
                        let mut locked = inner.lock().unwrap_or_else(|e| e.into_inner());
                        if locked.active == 0 && locked.release_gen == release_gen {
                            locked.release_task = None;
                            locked.held.take()
                        } else {
                            None
                        }
                    };
                    if let Some(h) = handle {
                        h.release();
                    }
                }));
                None
            } else {
                // 无 Tokio 运行时时直接同步释放，绝不泄漏防休眠锁。
                state.held.take()
            }
        };
        if let Some(h) = immediate {
            h.release();
        }
    }
}

#[cfg(all(target_os = "macos", not(test)))]
mod platform {
    use super::{AwakeHandle, AwakeSpawner};
    use std::process::{Child, Command, Stdio};
    use std::sync::Arc;

    struct CaffeinateHandle {
        child: Option<Child>,
    }

    impl CaffeinateHandle {
        fn stop(&mut self) {
            if let Some(mut child) = self.child.take() {
                let _ = child.kill();
                let _ = child.wait();
            }
        }
    }

    impl AwakeHandle for CaffeinateHandle {
        fn release(mut self: Box<Self>) {
            self.stop();
        }
    }

    impl Drop for CaffeinateHandle {
        fn drop(&mut self) {
            self.stop();
        }
    }

    pub(super) fn default_spawner() -> AwakeSpawner {
        Arc::new(|| {
            let pid = std::process::id().to_string();
            match Command::new("/usr/bin/caffeinate")
                .args(["-i", "-w", &pid])
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .spawn()
            {
                Ok(child) => {
                    tracing::debug!(hub_pid = %pid, caffeinate_pid = child.id(), "已开启 Mac 防休眠守卫");
                    Some(Box::new(CaffeinateHandle { child: Some(child) }) as Box<dyn AwakeHandle>)
                }
                Err(err) => {
                    tracing::warn!("启动 /usr/bin/caffeinate 失败，已降级跳过防休眠: {err}");
                    None
                }
            }
        })
    }
}

#[cfg(not(all(target_os = "macos", not(test))))]
mod platform {
    use super::AwakeSpawner;
    use std::sync::Arc;

    pub(super) fn default_spawner() -> AwakeSpawner {
        Arc::new(|| None)
    }
}

use self::platform::default_spawner;

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use tokio::sync::mpsc;

    struct MockHandle {
        releases: Arc<AtomicUsize>,
        released_tx: mpsc::UnboundedSender<()>,
    }

    impl AwakeHandle for MockHandle {
        fn release(self: Box<Self>) {
            self.releases.fetch_add(1, Ordering::SeqCst);
            let _ = self.released_tx.send(());
        }
    }

    fn mock_keep_awake(
        grace: Duration,
    ) -> (
        Arc<KeepAwake>,
        Arc<AtomicUsize>,
        Arc<AtomicUsize>,
        mpsc::UnboundedReceiver<()>,
    ) {
        let spawns = Arc::new(AtomicUsize::new(0));
        let releases = Arc::new(AtomicUsize::new(0));
        let (tx, rx) = mpsc::unbounded_channel();
        let sp = Arc::clone(&spawns);
        let rl = Arc::clone(&releases);
        let ka = KeepAwake::with_spawner(
            Arc::new(move || {
                sp.fetch_add(1, Ordering::SeqCst);
                Some(Box::new(MockHandle {
                    releases: Arc::clone(&rl),
                    released_tx: tx.clone(),
                }))
            }),
            grace,
        );
        (ka, spawns, releases, rx)
    }

    #[tokio::test(start_paused = true)]
    async fn zero_to_one_starts_and_grace_expiry_releases() {
        let (ka, spawns, releases, mut rx) = mock_keep_awake(Duration::from_secs(60));
        let g1 = ka.acquire();
        let g2 = ka.acquire();
        assert_eq!(spawns.load(Ordering::SeqCst), 1);
        assert_eq!(releases.load(Ordering::SeqCst), 0);
        assert_eq!(ka.active_count(), 2);
        assert!(ka.is_holding());

        drop(g1);
        assert_eq!(ka.active_count(), 1);
        assert_eq!(releases.load(Ordering::SeqCst), 0);

        drop(g2);
        assert_eq!(ka.active_count(), 0);
        assert!(ka.is_holding());
        assert_eq!(releases.load(Ordering::SeqCst), 0);

        // 宽限期内尚未释放。
        tokio::time::advance(Duration::from_secs(59)).await;
        tokio::task::yield_now().await;
        assert_eq!(releases.load(Ordering::SeqCst), 0);

        // 宽限到期自动释放。
        tokio::time::advance(Duration::from_secs(2)).await;
        tokio::task::yield_now().await;
        assert!(rx.try_recv().is_ok());
        assert_eq!(releases.load(Ordering::SeqCst), 1);
        assert!(!ka.is_holding());
    }

    #[tokio::test(start_paused = true)]
    async fn reacquire_within_grace_cancels_release_without_respawn() {
        let (ka, spawns, releases, mut rx) = mock_keep_awake(Duration::from_secs(60));
        let g1 = ka.acquire();
        assert_eq!(spawns.load(Ordering::SeqCst), 1);
        drop(g1);

        tokio::time::advance(Duration::from_secs(30)).await;
        tokio::task::yield_now().await;
        assert_eq!(releases.load(Ordering::SeqCst), 0);

        let g2 = ka.acquire();
        assert_eq!(spawns.load(Ordering::SeqCst), 1);
        assert!(ka.is_holding());

        // 即使越过原先的到期时间也不释放。
        tokio::time::advance(Duration::from_secs(90)).await;
        tokio::task::yield_now().await;
        assert_eq!(releases.load(Ordering::SeqCst), 0);
        assert!(rx.try_recv().is_err());

        drop(g2);
        tokio::time::advance(Duration::from_secs(61)).await;
        tokio::task::yield_now().await;
        assert_eq!(releases.load(Ordering::SeqCst), 1);
        assert!(!ka.is_holding());
    }

    #[tokio::test(start_paused = true)]
    async fn flush_if_idle_and_drop_reclaim_immediately() {
        let (ka, spawns, releases, mut rx) = mock_keep_awake(Duration::from_secs(60));
        let g = ka.acquire();
        ka.flush_if_idle();
        assert!(ka.is_holding());
        assert_eq!(releases.load(Ordering::SeqCst), 0);

        drop(g);
        ka.flush_if_idle();
        assert_eq!(releases.load(Ordering::SeqCst), 1);
        assert!(!ka.is_holding());
        assert!(rx.try_recv().is_ok());

        // Drop 即使在宽限中（甚至仍有租约）也会立刻回收底层句柄。
        let (ka2, spawns2, releases2, mut rx2) = mock_keep_awake(Duration::from_secs(60));
        let g2 = ka2.acquire();
        drop(g2);
        assert_eq!(spawns2.load(Ordering::SeqCst), 1);
        assert_eq!(releases2.load(Ordering::SeqCst), 0);
        drop(ka2);
        assert_eq!(releases2.load(Ordering::SeqCst), 1);
        assert!(rx2.try_recv().is_ok());
        assert_eq!(spawns.load(Ordering::SeqCst), 1);
    }
}
