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
    /// 非阻塞探测底层防休眠进程是否仍然存活；已提前退出时返回 `false` 以便回收重建。
    fn is_alive(&mut self) -> bool {
        true
    }

    fn release(self: Box<Self>);
}

/// 可注入的防休眠启动器（生产 macOS 使用 `/usr/bin/caffeinate`，单测注入 mock）。
pub type AwakeSpawner = Arc<dyn Fn() -> Option<Box<dyn AwakeHandle>> + Send + Sync>;

struct Inner {
    active: usize,
    held: Option<Box<dyn AwakeHandle>>,
    spawning: bool,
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
                spawning: false,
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
    /// 子进程派生与清理均在锁外执行，且位于 Tokio 运行时时卸载到 `spawn_blocking`。
    pub fn acquire(self: &Arc<Self>) -> KeepAwakeGuard {
        let (stale, need_spawn) = {
            let mut state = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            state.active = state.active.saturating_add(1);
            state.release_gen = state.release_gen.wrapping_add(1);
            if let Some(task) = state.release_task.take() {
                task.abort();
            }
            let dead = state.held.as_mut().is_some_and(|handle| !handle.is_alive());
            let stale = if dead { state.held.take() } else { None };
            let need_spawn = state.held.is_none() && !state.spawning;
            if need_spawn {
                state.spawning = true;
            }
            (stale, need_spawn)
        };
        if let Some(h) = stale {
            release_off_runtime(h);
        }
        if need_spawn {
            let guard = SpawningResetGuard::new(Arc::clone(&self.inner));
            if let Ok(rt) = tokio::runtime::Handle::try_current() {
                let spawner = Arc::clone(&self.spawner);
                rt.spawn_blocking(move || complete_spawn(guard, &spawner));
            } else {
                complete_spawn(guard, &self.spawner);
            }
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
                        let _ = tokio::task::spawn_blocking(move || h.release()).await;
                    }
                }));
                None
            } else {
                // 无 Tokio 运行时时直接同步释放，绝不泄漏防休眠锁。
                state.held.take()
            }
        };
        if let Some(h) = immediate {
            release_off_runtime(h);
        }
    }
}

/// 确保即使 `spawn_blocking` 在运行时退出时被直接丢弃或 panic，`spawning` 也会复位为 `false`。
struct SpawningResetGuard {
    inner: Arc<Mutex<Inner>>,
    disarmed: bool,
}

impl SpawningResetGuard {
    fn new(inner: Arc<Mutex<Inner>>) -> Self {
        Self {
            inner,
            disarmed: false,
        }
    }
}

impl Drop for SpawningResetGuard {
    fn drop(&mut self) {
        if !self.disarmed {
            let mut state = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            state.spawning = false;
        }
    }
}

fn complete_spawn(mut guard: SpawningResetGuard, spawner: &AwakeSpawner) {
    let spawned = spawner();
    let extra = {
        let mut state = guard.inner.lock().unwrap_or_else(|e| e.into_inner());
        state.spawning = false;
        guard.disarmed = true;
        if state.active > 0 && state.held.is_none() {
            state.held = spawned;
            None
        } else {
            spawned
        }
    };
    if let Some(h) = extra {
        h.release();
    }
}

fn release_off_runtime(handle: Box<dyn AwakeHandle>) {
    if let Ok(rt) = tokio::runtime::Handle::try_current() {
        rt.spawn_blocking(move || handle.release());
    } else {
        handle.release();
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
        fn is_alive(&mut self) -> bool {
            let Some(child) = self.child.as_mut() else {
                return false;
            };
            match child.try_wait() {
                Ok(None) => true,
                Ok(Some(_)) | Err(_) => {
                    self.child = None;
                    false
                }
            }
        }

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
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
    use tokio::sync::mpsc;

    struct MockHandle {
        alive: Arc<AtomicBool>,
        releases: Arc<AtomicUsize>,
        released_tx: mpsc::UnboundedSender<()>,
    }

    impl AwakeHandle for MockHandle {
        fn is_alive(&mut self) -> bool {
            self.alive.load(Ordering::SeqCst)
        }

        fn release(self: Box<Self>) {
            self.releases.fetch_add(1, Ordering::SeqCst);
            let _ = self.released_tx.send(());
        }
    }

    struct MockKit {
        ka: Arc<KeepAwake>,
        spawns: Arc<AtomicUsize>,
        releases: Arc<AtomicUsize>,
        alive: Arc<AtomicBool>,
        spawned_rx: mpsc::UnboundedReceiver<()>,
        released_rx: mpsc::UnboundedReceiver<()>,
    }

    fn mock_keep_awake(grace: Duration) -> MockKit {
        let spawns = Arc::new(AtomicUsize::new(0));
        let releases = Arc::new(AtomicUsize::new(0));
        let alive = Arc::new(AtomicBool::new(true));
        let (stx, spawned_rx) = mpsc::unbounded_channel();
        let (rtx, released_rx) = mpsc::unbounded_channel();
        let sp = Arc::clone(&spawns);
        let rl = Arc::clone(&releases);
        let al = Arc::clone(&alive);
        let ka = KeepAwake::with_spawner(
            Arc::new(move || {
                al.store(true, Ordering::SeqCst);
                sp.fetch_add(1, Ordering::SeqCst);
                let _ = stx.send(());
                Some(Box::new(MockHandle {
                    alive: Arc::clone(&al),
                    releases: Arc::clone(&rl),
                    released_tx: rtx.clone(),
                }))
            }),
            grace,
        );
        MockKit {
            ka,
            spawns,
            releases,
            alive,
            spawned_rx,
            released_rx,
        }
    }

    async fn wait_holding(kit: &mut MockKit) {
        let _ = kit.spawned_rx.recv().await;
        while !kit.ka.is_holding() {
            tokio::task::yield_now().await;
        }
    }

    #[tokio::test(start_paused = true)]
    async fn zero_to_one_starts_and_grace_expiry_releases() {
        let mut kit = mock_keep_awake(Duration::from_secs(60));
        let g1 = kit.ka.acquire();
        let g2 = kit.ka.acquire();
        wait_holding(&mut kit).await;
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
        wait_holding(&mut kit).await;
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
    async fn dead_handle_is_reclaimed_and_respawned_on_next_acquire() {
        let mut kit = mock_keep_awake(Duration::from_secs(60));
        let g1 = kit.ka.acquire();
        wait_holding(&mut kit).await;
        assert_eq!(kit.spawns.load(Ordering::SeqCst), 1);

        // 模拟底层 caffeinate 子进程被外部杀死。
        kit.alive.store(false, Ordering::SeqCst);
        let g2 = kit.ka.acquire();
        assert!(kit.released_rx.recv().await.is_some());
        wait_holding(&mut kit).await;
        assert_eq!(kit.spawns.load(Ordering::SeqCst), 2);
        assert_eq!(kit.releases.load(Ordering::SeqCst), 1);

        drop(g1);
        drop(g2);
        kit.ka.flush_if_idle();
        assert_eq!(kit.releases.load(Ordering::SeqCst), 2);
    }

    #[tokio::test(start_paused = true)]
    async fn flush_if_idle_and_drop_reclaim_immediately() {
        let mut kit = mock_keep_awake(Duration::from_secs(60));
        let g = kit.ka.acquire();
        wait_holding(&mut kit).await;
        kit.ka.flush_if_idle();
        assert!(kit.ka.is_holding());
        assert_eq!(kit.releases.load(Ordering::SeqCst), 0);

        drop(g);
        kit.ka.flush_if_idle();
        assert_eq!(kit.releases.load(Ordering::SeqCst), 1);
        assert!(!kit.ka.is_holding());
        assert!(kit.released_rx.try_recv().is_ok());

        // Drop 即使在宽限中也会立刻回收底层句柄。
        let mut kit2 = mock_keep_awake(Duration::from_secs(60));
        let g2 = kit2.ka.acquire();
        wait_holding(&mut kit2).await;
        drop(g2);
        assert_eq!(kit2.spawns.load(Ordering::SeqCst), 1);
        assert_eq!(kit2.releases.load(Ordering::SeqCst), 0);
        drop(kit2.ka);
        assert_eq!(kit2.releases.load(Ordering::SeqCst), 1);
        assert!(kit2.released_rx.try_recv().is_ok());
    }
}
