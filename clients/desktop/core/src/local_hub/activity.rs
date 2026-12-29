//! 同机 Hub 运行态快照（版本、协议号、内嵌归属、实时活跃负载）与旧版内嵌 Hub 空闲平滑重启。

use std::fs::TryLockError;
use std::io::ErrorKind;
use std::path::Path;
use std::time::Duration;

use mesh_protocol::HUB_LOCK_FILE;
use mesh_updater::is_newer_version;

use super::{LocalHub, lock_child, proc, stop};

pub(super) fn reject_symlink_data_dir(dir: &Path) -> Result<(), String> {
    match std::fs::symlink_metadata(dir) {
        Ok(meta) if meta.file_type().is_symlink() => Err("数据目录不能是符号链接".into()),
        Ok(meta) if !meta.is_dir() => Err("数据目录路径不是目录".into()),
        Ok(_) => Ok(()),
        Err(err) if err.kind() == ErrorKind::NotFound => Ok(()),
        Err(err) => Err(format!("无法检查数据目录: {err}")),
    }
}

pub(super) fn ensure_private_data_dir(dir: &Path) -> Result<(), String> {
    reject_symlink_data_dir(dir)?;
    let mut builder = std::fs::DirBuilder::new();
    builder.recursive(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;
        builder.mode(0o700);
    }
    builder
        .create(dir)
        .map_err(|err| format!("无法创建数据目录: {err}"))?;
    Ok(())
}

pub(super) fn remove_server_file_if_safe(dir: &Path) -> Result<(), String> {
    reject_symlink_data_dir(dir)?;
    let server_file = dir.join("server.json");
    match std::fs::remove_file(server_file) {
        Ok(()) => Ok(()),
        Err(err) if err.kind() == ErrorKind::NotFound => Ok(()),
        Err(err) => Err(format!("无法清理陈旧 server.json: {err}")),
    }
}

/// 同机 Hub 运行态汇总：供更新器、空闲切新守护与前端状态统一消费。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct LocalHubRuntimeSummary {
    pub running: bool,
    pub pid: Option<u32>,
    pub target: String,
    pub version: Option<String>,
    pub protocol_version: Option<u16>,
    pub embedded: bool,
    pub active_sessions: usize,
    pub active_bg_tasks: usize,
    /// `runtime/activity.json` 是否成功读取且 PID 匹配当前 Hub（为 `false` 时活跃负载未知，必须保守视作忙碌）。
    pub activity_known: bool,
}

impl LocalHubRuntimeSummary {
    /// 当前活跃工作总数（运行/待审批会话 + 托管后台命令/定时器/待投递唤醒）。
    pub fn active_work(&self) -> usize {
        self.active_sessions.saturating_add(self.active_bg_tasks)
    }

    /// 仅当 Hub 未运行，或已读取到匹配 PID 的权威活跃快照且任务归零时，才判定确认空闲。
    pub fn is_idle_confirmed(&self) -> bool {
        !self.running || (self.activity_known && self.active_work() == 0)
    }

    /// 运行中的本机 Hub 是否属于本应用包内嵌拉起且版本号落后于当前桌面端版本。
    pub fn is_outdated_embedded(&self, app_version: &str) -> bool {
        self.running
            && self.embedded
            && self
                .version
                .as_deref()
                .is_some_and(|v| is_newer_version(v, app_version).unwrap_or(false))
    }
}

const LOCK_RELEASE_WAIT: Duration = Duration::from_secs(18);
const LOCK_POLL_STEP: Duration = Duration::from_millis(250);
#[cfg(target_os = "macos")]
const LOCK_FALLBACK_POLL_STEP: Duration = Duration::from_millis(450);
#[cfg(not(target_os = "macos"))]
const LOCK_FALLBACK_POLL_STEP: Duration = Duration::from_millis(250);

/// 启动等待数据目录独占锁释放的结果。
pub(super) enum DataLockWait {
    Released,
    BecameReady,
}

/// 探测 `<dir>/hub.lock` 是否正被另一个 Hub 实例持有（绝不创建文件或跟随软链，异常严格失败关闭）：
/// - Linux 优先无锁读取 `/proc/locks` 判断 `FLOCK`，零 `try_lock()` 抢锁竞态；
/// - 其他平台（及 `/proc/locks` 不可读时）仅做低频只读/非阻塞探测，除 `NotFound` 外一律返回 `Err`。
pub(super) async fn is_hub_lock_held(dir: &Path) -> Result<bool, String> {
    let dir = dir.to_path_buf();
    tokio::task::spawn_blocking(move || probe_hub_lock_blocking(&dir))
        .await
        .map_err(|err| format!("探测 hub.lock 任务失败: {err}"))?
}

#[cfg(unix)]
const UNIX_OPEN_FLAGS: (i32, i32) = {
    #[cfg(any(
        target_os = "macos",
        target_os = "ios",
        target_os = "freebsd",
        target_os = "netbsd",
        target_os = "openbsd",
        target_os = "dragonfly"
    ))]
    {
        (0x0100, 0x0004)
    }
    #[cfg(all(
        any(target_os = "linux", target_os = "android"),
        any(
            target_arch = "mips",
            target_arch = "mips32r6",
            target_arch = "mips64",
            target_arch = "mips64r6"
        )
    ))]
    {
        (0o400_000, 0o200)
    }
    #[cfg(all(
        any(target_os = "linux", target_os = "android"),
        any(target_arch = "sparc", target_arch = "sparc64")
    ))]
    {
        (0o400_000, 0o40_000)
    }
    #[cfg(all(
        any(target_os = "linux", target_os = "android"),
        any(
            target_arch = "arm",
            target_arch = "aarch64",
            target_arch = "powerpc",
            target_arch = "powerpc64",
            target_arch = "m68k"
        )
    ))]
    {
        (0o100_000, 0o4000)
    }
    #[cfg(all(
        any(target_os = "linux", target_os = "android"),
        any(
            target_arch = "x86",
            target_arch = "x86_64",
            target_arch = "riscv32",
            target_arch = "riscv64",
            target_arch = "loongarch64",
            target_arch = "s390x",
            target_arch = "csky",
            target_arch = "hexagon",
            target_arch = "wasm32"
        )
    ))]
    {
        (0o400_000, 0o4000)
    }
    // 未知 Unix 目标直接编译期报错，严禁静默退回 None / 0 放行软链或 FIFO 阻塞。
    #[cfg(not(any(
        target_os = "macos",
        target_os = "ios",
        target_os = "freebsd",
        target_os = "netbsd",
        target_os = "openbsd",
        target_os = "dragonfly",
        all(
            any(target_os = "linux", target_os = "android"),
            any(
                target_arch = "x86",
                target_arch = "x86_64",
                target_arch = "riscv32",
                target_arch = "riscv64",
                target_arch = "loongarch64",
                target_arch = "s390x",
                target_arch = "arm",
                target_arch = "aarch64",
                target_arch = "powerpc",
                target_arch = "powerpc64",
                target_arch = "m68k",
                target_arch = "mips",
                target_arch = "mips32r6",
                target_arch = "mips64",
                target_arch = "mips64r6",
                target_arch = "sparc",
                target_arch = "sparc64",
                target_arch = "csky",
                target_arch = "hexagon",
                target_arch = "wasm32"
            )
        )
    )))]
    {
        compile_error!("未配置当前 Unix 目标平台的 O_NOFOLLOW/O_NONBLOCK 常量，禁止静默回退");
        (0, 0)
    }
};

#[cfg(unix)]
const O_NOFOLLOW_FLAG: i32 = UNIX_OPEN_FLAGS.0;
#[cfg(unix)]
const O_NONBLOCK_FLAG: i32 = UNIX_OPEN_FLAGS.1;

fn verify_same_regular_lock_file(
    link_meta: &std::fs::Metadata,
    open_meta: &std::fs::Metadata,
) -> Result<(), String> {
    if !open_meta.file_type().is_file() {
        return Err("hub.lock 不是普通文件，已拒绝启动同机 Hub".into());
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        if link_meta.dev() != open_meta.dev() || link_meta.ino() != open_meta.ino() {
            return Err("hub.lock 在打开期间被替换，已拒绝启动同机 Hub".into());
        }
    }
    #[cfg(not(unix))]
    let _ = link_meta;
    Ok(())
}

fn probe_hub_lock_blocking(dir: &Path) -> Result<bool, String> {
    reject_symlink_data_dir(dir)?;
    let lock_path = dir.join(HUB_LOCK_FILE);
    let meta = match std::fs::symlink_metadata(&lock_path) {
        Ok(m) => m,
        Err(err) if err.kind() == ErrorKind::NotFound => return Ok(false),
        Err(err) => return Err(format!("无法检查 hub.lock: {err}")),
    };
    if meta.file_type().is_symlink() || !meta.is_file() {
        return Err("hub.lock 不是普通文件，已拒绝启动同机 Hub".into());
    }
    #[cfg(target_os = "linux")]
    if let Some(held) = probe_proc_locks_flock(&meta) {
        return Ok(held);
    }
    let mut opts = std::fs::OpenOptions::new();
    opts.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.custom_flags(O_NOFOLLOW_FLAG | O_NONBLOCK_FLAG);
    }
    #[cfg(windows)]
    opts.write(true);
    let file = match opts.open(&lock_path) {
        Ok(f) => f,
        Err(err) if err.kind() == ErrorKind::NotFound => return Ok(false),
        Err(err) => return Err(format!("无法打开 hub.lock: {err}")),
    };
    let open_meta = file
        .metadata()
        .map_err(|err| format!("无法读取 hub.lock 状态: {err}"))?;
    verify_same_regular_lock_file(&meta, &open_meta)?;
    match file.try_lock() {
        Ok(()) => {
            let _ = file.unlock();
            Ok(false)
        }
        Err(TryLockError::WouldBlock) => Ok(true),
        Err(TryLockError::Error(err)) => Err(format!("探测 hub.lock 状态失败: {err}")),
    }
}

#[cfg(any(target_os = "linux", test))]
fn split_linux_dev(dev: u64) -> (u64, u64) {
    let major = ((dev >> 8) & 0xfff) | ((dev >> 32) & !0xfff);
    let minor = (dev & 0xff) | ((dev >> 12) & 0xffff_ff00);
    (major, minor)
}

#[cfg(target_os = "linux")]
fn probe_proc_locks_flock(meta: &std::fs::Metadata) -> Option<bool> {
    use std::os::unix::fs::MetadataExt;
    let raw = std::fs::read_to_string("/proc/locks").ok()?;
    let (major, minor) = split_linux_dev(meta.dev());
    let target = format!("{major:02x}:{minor:02x}:{}", meta.ino());
    Some(proc_locks_has_flock(&raw, &target))
}

#[cfg(any(target_os = "linux", test))]
fn proc_locks_has_flock(raw: &str, target_dev_ino: &str) -> bool {
    raw.lines().any(|line| {
        let mut fields = line.split_whitespace();
        let _seq = fields.next();
        let Some(kind) = fields.next() else {
            return false;
        };
        if kind != "FLOCK" {
            return false;
        }
        fields.any(|f| f == target_dev_ino)
    })
}

impl LocalHub {
    /// 等待正在优雅停机的旧 Hub 释放 `hub.lock`（期间若已知 PID 仍存活则不抢锁探测，进入更新闸门立即中止）。
    pub(super) async fn wait_data_lock_released(
        &self,
        dir: &Path,
        watch_pid: Option<u32>,
    ) -> Result<DataLockWait, String> {
        let timeout = self
            .options
            .lock_release_timeout
            .unwrap_or(LOCK_RELEASE_WAIT);
        let deadline = tokio::time::Instant::now() + timeout;
        loop {
            self.check_updating_abort().await?;
            let pid_still_alive = match watch_pid {
                Some(pid) => tokio::task::spawn_blocking(move || stop::is_pid_alive(pid))
                    .await
                    .unwrap_or(true),
                None => false,
            };
            if !pid_still_alive && !is_hub_lock_held(dir).await? {
                return Ok(DataLockWait::Released);
            }
            if self.is_ready(dir).await {
                self.check_updating_abort().await?;
                return Ok(DataLockWait::BecameReady);
            }
            let now = tokio::time::Instant::now();
            if now >= deadline {
                return Err("旧版同机 Hub 仍在退出中，请稍后重试".into());
            }
            // macOS 无 watch_pid 回退探测时拉长间隔，降低 try_lock() 与并发新启 Hub 撞车概率。
            let step = if watch_pid.is_some() {
                LOCK_POLL_STEP
            } else {
                LOCK_FALLBACK_POLL_STEP
            };
            tokio::time::sleep(step.min(deadline - now)).await;
        }
    }

    /// 读取本机 Hub 当前运行态与实时活跃任务数（不触碰正在运行的进程）。
    pub async fn runtime_summary(&self) -> LocalHubRuntimeSummary {
        let managed_pid = if let Ok(_guard) = self.start_lock.try_lock() {
            let _ = self.reap_exited();
            self.peek_managed_pid()
        } else {
            self.peek_managed_pid()
        };
        let Ok(dir) = self.data_dir() else {
            return LocalHubRuntimeSummary::default();
        };
        let Some(meta) =
            proc::read_ready_server(&dir, self.options.server_bin.as_deref(), managed_pid).await
        else {
            return LocalHubRuntimeSummary::default();
        };
        let (active_sessions, active_bg_tasks, activity_known) =
            match proc::read_activity(&dir, meta.pid).await {
                Some(activity) => (activity.active_sessions, activity.active_bg_tasks, true),
                None => (0, 0, false),
            };
        LocalHubRuntimeSummary {
            running: true,
            pid: Some(meta.pid),
            target: proc::tcp_target(&meta),
            version: meta.version,
            protocol_version: meta.protocol_version,
            embedded: meta.embedded,
            active_sessions,
            active_bg_tasks,
            activity_known,
        }
    }

    /// 确认旧版内嵌 Hub 仍处于权威空闲状态后，全程持锁完成停旧并拉起当前应用包内嵌的新版 Hub。
    ///
    /// - 外部独立 Hub（`embedded == false`）、版本已最新、活跃状态未知、仍在跑任务或正在安装更新时返回 `Ok(false)`；
    /// - 实际完成停旧并成功拉起新版 Hub 时返回 `Ok(true)`。
    pub async fn restart_outdated_embedded_if_idle(
        &self,
        app_version: &str,
    ) -> Result<bool, String> {
        if self.is_updating() {
            return Ok(false);
        }
        let _guard = self.start_lock.lock().await;
        if self.is_updating() {
            return Ok(false);
        }
        let dir = self.data_dir()?;
        let _ = self.reap_exited();
        let managed_pid = self.peek_managed_pid();
        let Some(meta) =
            proc::read_ready_server(&dir, self.options.server_bin.as_deref(), managed_pid).await
        else {
            return Ok(false);
        };
        let version_outdated = meta
            .version
            .as_deref()
            .is_some_and(|v| is_newer_version(v, app_version).unwrap_or(false));
        if !meta.embedded || !version_outdated {
            return Ok(false);
        }
        let Some(activity) = proc::read_activity(&dir, meta.pid).await else {
            return Ok(false);
        };
        if activity.active_sessions > 0 || activity.active_bg_tasks > 0 {
            return Ok(false);
        }
        let target = proc::tcp_target(&meta);
        let graceful = self.graceful_stop_timeout();
        let expected_pid = meta.pid;
        // 仅当托管子进程 PID 与目标一致时才取出句柄，防止误丢弃其他托管 Child。
        let managed = if managed_pid == Some(expected_pid) {
            self.take_managed_child()
        } else {
            None
        };
        let expected_bin = self.options.server_bin.clone();
        let (leftover_child, stop_res) = tokio::task::spawn_blocking(move || {
            if let Some(mut child) = managed {
                if child.id() == expected_pid {
                    let outcome = stop::terminate_child_gracefully(&mut child, graceful);
                    let leftover = matches!(
                        outcome,
                        stop::TerminateOutcome::StillAlive
                            | stop::TerminateOutcome::SkippedMismatch
                    )
                    .then_some(child);
                    return (leftover, outcome);
                }
                let outcome = stop::terminate_verified_pid(expected_pid, graceful, || {
                    stop::process_matches_server(
                        expected_pid,
                        expected_bin.as_deref(),
                        proc::server_file_name(),
                    )
                });
                return (Some(child), outcome);
            }
            let outcome = stop::terminate_verified_pid(expected_pid, graceful, || {
                stop::process_matches_server(
                    expected_pid,
                    expected_bin.as_deref(),
                    proc::server_file_name(),
                )
            });
            (None, outcome)
        })
        .await
        .map_err(|err| format!("停止旧版内嵌 Hub 失败: {err}"))?;
        if let Some(child) = leftover_child {
            *lock_child(&self.child)? = Some(child);
        }
        match stop_res {
            stop::TerminateOutcome::Stopped | stop::TerminateOutcome::AlreadyExited => {}
            stop::TerminateOutcome::SkippedMismatch => return Ok(false),
            stop::TerminateOutcome::StillAlive => {
                return Err(format!("旧版内嵌 Hub（PID {expected_pid}）未在时限内退出"));
            }
        }
        if !target.is_empty()
            && !proc::wait_port_released(&target, self.port_release_timeout()).await
        {
            return Err(format!("旧版内嵌 Hub 端口（{target}）未在超时内释放"));
        }
        tracing::info!(
            old_pid = expected_pid,
            old_version = ?meta.version,
            new_version = app_version,
            "旧版内嵌 Hub 已空闲，正在切换为当前应用内嵌的新版 Hub"
        );
        self.start_locked().await?;
        Ok(true)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn runtime_summary_identifies_outdated_embedded_busy_and_unknown_activity() {
        let mut s = LocalHubRuntimeSummary {
            running: true,
            pid: Some(1234),
            target: "127.0.0.1:39771".into(),
            version: Some("0.10.4".into()),
            protocol_version: Some(5),
            embedded: true,
            active_sessions: 0,
            active_bg_tasks: 0,
            activity_known: false,
        };
        assert!(!s.is_idle_confirmed(), "活跃状态未知时绝不能判定为空闲");
        s.activity_known = true;
        assert!(s.is_idle_confirmed());
        s.active_sessions = 1;
        s.active_bg_tasks = 2;
        assert_eq!(s.active_work(), 3);
        assert!(!s.is_idle_confirmed());
        assert!(s.is_outdated_embedded("0.10.5"));
        assert!(!s.is_outdated_embedded("0.10.4"));
        assert!(!s.is_outdated_embedded("0.10.3"));

        // 外部独立 Hub 绝不标记为待自动切新。
        s.embedded = false;
        assert!(!s.is_outdated_embedded("0.10.5"));
    }

    #[tokio::test]
    async fn read_activity_returns_none_when_missing_corrupt_or_pid_mismatch() {
        let tmp = tempfile::tempdir().expect("tempdir");
        assert_eq!(proc::read_activity(tmp.path(), 100).await, None);

        let runtime = tmp.path().join("runtime");
        std::fs::create_dir_all(&runtime).expect("mkdir");
        std::fs::write(runtime.join("activity.json"), "{broken").expect("write");
        assert_eq!(proc::read_activity(tmp.path(), 100).await, None);

        std::fs::write(
            runtime.join("activity.json"),
            r#"{"pid":100,"active_sessions":2,"active_bg_tasks":3}"#,
        )
        .expect("write");

        let matched = proc::read_activity(tmp.path(), 100)
            .await
            .expect("matching pid should return Some");
        assert_eq!(matched.active_sessions, 2);
        assert_eq!(matched.active_bg_tasks, 3);

        // PID 不一致的旧残留必须返回 None，由调用方保守视作忙碌。
        assert_eq!(proc::read_activity(tmp.path(), 999).await, None);
    }

    #[test]
    fn proc_locks_parser_matches_only_active_flock_entries() {
        let sample = "\
1: FLOCK  ADVISORY  WRITE 12345 08:01:987654 0 EOF\n\
2: -> FLOCK  ADVISORY  WRITE 12346 08:01:111111 0 EOF\n\
3: POSIX  ADVISORY  WRITE 12347 08:01:222222 0 EOF\n";
        assert!(proc_locks_has_flock(sample, "08:01:987654"));
        assert!(!proc_locks_has_flock(sample, "08:01:111111"));
        assert!(!proc_locks_has_flock(sample, "08:01:222222"));
        assert_eq!(split_linux_dev(0x0801), (8, 1));
        // major >= 4096 时高 32 位不得污染 minor。
        assert_eq!(
            split_linux_dev(0x0000_1000_1232_3445),
            (0x1234, 0x0001_2345)
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn is_hub_lock_held_fails_closed_on_symlink_and_inode_mismatch() -> Result<(), String> {
        let dir = tempfile::tempdir().map_err(|e| e.to_string())?;
        let target = dir.path().join("target.lock");
        let other = dir.path().join("other.lock");
        std::fs::write(&target, b"").map_err(|e| e.to_string())?;
        std::fs::write(&other, b"").map_err(|e| e.to_string())?;
        let target_meta = std::fs::symlink_metadata(&target).map_err(|e| e.to_string())?;
        let other_meta = std::fs::symlink_metadata(&other).map_err(|e| e.to_string())?;
        assert!(verify_same_regular_lock_file(&target_meta, &target_meta).is_ok());
        assert!(
            verify_same_regular_lock_file(&target_meta, &other_meta)
                .is_err_and(|err| err.contains("被替换"))
        );

        std::os::unix::fs::symlink(&target, dir.path().join(HUB_LOCK_FILE))
            .map_err(|e| e.to_string())?;
        assert!(is_hub_lock_held(dir.path()).await.is_err());
        Ok(())
    }
}
