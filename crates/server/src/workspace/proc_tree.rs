//! 会话真实 OS 进程树观测器：扫描指定会话 Agent CLI 与 PTY 终端派生的真实子进程，支持安全终止非根子进程。

use std::collections::{HashMap, HashSet, VecDeque};

use mesh_protocol::SessionProcessEntry;

use crate::workspace::traits::WorkspaceError;

#[derive(Debug, Clone)]
struct RawProc {
    pid: u32,
    ppid: u32,
    cpu_tenths: u32,
    memory_bytes: u64,
    elapsed: String,
    command: String,
}

/// 列出指定会话关联的全部真实操作系统进程（Agent 主进程及其子进程树 + 终端根进程及其子进程树）。
pub async fn list_session_processes(
    agent_pid: Option<u32>,
    terminal_pids: &[u32],
) -> Vec<SessionProcessEntry> {
    if agent_pid.is_none() && terminal_pids.is_empty() {
        return Vec::new();
    }
    let term_owned = terminal_pids.to_vec();
    tokio::task::spawn_blocking(move || collect_tree(agent_pid, &term_owned))
        .await
        .unwrap_or_default()
}

/// 优雅终止指定会话进程树中的派生子进程（严格校验必须属于该会话派生树且非根进程，禁止越权杀宿主无关进程）。
pub async fn kill_session_child_process(
    agent_pid: Option<u32>,
    terminal_pids: &[u32],
    target_pid: u32,
) -> Result<(), WorkspaceError> {
    if target_pid <= 1 {
        return Err(WorkspaceError::InvalidPath("禁止终止系统关键进程".into()));
    }
    let tree = list_session_processes(agent_pid, terminal_pids).await;
    let Some(entry) = tree.iter().find(|p| p.pid == target_pid) else {
        return Err(WorkspaceError::NotFound(format!(
            "PID {target_pid} 不在当前会话的进程树内"
        )));
    };
    if entry.is_root {
        return Err(WorkspaceError::InvalidPath(
            "不能在此终止 Agent 或终端根进程，请使用休眠或关闭终端标签".into(),
        ));
    }
    terminate_pid(target_pid).await
}

fn collect_tree(agent_pid: Option<u32>, terminal_pids: &[u32]) -> Vec<SessionProcessEntry> {
    let raw = snapshot_os_processes();
    if raw.is_empty() {
        return Vec::new();
    }
    let mut by_pid: HashMap<u32, &RawProc> = HashMap::with_capacity(raw.len());
    let mut children: HashMap<u32, Vec<u32>> = HashMap::new();
    for proc in &raw {
        by_pid.insert(proc.pid, proc);
        children.entry(proc.ppid).or_default().push(proc.pid);
    }

    let mut roots: Vec<(u32, &'static str)> = Vec::new();
    if let Some(pid) = agent_pid {
        roots.push((pid, "agent"));
    }
    for &pid in terminal_pids {
        if Some(pid) != agent_pid {
            roots.push((pid, "terminal"));
        }
    }

    let mut seen = HashSet::new();
    let mut out = Vec::new();
    for (root_pid, source) in roots {
        let mut queue = VecDeque::new();
        queue.push_back((root_pid, true));
        while let Some((pid, is_root)) = queue.pop_front() {
            if !seen.insert(pid) {
                continue;
            }
            if let Some(info) = by_pid.get(&pid) {
                out.push(SessionProcessEntry {
                    pid: info.pid,
                    ppid: info.ppid,
                    source: source.to_owned(),
                    command: info.command.clone(),
                    cpu_percent_tenths: info.cpu_tenths,
                    memory_bytes: info.memory_bytes,
                    elapsed: info.elapsed.clone(),
                    is_root,
                });
            }
            if let Some(kids) = children.get(&pid) {
                let mut sorted = kids.clone();
                sorted.sort_unstable();
                for kid in sorted {
                    queue.push_back((kid, false));
                }
            }
        }
    }
    out
}

#[cfg(unix)]
fn snapshot_os_processes() -> Vec<RawProc> {
    let Ok(output) = std::process::Command::new("ps")
        .args(["-ww", "-eo", "pid=,ppid=,%cpu=,rss=,etime=,command="])
        .output()
    else {
        return Vec::new();
    };
    if !output.status.success() {
        return Vec::new();
    }
    parse_ps_output(&String::from_utf8_lossy(&output.stdout))
}

#[cfg(not(unix))]
fn snapshot_os_processes() -> Vec<RawProc> {
    Vec::new()
}

fn parse_ps_output(stdout: &str) -> Vec<RawProc> {
    let mut out = Vec::new();
    for line in stdout.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let mut parts = trimmed.splitn(6, char::is_whitespace);
        let Some(pid) = parts.next().and_then(|s| s.parse::<u32>().ok()) else {
            continue;
        };
        let rest1 =
            trimmed[trimmed.find(char::is_whitespace).unwrap_or(trimmed.len())..].trim_start();
        let fields = split_first_n(rest1, 5);
        if fields.len() < 5 {
            continue;
        }
        let Ok(ppid) = fields[0].parse::<u32>() else {
            continue;
        };
        let cpu_tenths = fields[1]
            .parse::<f64>()
            .ok()
            .map(|v| (v.max(0.0) * 10.0).round() as u32)
            .unwrap_or(0);
        let rss_kib = fields[2].parse::<u64>().unwrap_or(0);
        let elapsed = fields[3].to_owned();
        let command = fields[4].to_owned();
        out.push(RawProc {
            pid,
            ppid,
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
        match s.find(char::is_whitespace) {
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

#[cfg(unix)]
async fn terminate_pid(pid: u32) -> Result<(), WorkspaceError> {
    let pid_str = pid.to_string();
    let out = tokio::process::Command::new("kill")
        .args(["-TERM", &pid_str])
        .output()
        .await
        .map_err(|err| WorkspaceError::Io(format!("发送终止信号失败: {err}")))?;
    if !out.status.success() {
        let stderr = String::from_utf8_lossy(&out.stderr).trim().to_owned();
        return Err(WorkspaceError::Io(if stderr.is_empty() {
            format!("终止进程 {pid} 失败")
        } else {
            stderr
        }));
    }
    Ok(())
}

#[cfg(not(unix))]
async fn terminate_pid(_pid: u32) -> Result<(), WorkspaceError> {
    Err(WorkspaceError::Io("当前平台暂不支持进程树终止".into()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_ps_rows_with_spaces_in_command() {
        let sample = "  1234     1   1.5  20480  02:15 node /Users/me/My App/server.js --port 3000\n  1235  1234  12.4   4096  00:10 cargo test --lib\n";
        let parsed = parse_ps_output(sample);
        assert_eq!(parsed.len(), 2);
        assert_eq!(parsed[0].pid, 1234);
        assert_eq!(parsed[0].cpu_tenths, 15);
        assert_eq!(parsed[0].memory_bytes, 20480 * 1024);
        assert!(parsed[0].command.contains("My App/server.js"));
        assert_eq!(parsed[1].ppid, 1234);
        assert_eq!(parsed[1].cpu_tenths, 124);
    }
}
