//! 会话进程树只信任 Hub 的直接子进程；发信号前再次校验目标身份。
#[cfg(any(target_os = "macos", target_os = "linux", test))]
use std::collections::BTreeSet;
use std::collections::{HashMap, VecDeque};

use mesh_execution::{
    ProcessSnapshot, collect_ancestors, kill_process_tree_verified, snapshot_processes,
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

fn matches_infra_pattern(tok: &str) -> bool {
    let lower = tok.trim_matches(['"', '\'']).to_ascii_lowercase();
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
}

fn is_internal_infra_command(command: &str) -> bool {
    let tokens: Vec<&str> = command.split_whitespace().collect();
    let Some(&first) = tokens.first() else {
        return false;
    };
    if matches_infra_pattern(first) {
        return true;
    }
    // 兼容安装目录含空格（如 `/Applications/My App/mesh-server bg-mcp`）：
    // 在前段路径中找到已知宿主/运行时可执行名后，取其后第一个非参数子命令进行精确匹配。
    let is_host_bin = |tok: &str| {
        let cleaned = tok.trim_matches(['"', '\'']);
        let base = cleaned
            .rsplit(['/', '\\'])
            .next()
            .unwrap_or(cleaned)
            .to_ascii_lowercase();
        matches!(
            base.as_str(),
            "node"
                | "nodejs"
                | "npx"
                | "pnpm"
                | "yarn"
                | "bun"
                | "meshagent"
                | "mesh-server"
                | "meshagent.exe"
                | "mesh-server.exe"
        )
    };
    if let Some(pos) = tokens.iter().position(|t| is_host_bin(t))
        && let Some(sub) = tokens[pos + 1..].iter().find(|t| !t.starts_with('-'))
    {
        return matches_infra_pattern(sub);
    }
    false
}

/// 需要脱敏的参数开关：`(参数名, 是否为可能含空格的文件路径)`。
const REDACTED_VALUE_FLAGS: &[(&str, bool)] = &[
    ("--mcp-config", true),
    ("--token-file", true),
    ("--config", true),
    ("--token", false),
    ("--api-key", false),
    ("--secret", false),
    ("--password", false),
];

const REDACTED_TOKEN_SUBSTRINGS: &[&str] = &[
    "meshagent-claude-mcp-",
    "/bg-tokens/",
    "\\bg-tokens\\",
    "/team-tokens/",
    "\\team-tokens\\",
    "/runtime/team-",
    "\\runtime\\team-",
    "/browser-tokens/",
    "\\browser-tokens\\",
    "/browser-mcp/",
    "\\browser-mcp\\",
];

const REDACTED_ENV_KEY_SUBSTRINGS: &[&str] = &[
    "TOKEN",
    "SECRET",
    "PASSWORD",
    "PASSWD",
    "API_KEY",
    "APIKEY",
    "PRIVATE_KEY",
    "ACCESS_KEY",
];

fn is_sensitive_command_token(tok: &str) -> bool {
    let lower = tok.to_ascii_lowercase();
    REDACTED_TOKEN_SUBSTRINGS
        .iter()
        .any(|pat| lower.contains(pat))
        || lower.trim_matches(['"', '\'']).ends_with(".token")
}

fn match_redacted_env_assignment(tok: &str) -> Option<(&str, &str)> {
    let (key, val) = tok.split_once('=')?;
    let mut bytes = key.bytes();
    let first = bytes.next()?;
    if !(first.is_ascii_alphabetic() || first == b'_')
        || !bytes.all(|b| b.is_ascii_alphanumeric() || b == b'_')
    {
        return None;
    }
    let upper = key.to_ascii_uppercase();
    REDACTED_ENV_KEY_SUBSTRINGS
        .iter()
        .any(|pat| upper.contains(pat))
        .then_some((key, val))
}

fn match_redacted_flag(tok: &str) -> Option<(&'static str, bool)> {
    REDACTED_VALUE_FLAGS
        .iter()
        .copied()
        .find(|(flag, _)| tok.eq_ignore_ascii_case(flag))
}

fn match_redacted_flag_eq(tok: &str) -> Option<(&str, &str, bool)> {
    let (head, val) = tok.split_once('=')?;
    let (_, is_path) = match_redacted_flag(head)?;
    Some((head, val, is_path))
}

fn ends_with_unescaped_quote(tok: &str, quote: char) -> bool {
    let Some(prefix) = tok.strip_suffix(quote) else {
        return false;
    };
    if quote == '\'' {
        return true;
    }
    let backslashes = prefix.bytes().rev().take_while(|&b| b == b'\\').count();
    backslashes % 2 == 0
}

fn is_cli_flag_token(tok: &str) -> bool {
    if tok == "--" {
        return true;
    }
    if let Some(rest) = tok.strip_prefix("--") {
        return !rest.is_empty();
    }
    let bytes = tok.as_bytes();
    bytes.len() >= 2 && bytes[0] == b'-' && bytes[1].is_ascii_alphabetic()
}

fn consume_quoted_value<'a>(
    first: &str,
    iter: &mut std::iter::Peekable<impl Iterator<Item = &'a str>>,
) -> bool {
    let Some(quote) = first.chars().next().filter(|&c| c == '"' || c == '\'') else {
        return false;
    };
    if first.len() > 1 && ends_with_unescaped_quote(first, quote) {
        return true;
    }
    for next in iter.by_ref() {
        if ends_with_unescaped_quote(next, quote) {
            break;
        }
    }
    true
}

fn consume_redacted_continuation<'a>(
    first: &str,
    is_path: bool,
    iter: &mut std::iter::Peekable<impl Iterator<Item = &'a str>>,
) {
    if consume_quoted_value(first, iter) || !is_path {
        return;
    }
    // `ps` 展开的含空格路径（如 `My - Dir/...`）无引号包裹，仅在遇到真正的选项开关（`--...` / `-x`）时停止。
    while iter.peek().is_some_and(|next| !is_cli_flag_token(next)) {
        let _ = iter.next();
    }
}

/// 脱敏进程命令行中的内部凭据路径与密钥参数（如 `--token-file`、`--mcp-config`、`--config`、`--token`），兼容含空格与 `-` 开头取值。
fn redact_process_command(command: &str) -> String {
    let mut out = Vec::new();
    let mut iter = command.split_whitespace().peekable();
    while let Some(tok) = iter.next() {
        if let Some((_, is_path)) = match_redacted_flag(tok) {
            out.push(tok.to_owned());
            if let Some(first) = iter.next() {
                out.push("<redacted>".to_owned());
                consume_redacted_continuation(first, is_path, &mut iter);
            }
        } else if let Some((head, val, is_path)) = match_redacted_flag_eq(tok) {
            out.push(format!("{head}=<redacted>"));
            consume_redacted_continuation(val, is_path, &mut iter);
        } else if let Some((key, val)) = match_redacted_env_assignment(tok) {
            out.push(format!("{key}=<redacted>"));
            let _ = consume_quoted_value(val, &mut iter);
        } else if is_sensitive_command_token(tok) {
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
    let Ok(Ok(output)) =
        tokio::time::timeout(std::time::Duration::from_secs(2), cmd.output()).await
    else {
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
    kill_process_tree_verified(root, target_pid)
        .await
        .map_err(|err| match err.kind() {
            std::io::ErrorKind::InvalidInput => WorkspaceError::InvalidPath(err.to_string()),
            std::io::ErrorKind::NotFound => missing(),
            _ => WorkspaceError::Io(format!("终止进程树失败: {err}")),
        })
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

#[cfg(test)]
#[path = "proc_tree_tests.rs"]
mod tests;
