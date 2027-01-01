//! `tree` 子进程树回收计划单元测试（整树停机与轮次中断隔离）。

use super::*;

#[test]
fn shutdown_reaps_verified_detached_tools_and_residents_but_not_reused_pids() {
    let start = parse("100 10 100 cli\n101 100 101 resident");
    let before = Children::from_snapshot(100, 10, &start).expect("轮次基线");
    let observed = parse(
        "100 10 100 cli\n101 100 101 resident\n102 100 102 tool\n103 100 103 tool\n104 100 104 tool",
    );
    before.since_snapshot(10, &observed).expect("工具启动");
    let stop = parse(
        "100 10 100 cli\n101 100 101 resident\n102 1 102 tool\n103 1 103 reused\n104 10 104 tool",
    );
    let tree = Children::shutdown_snapshot(100, 10, &stop, Some(&before)).expect("停机前快照");
    let after = parse("101 1 101 resident\n102 1 102 tool\n103 1 103 reused\n104 10 104 tool");
    assert_eq!(tree.reap_plan(10, &after), vec![101, 102]);
}

#[test]
fn observed_orphans_must_keep_their_identity_and_turn() {
    let baseline = parse("100 10 100 cli\n101 100 100 resident");
    let before = Children::from_snapshot(100, 10, &baseline).expect("基线");
    let during = parse(
        "100 10 100 cli\n101 100 101 resident\n102 100 100 wrapper\n103 102 103 tool\n104 102 104 tool\n105 102 105 tool",
    );
    before.since_snapshot(10, &during).expect("工具仍在树内");
    let after = parse(
        "100 10 100 cli\n101 100 101 resident\n103 1 103 tool\n104 1 104 reused\n105 1 106 tool\n106 103 103 unknown\n107 10 107 peer\n108 100 108 new",
    );
    let got = before.since_snapshot(10, &after).expect("取消");
    assert_eq!(
        got.members.iter().map(|p| p.pid).collect::<HashSet<_>>(),
        HashSet::from([103, 108])
    );
    assert!(
        before
            .since_snapshot(10, &parse("100 10 100 replacement\n103 1 103 tool"))
            .is_none()
    );
    let next = Children::turn_snapshot(100, 10, &after, Some(&before)).expect("下一轮");
    let shutdown = Children::shutdown_snapshot(100, 10, &after, Some(&next)).expect("休眠");
    let plan = shutdown.reap_plan(10, &after);
    assert!(plan.contains(&103) && !plan.contains(&104) && !plan.contains(&105));
    assert!(
        next.since_snapshot(10, &after)
            .expect("取消")
            .members
            .is_empty()
    );
}

#[test]
fn ancestry_includes_detached_tools_not_peer_jobs_or_reused_pids() {
    let all = parse(
        "100 10 100 start0\n101 100 100 start1\n102 101 102 start2\n103 102 102 start3\n104 10 104 start4\n105 104 105 start5\n",
    );
    let got = Children::from_snapshot(100, 10, &all).expect("CLI");
    assert_eq!(
        got.members.iter().map(|p| p.pid).collect::<HashSet<_>>(),
        HashSet::from([101, 102, 103])
    );
    assert!(Children::from_snapshot(101, 10, &all).is_none());
    let recycled = parse("102 1 102 other-start");
    assert!(
        !got.members
            .contains(&Identity::from_record(&recycled[&102]))
    );
}

#[test]
fn reap_plan_catches_late_and_regrouped_children_under_root_and_orders_top_down() {
    let baseline = parse("100 10 100 cli\n101 100 100 resident");
    let before = Children::from_snapshot(100, 10, &baseline).expect("基线");
    let during =
        parse("100 10 100 cli\n101 100 101 resident\n102 100 100 shell\n103 102 103 detached");
    let turn = before.since_snapshot(10, &during).expect("取消前");
    // 取消到回收窗口内：102 仍在根树下但已换组并新派生 109；103 已脱离父树但身份未变；101 换组但属基线。
    let now = parse(
        "100 10 100 cli\n101 100 101 resident\n102 100 102 shell\n103 1 103 detached\n107 10 107 peer\n109 102 109 late",
    );
    let plan = turn.reap_plan(10, &now);
    assert_eq!(
        plan.iter().copied().collect::<HashSet<_>>(),
        HashSet::from([102, 103, 109])
    );
    let pos_parent = plan.iter().position(|&pid| pid == 102).expect("父工具");
    let pos_child = plan.iter().position(|&pid| pid == 109).expect("孙工具");
    assert!(
        pos_parent < pos_child,
        "应先结束父进程再结束子进程: {plan:?}"
    );
}

#[test]
fn reap_plan_orders_detached_chain_parents_before_children() {
    let baseline = parse("100 10 100 cli");
    let before = Children::from_snapshot(100, 10, &baseline).expect("基线");
    let during = parse("100 10 100 cli\n102 100 102 wrap\n103 102 102 mid\n104 103 104 leaf");
    let turn = before.since_snapshot(10, &during).expect("采样");
    let detached = parse("100 10 100 cli\n102 1 102 wrap\n103 102 102 mid\n104 103 104 leaf");
    assert_eq!(turn.reap_plan(10, &detached), vec![102, 103, 104]);
}

#[test]
fn same_second_pid_reuse_under_peer_or_replaced_root_is_rejected() {
    let baseline = parse("100 10 100 cli");
    let before = Children::from_snapshot(100, 10, &baseline).expect("基线");
    let during = parse("100 10 100 cli\n103 100 103 tool\n104 100 104 tool\n105 100 105 tool");
    let turn = before.since_snapshot(10, &during).expect("采样");
    // 103 被 Hub 直接托管任务同秒复用，104 被另一会话 200 的子进程同秒复用，105 仍为已脱离后代。
    let peer_reused = parse(
        "100 10 100 cli\n200 10 200 other_cli\n103 10 103 tool\n104 200 104 tool\n105 1 105 tool",
    );
    let second = before.since_snapshot(10, &peer_reused).expect("二次采样");
    assert_eq!(
        second.members.iter().map(|p| p.pid).collect::<HashSet<_>>(),
        HashSet::from([105])
    );
    assert_eq!(turn.reap_plan(10, &peer_reused), vec![105]);

    // 根进程被同秒替换后，新根下的 103 与新子进程 110 都不能回收；仅已核实的脱离 105 可回收。
    let replaced_root =
        parse("100 10 100 replacement\n103 100 103 tool\n105 1 105 tool\n110 100 110 fresh");
    assert_eq!(turn.reap_plan(10, &replaced_root), vec![105]);
}

#[test]
fn owner_ancestors_and_cycles_are_never_targeted() {
    // 父链 5 -> 10(owner) -> 100(root)；若异常快照把祖先 5 挂到根子树下，绝不可误伤父进程链。
    let normal = parse(
        "5 1 5 terminal\n10 5 10 hub\n100 10 100 cli\n102 100 102 a\n103 102 103 b\n104 103 104 c",
    );
    let captured = Children::from_snapshot(100, 10, &normal).expect("快照");
    assert_eq!(captured.reap_plan(10, &normal), vec![102, 103, 104]);

    // 祖先 5 出现在 root 子树内时被保护，不影响正常后代 104。
    let ancestor_under_root = parse("5 100 5 terminal\n10 5 10 hub\n100 10 100 cli\n104 100 104 c");
    assert_eq!(captured.reap_plan(10, &ancestor_under_root), vec![104]);

    // 脱离后的异常父子环 102 <-> 103 不能导致死循环，且不误伤 5/10/100。
    let cyclic = parse("5 1 5 terminal\n10 5 10 hub\n100 10 100 cli\n102 103 102 a\n103 102 103 b");
    let plan = captured.reap_plan(10, &cyclic);
    assert!(!plan.contains(&5) && !plan.contains(&10) && !plan.contains(&100));
    assert_eq!(
        plan.into_iter().collect::<HashSet<_>>(),
        HashSet::from([102, 103])
    );
}

#[test]
fn refresh_merges_sigterm_window_descendants_without_losing_verified_orphans() {
    let initial = parse("100 10 100 cli\n101 100 100 child\n102 100 102 detached");
    let mut captured = Children::from_snapshot(100, 10, &initial).expect("初采");
    let grace = parse(
        "100 10 100 cli\n101 100 101 child\n102 1 102 detached\n103 100 103 spawned\n104 10 104 peer",
    );
    captured.refresh_snapshot(10, &grace);
    // 随后 100 被 SIGKILL 结束，reap_plan 应同时命中换组的 101、脱离的 102 与宽限期新生的 103，不碰 104。
    let after_kill =
        parse("101 1 101 child\n102 1 102 detached\n103 1 103 spawned\n104 10 104 peer");
    assert_eq!(captured.reap_plan(10, &after_kill), vec![101, 102, 103]);
}

#[test]
fn shutdown_snapshot_reaps_detached_baseline_residents_under_same_root() {
    let start = parse("100 10 100 cli\n101 100 101 mcp\n105 100 105 old_mcp");
    let before = Children::from_snapshot(100, 10, &start).expect("轮次基线");
    // 停机前常驻独立进程组 MCP 101 已重挂到 ppid=1，105 已被其他进程复用。
    let stop = parse("100 10 100 cli\n101 1 101 mcp\n102 100 102 tool\n105 1 105 reused");
    let tree = Children::shutdown_snapshot(100, 10, &stop, Some(&before)).expect("停机");
    let after = parse("101 1 101 mcp\n102 1 102 tool\n105 1 105 reused\n109 10 109 peer");
    assert_eq!(tree.reap_plan(10, &after), vec![101, 102]);
}

#[test]
fn shutdown_snapshot_falls_back_when_root_already_exited() {
    let start = parse("100 10 100 cli\n101 100 101 mcp");
    let before = Children::from_snapshot(100, 10, &start).expect("轮次基线");
    let during = parse("100 10 100 cli\n101 100 101 mcp\n102 100 102 tool\n103 100 103 tool");
    before.since_snapshot(10, &during).expect("记录本轮后代");
    // 根进程 100 已退出不可见：应合并基线常驻 101 与本轮观测 102，并拒绝复用 PID 103 与同级 104。
    let exited = parse("101 1 101 mcp\n102 1 102 tool\n103 1 103 reused\n104 10 104 peer");
    assert!(Children::shutdown_snapshot(999, 10, &exited, Some(&before)).is_none());
    let fallback = Children::shutdown_snapshot(100, 10, &exited, Some(&before)).expect("退化停机");
    assert_eq!(fallback.reap_plan(10, &exited), vec![101, 102]);
    // `child.id() == None` 时直接从 `before.for_exited_root()` 构造退化快照，仅回收已验证成员且严禁裸扫 pgid=root.pid。
    let exited_with_bare_pgid = parse(
        "101 1 101 mcp\n102 1 102 tool\n103 1 103 reused\n104 10 104 peer\n199 1 100 unrelated_same_pgid",
    );
    assert_eq!(
        before
            .for_exited_root()
            .reap_plan(10, &exited_with_bare_pgid),
        vec![101, 102]
    );
}

#[test]
fn turn_reap_never_kills_new_turn_direct_children_under_same_root() {
    let baseline = parse("100 10 100 cli\n101 100 101 resident");
    let before = Children::from_snapshot(100, 10, &baseline).expect("基线");
    let during_turn1 = parse("100 10 100 cli\n101 100 101 resident\n102 100 102 old_tool");
    let turn1 = before.since_snapshot(10, &during_turn1).expect("旧轮采样");
    // 旧轮结束后，同一根进程 100 立即开启新轮并派生直接子进程 120 与其孙进程 121；
    // 同时旧轮工具 102 已脱离且派生 103。轮次回收只能清理 102/103，绝不能误杀 120/121。
    let during_turn2 = parse(
        "100 10 100 cli\n101 100 101 resident\n102 1 102 old_tool\n103 102 103 old_sub\n120 100 120 new_tool\n121 120 121 new_sub",
    );
    assert_eq!(turn1.reap_plan(10, &during_turn2), vec![102, 103]);
    // 对比整树停机回收：停机时 100 树下全部非基线成员（含 120/121）均须回收。
    let shutdown =
        Children::shutdown_snapshot(100, 10, &during_turn2, Some(&before)).expect("停机");
    let plan = shutdown.reap_plan(10, &during_turn2);
    assert_eq!(
        plan.into_iter().collect::<HashSet<_>>(),
        HashSet::from([101, 102, 103, 120, 121])
    );
}

#[test]
fn same_group_orphans_are_captured_and_reaped_even_after_leader_exits_on_sigterm() {
    // 102 已在停机前脱离中间父进程过继给 ppid=1，但仍留在组长 100 的进程组内；
    // 103 为 102 另建进程组的子进程；104 为被复用的无关进程；105 为同 owner 下的兄弟会话。
    let before_term = parse(
        "10 1 10 hub\n100 10 100 cli\n102 1 100 orphan_worker\n103 102 103 sub_tool\n105 10 105 peer",
    );
    let captured = Children::shutdown_snapshot(100, 10, &before_term, None).expect("停机前快照");
    assert!(
        !captured.is_empty(),
        "仅存 ppid=1 同组 worker 时快照不得为空，确保组长响应 SIGTERM 先退出后仍执行 reap"
    );
    assert_eq!(
        captured
            .members
            .iter()
            .map(|p| p.pid)
            .collect::<HashSet<_>>(),
        HashSet::from([102, 103])
    );

    // 组长 100 先响应 SIGTERM 退出，102 忽略 SIGTERM 存活且新派生 106，103 被其他进程复用启动时间变化。
    let after_leader_exited = parse(
        "10 1 10 hub\n102 1 100 orphan_worker\n103 1 103 reused\n105 10 105 peer\n106 102 100 late",
    );
    assert_eq!(captured.reap_plan(10, &after_leader_exited), vec![102, 106]);
}

#[test]
fn fast_exit_window_same_group_descendants_and_detached_grandchildren_are_reaped() {
    // 停机前快照仅见根进程 100（members 为空），随后 100 在 SIGTERM 窗口期派生 101(同组) 与 102(换组孙进程) 并快退。
    let before_term = parse("5 1 5 init_anc\n10 5 10 hub\n100 10 100 cli\n105 10 105 peer");
    let captured = Children::shutdown_snapshot(100, 10, &before_term, None).expect("停机前快照");
    assert!(captured.is_empty());

    let after_fast_exit = parse(
        "5 1 5 init_anc\n10 5 10 hub\n101 1 100 late_child\n102 101 102 detached_grand\n105 10 105 peer",
    );
    assert_eq!(captured.reap_plan(10, &after_fast_exit), vec![101, 102]);

    // 若 100 已被内核复用为无关进程，绝不可按 pgid=100 误杀新进程组后代。
    let reused_root = parse(
        "5 1 5 init_anc\n10 5 10 hub\n100 10 100 new_cli\n101 100 100 new_child\n105 10 105 peer",
    );
    assert!(captured.reap_plan(10, &reused_root).is_empty());
}

#[test]
fn reap_plan_skips_zombie_entries_while_keeping_live_descendants() {
    let start = index_records(crate::proc_ops::parse_process_records_with_stat(
        "10 1 10 Ss Mon Dec 5 10:00:00 2026\n\
         100 10 100 Ss Mon Dec 5 10:00:01 2026\n\
         101 100 100 S Mon Dec 5 10:00:02 2026\n",
    ));
    let captured = Children::shutdown_snapshot(100, 10, &start, None).expect("停机快照");
    let now = index_records(crate::proc_ops::parse_process_records_with_stat(
        "10 1 10 Ss Mon Dec 5 10:00:00 2026\n\
         101 1 100 Z Mon Dec 5 10:00:02 2026\n\
         102 1 100 S Mon Dec 5 10:00:03 2026\n",
    ));
    assert_eq!(captured.reap_plan(10, &now), vec![102]);
}

#[tokio::test]
async fn terminate_sends_sigterm_to_non_group_leader_child() -> Result<(), String> {
    use std::process::Stdio;
    use tokio::io::{AsyncBufReadExt, BufReader};
    use tokio::process::Command;

    // 刻意不设 `.process_group(0)`，验证 `children.is_none()` 时回退 `kill_pid(pid, Term)`。
    let script = r#"
        trap 'echo GOT_TERM; exit 0' TERM
        echo READY
        read dummy
    "#;
    let mut child = Command::new("/bin/sh")
        .args(["-c", script])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .kill_on_drop(true)
        .spawn()
        .map_err(|e| format!("启动非独立组子进程失败: {e}"))?;
    let _stdin_keepalive = child.stdin.take();
    let stdout = child.stdout.take().ok_or("缺少 stdout")?;
    let mut lines = BufReader::new(stdout).lines();

    let first = timeout(Duration::from_secs(2), lines.next_line())
        .await
        .map_err(|_| "等待 READY 超时".to_owned())?
        .map_err(|e| e.to_string())?;
    assert_eq!(first.as_deref(), Some("READY"));

    terminate(&mut child).await;

    let second = timeout(Duration::from_secs(2), lines.next_line())
        .await
        .map_err(|_| "等待 GOT_TERM 超时".to_owned())?
        .map_err(|e| e.to_string())?;
    assert_eq!(
        second.as_deref(),
        Some("GOT_TERM"),
        "非独立进程组子进程必须收到 SIGTERM 而非盲调 killpg 失效"
    );
    Ok(())
}

#[tokio::test]
async fn terminate_reaps_same_group_grandchild_spawned_before_fast_root_exit() -> Result<(), String>
{
    use std::path::Path;
    use std::process::Stdio;
    use tokio::io::{AsyncBufReadExt, BufReader};

    // 根进程启动时无任何子进程（停机前 `children.is_empty() == true`）；
    // 收到 SIGTERM 后在 trap 中派生同组常驻孙进程（通过 fd 3 继承管道保活，零 sleep），输出 PID 后立刻退出（400ms 内 exited == true）。
    let script = r#"
        exec 3<&0
        trap '
            /bin/cat <&3 >/dev/null &
            grand_pid=$!
            echo "GRAND $grand_pid"
            exit 0
        ' TERM
        echo READY
        read dummy
    "#;
    let mut cmd = crate::agent_command(Path::new("/bin/sh"), Path::new("."));
    cmd.args(["-c", script])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null());
    let mut child = cmd
        .spawn()
        .map_err(|e| format!("启动独立组根进程失败: {e}"))?;
    let _stdin_keepalive = child.stdin.take();
    let stdout = child.stdout.take().ok_or("缺少 stdout")?;
    let mut lines = BufReader::new(stdout).lines();

    let ready = timeout(Duration::from_secs(2), lines.next_line())
        .await
        .map_err(|_| "等待 READY 超时".to_owned())?
        .map_err(|e| e.to_string())?;
    assert_eq!(ready.as_deref(), Some("READY"));

    terminate(&mut child).await;

    // 根进程在 exit 0 前已同步输出 `GRAND <pid>`，此处强断言必须读到并确认该孙进程已被 SIGKILL 彻底回收。
    let grand_line = timeout(Duration::from_secs(2), lines.next_line())
        .await
        .map_err(|_| "读取 GRAND PID 超时".to_owned())?
        .map_err(|e| e.to_string())?
        .ok_or("stdout 提前结束，未输出 GRAND PID")?;
    let grand_pid: u32 = grand_line
        .strip_prefix("GRAND ")
        .ok_or_else(|| format!("非预期的孙进程输出: {grand_line}"))?
        .trim()
        .parse()
        .map_err(|_| format!("解析 GRAND PID 失败: {grand_line}"))?;
    assert!(grand_pid > 1);

    timeout(Duration::from_secs(2), async {
        loop {
            if crate::process_identity(grand_pid).await.is_none() {
                break;
            }
            tokio::task::yield_now().await;
        }
    })
    .await
    .map_err(|_| format!("根进程快退窗口派生的同组孙进程 {grand_pid} 发生逃逸未回收"))?;
    Ok(())
}

#[test]
fn sub_leader_same_group_double_fork_orphan_is_captured_and_reaped() {
    // 100(root) -> 101(同组) -> 102(setsid 独立子组长 pgid=102) -> (mid 已退出) -> 104(ppid=1, pgid=102 孤儿 leaf)。
    // 105 为 104 另建进程组并 double-fork 的 106(ppid=1, pgid=105)。
    let start = parse(
        "10 1 10 hub\n\
         100 10 100 cli\n\
         101 100 100 mid\n\
         102 101 102 sub_leader\n\
         104 1 102 leaf\n\
         105 104 105 sub_leader2\n\
         106 1 105 leaf2\n\
         200 10 200 peer\n",
    );
    let captured = Children::shutdown_snapshot(100, 10, &start, None).expect("停机前快照");
    assert_eq!(
        captured
            .members
            .iter()
            .map(|p| p.pid)
            .collect::<HashSet<_>>(),
        HashSet::from([101, 102, 104, 105, 106])
    );

    // 即使 100 与 102 均已退出，reap_plan 仍应通过已记录独立子组长 102/105 补扫出同组孤儿 104/106，且不碰 200。
    let after_leader_exit =
        parse("10 1 10 hub\n104 1 102 leaf\n106 1 105 leaf2\n200 10 200 peer\n");
    assert_eq!(captured.reap_plan(10, &after_leader_exit), vec![104, 106]);

    // 若同组中混入兄弟会话 200，安全守卫必须跳过该组避免误杀。
    let unsafe_group = parse(
        "10 1 10 hub\n\
         100 10 100 cli\n\
         102 100 102 sub_leader\n\
         104 1 102 leaf\n\
         200 10 102 peer_same_pgid\n",
    );
    let safe_captured =
        Children::shutdown_snapshot(100, 10, &unsafe_group, None).expect("停机前快照");
    assert!(!safe_captured.members.iter().any(|p| p.pid == 200));
    assert!(!safe_captured.members.iter().any(|p| p.pid == 104));
}

#[test]
fn non_leader_child_calling_setsid_during_fast_root_exit_is_still_reaped() {
    // 停机前 101 为 100 的非组长子进程（pgid=100），102 为 101 的子进程（pgid=100）。
    let start = parse(
        "10 1 10 hub\n\
         100 10 100 cli\n\
         101 100 100 worker\n\
         102 101 100 helper\n\
         200 10 200 peer\n",
    );
    let captured = Children::shutdown_snapshot(100, 10, &start, None).expect("停机前快照");

    // SIGTERM 宽限期内根进程 100 快退，101 调 setsid()（pgid=101, ppid=1），
    // 其派生的 103(ppid=1, pgid=101) double-fork 孤儿也应一并命中；104 为被外部复用的无关进程（ppid=999）。
    let after_fast_exit = parse(
        "10 1 10 hub\n\
         101 1 101 worker\n\
         103 1 101 orphan_from_worker\n\
         200 10 200 peer\n",
    );
    let mut promoted = HashSet::new();
    let plan1 = captured.reap_plan_with(10, &after_fast_exit, &mut promoted);
    assert_eq!(plan1, vec![101, 103]);
    assert!(promoted.contains(&101));

    // 第二轮中 101 已退出，依赖 promoted_leaders 仍可继续清理残留的 103。
    let round2 = parse("10 1 10 hub\n103 1 101 orphan_from_worker\n200 10 200 peer\n");
    assert_eq!(
        captured.reap_plan_with(10, &round2, &mut promoted),
        vec![103]
    );

    // 若原非组长 101 的 PID 在非 ppid<=1 且非已跟踪父进程下被外部复用（如 ppid=999），必须拒绝误杀。
    let external_reused = parse("10 1 10 hub\n101 999 101 worker\n200 10 200 peer\n");
    assert!(captured.reap_plan(10, &external_reused).is_empty());

    // 根进程未快退（走 refresh_snapshot）时，已脱离自举的非组长 101 与已退出子组长的同组孤儿也必须保留。
    let with_sub_leader = parse(
        "10 1 10 hub\n100 10 100 cli\n101 100 100 worker\n105 100 105 sub\n106 1 105 orphan\n",
    );
    let mut refreshed = Children::shutdown_snapshot(100, 10, &with_sub_leader, None).expect("初采");
    let grace = parse("10 1 10 hub\n100 10 100 cli\n101 1 101 worker\n106 1 105 orphan\n");
    refreshed.refresh_snapshot(10, &grace);
    assert_eq!(refreshed.reap_plan(10, &grace), vec![101, 106]);
}

#[test]
fn since_snapshot_keeps_self_promoted_descendant_and_exited_sub_leader_with_orphans() {
    let baseline = parse("10 1 10 hub\n100 10 100 cli\n200 10 200 peer");
    let before = Children::from_snapshot(100, 10, &baseline).expect("轮次基线");

    // 观测到非组长 101（pgid=100）与独立子组长 102（pgid=102）。
    let during1 = parse(
        "10 1 10 hub\n\
         100 10 100 cli\n\
         101 100 100 non_leader\n\
         102 100 102 sub_leader\n\
         200 10 200 peer",
    );
    before.since_snapshot(10, &during1).expect("首次采样");

    // 101 调 setsid() 自举（ppid=1, pgid=101）且 102 已退出但留有 double-fork 同组孤儿 104（ppid=1, pgid=102）。
    // 105 为外部复用伪造场景（非组长 105 若被外部父进程 999 接管应被拒绝）。
    let during2 = parse(
        "10 1 10 hub\n\
         100 10 100 cli\n\
         101 1 101 non_leader\n\
         104 1 102 orphan_leaf\n\
         200 10 200 peer",
    );
    let turn = before.since_snapshot(10, &during2).expect("二次采样");
    let observed_pids: HashSet<u32> = turn.members.iter().map(|p| p.pid).collect();
    assert_eq!(observed_pids, HashSet::from([101, 102]));
    assert_eq!(turn.reap_plan(10, &during2), vec![101, 104]);

    // 后续 101 也退出并留有同组孤儿 103（ppid=1, pgid=101）：因自举时已升级组号，仍应保留并回收 103 与 104。
    let during3 = parse(
        "10 1 10 hub\n\
         100 10 100 cli\n\
         103 1 101 orphan_from_promoted\n\
         104 1 102 orphan_leaf\n\
         200 10 200 peer",
    );
    let turn3 = before.since_snapshot(10, &during3).expect("三次采样");
    assert_eq!(turn3.reap_plan(10, &during3), vec![103, 104]);

    // 停机快照同样应保留 103 与 104；且当组内混入兄弟会话 200 时不再保留已退出子组长。
    let shutdown = Children::shutdown_snapshot(100, 10, &during3, Some(&before)).expect("停机快照");
    assert_eq!(shutdown.reap_plan(10, &during3), vec![103, 104]);

    let unsafe_peer = parse(
        "10 1 10 hub\n\
         100 10 100 cli\n\
         104 1 102 orphan_leaf\n\
         200 10 102 peer",
    );
    let safe_turn = before.since_snapshot(10, &unsafe_peer).expect("安全过滤");
    assert!(!safe_turn.members.iter().any(|p| p.pid == 102));

    // 若非组长 106 自举后在外部父进程（ppid=999）下出现同秒复用，必须驱逐。
    let before2 = Children::from_snapshot(100, 10, &baseline).expect("基线2");
    let d_a = parse("10 1 10 hub\n100 10 100 cli\n106 100 100 worker");
    before2.since_snapshot(10, &d_a).expect("采样A");
    let d_b = parse("10 1 10 hub\n100 10 100 cli\n106 999 106 worker");
    let t_b = before2.since_snapshot(10, &d_b).expect("采样B");
    assert!(t_b.members.is_empty());
}

#[tokio::test]
async fn terminate_without_ps_kills_group_and_reaps_without_dropping_before() -> Result<(), String>
{
    use std::path::Path;
    use std::process::Stdio;
    use tokio::io::{AsyncBufReadExt, BufReader};

    let script = r#"
        exec 3<&0
        trap '' TERM
        /bin/cat <&3 >/dev/null &
        echo "GRAND $!"
        /bin/cat <&3 >/dev/null
    "#;
    let mut child = crate::agent_command(Path::new("/bin/sh"), Path::new("."))
        .args(["-c", script])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .map_err(|e| format!("启动测试根进程失败: {e}"))?;
    let _stdin = child.stdin.take();
    let root_pid = child.id().ok_or("缺少 root_pid")?;
    let mut lines = BufReader::new(child.stdout.take().ok_or("缺少 stdout")?).lines();
    let grand_pid: u32 = timeout(Duration::from_secs(2), lines.next_line())
        .await
        .map_err(|_| "等待 GRAND 超时".to_owned())?
        .map_err(|e| e.to_string())?
        .and_then(|l| l.strip_prefix("GRAND ").and_then(|s| s.trim().parse().ok()))
        .ok_or("解析 GRAND PID 失败")?;
    assert!(crate::process_identity(grand_pid).await.is_some());

    let mut calls = 0usize;
    let before = Children::capture(Some(root_pid)).await;
    terminate_with_turn_using(&mut child, before.as_ref(), || {
        calls += 1;
        async { None }
    })
    .await;
    assert_eq!(calls, 3, "ps 失败后必须重试并在 reap 阶段保留 before");
    assert!(child.id().is_none(), "根进程必须已 wait 回收");
    timeout(Duration::from_secs(2), async {
        while crate::process_identity(grand_pid).await.is_some() {
            tokio::task::yield_now().await;
        }
    })
    .await
    .map_err(|_| format!("ps 不可用时同组孙进程 {grand_pid} 泄漏"))?;
    Ok(())
}
