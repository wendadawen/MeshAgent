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

/// 查询目标用户态 PID 是否仍存在于系统进程表中（Unix 基于 `kill(pid, 0)`，`EPERM` 视为存活）。
pub fn is_process_alive(pid: u32) -> bool {
    let Ok(raw) = validate_pid(pid) else {
        return false;
    };
    #[cfg(unix)]
    {
        use nix::{errno::Errno, sys::signal::kill, unistd::Pid};
        matches!(kill(Pid::from_raw(raw), None), Ok(()) | Err(Errno::EPERM))
    }
    #[cfg(not(unix))]
    {
        let _ = raw;
        false
    }
}

/// 返回当前进程有效用户 ID（Unix `geteuid()`），非 Unix 返回 `None`。
pub fn current_effective_uid() -> Option<u32> {
    #[cfg(unix)]
    {
        Some(nix::unistd::geteuid().as_raw())
    }
    #[cfg(not(unix))]
    {
        None
    }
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

/// 解析 Linux `/proc/<pid>/stat` 原始字节（兼容 `comm` 含空格、括号、换行与非 UTF-8 字节），
/// 提取第 22 列单调启动 tick 作为亚秒级身份标识（`tick:{starttime}`），防同秒 PID 复用。
#[cfg(any(target_os = "linux", test))]
pub(crate) fn parse_linux_proc_stat(raw: &[u8]) -> Option<ProcessRecord> {
    let line = raw.trim_ascii();
    let open = line.iter().position(|&b| b == b'(')?;
    let close = line.iter().rposition(|&b| b == b')')?;
    if close <= open
        || open == 0
        || !line[open - 1].is_ascii_whitespace()
        || close + 1 >= line.len()
        || !line[close + 1].is_ascii_whitespace()
    {
        return None;
    }
    let pid_str = std::str::from_utf8(line[..open].trim_ascii()).ok()?;
    let pid = parse_ascii_u32(pid_str).filter(|&p| is_valid_user_pid(p))?;
    let tail = std::str::from_utf8(&line[close + 1..]).ok()?;
    let mut fields = tail.split_ascii_whitespace();
    let state = fields.next()?;
    if !matches!(
        state,
        "R" | "S" | "D" | "Z" | "T" | "t" | "W" | "X" | "x" | "K" | "P" | "I"
    ) {
        return None;
    }
    let zombie = is_zombie_stat(state);
    let ppid = parse_ascii_u32(fields.next()?).filter(|&p| p <= i32::MAX as u32)?;
    let pgid = parse_ascii_u32(fields.next()?).filter(|&p| p <= i32::MAX as u32)?;
    // 第 3..=5 列已消费；跳过第 6..=21 列（16 项），取第 22 列 starttime。
    let starttime = fields.nth(16).and_then(parse_ascii_u64)?;
    Some(ProcessRecord {
        pid,
        ppid,
        pgid,
        zombie,
        started: format!("tick:{starttime}"),
    })
}

#[cfg(target_os = "linux")]
pub(crate) fn read_linux_proc_stat(pid: u32) -> Option<ProcessRecord> {
    parse_linux_proc_stat(&std::fs::read(format!("/proc/{pid}/stat")).ok()?)
}

#[cfg(target_os = "linux")]
fn read_linux_proc_records() -> Option<Vec<ProcessRecord>> {
    let entries = std::fs::read_dir("/proc").ok()?;
    let mut out = Vec::new();
    for entry in entries.flatten() {
        let name = entry.file_name();
        let Some(pid) = name
            .to_str()
            .and_then(parse_ascii_u32)
            .filter(|&p| is_valid_user_pid(p))
        else {
            continue;
        };
        if let Some(rec) = read_linux_proc_stat(pid) {
            out.push(rec);
        }
    }
    (!out.is_empty()).then_some(out)
}

/// 查询单个进程的进程组、僵尸标记与启动标识（Linux 优先 `/proc/<pid>/stat` 单调 tick，其余回退 `ps lstart=`）。
#[cfg(unix)]
pub(crate) async fn process_identity_raw(pid: u32) -> Option<(u32, bool, String)> {
    validate_pid(pid).ok()?;
    #[cfg(target_os = "linux")]
    if let Some(rec) = read_linux_proc_stat(pid) {
        return Some((rec.pgid, rec.zombie, rec.started));
    }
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

/// 获取全机进程快照（Linux 合并 `/proc/<pid>/stat` 单调 tick 保持与 `process_identity` 一致）。
pub async fn snapshot_processes() -> Option<Vec<ProcessSnapshot>> {
    #[cfg(unix)]
    {
        let text = query_ps(&[
            "-ww",
            "-eo",
            "pid=,ppid=,pgid=,%cpu=,rss=,etime=,lstart=,command=",
        ])
        .await?;
        let snaps = parse_process_snapshot(&text);
        #[cfg(target_os = "linux")]
        let snaps = merge_linux_proc_started(snaps);
        Some(snaps)
    }
    #[cfg(not(unix))]
    {
        None
    }
}

#[cfg(target_os = "linux")]
fn merge_linux_proc_started(snaps: Vec<ProcessSnapshot>) -> Vec<ProcessSnapshot> {
    match read_linux_proc_records() {
        Some(records) => merge_linux_proc_started_from(snaps, &records),
        None => snaps,
    }
}

#[cfg(any(target_os = "linux", test))]
fn merge_linux_proc_started_from(
    mut snaps: Vec<ProcessSnapshot>,
    records: &[ProcessRecord],
) -> Vec<ProcessSnapshot> {
    let by_pid: std::collections::HashMap<u32, &ProcessRecord> =
        records.iter().map(|r| (r.pid, r)).collect();
    for snap in &mut snaps {
        // 核对 ppid 与 pgid 一致，防 `/bin/ps` 与 `/proc/*/stat` 两次采样间 PID 复用混拼元数据。
        if let Some(rec) = by_pid.get(&snap.pid)
            && rec.ppid == snap.ppid
            && rec.pgid == snap.pgid
        {
            snap.started = rec.started.clone();
        }
    }
    snaps
}

/// 获取轻量全机进程记录（Linux 优先读 `/proc` 单调 tick，其余平台回退 `ps`）。
#[cfg(unix)]
pub(crate) async fn snapshot_process_records() -> Option<Vec<ProcessRecord>> {
    #[cfg(target_os = "linux")]
    if let Some(records) = read_linux_proc_records() {
        return Some(records);
    }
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

fn parse_ascii_u32(s: &str) -> Option<u32> {
    (!s.is_empty() && s.bytes().all(|b| b.is_ascii_digit()))
        .then(|| s.parse().ok())
        .flatten()
}

fn parse_ascii_u64(s: &str) -> Option<u64> {
    (!s.is_empty() && s.bytes().all(|b| b.is_ascii_digit()))
        .then(|| s.parse().ok())
        .flatten()
}

fn parse_cpu_tenths(raw: &str) -> Option<u32> {
    if raw.is_empty() || raw.starts_with('+') {
        return None;
    }
    let v: f64 = raw.parse().ok()?;
    if !v.is_finite() || v < 0.0 {
        return None;
    }
    let scaled = (v * 10.0).round();
    if !scaled.is_finite() || scaled > f64::from(u32::MAX) {
        return None;
    }
    Some(scaled as u32)
}

fn is_valid_lstart(tokens: &[&str]) -> bool {
    if tokens.len() != 5 {
        return false;
    }
    let valid_dow = matches!(
        tokens[0],
        "Mon" | "Tue" | "Wed" | "Thu" | "Fri" | "Sat" | "Sun"
    );
    let valid_mon = matches!(
        tokens[1],
        "Jan"
            | "Feb"
            | "Mar"
            | "Apr"
            | "May"
            | "Jun"
            | "Jul"
            | "Aug"
            | "Sep"
            | "Oct"
            | "Nov"
            | "Dec"
    );
    let valid_day = parse_ascii_u32(tokens[2]).is_some_and(|d| (1..=31).contains(&d));
    let time_bytes = tokens[3].as_bytes();
    let valid_time = time_bytes.len() == 8
        && time_bytes[2] == b':'
        && time_bytes[5] == b':'
        && parse_ascii_u32(&tokens[3][0..2]).is_some_and(|h| h <= 23)
        && parse_ascii_u32(&tokens[3][3..5]).is_some_and(|m| m <= 59)
        && parse_ascii_u32(&tokens[3][6..8]).is_some_and(|s| s <= 60);
    let valid_year = tokens[4].len() == 4 && parse_ascii_u32(tokens[4]).is_some();
    valid_dow && valid_mon && valid_day && valid_time && valid_year
}

fn looks_like_signed_number(s: &str) -> bool {
    let digits = s.strip_prefix(['+', '-']).unwrap_or(s);
    !digits.is_empty() && digits.bytes().all(|b| b.is_ascii_digit())
}

fn looks_like_ps_row(trimmed: &str) -> bool {
    let fields = split_first_n(trimmed, 12);
    fields.len() >= 11
        && ((looks_like_signed_number(fields[0])
            && looks_like_signed_number(fields[1])
            && looks_like_signed_number(fields[2]))
            || is_valid_lstart(&fields[6..11]))
}

#[cfg(any(unix, test))]
fn is_zombie_stat(stat: &str) -> bool {
    stat.starts_with(['Z', 'X', 'x'])
}

#[cfg(any(unix, test))]
fn parse_record_line(line: &str, has_stat: bool) -> Option<ProcessRecord> {
    let mut fields = line.split_ascii_whitespace();
    let pid = parse_ascii_u32(fields.next()?)?;
    if !is_valid_user_pid(pid) {
        return None;
    }
    let ppid = parse_ascii_u32(fields.next()?).filter(|&p| p <= i32::MAX as u32)?;
    let pgid = parse_ascii_u32(fields.next()?).filter(|&p| p <= i32::MAX as u32)?;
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
    let line = text.lines().find(|l| !l.trim_ascii().is_empty())?;
    let mut parts = line.split_ascii_whitespace();
    let pgid = parse_ascii_u32(parts.next()?).filter(|&p| p <= i32::MAX as u32)?;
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

/// 解析单条 `ps -ww -eo pid=,ppid=,pgid=,%cpu=,rss=,etime=,lstart=,command=` 行。
fn parse_snapshot_row(trimmed: &str) -> Option<ProcessSnapshot> {
    // 前 6 列：pid, ppid, pgid, %cpu, rss, etime；接着 5 词 lstart；剩余为完整 command。
    let fields = split_first_n(trimmed, 12);
    if fields.len() < 12 {
        return None;
    }
    let pid = parse_ascii_u32(fields[0]).filter(|&p| is_valid_user_pid(p))?;
    let ppid = parse_ascii_u32(fields[1]).filter(|&p| p <= i32::MAX as u32)?;
    let pgid = parse_ascii_u32(fields[2]).filter(|&p| p <= i32::MAX as u32)?;
    let cpu_tenths = parse_cpu_tenths(fields[3])?;
    let rss_kib = parse_ascii_u64(fields[4])?;
    let memory_bytes = rss_kib.checked_mul(1024)?;
    let elapsed = fields[5].to_owned();
    if !is_valid_lstart(&fields[6..11]) {
        return None;
    }
    let started = normalize_lstart(fields[6..11].iter().copied())?;
    let command = fields[11].to_owned();
    Some(ProcessSnapshot {
        pid,
        ppid,
        pgid,
        started,
        cpu_tenths,
        memory_bytes,
        elapsed,
        command,
    })
}

/// 解析 `ps -ww -eo pid=,ppid=,pgid=,%cpu=,rss=,etime=,lstart=,command=` 输出。
/// 在 `LC_ALL=C` + `TZ=UTC` 下 `lstart` 固定为 5 个 ASCII 空白分隔词（如 `Mon Dec 14 19:32:17 2026`）。
pub fn parse_process_snapshot(stdout: &str) -> Vec<ProcessSnapshot> {
    let mut out: Vec<ProcessSnapshot> = Vec::new();
    let mut seen_pids = HashSet::new();
    let mut can_continue = false;
    for raw_line in stdout.lines() {
        let trimmed = raw_line.trim_ascii();
        if trimmed.is_empty() {
            continue;
        }
        if let Some(snapshot) = parse_snapshot_row(trimmed) {
            if seen_pids.insert(snapshot.pid) {
                out.push(snapshot);
                can_continue = true;
            } else {
                can_continue = false;
            }
            continue;
        }
        if can_continue && !looks_like_ps_row(trimmed) {
            if let Some(prev) = out.last_mut() {
                prev.command.push('\n');
                prev.command.push_str(raw_line);
            }
        } else {
            can_continue = false;
        }
    }
    out
}

fn split_first_n(mut s: &str, count: usize) -> Vec<&str> {
    let mut out = Vec::with_capacity(count);
    for idx in 0..count {
        s = s.trim_ascii_start();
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
#[path = "proc_ops_tests.rs"]
mod tests;
