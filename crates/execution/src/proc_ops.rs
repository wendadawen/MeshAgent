//! 统一进程身份核验、信号终止与带超时的 UTC 进程快照查询，供进程树与后台任务复用。

use std::collections::HashSet;
use std::io;
#[cfg(unix)]
use std::time::Duration;

/// 进程快照与身份查询超时上限。
#[cfg(unix)]
const SNAPSHOT_TIMEOUT: Duration = Duration::from_secs(1);

/// 跨平台进程信号类型（屏蔽底层平台信号差异）。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ProcessSignal {
    /// 优雅终止（Unix SIGTERM）。
    Term,
    /// 强制终止（Unix SIGKILL）。
    Kill,
}

/// 单条操作系统进程快照（含父子关系、进程组、UTC 启动时间与资源占用）。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ProcessSnapshot {
    pub pid: u32,
    pub ppid: u32,
    pub pgid: u32,
    pub started: String,
    pub cpu_tenths: u32,
    pub memory_bytes: u64,
    pub elapsed: String,
    pub command: String,
}

/// 单条轻量进程记录（仅含 PID、PPID、PGID、僵尸标记与归一化 UTC 启动时间，供进程树与安全强杀共用）。
#[cfg(any(unix, test))]
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct ProcessRecord {
    pub pid: u32,
    pub ppid: u32,
    pub pgid: u32,
    pub zombie: bool,
    pub started: String,
}

/// 校验目标 PID 是否属于合法用户态进程范围（拒绝 0/1 与超出有符号 `pid_t` 上限的值）。
pub(crate) fn is_valid_user_pid(pid: u32) -> bool {
    pid > 1 && pid <= i32::MAX as u32
}

/// 同步向独立进程组发送 SIGKILL，供 `Drop` 等同步路径无 `.await` 兜底回收。
pub fn kill_process_group_now(pid: u32) {
    let _ = kill_group(pid, ProcessSignal::Kill);
}

/// 向单个进程发送信号（拒绝 PID <= 1 或超出平台有符号整数范围的 PID）。
pub fn kill_pid(pid: u32, signal: ProcessSignal) -> io::Result<()> {
    let raw = validate_pid(pid)?;
    #[cfg(unix)]
    {
        use nix::{sys::signal::kill, unistd::Pid};
        kill(Pid::from_raw(raw), to_nix_signal(signal))
            .map_err(|err| io::Error::from_raw_os_error(err as i32))
    }
    #[cfg(not(unix))]
    {
        let _ = (raw, signal);
        Err(io::Error::new(
            io::ErrorKind::Unsupported,
            "当前平台暂不支持进程信号终止",
        ))
    }
}

/// 向整个进程组发送信号（拒绝 PGID <= 1 或超出平台有符号整数范围的 PGID）。
pub fn kill_group(pgid: u32, signal: ProcessSignal) -> io::Result<()> {
    let raw = validate_pid(pgid)?;
    #[cfg(unix)]
    {
        use nix::{sys::signal::killpg, unistd::Pid};
        killpg(Pid::from_raw(raw), to_nix_signal(signal))
            .map_err(|err| io::Error::from_raw_os_error(err as i32))
    }
    #[cfg(not(unix))]
    {
        let _ = (raw, signal);
        Err(io::Error::new(
            io::ErrorKind::Unsupported,
            "当前平台暂不支持进程组信号终止",
        ))
    }
}

/// 身份查询与进程树采样使用同一时间基准，超时后由 Tokio 回收 ps。
#[cfg(unix)]
pub(crate) async fn query_ps(args: &[&str]) -> Option<String> {
    let mut ps = tokio::process::Command::new("/bin/ps");
    ps.env("LC_ALL", "C")
        .env("TZ", "UTC")
        .args(args)
        .stdin(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .kill_on_drop(true);
    let output = tokio::time::timeout(SNAPSHOT_TIMEOUT, ps.output())
        .await
        .ok()?
        .ok()?;
    output
        .status
        .success()
        .then(|| String::from_utf8_lossy(&output.stdout).into_owned())
}

/// 查询单个进程的进程组、僵尸标记与 UTC 启动标识（供安全终止核验僵尸组长身份复用）。
#[cfg(unix)]
pub(crate) async fn process_identity_raw(pid: u32) -> Option<(u32, bool, String)> {
    validate_pid(pid).ok()?;
    parse_single_identity_record(
        &query_ps(&["-o", "pgid=,stat=,lstart=", "-p", &pid.to_string()]).await?,
    )
}

/// 查询单个进程的进程组与 UTC 启动标识（自动过滤 `stat=Z` 僵尸进程，避免误判已退出进程仍存活）。
pub async fn process_identity(pid: u32) -> Option<(u32, String)> {
    validate_pid(pid).ok()?;
    #[cfg(unix)]
    {
        let (pgid, zombie, started) = process_identity_raw(pid).await?;
        (!zombie).then_some((pgid, started))
    }
    #[cfg(not(unix))]
    {
        None
    }
}

/// 读取独立进程组组长 `pid` 的启动标识（固定 `LC_ALL=C` + `TZ=UTC`，仅当 `pgid == pid` 时返回）。
pub async fn start_identity(pid: u32) -> Option<String> {
    let (pgid, started) = process_identity(pid).await?;
    (pgid == pid).then_some(started)
}

/// 核对 `pid` 是否仍为同一起点创建的独立进程组组长；进程已退出或 PID 复用时返回 `false`。
pub async fn is_same_group(pid: u32, expected_start: &str) -> bool {
    start_identity(pid).await.as_deref() == Some(expected_start)
}

/// 获取全机进程快照（固定 `LC_ALL=C` + `TZ=UTC`，带 1s 超时与 `kill_on_drop`）。
pub async fn snapshot_processes() -> Option<Vec<ProcessSnapshot>> {
    #[cfg(unix)]
    {
        let text = query_ps(&[
            "-ww",
            "-eo",
            "pid=,ppid=,pgid=,%cpu=,rss=,etime=,lstart=,command=",
        ])
        .await?;
        Some(parse_process_snapshot(&text))
    }
    #[cfg(not(unix))]
    {
        None
    }
}

/// 获取轻量全机进程记录（含 `stat=` 以识别僵尸状态，固定 `LC_ALL=C` + `TZ=UTC`）。
#[cfg(unix)]
pub(crate) async fn snapshot_process_records() -> Option<Vec<ProcessRecord>> {
    let text = query_ps(&["-eo", "pid=,ppid=,pgid=,stat=,lstart="]).await?;
    Some(parse_process_records_with_stat(&text))
}

/// 解析 `ps -eo pid=,ppid=,pgid=,stat=,lstart=` 输出。
#[cfg(any(unix, test))]
pub(crate) fn parse_process_records_with_stat(raw: &str) -> Vec<ProcessRecord> {
    raw.lines()
        .filter_map(|line| parse_record_line(line, true))
        .collect()
}

/// 解析 `ps -eo pid=,ppid=,pgid=,lstart=`（不含 `stat` 列）输出。
#[cfg(test)]
pub(crate) fn parse_process_records(raw: &str) -> Vec<ProcessRecord> {
    raw.lines()
        .filter_map(|line| parse_record_line(line, false))
        .collect()
}

/// 收集指定进程及其全部祖先 PID（含自身），用于防御异常快照中的父链闭环误伤宿主进程。
pub fn collect_ancestors(start_pid: u32, parent_of: impl Fn(u32) -> Option<u32>) -> HashSet<u32> {
    let mut protected = HashSet::from([start_pid]);
    let mut cur = start_pid;
    while let Some(ppid) = parent_of(cur) {
        if ppid <= 1 || !protected.insert(ppid) {
            break;
        }
        cur = ppid;
    }
    protected
}

/// 计算指定进程在当前快照中的祖先深度（带环保护），供进程树回收与定点强杀自顶向下排序共用。
#[cfg(any(unix, test))]
pub(crate) fn process_depth(pid: u32, parent_of: impl Fn(u32) -> Option<u32>) -> usize {
    let mut depth = 0;
    let mut cur = pid;
    let mut seen = HashSet::new();
    while seen.insert(cur) {
        let Some(ppid) = parent_of(cur) else {
            break;
        };
        if ppid <= 1 {
            break;
        }
        depth += 1;
        cur = ppid;
    }
    depth
}

fn validate_pid(pid: u32) -> io::Result<i32> {
    if !is_valid_user_pid(pid) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("非法的目标 PID: {pid}"),
        ));
    }
    Ok(pid as i32)
}

#[cfg(unix)]
fn to_nix_signal(signal: ProcessSignal) -> nix::sys::signal::Signal {
    match signal {
        ProcessSignal::Term => nix::sys::signal::Signal::SIGTERM,
        ProcessSignal::Kill => nix::sys::signal::Signal::SIGKILL,
    }
}

/// 统一归一化 `ps` `lstart` 空白分隔词为单空格字符串（单一真源，避免跨模块漂移）。
pub(crate) fn normalize_lstart<'a>(tokens: impl IntoIterator<Item = &'a str>) -> Option<String> {
    let mut out = String::new();
    for token in tokens {
        if token.is_empty() {
            continue;
        }
        if !out.is_empty() {
            out.push(' ');
        }
        out.push_str(token);
    }
    (!out.is_empty()).then_some(out)
}

#[cfg(any(unix, test))]
fn is_zombie_stat(stat: &str) -> bool {
    stat.starts_with('Z')
}

#[cfg(any(unix, test))]
fn parse_record_line(line: &str, has_stat: bool) -> Option<ProcessRecord> {
    let mut fields = line.split_ascii_whitespace();
    let pid: u32 = fields.next()?.parse().ok()?;
    if !is_valid_user_pid(pid) {
        return None;
    }
    let ppid: u32 = fields.next()?.parse().ok()?;
    let pgid: u32 = fields.next()?.parse().ok()?;
    let zombie = if has_stat {
        is_zombie_stat(fields.next()?)
    } else {
        false
    };
    let started = normalize_lstart(fields)?;
    Some(ProcessRecord {
        pid,
        ppid,
        pgid,
        zombie,
        started,
    })
}

/// 解析 `ps -o pgid=,stat=,lstart=` 单行输出为 `(pgid, zombie, normalized_lstart)`。
#[cfg(any(unix, test))]
pub(crate) fn parse_single_identity_record(text: &str) -> Option<(u32, bool, String)> {
    let line = text.lines().find(|l| !l.trim().is_empty())?;
    let mut parts = line.split_ascii_whitespace();
    let pgid: u32 = parts.next()?.parse().ok()?;
    let stat = parts.next()?;
    let zombie = is_zombie_stat(stat);
    let started = normalize_lstart(parts)?;
    Some((pgid, zombie, started))
}

/// 解析 `ps -o pgid=,stat=,lstart=` 单行输出为 `(pgid, normalized_lstart)`；僵尸进程（`stat` 以 `Z` 开头）返回 `None`。
#[cfg(test)]
fn parse_single_identity_with_stat(text: &str) -> Option<(u32, String)> {
    let (pgid, zombie, started) = parse_single_identity_record(text)?;
    (!zombie).then_some((pgid, started))
}

/// 解析 `ps -ww -eo pid=,ppid=,pgid=,%cpu=,rss=,etime=,lstart=,command=` 输出。
/// 在 `LC_ALL=C` + `TZ=UTC` 下 `lstart` 固定为 5 个空白分隔词（如 `Mon Dec 14 19:32:17 2026`）。
pub fn parse_process_snapshot(stdout: &str) -> Vec<ProcessSnapshot> {
    let mut out = Vec::new();
    for line in stdout.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        // 前 6 列：pid, ppid, pgid, %cpu, rss, etime；接着 5 词 lstart；剩余为完整 command。
        let fields = split_first_n(trimmed, 12);
        if fields.len() < 12 {
            continue;
        }
        let Ok(pid) = fields[0].parse::<u32>() else {
            continue;
        };
        if pid == 0 {
            continue;
        }
        let Ok(ppid) = fields[1].parse::<u32>() else {
            continue;
        };
        let Ok(pgid) = fields[2].parse::<u32>() else {
            continue;
        };
        let cpu_tenths = fields[3]
            .parse::<f64>()
            .ok()
            .map(|v| (v.max(0.0) * 10.0).round() as u32)
            .unwrap_or(0);
        let rss_kib = fields[4].parse::<u64>().unwrap_or(0);
        let elapsed = fields[5].to_owned();
        let Some(started) = normalize_lstart(fields[6..11].iter().copied()) else {
            continue;
        };
        let command = fields[11].to_owned();
        out.push(ProcessSnapshot {
            pid,
            ppid,
            pgid,
            started,
            cpu_tenths,
            memory_bytes: rss_kib.saturating_mul(1024),
            elapsed,
            command,
        });
    }
    out
}

fn split_first_n(mut s: &str, count: usize) -> Vec<&str> {
    let mut out = Vec::with_capacity(count);
    for idx in 0..count {
        s = s.trim_start();
        if s.is_empty() {
            break;
        }
        if idx + 1 == count {
            out.push(s);
            break;
        }
        match s.find(|c: char| c.is_ascii_whitespace()) {
            Some(pos) => {
                out.push(&s[..pos]);
                s = &s[pos..];
            }
            None => {
                out.push(s);
                break;
            }
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_single_identity_normalizes_whitespace_and_filters_zombies() {
        let out = "  4242 S+   Mon Dec  5 19:32:17 2026\n";
        assert_eq!(
            parse_single_identity_with_stat(out),
            Some((4242, "Mon Dec 5 19:32:17 2026".to_owned()))
        );
        for zombie in [
            "4242 Z    Mon Dec  5 19:32:17 2026\n",
            "4242 Z+   Mon Dec  5 19:32:17 2026\n",
            "4242 Zs   Mon Dec  5 19:32:17 2026\n",
        ] {
            assert_eq!(parse_single_identity_with_stat(zombie), None);
        }
        assert_eq!(parse_single_identity_with_stat(""), None);
        assert_eq!(parse_single_identity_with_stat("4242 S\n"), None);
    }

    #[test]
    fn parse_process_snapshot_preserves_lstart_and_spaces_in_command() {
        let sample = "  1234     1  1234   1.5  20480  02:15 Sat Dec  5 13:34:05 2026   node /Users/me/My App/server.js --port 3000\n  1235  1234  1234  12.4   4096  00:10 Sat Dec  5 13:35:00 2026 cargo test --lib\n";
        let parsed = parse_process_snapshot(sample);
        assert_eq!(parsed.len(), 2);
        assert_eq!(parsed[0].pid, 1234);
        assert_eq!(parsed[0].ppid, 1);
        assert_eq!(parsed[0].pgid, 1234);
        assert_eq!(parsed[0].cpu_tenths, 15);
        assert_eq!(parsed[0].memory_bytes, 20480 * 1024);
        assert_eq!(parsed[0].elapsed, "02:15");
        assert_eq!(parsed[0].started, "Sat Dec 5 13:34:05 2026");
        assert_eq!(
            parsed[0].command,
            "node /Users/me/My App/server.js --port 3000"
        );
        assert_eq!(parsed[1].pid, 1235);
        assert_eq!(parsed[1].ppid, 1234);
        assert_eq!(parsed[1].started, "Sat Dec 5 13:35:00 2026");
    }

    #[test]
    fn reject_system_and_overflow_pids_for_signals() {
        assert!(kill_pid(0, ProcessSignal::Term).is_err());
        assert!(kill_pid(1, ProcessSignal::Term).is_err());
        assert!(kill_group(0, ProcessSignal::Kill).is_err());
        assert!(kill_group(1, ProcessSignal::Kill).is_err());
        assert!(kill_pid(u32::MAX, ProcessSignal::Term).is_err());
        assert!(kill_group(u32::MAX, ProcessSignal::Kill).is_err());
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn process_identity_and_is_same_group_return_empty_for_unreaped_zombie()
    -> Result<(), String> {
        use std::path::Path;
        use std::process::Stdio;
        use std::time::Duration;

        // 拉起独立进程组子进程并立即退出但不 wait，制造真实未回收僵尸态。
        let mut child = crate::agent_command(Path::new("/bin/sh"), Path::new("."))
            .args(["-c", "exit 0"])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .map_err(|e| format!("启动僵尸测试子进程失败: {e}"))?;
        let pid = child.id().ok_or("缺少测试子进程 PID")?;

        // 等待内核将子进程切换为 Z 僵尸态（不调用 child.wait() 保持未回收）。
        let became_zombie = tokio::time::timeout(Duration::from_secs(2), async {
            loop {
                let raw = query_ps(&["-o", "stat=", "-p", &pid.to_string()]).await;
                if raw.as_deref().is_some_and(|s| is_zombie_stat(s.trim())) {
                    break;
                }
                tokio::task::yield_now().await;
            }
        })
        .await;
        assert!(became_zombie.is_ok(), "等待子进程进入僵尸态超时");

        assert_eq!(process_identity(pid).await, None);
        assert_eq!(start_identity(pid).await, None);
        assert!(!is_same_group(pid, "any-start").await);

        let _ = child.wait().await;
        Ok(())
    }

    #[test]
    fn single_and_full_snapshots_share_identity() {
        let raw = "4242 42 4242 1.0 4096 01:00 Mon Dec  5 19:32:17 2026 tool";
        let all = parse_process_snapshot(raw);
        let records = parse_process_records_with_stat(
            "  1     0    1 Ss  Mon Dec  5 19:30:00 2026\n\
              4242   42 4242 S+  Mon Dec  5 19:32:17 2026\n\
              4243 4242 4242 Z+  Mon Dec  5 19:32:18 2026\n",
        );
        assert_eq!(records.len(), 2);
        assert_eq!(records[0].pid, 4242);
        assert!(!records[0].zombie);
        assert_eq!(records[0].started, all[0].started);
        assert_eq!(records[1].pid, 4243);
        assert!(records[1].zombie);
        assert_eq!(
            parse_single_identity_with_stat("4242 S+ Mon Dec 5 19:32:17 2026"),
            Some((all[0].pgid, all[0].started.clone()))
        );
        assert_eq!(
            collect_ancestors(4, |pid| Some(if pid == 4 { 3 } else { 4 })),
            HashSet::from([3, 4])
        );
        assert_eq!(
            process_depth(4, |pid| match pid {
                4 => Some(3),
                3 => Some(2),
                2 => Some(1),
                _ => None,
            }),
            2
        );
    }
}
