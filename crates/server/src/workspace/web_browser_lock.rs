//! 隔离浏览器 `SingletonLock` 孤儿进程与残留锁文件自愈：
//! 仅当锁指向已死亡进程，或严格核实为同 `browser-profile` 目录下的无头隔离浏览器主进程时才执行清理，
//! 绝不误伤用户日常 Chrome 或无关进程。

use std::path::Path;

#[cfg(unix)]
use std::process::Stdio;
#[cfg(unix)]
use std::time::Duration;

#[cfg(unix)]
use mesh_execution::ProcessSignal;
#[cfg(unix)]
use tokio::process::Command;

#[cfg(unix)]
use crate::workspace::web_browser::request_browser_close;

/// Chromium `RESULT_CODE_PROFILE_IN_USE`：配置目录被另一进程或残留 `SingletonLock` 占用。
pub(super) const CHROMIUM_PROFILE_IN_USE_CODE: i32 = 21;

/// 旧版 Chromium 标签会话恢复文件名（新版集中在 `Default/Sessions/` 目录）。
const LEGACY_SESSION_FILES: [&str; 4] = [
    "Current Session",
    "Current Tabs",
    "Last Session",
    "Last Tabs",
];

#[cfg(unix)]
const PS_TIMEOUT: Duration = Duration::from_secs(2);
#[cfg(unix)]
const TERM_WAIT: Duration = Duration::from_millis(2500);
#[cfg(unix)]
const KILL_WAIT: Duration = Duration::from_secs(1);
#[cfg(unix)]
const POLL_STEP: Duration = Duration::from_millis(80);
#[cfg(unix)]
const SINGLETON_FILES: [&str; 3] = ["SingletonLock", "SingletonCookie", "SingletonSocket"];

/// 从 Chromium `SingletonLock` 软链目标（`<hostname>-<pid>`）提取有效进程号（拒绝 0/1）。
#[cfg(any(unix, test))]
fn parse_singleton_lock_pid(target: &str) -> Option<u32> {
    let (host, pid_str) = target.trim().rsplit_once('-')?;
    if host.is_empty() || pid_str.is_empty() || !pid_str.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    let pid: u32 = pid_str.parse().ok()?;
    (pid > 1).then_some(pid)
}

/// 校验命令行是否显式指向当前 `profile_dir`（精确边界匹配，杜绝 `browser-profile-2` 前缀碰撞）。
#[cfg(any(unix, test))]
fn uses_profile_dir(cmdline: &str, profile_dir: &Path, canon_dir: Option<&Path>) -> bool {
    let matches_dir = |dir: &Path| -> bool {
        let needle = format!("--user-data-dir={}", dir.to_string_lossy());
        cmdline.match_indices(&needle).any(|(start, _)| {
            let before_ok =
                start == 0 || cmdline[..start].ends_with(|c: char| c.is_ascii_whitespace());
            let end = start + needle.len();
            let after_ok = end == cmdline.len()
                || cmdline[end..].starts_with(|c: char| c.is_ascii_whitespace());
            before_ok && after_ok
        })
    };
    matches_dir(profile_dir) || canon_dir.is_some_and(matches_dir)
}

/// 精确核实命令行属于「托管隔离模式（无头或本机回环调试） + 指向同一 `profile_dir` + 非子 Helper 进程」的主进程。
#[cfg(any(unix, test))]
fn is_owned_managed_browser(cmdline: &str, profile_dir: &Path, canon_dir: Option<&Path>) -> bool {
    let has_headless = cmdline
        .split_whitespace()
        .any(|tok| tok == "--headless" || tok.starts_with("--headless="));
    let has_loopback_cdp = cmdline
        .split_whitespace()
        .any(|tok| tok == "--remote-debugging-address=127.0.0.1")
        && parse_debug_port(cmdline).is_some();
    if !has_headless && !has_loopback_cdp {
        return false;
    }
    if cmdline
        .split_whitespace()
        .any(|tok| tok.starts_with("--type="))
    {
        return false;
    }
    uses_profile_dir(cmdline, profile_dir, canon_dir)
}

/// 从命令行提取 `--remote-debugging-port=<port>`，用于优先走 CDP 优雅关闭。
#[cfg(any(unix, test))]
fn parse_debug_port(cmdline: &str) -> Option<u16> {
    cmdline.split_whitespace().find_map(|tok| {
        let port: u16 = tok.strip_prefix("--remote-debugging-port=")?.parse().ok()?;
        (port > 0).then_some(port)
    })
}

/// 尝试自愈被旧版孤儿无头浏览器或残留 `Singleton*` 锁占用的配置目录；返回是否已清理并值得重试。
#[cfg(unix)]
pub(super) async fn reclaim_stale_profile_lock(profile_dir: &Path) -> bool {
    let lock_path = profile_dir.join("SingletonLock");
    let target = match tokio::fs::read_link(&lock_path).await {
        Ok(path) => path.to_string_lossy().into_owned(),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
            return remove_singleton_files(profile_dir).await;
        }
        Err(err) => {
            tracing::warn!(
                profile = %profile_dir.display(),
                "读取浏览器 SingletonLock 失败，拒绝自动清理: {err}"
            );
            return false;
        }
    };
    let Some(pid) = parse_singleton_lock_pid(&target) else {
        tracing::warn!(
            target = %target,
            "无法解析浏览器 SingletonLock 进程号，跳过自动清理"
        );
        return false;
    };

    let initial_identity = mesh_execution::process_identity(pid).await;
    if initial_identity.is_none() {
        // 明确确认锁指向的进程已退出，才安全清除陈旧锁文件。
        tracing::info!(pid, profile = %profile_dir.display(), "清理已退出孤儿浏览器残留 SingletonLock");
        return remove_singleton_files(profile_dir).await;
    }

    let Some(cmdline) = read_process_cmdline(pid).await else {
        // 进程仍存在但读取命令行失败（超时或 ps 不可用），严禁误删锁文件。
        tracing::warn!(
            pid,
            profile = %profile_dir.display(),
            "无法核实存活进程命令行，拒绝清理 SingletonLock"
        );
        return false;
    };

    let canon_dir = tokio::fs::canonicalize(profile_dir).await.ok();
    if !uses_profile_dir(&cmdline, profile_dir, canon_dir.as_deref()) {
        // 已确认存活 PID 属于未占用当前 profile_dir 的无关复用进程：不发任何信号，但直接清理残留锁文件避免永久 exit 21。
        tracing::info!(
            pid,
            profile = %profile_dir.display(),
            "SingletonLock 指向无关复用进程，不发信号并直接清理陈旧 Singleton 锁文件"
        );
        return remove_singleton_files(profile_dir).await;
    }
    if !is_owned_managed_browser(&cmdline, profile_dir, canon_dir.as_deref()) {
        tracing::warn!(
            pid,
            profile = %profile_dir.display(),
            "SingletonLock 指向正占用当前配置目录的非托管浏览器进程，拒绝自动终止或删锁"
        );
        return false;
    }

    tracing::warn!(
        pid,
        profile = %profile_dir.display(),
        "发现旧版孤儿隔离浏览器占用配置目录，正在优雅回收"
    );
    if let Some(port) = parse_debug_port(&cmdline) {
        request_browser_close(port).await;
        if wait_process_exit(pid, initial_identity.as_ref(), Duration::from_millis(1200)).await {
            let _ = remove_singleton_files(profile_dir).await;
            return true;
        }
    }

    if mesh_execution::process_identity(pid).await != initial_identity {
        return false;
    }
    let _ = mesh_execution::kill_pid(pid, ProcessSignal::Term);
    if !wait_process_exit(pid, initial_identity.as_ref(), TERM_WAIT).await {
        if mesh_execution::process_identity(pid).await != initial_identity {
            return false;
        }
        let _ = mesh_execution::kill_pid(pid, ProcessSignal::Kill);
        if !wait_process_exit(pid, initial_identity.as_ref(), KILL_WAIT).await {
            tracing::warn!(pid, "等待孤儿隔离浏览器退出超时");
            return false;
        }
    }
    let _ = remove_singleton_files(profile_dir).await;
    true
}

#[cfg(not(unix))]
pub(super) async fn reclaim_stale_profile_lock(_profile_dir: &Path) -> bool {
    false
}

#[cfg(unix)]
async fn read_process_cmdline(pid: u32) -> Option<String> {
    let mut cmd = Command::new("ps");
    cmd.args(["-ww", "-p", &pid.to_string(), "-o", "args="])
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .kill_on_drop(true);
    let output = tokio::time::timeout(PS_TIMEOUT, cmd.output())
        .await
        .ok()?
        .ok()?;
    if !output.status.success() {
        return None;
    }
    let line = String::from_utf8_lossy(&output.stdout).trim().to_owned();
    (!line.is_empty()).then_some(line)
}

#[cfg(unix)]
async fn process_alive(pid: u32) -> bool {
    mesh_execution::process_identity(pid).await.is_some()
}

#[cfg(unix)]
async fn wait_process_exit(
    pid: u32,
    expected_identity: Option<&(u32, String)>,
    timeout: Duration,
) -> bool {
    let deadline = tokio::time::Instant::now() + timeout;
    loop {
        let cur = mesh_execution::process_identity(pid).await;
        if cur.is_none() || cur.as_ref() != expected_identity {
            return true;
        }
        if tokio::time::Instant::now() >= deadline {
            return false;
        }
        tokio::time::sleep(POLL_STEP).await;
    }
}

#[cfg(unix)]
async fn remove_singleton_files(profile_dir: &Path) -> bool {
    let mut removed_any = false;
    for name in SINGLETON_FILES {
        let path = profile_dir.join(name);
        if tokio::fs::symlink_metadata(&path).await.is_ok()
            && tokio::fs::remove_file(&path).await.is_ok()
        {
            removed_any = true;
        }
    }
    removed_any
}

/// 判断配置目录 `SingletonLock` 是否正指向仍在存活且确实占用当前 `profile_dir` 的进程，避免运行期误触会话文件。
#[cfg(unix)]
pub(super) async fn has_live_profile_lock(profile_dir: &Path) -> bool {
    let lock_path = profile_dir.join("SingletonLock");
    let Ok(target) = tokio::fs::read_link(&lock_path).await else {
        return false;
    };
    let Some(pid) = parse_singleton_lock_pid(&target.to_string_lossy()) else {
        return false;
    };
    if !process_alive(pid).await {
        return false;
    }
    let Some(cmdline) = read_process_cmdline(pid).await else {
        return true;
    };
    let canon_dir = tokio::fs::canonicalize(profile_dir).await.ok();
    uses_profile_dir(&cmdline, profile_dir, canon_dir.as_deref())
}

#[cfg(not(unix))]
pub(super) async fn has_live_profile_lock(_profile_dir: &Path) -> bool {
    false
}

/// 清理 Chromium 标签恢复快照（`Default/Sessions` 与旧版 `Current/Last Session|Tabs`），
/// 彻底杜绝 macOS/Chromium 重启时恢复历史标签并叠加新 `about:blank` 导致「新标签页」雪球式累积；
/// 严格保留 `Cookies`、`Local Storage`、`IndexedDB`、`Preferences` 等登录态，且绝不跟随符号链接。
pub(super) async fn clear_session_restore_state(profile_dir: &Path) {
    let default_dir = profile_dir.join("Default");
    let Ok(meta) = tokio::fs::symlink_metadata(&default_dir).await else {
        return;
    };
    if !meta.file_type().is_dir() {
        return;
    }
    let sessions_dir = default_dir.join("Sessions");
    if let Ok(smeta) = tokio::fs::symlink_metadata(&sessions_dir).await
        && smeta.file_type().is_dir()
    {
        let _ = tokio::fs::remove_dir_all(&sessions_dir).await;
    }
    for name in LEGACY_SESSION_FILES {
        let path = default_dir.join(name);
        if let Ok(fmeta) = tokio::fs::symlink_metadata(&path).await
            && fmeta.file_type().is_file()
        {
            let _ = tokio::fs::remove_file(&path).await;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_singleton_lock_pid_strictly() {
        assert_eq!(
            parse_singleton_lock_pid("MacBook-Pro-2.local-97962"),
            Some(97962)
        );
        assert_eq!(parse_singleton_lock_pid("host-42"), Some(42));
        assert_eq!(parse_singleton_lock_pid("host-1"), None);
        assert_eq!(parse_singleton_lock_pid("host-0"), None);
        assert_eq!(parse_singleton_lock_pid("-999"), None);
        assert_eq!(parse_singleton_lock_pid("host-abc"), None);
    }

    #[test]
    fn matches_only_owned_managed_root_browser_for_exact_profile_dir() {
        let dir = Path::new("/work/user/my data/.meshagent/v4/browser-profile");
        let canon = Path::new("/private/work/user/my data/.meshagent/v4/browser-profile");

        let owned = "/Applications/Google Chrome.app/Contents/MacOS/Google Chrome --headless=new --disable-gpu --remote-debugging-port=9222 --user-data-dir=/work/user/my data/.meshagent/v4/browser-profile --no-first-run";
        assert!(is_owned_managed_browser(owned, dir, Some(canon)));
        assert_eq!(parse_debug_port(owned), Some(9222));

        let owned_headed = "/Applications/Google Chrome for Testing.app/Contents/MacOS/Google Chrome for Testing --remote-debugging-address=127.0.0.1 --remote-debugging-port=51234 --user-data-dir=/work/user/my data/.meshagent/v4/browser-profile --no-first-run";
        assert!(is_owned_managed_browser(owned_headed, dir, Some(canon)));
        assert_eq!(parse_debug_port(owned_headed), Some(51234));

        let owned_canon = "/opt/chromium --headless --user-data-dir=/private/work/user/my data/.meshagent/v4/browser-profile";
        assert!(is_owned_managed_browser(owned_canon, dir, Some(canon)));
        assert_eq!(parse_debug_port(owned_canon), None);

        // 用户日常 GUI Chrome（无 --headless 且无本机回环 CDP 调试参数）绝不能匹配。
        let gui_chrome = "/Applications/Google Chrome.app/Contents/MacOS/Google Chrome --user-data-dir=/work/user/my data/.meshagent/v4/browser-profile";
        assert!(!is_owned_managed_browser(gui_chrome, dir, Some(canon)));

        // 子渲染进程（带 --type=renderer）绝不能当作主进程。
        let renderer = "/Applications/Google Chrome Helper --type=renderer --headless=new --user-data-dir=/work/user/my data/.meshagent/v4/browser-profile";
        assert!(!is_owned_managed_browser(renderer, dir, Some(canon)));

        // 目录前缀碰撞（browser-profile-2）绝不能误匹配。
        let sibling = "/opt/chromium --headless=new --user-data-dir=/work/user/my data/.meshagent/v4/browser-profile-2";
        assert!(!is_owned_managed_browser(sibling, dir, Some(canon)));
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn reclaims_stale_singleton_symlinks_when_pid_is_dead()
    -> Result<(), Box<dyn std::error::Error>> {
        let dir = std::env::temp_dir().join(format!("mesh-lock-test-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir)?;
        std::os::unix::fs::symlink("localhost-99999999", dir.join("SingletonLock"))?;
        std::os::unix::fs::symlink("cookie", dir.join("SingletonCookie"))?;
        std::os::unix::fs::symlink("/tmp/missing.sock", dir.join("SingletonSocket"))?;

        assert!(reclaim_stale_profile_lock(&dir).await);
        assert!(std::fs::symlink_metadata(dir.join("SingletonLock")).is_err());
        assert!(std::fs::symlink_metadata(dir.join("SingletonCookie")).is_err());
        assert!(std::fs::symlink_metadata(dir.join("SingletonSocket")).is_err());

        let _ = std::fs::remove_dir_all(&dir);
        Ok(())
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn reclaims_stale_files_without_signaling_reused_unrelated_pid_and_protects_occupying_non_managed_proc()
    -> Result<(), Box<dyn std::error::Error>> {
        // 1) PID 被无关进程（本测试进程自身，未携带 --user-data-dir=<dir>）复用：不发信号，直接清理残留 Singleton* 文件。
        let dir = std::env::temp_dir().join(format!("mesh-lock-live-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir)?;
        let my_pid = std::process::id();
        std::os::unix::fs::symlink(format!("localhost-{my_pid}"), dir.join("SingletonLock"))?;
        std::os::unix::fs::symlink("cookie", dir.join("SingletonCookie"))?;
        std::os::unix::fs::symlink("/tmp/stale.sock", dir.join("SingletonSocket"))?;

        assert!(!has_live_profile_lock(&dir).await);
        assert!(reclaim_stale_profile_lock(&dir).await);
        assert!(std::fs::symlink_metadata(dir.join("SingletonLock")).is_err());
        assert!(std::fs::symlink_metadata(dir.join("SingletonCookie")).is_err());
        assert!(std::fs::symlink_metadata(dir.join("SingletonSocket")).is_err());

        // 2) 存活的非托管进程显式占用了当前 --user-data-dir=<dir>：既不发终止信号，也不误删锁文件。
        let occupied =
            std::env::temp_dir().join(format!("mesh-lock-occupied-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&occupied)?;
        let user_data_arg = format!("--user-data-dir={}", occupied.display());
        let mut child = tokio::process::Command::new("/bin/sh")
            .args(["-c", "/bin/sleep 60; :", "chrome-gui", &user_data_arg])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .kill_on_drop(true)
            .spawn()?;
        let child_pid = child.id().ok_or("missing child pid")?;
        std::os::unix::fs::symlink(
            format!("localhost-{child_pid}"),
            occupied.join("SingletonLock"),
        )?;

        assert!(has_live_profile_lock(&occupied).await);
        assert!(!reclaim_stale_profile_lock(&occupied).await);
        assert!(std::fs::symlink_metadata(occupied.join("SingletonLock")).is_ok());
        assert!(child.try_wait()?.is_none(), "非托管占用进程不得被终止");

        let _ = child.kill().await;
        let _ = std::fs::remove_dir_all(&dir);
        let _ = std::fs::remove_dir_all(&occupied);
        Ok(())
    }

    #[tokio::test]
    async fn clears_chromium_session_restore_without_touching_cookies_or_symlinks()
    -> Result<(), Box<dyn std::error::Error>> {
        let dir =
            std::env::temp_dir().join(format!("mesh-sessions-clean-{}", uuid::Uuid::new_v4()));
        let default_dir = dir.join("Default");
        let sessions_dir = default_dir.join("Sessions");
        std::fs::create_dir_all(&sessions_dir)?;
        std::fs::write(sessions_dir.join("Session_1"), b"tabs")?;
        std::fs::write(sessions_dir.join("Tabs_1"), b"tabs")?;
        for name in LEGACY_SESSION_FILES {
            std::fs::write(default_dir.join(name), b"legacy")?;
        }
        std::fs::write(default_dir.join("Cookies"), b"login-cookie")?;
        std::fs::write(default_dir.join("Preferences"), b"{}")?;

        clear_session_restore_state(&dir).await;

        assert!(!sessions_dir.exists());
        for name in LEGACY_SESSION_FILES {
            assert!(!default_dir.join(name).exists());
        }
        assert_eq!(std::fs::read(default_dir.join("Cookies"))?, b"login-cookie");
        assert_eq!(std::fs::read(default_dir.join("Preferences"))?, b"{}");

        #[cfg(unix)]
        {
            let outside = dir.join("outside-target");
            std::fs::create_dir_all(&outside)?;
            std::fs::write(outside.join("keep.txt"), b"keep")?;
            std::os::unix::fs::symlink(&outside, &sessions_dir)?;

            clear_session_restore_state(&dir).await;

            assert!(outside.join("keep.txt").is_file());
        }

        let _ = std::fs::remove_dir_all(&dir);
        Ok(())
    }
}
