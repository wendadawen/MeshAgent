//! 会话进程树只信任 Hub 的直接子进程；发信号前再次校验目标身份。
use std::collections::{HashMap, VecDeque};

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
    collect_tree(root, &raw)
        .into_iter()
        .map(|info| SessionProcessEntry {
            pid: info.pid,
            ppid: info.ppid,
            command: info.command.clone(),
            cpu_percent_tenths: info.cpu_tenths,
            memory_bytes: info.memory_bytes,
            elapsed: info.elapsed.clone(),
            is_root: info.pid == root,
        })
        .collect()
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
}
