use std::time::Duration;

use super::*;
use mesh_execution::{parse_process_snapshot, process_identity};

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
fn redacts_mcp_config_and_token_paths_including_spaces_in_process_command() {
    assert_eq!(
        redact_process_command("claude --mcp-config /tmp/meshagent-claude-mcp-1234.json --verbose"),
        "claude --mcp-config <redacted> --verbose"
    );
    assert_eq!(
        redact_process_command("claude --mcp-config=/var/folders/x/meshagent-claude-mcp-9.json"),
        "claude --mcp-config=<redacted>"
    );
    assert_eq!(
        redact_process_command(
            "mesh-server bg-mcp --addr 127.0.0.1:9123 --token-file /Users/Alice Smith/Library/Application Support/MeshAgent/runtime/bg-tokens/abc.token --debug"
        ),
        "mesh-server bg-mcp --addr 127.0.0.1:9123 --token-file <redacted> --debug"
    );
    assert_eq!(
        redact_process_command(
            "mesh-server bg-mcp --token-file=/Users/Alice Smith/Application Support/t.token --addr 127.0.0.1:9123"
        ),
        "mesh-server bg-mcp --token-file=<redacted> --addr 127.0.0.1:9123"
    );
    assert_eq!(
        redact_process_command(
            "mesh-server bg-mcp --token-file \"/Users/a -b/c.token\" --addr 127.0.0.1:9123"
        ),
        "mesh-server bg-mcp --token-file <redacted> --addr 127.0.0.1:9123"
    );
    assert_eq!(
        redact_process_command("cli --token secret-1 --api-key=sk-2 run"),
        "cli --token <redacted> --api-key=<redacted> run"
    );
    // 以 `-` 开头的密钥或路径同样必须被无条件脱敏，且 `--config` 与各类内部 token 目录纳入兜底。
    assert_eq!(
        redact_process_command("cli --token -dash-secret --api-key -sk-dash --verbose"),
        "cli --token <redacted> --api-key <redacted> --verbose"
    );
    assert_eq!(
        redact_process_command("cli --token-file -dash.token --addr 127.0.0.1:9123"),
        "cli --token-file <redacted> --addr 127.0.0.1:9123"
    );
    assert_eq!(
        redact_process_command(
            "node /app/cli.js --config /Users/Alice Smith/runtime/browser-mcp/pw-1.json --debug"
        ),
        "node /app/cli.js --config <redacted> --debug"
    );
    assert_eq!(
        redact_process_command("node /app/cli.js --config=/tmp/pw-2.json"),
        "node /app/cli.js --config=<redacted>"
    );
    for raw in [
        "tool /data/runtime/team-tokens/t1.token",
        "tool /data/runtime/team-deadbeef0123456789.token",
        "tool /data/runtime/browser-tokens/b1.token",
        "tool /data/runtime/browser-mcp/pw-3.json",
        "tool /tmp/custom.token",
        r"tool C:\data\runtime\team-tokens\t1.token",
        r"tool C:\data\runtime\team-deadbeef0123456789.token",
        r"tool C:\data\runtime\browser-tokens\b1.token",
        r"tool C:\data\runtime\browser-mcp\pw-3.json",
    ] {
        assert_eq!(redact_process_command(raw), "tool <redacted>", "{raw}");
    }
    // `KEY=VALUE` 环境变量密钥赋值（含引号空格值）必须脱敏，普通环境变量保持原样。
    assert_eq!(
        redact_process_command(
            "env OPENAI_API_KEY=sk-123 DB_PASSWORD=\"my secret pass\" my_token='a b c' AWS_ACCESS_KEY_ID=AKIA1 GITHUB_PRIVATE_KEY=pem pg_passwd=pw MY_APIKEY=k AUTH_SECRET=s SAFE_MODE=1 node app.js"
        ),
        "env OPENAI_API_KEY=<redacted> DB_PASSWORD=<redacted> my_token=<redacted> AWS_ACCESS_KEY_ID=<redacted> GITHUB_PRIVATE_KEY=<redacted> pg_passwd=<redacted> MY_APIKEY=<redacted> AUTH_SECRET=<redacted> SAFE_MODE=1 node app.js"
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

#[tokio::test]
async fn kill_session_child_process_maps_validation_and_not_found_errors() {
    assert!(matches!(
        kill_session_child_process(Some(100), 1).await,
        Err(WorkspaceError::InvalidPath(_))
    ));
    assert!(matches!(
        kill_session_child_process(Some(100), 100).await,
        Err(WorkspaceError::InvalidPath(_))
    ));
    assert!(matches!(
        kill_session_child_process(None, 200).await,
        Err(WorkspaceError::NotFound(_))
    ));
    assert!(matches!(
        kill_session_child_process(Some(100), u32::MAX - 2).await,
        Err(WorkspaceError::InvalidPath(_))
    ));
    assert!(matches!(
        kill_session_child_process(Some(i32::MAX as u32 - 1), i32::MAX as u32 - 2).await,
        Err(WorkspaceError::NotFound(_))
    ));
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

#[test]
fn redacts_paths_with_spaced_dash_and_escaped_quotes_and_spaced_install_dir() {
    // BUG-419: unquoted path containing " - " must not stop redaction at standalone "-".
    let cmd = "mesh-server --token-file /Users/a/My - Dir/secret.token --port 8080";
    let redacted = redact_process_command(cmd);
    assert!(
        !redacted.contains("secret.token"),
        "应脱敏含空格连字符路径: {redacted}"
    );
    assert!(
        redacted.contains("--port 8080"),
        "后续真实参数应保留: {redacted}"
    );

    // BUG-419: escaped quote inside double-quoted secret value must not end redaction early.
    let quoted = r#"tool --token "part1\" leak2" --ok"#;
    let redacted_q = redact_process_command(quoted);
    assert!(
        !redacted_q.contains("leak2"),
        "应脱敏转义引号后的秘密片段: {redacted_q}"
    );
    assert!(
        redacted_q.contains("--ok"),
        "闭合引号后的参数应保留: {redacted_q}"
    );

    // BUG-419: app install directory containing spaces must still match internal infra command.
    assert!(is_internal_infra_command(
        "/Applications/My App/Contents/MacOS/mesh-server bg-mcp --addr 127.0.0.1:1"
    ));
    assert!(is_internal_infra_command(
        "/Applications/My App/Contents/MacOS/mesh-server mcp-bridge --addr 127.0.0.1:1"
    ));
}
