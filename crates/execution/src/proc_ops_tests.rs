//! `proc_ops` 进程身份解析、快照严格校验与信号边界单元测试。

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
    assert_eq!(
        parse_single_identity_with_stat("+4242 S Mon Dec 5 19:32:17 2026\n"),
        None
    );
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
fn parse_process_snapshot_rejects_invalid_pids_cpu_rss_and_lstart() {
    let bad_lines = [
        // 非法或越界 PID、pid=1、前导 + 号。
        "0 0 0 1.0 1024 00:01 Mon Dec 5 19:32:17 2026 zero",
        "1 0 1 1.0 1024 00:01 Mon Dec 5 19:32:17 2026 init",
        "2147483648 1 2147483648 1.0 1024 00:01 Mon Dec 5 19:32:17 2026 over_i32",
        "4294967295 1 4294967295 1.0 1024 00:01 Mon Dec 5 19:32:17 2026 u32_max",
        "+1234 1 1234 1.0 1024 00:01 Mon Dec 5 19:32:17 2026 plus_pid",
        "1234 +1 1234 1.0 1024 00:01 Mon Dec 5 19:32:17 2026 plus_ppid",
        "1234 1 4294967295 1.0 1024 00:01 Mon Dec 5 19:32:17 2026 bad_pgid",
        // 非有限或溢出 %cpu。
        "1234 1 1234 inf 1024 00:01 Mon Dec 5 19:32:17 2026 inf_cpu",
        "1234 1 1234 -inf 1024 00:01 Mon Dec 5 19:32:17 2026 ninf_cpu",
        "1234 1 1234 NaN 1024 00:01 Mon Dec 5 19:32:17 2026 nan_cpu",
        "1234 1 1234 1e20 1024 00:01 Mon Dec 5 19:32:17 2026 huge_cpu",
        "1234 1 1234 -1.0 1024 00:01 Mon Dec 5 19:32:17 2026 neg_cpu",
        "1234 1 1234 +1.0 1024 00:01 Mon Dec 5 19:32:17 2026 plus_cpu",
        "1234 1 1234 bad 1024 00:01 Mon Dec 5 19:32:17 2026 dirty_cpu",
        // 负数、脏串或乘法溢出的 rss。
        "1234 1 1234 1.0 -512 00:01 Mon Dec 5 19:32:17 2026 neg_rss",
        "1234 1 1234 1.0 +512 00:01 Mon Dec 5 19:32:17 2026 plus_rss",
        "1234 1 1234 1.0 abc 00:01 Mon Dec 5 19:32:17 2026 dirty_rss",
        "1234 1 1234 1.0 18014398509481984 00:01 Mon Dec 5 19:32:17 2026 overflow_rss",
        // 结构损坏或短时间戳 lstart（防止吞并 command 前缀）。
        "1234 1 1234 1.0 1024 00:01 Mon Dec 5 cmd arg1 arg2",
        "1234 1 1234 1.0 1024 00:01 Bad Dec 5 19:32:17 2026 cmd",
        "1234 1 1234 1.0 1024 00:01 Mon Xxx 5 19:32:17 2026 cmd",
        "1234 1 1234 1.0 1024 00:01 Mon Dec 32 19:32:17 2026 cmd",
        "1234 1 1234 1.0 1024 00:01 Mon Dec 5 24:00:00 2026 cmd",
        "1234 1 1234 1.0 1024 00:01 Mon Dec 5 19:32:17 26 cmd",
        // 前导全角空格不得被 Unicode trim 剥离。
        "\u{3000}1234 1 1234 1.0 1024 00:01 Mon Dec 5 19:32:17 2026 fw_space",
        // 非 ASCII 空白分隔符不得被误解析。
        "1234\u{00A0}1\u{00A0}1234\u{00A0}1.0\u{00A0}1024\u{00A0}00:01\u{00A0}Mon\u{00A0}Dec\u{00A0}5\u{00A0}19:32:17\u{00A0}2026\u{00A0}nbsp",
        "1234\x0b1\x0b1234\x0b1.0\x0b1024\x0b00:01\x0bMon\x0bDec\x0b5\x0b19:32:17\x0b2026\x0bvt",
    ];
    for line in bad_lines {
        assert!(
            parse_process_snapshot(line).is_empty(),
            "畸形快照行必须丢弃: {line:?}"
        );
    }
    // 含前导全角空格的合法 command 应原样保留，不被 Unicode trim_start 剥离。
    let keep_cmd =
        parse_process_snapshot("1234 1 1234 1.0 1024 00:01 Mon Dec 5 19:32:17 2026 \u{3000}tool");
    assert_eq!(keep_cmd.len(), 1);
    assert_eq!(keep_cmd[0].command, "\u{3000}tool");
}

#[test]
fn parse_process_snapshot_dedups_pids_and_preserves_multiline_commands() {
    let input = concat!(
        "1234 1 1234 1.0 1024 00:01 Mon Dec 5 19:32:17 2026 sh -c 'echo\n",
        "  hello\n",
        "world'\n",
        "1234 1 1234 9.0 2048 00:02 Mon Dec 5 19:32:18 2026 duplicate_should_drop\n",
        "4294967295 1 1 1.0 1024 00:01 Mon Dec 5 19:32:17 2026 malformed_row_should_not_append\n",
        "1235 1 1235 0.5 512 00:03 Mon Dec 5 19:32:19 2026 cat\n",
    );
    let parsed = parse_process_snapshot(input);
    assert_eq!(parsed.len(), 2);
    assert_eq!(parsed[0].pid, 1234);
    assert_eq!(parsed[0].command, "sh -c 'echo\n  hello\nworld'");
    assert_eq!(parsed[1].pid, 1235);
    assert_eq!(parsed[1].command, "cat");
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
async fn process_identity_and_is_same_group_return_empty_for_unreaped_zombie() -> Result<(), String>
{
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
