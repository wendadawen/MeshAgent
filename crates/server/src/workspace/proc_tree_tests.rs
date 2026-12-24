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
        redact_process_command("claude --mcp-config /tmp/meshagent-claude-mcp-1234.json --verbose"),
        "claude --mcp-config <redacted> --verbose"
    );
    assert_eq!(
        redact_process_command("claude --mcp-config=/var/folders/x/meshagent-claude-mcp-9.json"),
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

#[test]
fn target_subtree_orders_bottom_up_and_excludes_root_and_siblings() {
    let parsed = parse_process_snapshot(
        "50 1 50 0.0 1024 00:10 Sat Dec 5 13:34:00 2026 hub\n\
         100 50 100 0.1 1024 00:09 Sat Dec 5 13:34:01 2026 agent\n\
         101 100 100 0.1 1024 00:08 Sat Dec 5 13:34:02 2026 sh -c wrapper\n\
         102 101 100 0.1 1024 00:07 Sat Dec 5 13:34:03 2026 node child\n\
         103 102 100 0.1 1024 00:06 Sat Dec 5 13:34:04 2026 worker grandchild\n\
         104 100 100 0.1 1024 00:05 Sat Dec 5 13:34:05 2026 sibling_keep\n",
    );
    let subtree =
        collect_target_subtree_bottom_up(50, 100, 101, &parsed).expect("应收集 target=101 子树");
    let pids: Vec<u32> = subtree.iter().map(|p| p.pid).collect();
    assert_eq!(pids, vec![103, 102, 101]);
    assert!(collect_target_subtree_bottom_up(50, 100, 100, &parsed).is_none());
    assert!(collect_target_subtree_bottom_up(50, 100, 50, &parsed).is_none());
}

#[cfg(unix)]
#[tokio::test]
async fn kill_non_leader_node_reaps_grandchildren_and_escalates_sigkill_without_hurting_agent()
-> Result<(), String> {
    use std::os::unix::process::CommandExt;
    use tokio::io::{AsyncBufReadExt, BufReader};

    let script = r#"
        /bin/sleep 60 &
        sibling=$!
        /bin/sh -c 'trap "" TERM; /bin/sleep 60 & echo $!; wait' &
        mid=$!
        echo "ROOT_CHILDREN $mid $sibling"
        wait $mid 2>/dev/null
        wait $sibling 2>/dev/null
    "#;
    let mut agent = std::process::Command::new("/bin/sh");
    agent
        .args(["-c", script])
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::null())
        .process_group(0);
    let mut agent = tokio::process::Command::from(agent)
        .kill_on_drop(true)
        .spawn()
        .map_err(|e| format!("启动模拟 Agent 失败: {e}"))?;
    let agent_pid = agent.id().ok_or("缺少 Agent PID")?;
    let stdout = agent.stdout.take().ok_or("缺少 stdout")?;
    let mut lines = BufReader::new(stdout).lines();

    let mut mid_pid = 0u32;
    let mut sibling_pid = 0u32;
    let mut leaf_pid = 0u32;
    for _ in 0..2 {
        let line = tokio::time::timeout(Duration::from_secs(3), lines.next_line())
            .await
            .map_err(|_| "读取子进程 PID 超时".to_owned())?
            .map_err(|e| e.to_string())?
            .ok_or("stdout 提前结束")?;
        if let Some(rest) = line.strip_prefix("ROOT_CHILDREN ") {
            let mut parts = rest.split_whitespace();
            mid_pid = parts
                .next()
                .and_then(|s| s.parse().ok())
                .ok_or("解析 mid_pid 失败")?;
            sibling_pid = parts
                .next()
                .and_then(|s| s.parse().ok())
                .ok_or("解析 sibling_pid 失败")?;
        } else {
            leaf_pid = line.trim().parse().map_err(|_| "解析 leaf_pid 失败")?;
        }
    }
    assert!(mid_pid > 1 && sibling_pid > 1 && leaf_pid > 1);

    kill_session_child_process(Some(agent_pid), mid_pid)
        .await
        .map_err(|e| e.to_string())?;

    tokio::time::timeout(Duration::from_secs(2), async {
        loop {
            if process_identity(mid_pid).await.is_none()
                && process_identity(leaf_pid).await.is_none()
            {
                break;
            }
            tokio::task::yield_now().await;
        }
    })
    .await
    .map_err(|_| format!("非组长节点 {mid_pid} 或其孙进程 {leaf_pid} 未被回收"))?;

    assert!(
        process_identity(agent_pid).await.is_some(),
        "Agent 主进程不得被误杀"
    );
    assert!(
        process_identity(sibling_pid).await.is_some(),
        "兄弟子进程不得被误杀"
    );
    mesh_execution::terminate(&mut agent).await;
    Ok(())
}
