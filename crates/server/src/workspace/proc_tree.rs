//! 会话进程树只信任 Hub 的直接子进程；发信号前再次校验目标身份。
use std::collections::{BTreeSet, HashMap, VecDeque};
#[cfg(target_os = "macos")]
use std::time::Duration;

use mesh_execution::{
    ProcessSignal, ProcessSnapshot, collect_ancestors, kill_group, kill_pid, process_identity,
    snapshot_processes,
};
use mesh_protocol::SessionProcessEntry;

use crate::workspace::traits::WorkspaceError;

pub async fn list_session_processes(agent_pid: Option<u32>) -> Vec<SessionProcessEntry> {
    let Some(root) = agent_pid else {
        return Vec::new();
    };
    let raw = snapshot_processes().await.unwrap_or_default();
    let tree = collect_tree(root, &raw);
    // 跳过 Agent 根进程（如 agy/claude 自身内部 RPC 端口）及 MeshAgent 内置 MCP 桥接进程，
    // 只向用户展示子进程启动的真实本地服务端口。
    let probe_pids: Vec<u32> = tree
        .iter()
        .filter(|info| should_probe_listening_ports(root, info))
        .map(|info| info.pid)
        .collect();
    let ports = collect_listening_ports(&probe_pids).await;
    tree.into_iter()
        .map(|info| SessionProcessEntry {
            pid: info.pid,
            ppid: info.ppid,
            command: redact_process_command(&info.command),
            cpu_percent_tenths: info.cpu_tenths,
            memory_bytes: info.memory_bytes,
            elapsed: info.elapsed.clone(),
            is_root: info.pid == root,
            listening_ports: ports.get(&info.pid).cloned().unwrap_or_default(),
        })
        .collect()
}

/// 仅对非根、非内置基础设施的用户子进程探测监听端口，避免暴露 Agent 内部 RPC 端口（404 且不可关闭）。
fn should_probe_listening_ports(root: u32, info: &ProcessSnapshot) -> bool {
    if info.pid == root {
        return false;
    }
    !is_internal_infra_command(&info.command)
}

fn is_internal_infra_command(command: &str) -> bool {
    let mut tokens = command.split_whitespace();
    let Some(argv0) = tokens.next() else {
        return false;
    };
    let base = argv0.rsplit(['/', '\\']).next().unwrap_or(argv0);
    let mut candidates = vec![argv0];
    if matches!(
        base.to_ascii_lowercase().as_str(),
        "node" | "nodejs" | "npx" | "pnpm" | "yarn" | "bun" | "meshagent" | "mesh-server"
    ) && let Some(sub) = tokens.find(|t| !t.starts_with('-'))
    {
        candidates.push(sub);
    }
    candidates.into_iter().any(|tok| {
        let lower = tok.to_ascii_lowercase();
        [
            "mcp-bridge",
            "browser-mcp",
            "bg-mcp",
            "@playwright/mcp",
            "playwright-mcp",
        ]
        .iter()
        .any(|pat| {
            lower == *pat
                || lower.starts_with(&format!("{pat}@"))
                || lower
                    .split(['/', '\\'])
                    .any(|seg| seg == *pat || seg.starts_with(&format!("{pat}@")))
        })
    })
}

/// 脱敏进程命令行中的内部临时配置文件路径（如 Claude `--mcp-config`），避免通过进程列表泄漏临时密钥路径。
fn redact_process_command(command: &str) -> String {
    let mut out = Vec::new();
    let mut iter = command.split_whitespace().peekable();
    while let Some(tok) = iter.next() {
        if tok == "--mcp-config" {
            out.push(tok.to_owned());
            if iter.next().is_some() {
                out.push("<redacted>".to_owned());
            }
        } else if tok.starts_with("--mcp-config=") {
            out.push("--mcp-config=<redacted>".to_owned());
        } else if tok.contains("meshagent-claude-mcp-") {
            out.push("<redacted>".to_owned());
        } else {
            out.push(tok.to_owned());
        }
    }
    out.join(" ")
}

/// 仅对已校验归属当前会话的子树 PID 按需探测监听中的 TCP 端口，绝不做全局后台轮询。
async fn collect_listening_ports(pids: &[u32]) -> HashMap<u32, Vec<u16>> {
    if pids.is_empty() {
        return HashMap::new();
    }
    #[cfg(target_os = "macos")]
    {
        collect_listening_ports_macos(pids).await
    }
    #[cfg(target_os = "linux")]
    {
        let owned = pids.to_vec();
        tokio::task::spawn_blocking(move || collect_listening_ports_linux(&owned))
            .await
            .unwrap_or_default()
    }
    #[cfg(not(any(target_os = "macos", target_os = "linux")))]
    {
        HashMap::new()
    }
}

#[cfg(target_os = "macos")]
async fn collect_listening_ports_macos(pids: &[u32]) -> HashMap<u32, Vec<u16>> {
    let pid_arg = pids
        .iter()
        .map(u32::to_string)
        .collect::<Vec<_>>()
        .join(",");
    let mut cmd = tokio::process::Command::new("/usr/sbin/lsof");
    cmd.args(["-nP", "-a", "-p", &pid_arg, "-iTCP", "-sTCP:LISTEN", "-Fn"])
        .stdin(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .kill_on_drop(true);
    let Ok(Ok(output)) = tokio::time::timeout(Duration::from_secs(2), cmd.output()).await else {
        return HashMap::new();
    };
    let text = String::from_utf8_lossy(&output.stdout);
    parse_lsof_listen_output(&text)
}

#[cfg(any(target_os = "macos", test))]
/// 解析 `lsof -nP -a -p <pids> -iTCP -sTCP:LISTEN -Fn` 输出，按 PID 收集升序去重监听端口。
fn parse_lsof_listen_output(output: &str) -> HashMap<u32, Vec<u16>> {
    let mut by_pid: HashMap<u32, BTreeSet<u16>> = HashMap::new();
    let mut current_pid: Option<u32> = None;
    for line in output.lines() {
        if let Some(rest) = line.strip_prefix('p') {
            current_pid = rest.trim().parse::<u32>().ok();
        } else if let Some(rest) = line.strip_prefix('n')
            && let Some(pid) = current_pid
            && let Some(port) = parse_endpoint_port(rest)
        {
            by_pid.entry(pid).or_default().insert(port);
        }
    }
    by_pid
        .into_iter()
        .map(|(pid, set)| (pid, set.into_iter().collect()))
        .collect()
}

#[cfg(any(target_os = "macos", test))]
fn parse_endpoint_port(endpoint: &str) -> Option<u16> {
    let cleaned = endpoint.trim();
    let (_, port_part) = cleaned.rsplit_once(':')?;
    let digits = port_part.split_whitespace().next()?;
    let port = digits.parse::<u16>().ok()?;
    (port > 0).then_some(port)
}

#[cfg(any(target_os = "linux", test))]
fn parse_proc_net_tcp_listen(content: &str) -> HashMap<u64, u16> {
    let mut inode_ports = HashMap::new();
    for line in content.lines().skip(1) {
        let cols: Vec<&str> = line.split_whitespace().collect();
        if cols.len() < 10 || cols[3] != "0A" {
            continue;
        }
        let Some((_, hex_port)) = cols[1].rsplit_once(':') else {
            continue;
        };
        let (Ok(port), Ok(inode)) = (u16::from_str_radix(hex_port, 16), cols[9].parse::<u64>())
        else {
            continue;
        };
        if port > 0 && inode > 0 {
            inode_ports.insert(inode, port);
        }
    }
    inode_ports
}

#[cfg(target_os = "linux")]
fn collect_listening_ports_linux(pids: &[u32]) -> HashMap<u32, Vec<u16>> {
    let mut inode_ports = HashMap::new();
    for path in ["/proc/net/tcp", "/proc/net/tcp6"] {
        if let Ok(text) = std::fs::read_to_string(path) {
            inode_ports.extend(parse_proc_net_tcp_listen(&text));
        }
    }
    if inode_ports.is_empty() {
        return HashMap::new();
    }
    let mut out = HashMap::new();
    for &pid in pids {
        let Ok(entries) = std::fs::read_dir(format!("/proc/{pid}/fd")) else {
            continue;
        };
        let mut ports = BTreeSet::new();
        for entry in entries.flatten() {
            let Ok(target) = std::fs::read_link(entry.path()) else {
                continue;
            };
            if let Some(s) = target.to_str()
                && let Some(inner) = s.strip_prefix("socket:[").and_then(|v| v.strip_suffix(']'))
                && let Ok(inode) = inner.parse::<u64>()
                && let Some(&port) = inode_ports.get(&inode)
            {
                ports.insert(port);
            }
        }
        if !ports.is_empty() {
            out.insert(pid, ports.into_iter().collect());
        }
    }
    out
}

pub async fn kill_session_child_process(
    agent_pid: Option<u32>,
    target_pid: u32,
) -> Result<(), WorkspaceError> {
    if target_pid <= 1 {
        return Err(WorkspaceError::InvalidPath("禁止终止系统关键进程".into()));
    }
    if Some(target_pid) == agent_pid {
        return Err(WorkspaceError::InvalidPath(
            "不能在此终止 Agent 主进程，请使用休眠".into(),
        ));
    }
    let missing =
        || WorkspaceError::NotFound(format!("PID {target_pid} 不在当前会话的进程树内或已退出"));
    let root = agent_pid.ok_or_else(missing)?;
    let raw = snapshot_processes().await.ok_or_else(missing)?;
    let entry = collect_tree(root, &raw)
        .into_iter()
        .find(|p| p.pid == target_pid)
        .ok_or_else(missing)?;
    let identity = process_identity(target_pid).await.ok_or_else(missing)?;
    if identity.0 != entry.pgid || identity.1 != entry.started {
        return Err(missing());
    }
    // 仅组长可按组终止，绝不向继承自 Agent 的进程组发信号。
    if entry.pgid == target_pid {
        kill_group(target_pid, ProcessSignal::Term)
    } else {
        kill_pid(target_pid, ProcessSignal::Term)
    }
    .map_err(|err| WorkspaceError::Io(format!("发送终止信号失败: {err}")))
}

fn collect_tree(root: u32, raw: &[ProcessSnapshot]) -> Vec<&ProcessSnapshot> {
    let owner = std::process::id();
    let by_pid: HashMap<_, _> = raw.iter().map(|p| (p.pid, p)).collect();
    if root <= 1 || !by_pid.get(&root).is_some_and(|p| p.ppid == owner) {
        return Vec::new();
    }
    let mut seen = collect_ancestors(owner, |pid| by_pid.get(&pid).map(|p| p.ppid));
    let mut children: HashMap<u32, Vec<u32>> = HashMap::new();
    for p in raw {
        children.entry(p.ppid).or_default().push(p.pid);
    }
    let mut queue = VecDeque::from([root]);
    let mut out = Vec::new();
    while let Some(pid) = queue.pop_front() {
        if pid <= 1 || !seen.insert(pid) {
            continue;
        }
        if let Some(&info) = by_pid.get(&pid) {
            out.push(info);
            if let Some(kids) = children.get_mut(&pid) {
                kids.sort_unstable();
                queue.extend(kids.iter().copied());
            }
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use mesh_execution::parse_process_snapshot;

    #[test]
    fn parses_ps_rows_with_spaces_in_command() {
        let sample = "1234 1 1234 1.5 20480 02:15 Sat Dec 5 13:34:05 2026 node /work/user/My App/server.js --port 3000\n1235 1234 1234 12.4 4096 00:10 Sat Dec 5 13:35:00 2026 cargo test --lib\n";
        let parsed = parse_process_snapshot(sample);
        assert_eq!(parsed.len(), 2);
        assert_eq!(parsed[0].pid, 1234);
        assert_eq!(parsed[0].cpu_tenths, 15);
        assert_eq!(parsed[0].memory_bytes, 20480 * 1024);
        assert!(parsed[0].command.contains("My App/server.js"));
        assert_eq!(parsed[1].ppid, 1234);
        assert_eq!(parsed[1].cpu_tenths, 124);
    }

    #[test]
    fn rejects_reparented_root_and_protects_owner_chain() {
        let owner = std::process::id();
        let root = owner + 10;
        let ancestor = owner + 11;
        let child = owner + 12;
        let rows = [
            (owner, ancestor),
            (ancestor, 1),
            (root, owner),
            (child, root),
        ];
        let mut raw = parse_process_snapshot(
            &rows
                .into_iter()
                .map(|(pid, ppid)| {
                    format!("{pid} {ppid} {pid} 0 0 00:01 Sat Dec 5 13:34:05 2026 cli\n")
                })
                .collect::<String>(),
        );
        assert_eq!(
            collect_tree(root, &raw)
                .iter()
                .map(|p| p.pid)
                .collect::<Vec<_>>(),
            vec![root, child]
        );
        // 异常父链成环时根也成了宿主祖先，整个子树都不得放行。
        raw[1].ppid = root;
        assert!(collect_tree(root, &raw).is_empty());
        raw[1].ppid = 1;
        raw[2].ppid = 1;
        assert!(collect_tree(root, &raw).is_empty());
        assert!(collect_tree(root, &raw[3..]).is_empty());
    }

    #[test]
    fn parses_lsof_and_proc_net_tcp_listening_ports() {
        let lsof =
            "p4201\nf12\nn127.0.0.1:5173\nf14\nn[::1]:5173\nf15\nn*:3000\np4202\nf8\nn[::]:8080\n";
        let parsed = parse_lsof_listen_output(lsof);
        assert_eq!(parsed.get(&4201), Some(&vec![3000, 5173]));
        assert_eq!(parsed.get(&4202), Some(&vec![8080]));

        let proc_tcp = "  sl  local_address rem_address   st tx_queue rx_queue tr tm->when retrnsmt   uid  timeout inode\n\
   0: 0100007F:1435 00000000:0000 0A 00000000:00000000 00:00000000 00000000  1000        0 98765 1 0 100 0 0 10 0\n\
   1: 0100007F:1F90 0100007F:C123 01 00000000:00000000 00:00000000 00000000  1000        0 99999 1 0 100 0 0 10 0\n";
        let inodes = parse_proc_net_tcp_listen(proc_tcp);
        assert_eq!(inodes.get(&98765), Some(&0x1435));
        assert_eq!(inodes.get(&99999), None);
    }

    #[test]
    fn redacts_mcp_config_paths_in_process_command() {
        assert_eq!(
            redact_process_command(
                "claude --mcp-config /tmp/meshagent-claude-mcp-1234.json --verbose"
            ),
            "claude --mcp-config <redacted> --verbose"
        );
        assert_eq!(
            redact_process_command(
                "claude --mcp-config=/var/folders/x/meshagent-claude-mcp-9.json"
            ),
            "claude --mcp-config=<redacted>"
        );
    }

    #[test]
    fn skips_root_and_internal_infra_processes_from_port_probing() {
        let parsed = parse_process_snapshot(
            "100 1 100 0.1 1024 00:05 Sat Dec 5 13:34:05 2026 agy acp\n\
             101 100 100 0.1 1024 00:05 Sat Dec 5 13:34:05 2026 mesh-server mcp-bridge\n\
             102 100 100 0.1 1024 00:05 Sat Dec 5 13:34:05 2026 node /app/vite.js --port 5173\n",
        );
        assert!(!should_probe_listening_ports(100, &parsed[0]));
        assert!(!should_probe_listening_ports(100, &parsed[1]));
        assert!(should_probe_listening_ports(100, &parsed[2]));
    }
}
