//! 会话进程树只信任 Hub 的直接子进程；发信号前再次校验目标身份。
use std::collections::{BTreeSet, HashMap, HashSet, VecDeque};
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

const SUBTREE_TERM_GRACE: Duration = Duration::from_millis(350);
const SUBTREE_KILL_GRACE: Duration = Duration::from_millis(150);
const SUBTREE_POLL_STEP: Duration = Duration::from_millis(25);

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
    let subtree = collect_target_subtree_bottom_up(std::process::id(), root, target_pid, &raw)
        .ok_or_else(missing)?;
    let target_entry = subtree.last().ok_or_else(missing)?;
    let identity = process_identity(target_pid).await.ok_or_else(missing)?;
    if identity.1 != target_entry.started {
        return Err(missing());
    }

    // 自底向上先发 SIGTERM，逐节点复核 started 启动标识，绝不向继承自 Agent 的进程组发组信号。
    for node in &subtree {
        if let Err(err) = signal_verified_node(root, node, ProcessSignal::Term).await
            && node.pid == target_pid
        {
            return Err(WorkspaceError::Io(format!("发送终止信号失败: {err}")));
        }
    }

    // 短暂有界等待后，对仍存活的同身份节点自底向上升级 SIGKILL。
    if !wait_subtree_exit(&subtree, SUBTREE_TERM_GRACE).await {
        for node in &subtree {
            let _ = signal_verified_node(root, node, ProcessSignal::Kill).await;
        }
        let _ = wait_subtree_exit(&subtree, SUBTREE_KILL_GRACE).await;
    }
    Ok(())
}

async fn signal_verified_node(
    root: u32,
    node: &ProcessSnapshot,
    signal: ProcessSignal,
) -> Result<bool, std::io::Error> {
    let Some((cur_pgid, cur_started)) = process_identity(node.pid).await else {
        return Ok(false);
    };
    if cur_started != node.started {
        return Ok(false);
    }
    let res = if cur_pgid == node.pid && node.pid != root {
        kill_group(node.pid, signal)
    } else {
        kill_pid(node.pid, signal)
    };
    match res {
        Ok(()) => Ok(true),
        Err(err) => {
            if process_identity(node.pid)
                .await
                .is_some_and(|(_, s)| s == node.started)
            {
                Err(err)
            } else {
                Ok(false)
            }
        }
    }
}

async fn wait_subtree_exit(subtree: &[ProcessSnapshot], grace: Duration) -> bool {
    let deadline = tokio::time::Instant::now() + grace;
    loop {
        let mut any_alive = false;
        for node in subtree {
            if process_identity(node.pid)
                .await
                .is_some_and(|(_, s)| s == node.started)
            {
                any_alive = true;
                break;
            }
        }
        if !any_alive {
            return true;
        }
        if tokio::time::Instant::now() >= deadline {
            return false;
        }
        tokio::time::sleep(SUBTREE_POLL_STEP).await;
    }
}

fn collect_tree(root: u32, raw: &[ProcessSnapshot]) -> Vec<&ProcessSnapshot> {
    collect_tree_with_owner(std::process::id(), root, raw)
}

fn collect_tree_with_owner(
    owner: u32,
    root: u32,
    raw: &[ProcessSnapshot],
) -> Vec<&ProcessSnapshot> {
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

/// 在已校验归属 `root` 的会话进程树内，收集以 `target_pid` 为根的子树并按自底向上顺序返回（绝不含 `owner` 或 `root`）。
fn collect_target_subtree_bottom_up(
    owner: u32,
    root: u32,
    target_pid: u32,
    raw: &[ProcessSnapshot],
) -> Option<Vec<ProcessSnapshot>> {
    if target_pid <= 1 || target_pid == root {
        return None;
    }
    let tree = collect_tree_with_owner(owner, root, raw);
    let by_pid: HashMap<u32, &ProcessSnapshot> = tree
        .into_iter()
        .filter(|p| p.pid != root)
        .map(|p| (p.pid, p))
        .collect();
    if !by_pid.contains_key(&target_pid) {
        return None;
    }
    let mut children: HashMap<u32, Vec<u32>> = HashMap::new();
    for p in by_pid.values() {
        children.entry(p.ppid).or_default().push(p.pid);
    }
    let mut visited = HashSet::from([owner, root]);
    let mut queue = VecDeque::from([target_pid]);
    let mut bfs = Vec::new();
    while let Some(pid) = queue.pop_front() {
        if pid <= 1 || !visited.insert(pid) {
            continue;
        }
        if let Some(&snap) = by_pid.get(&pid) {
            bfs.push(snap.clone());
            if let Some(kids) = children.get_mut(&pid) {
                kids.sort_unstable();
                queue.extend(kids.iter().copied());
            }
        }
    }
    if bfs.is_empty() {
        return None;
    }
    bfs.reverse();
    Some(bfs)
}

#[cfg(test)]
#[path = "proc_tree_tests.rs"]
mod tests;
