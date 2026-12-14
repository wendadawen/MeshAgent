//! 后台命令的进程组身份：落盘 pid 与进程启动标识，重启后仅在身份一致时回收残留进程组。

use std::time::Duration;

/// 命令外部进程的探测与清理时限。
const PROBE_TIMEOUT: Duration = Duration::from_secs(2);

/// 读取 `pid` 的启动标识（`ps` 的 `lstart`）；仅当它仍是自己进程组的组长时返回。
/// 无法探测（进程已退出、非 Unix、`ps` 不可用）时返回 `None`，调用方按“无法核实”处理。
pub(super) async fn start_identity(pid: u32) -> Option<String> {
    #[cfg(unix)]
    {
        let mut ps = tokio::process::Command::new("/bin/ps");
        ps.env("LC_ALL", "C")
            .args(["-o", "pgid=,lstart=", "-p", &pid.to_string()])
            .stdin(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .kill_on_drop(true);
        let output = tokio::time::timeout(PROBE_TIMEOUT, ps.output())
            .await
            .ok()?
            .ok()?;
        if !output.status.success() {
            return None;
        }
        parse_identity(&String::from_utf8_lossy(&output.stdout), pid)
    }
    #[cfg(not(unix))]
    {
        let _ = pid;
        None
    }
}

/// 解析 `ps -o pgid=,lstart=` 输出：组长校验通过后返回规整的启动时间文本。
fn parse_identity(text: &str, pid: u32) -> Option<String> {
    let line = text.lines().find(|l| !l.trim().is_empty())?;
    let mut parts = line.split_whitespace();
    let pgid: u32 = parts.next()?.parse().ok()?;
    let start = parts.collect::<Vec<_>>().join(" ");
    (pgid == pid && !start.is_empty()).then_some(start)
}

/// 重启后核对身份：与落盘启动标识一致才视为同一进程组；否则（含已退出、pid 被复用）返回 `false`。
pub(super) async fn is_same_group(pid: u32, expected_start: &str) -> bool {
    start_identity(pid).await.as_deref() == Some(expected_start)
}

/// 向进程组整体发送 SIGKILL；`pid` 为组长（命令以独立进程组启动）。
pub(super) async fn kill_group(pid: Option<u32>) {
    #[cfg(unix)]
    if let Some(group) = pid.filter(|id| *id > 1 && *id <= i32::MAX as u32) {
        let mut kill = tokio::process::Command::new("/bin/kill");
        kill.args(["-KILL", "--", &format!("-{group}")])
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .kill_on_drop(true);
        if !matches!(tokio::time::timeout(PROBE_TIMEOUT, kill.status()).await, Ok(Ok(status)) if status.success())
        {
            tracing::warn!(group, "回收后台命令残留进程组失败或进程组已退出");
        }
    }
    #[cfg(not(unix))]
    let _ = pid;
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_identity_requires_group_leader() {
        let out = "  4242 Mon Dec 14 19:32:17 2026\n";
        assert_eq!(
            parse_identity(out, 4242).as_deref(),
            Some("Mon Dec 14 19:32:17 2026")
        );
        assert_eq!(parse_identity(out, 4243), None, "非组长不得视为同一进程组");
        assert_eq!(parse_identity("", 4242), None);
        assert_eq!(parse_identity("4242\n", 4242), None, "缺少启动时间不可核实");
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn live_group_leader_identity_is_stable_and_mismatch_rejected() {
        use std::os::unix::process::CommandExt;
        let mut child = std::process::Command::new("/bin/sleep");
        child.arg("30").process_group(0);
        let Ok(mut child) = child.spawn() else {
            return;
        };
        let pid = child.id();
        let first = start_identity(pid).await;
        assert!(first.is_some(), "独立进程组组长应可取得启动标识");
        let expected = first.unwrap_or_default();
        assert!(is_same_group(pid, &expected).await);
        assert!(!is_same_group(pid, "Thu Jan  1 00:00:00 1970").await);
        kill_group(Some(pid)).await;
        let _ = child.wait();
        assert!(
            !is_same_group(pid, &expected).await,
            "进程退出后身份核对必须失败"
        );
    }
}
