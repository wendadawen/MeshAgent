//! `verified_kill` 边界回归测试（非组长脱离自举、子组长 double-fork、取消脱钩与僵尸态过滤）。

use std::collections::{HashMap, HashSet};
use std::io;
use std::time::Duration;

use super::imp::{KillPolicy, TreeKillOps, kill_process_tree_with};
use super::kill_process_tree_verified;
use super::tree_index::{TreeContext, collect_verified_subtree_top_down, expand_live_tracked};
use crate::ProcessSignal;
use crate::proc_ops::{ProcessRecord, parse_process_records_with_stat};

const ZERO_POLICY: KillPolicy = KillPolicy {
    term_grace: Duration::ZERO,
    kill_grace: Duration::ZERO,
    poll_step: Duration::ZERO,
    max_kill_rounds: 3,
};

#[test]
fn expand_live_tracked_keeps_descendant_calling_setsid_after_target_exits() {
    let initial = parse_process_records_with_stat(
        "50 1 50 Ss Mon Dec 5 10:00:00 2026\n\
         100 50 100 Ss Mon Dec 5 10:00:01 2026\n\
         101 100 100 S Mon Dec 5 10:00:02 2026\n\
         102 101 100 S Mon Dec 5 10:00:02 2026\n\
         104 100 100 S Mon Dec 5 10:00:02 2026\n",
    );
    let subtree = collect_verified_subtree_top_down(50, 100, 101, &initial).expect("初始子树");
    let subtree_pids: HashSet<u32> = subtree.iter().map(|r| r.pid).collect();
    let mut ctx = TreeContext::from_snapshot(50, 100, subtree[0].clone(), &initial, &subtree_pids)
        .expect("ctx");
    let mut tracked: HashMap<u32, ProcessRecord> =
        subtree.into_iter().map(|r| (r.pid, r)).collect();

    // 目标 101 退出后，原非组长子孙 102 调用 setsid()/setpgid(0,0)（ppid=1, pgid=102），
    // 并 double-fork 产生孤儿 103（ppid=1, pgid=102）；兄弟 104 不得被误伤。
    let next = parse_process_records_with_stat(
        "50 1 50 Ss Mon Dec 5 10:00:00 2026\n\
         100 50 100 Ss Mon Dec 5 10:00:01 2026\n\
         102 1 102 S Mon Dec 5 10:00:02 2026\n\
         103 1 102 S Mon Dec 5 10:00:03 2026\n\
         104 100 100 S Mon Dec 5 10:00:02 2026\n",
    );
    let live = expand_live_tracked(&mut ctx, &mut tracked, &next);
    let pids: HashSet<u32> = live.iter().map(|r| r.pid).collect();
    assert_eq!(pids, HashSet::from([102, 103]));
    assert!(tracked.contains_key(&102));
    assert!(tracked.contains_key(&103));

    // 若非组长 102 在外部父进程（如 ppid=999）下被同秒复用，必须拒绝并驱逐。
    let mut tracked_reused: HashMap<u32, ProcessRecord> = initial
        .iter()
        .filter(|r| r.pid == 101 || r.pid == 102)
        .map(|r| (r.pid, r.clone()))
        .collect();
    let reused = parse_process_records_with_stat(
        "50 1 50 Ss Mon Dec 5 10:00:00 2026\n\
         100 50 100 Ss Mon Dec 5 10:00:01 2026\n\
         102 999 102 S Mon Dec 5 10:00:02 2026\n",
    );
    assert!(expand_live_tracked(&mut ctx, &mut tracked_reused, &reused).is_empty());
    assert!(!tracked_reused.contains_key(&102));
}

#[test]
fn collect_subtree_follows_nested_sub_leader_same_group_orphans() {
    let rows = parse_process_records_with_stat(
        "50 1 50 Ss Mon Dec 5 10:00:00 2026\n\
         100 50 100 Ss Mon Dec 5 10:00:01 2026\n\
         101 100 100 S Mon Dec 5 10:00:02 2026\n\
         102 101 102 S Mon Dec 5 10:00:02 2026\n\
         103 1 102 S Mon Dec 5 10:00:02 2026\n\
         104 103 104 S Mon Dec 5 10:00:02 2026\n\
         105 1 104 S Mon Dec 5 10:00:02 2026\n",
    );
    let subtree = collect_verified_subtree_top_down(50, 100, 101, &rows).expect("嵌套子组长子树");
    let pids: HashSet<u32> = subtree.iter().map(|r| r.pid).collect();
    assert_eq!(pids, HashSet::from([101, 102, 103, 104, 105]));
}

#[tokio::test]
async fn zombie_target_returning_eperm_on_killpg_is_treated_as_exited() {
    struct ZombieOps {
        snap: Vec<ProcessRecord>,
    }

    impl TreeKillOps for ZombieOps {
        async fn snapshot(&self) -> Option<Vec<ProcessRecord>> {
            Some(self.snap.clone())
        }

        async fn identity(&self, pid: u32) -> Option<(u32, String)> {
            // 与真实 `process_identity` 一致：过滤 stat=Z 僵尸进程。
            self.snap
                .iter()
                .find(|r| r.pid == pid && !r.zombie)
                .map(|r| (r.pgid, r.started.clone()))
        }

        fn send_pid(&self, _pid: u32, _signal: ProcessSignal) -> io::Result<()> {
            Err(io::Error::from(io::ErrorKind::PermissionDenied))
        }

        fn send_group(&self, _pgid: u32, _signal: ProcessSignal) -> io::Result<()> {
            Err(io::Error::from(io::ErrorKind::PermissionDenied))
        }
    }

    let snap = parse_process_records_with_stat(
        "50 1 50 Ss Mon Dec 5 10:00:00 2026\n\
         100 50 100 Ss Mon Dec 5 10:00:01 2026\n\
         101 100 101 Z Mon Dec 5 10:00:02 2026\n",
    );
    let ops = ZombieOps { snap };
    let res = kill_process_tree_with(&ops, 50, 100, 101, ZERO_POLICY).await;
    assert_eq!(
        res.expect_err("僵尸目标应视为已退出返回 NotFound").kind(),
        io::ErrorKind::NotFound
    );
}

#[tokio::test]
async fn zombie_setsid_leader_with_live_same_group_orphan_still_reaps_orphan() {
    struct ZombieLeaderOps {
        snaps: std::sync::Mutex<std::collections::VecDeque<Vec<ProcessRecord>>>,
        last: std::sync::Mutex<Vec<ProcessRecord>>,
        calls: std::sync::Mutex<Vec<(u32, ProcessSignal)>>,
        reaped_before_check: bool,
        reused_override: Option<(u32, bool, String)>,
    }

    impl TreeKillOps for ZombieLeaderOps {
        async fn snapshot(&self) -> Option<Vec<ProcessRecord>> {
            let next = self.snaps.lock().expect("snaps").pop_front();
            match next {
                Some(rows) => {
                    *self.last.lock().expect("last") = rows.clone();
                    Some(rows)
                }
                None => Some(self.last.lock().expect("last").clone()),
            }
        }

        async fn identity(&self, pid: u32) -> Option<(u32, String)> {
            let (pgid, zombie, started) = self.identity_raw(pid).await?;
            (!zombie).then_some((pgid, started))
        }

        async fn identity_raw(&self, pid: u32) -> Option<(u32, bool, String)> {
            if pid == 101 {
                if self.reaped_before_check {
                    return None;
                }
                if let Some(ov) = &self.reused_override {
                    return Some(ov.clone());
                }
            }
            self.last
                .lock()
                .expect("last")
                .iter()
                .find(|r| r.pid == pid)
                .map(|r| (r.pgid, r.zombie, r.started.clone()))
        }

        fn send_pid(&self, pid: u32, signal: ProcessSignal) -> io::Result<()> {
            self.calls.lock().expect("calls").push((pid, signal));
            if signal == ProcessSignal::Kill {
                self.last.lock().expect("last").retain(|r| r.pid != pid);
            }
            Ok(())
        }

        fn send_group(&self, _pgid: u32, _signal: ProcessSignal) -> io::Result<()> {
            Ok(())
        }
    }

    let snap0 = parse_process_records_with_stat(
        "50 1 50 Ss Mon Dec 5 10:00:00 2026\n\
         100 50 100 Ss Mon Dec 5 10:00:01 2026\n\
         101 100 101 Z Mon Dec 5 10:00:02 2026\n\
         102 1 101 S Mon Dec 5 10:00:03 2026\n",
    );
    let snap_cleared = parse_process_records_with_stat(
        "50 1 50 Ss Mon Dec 5 10:00:00 2026\n\
         100 50 100 Ss Mon Dec 5 10:00:01 2026\n\
         101 100 101 Z Mon Dec 5 10:00:02 2026\n",
    );

    // 1. 僵尸 setsid 组长身份未复用时，必须跳过 101 并清理存活同组孤儿 102。
    let ops = ZombieLeaderOps {
        last: std::sync::Mutex::new(snap0.clone()),
        snaps: std::sync::Mutex::new(std::collections::VecDeque::from([
            snap0.clone(),
            snap0.clone(),
            snap_cleared.clone(),
        ])),
        calls: std::sync::Mutex::new(Vec::new()),
        reaped_before_check: false,
        reused_override: None,
    };
    kill_process_tree_with(&ops, 50, 100, 101, ZERO_POLICY)
        .await
        .expect("僵尸组长挂有存活孤儿时不得返回 NotFound");
    assert_eq!(
        *ops.calls.lock().expect("calls"),
        vec![(102, ProcessSignal::Term), (102, ProcessSignal::Kill)]
    );

    // 2. 快照后至发信号前僵尸组长恰好被回收（identity_raw=None），仍须继续清理存活孤儿 102。
    let ops_reaped = ZombieLeaderOps {
        last: std::sync::Mutex::new(snap0.clone()),
        snaps: std::sync::Mutex::new(std::collections::VecDeque::from([
            snap0.clone(),
            snap0.clone(),
            snap_cleared,
        ])),
        calls: std::sync::Mutex::new(Vec::new()),
        reaped_before_check: true,
        reused_override: None,
    };
    kill_process_tree_with(&ops_reaped, 50, 100, 101, ZERO_POLICY)
        .await
        .expect("僵尸组长刚被回收时仍须清理存活孤儿");
    assert_eq!(
        *ops_reaped.calls.lock().expect("calls"),
        vec![(102, ProcessSignal::Term), (102, ProcessSignal::Kill)]
    );

    // 3. 若僵尸组长 PID 在发信号前被新进程复用（started 不匹配），必须拒绝发信号返回 NotFound。
    let ops_reused = ZombieLeaderOps {
        last: std::sync::Mutex::new(snap0.clone()),
        snaps: std::sync::Mutex::new(std::collections::VecDeque::from([snap0])),
        calls: std::sync::Mutex::new(Vec::new()),
        reaped_before_check: false,
        reused_override: Some((101, false, "Mon Dec 5 10:00:09 2026".to_owned())),
    };
    let err = kill_process_tree_with(&ops_reused, 50, 100, 101, ZERO_POLICY)
        .await
        .expect_err("PID 复用时必须返回 NotFound");
    assert_eq!(err.kind(), io::ErrorKind::NotFound);
    assert!(ops_reused.calls.lock().expect("calls").is_empty());
}

#[cfg(unix)]
#[tokio::test]
async fn cancelling_kill_process_tree_verified_during_sigterm_grace_still_escalates_sigkill()
-> Result<(), String> {
    use std::path::Path;
    use std::process::Stdio;
    use tokio::io::{AsyncBufReadExt, BufReader};

    // 模拟屏蔽 SIGTERM 的子进程：收到 SIGTERM 时打印 GOT_TERM 后继续阻塞不退出，直到被 SIGKILL 结束。
    let script = r#"
        exec 3<&0
        /bin/sh -c 'trap "echo GOT_TERM" TERM; echo "TARGET $$"; while :; do read _ <&3 || :; done' &
        wait
    "#;
    let mut agent = crate::agent_command(Path::new("/bin/sh"), Path::new("."))
        .args(["-c", script])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .map_err(|e| format!("启动模拟 Agent 失败: {e}"))?;
    let _stdin_keepalive = agent.stdin.take();
    let agent_pid = agent.id().ok_or("缺少 Agent PID")?;
    let stdout = agent.stdout.take().ok_or("缺少 stdout")?;
    let mut lines = BufReader::new(stdout).lines();

    let target_line = tokio::time::timeout(Duration::from_secs(2), lines.next_line())
        .await
        .map_err(|_| "等待 TARGET PID 超时".to_owned())?
        .map_err(|e| e.to_string())?
        .ok_or("stdout 提前结束")?;
    let target_pid: u32 = target_line
        .strip_prefix("TARGET ")
        .ok_or_else(|| format!("非预期输出: {target_line}"))?
        .trim()
        .parse()
        .map_err(|_| format!("解析 TARGET PID 失败: {target_line}"))?;

    // 在收到 GOT_TERM（表示已发出 SIGTERM 且正处于 350ms 宽限期）瞬间取消外层 Future，
    // 验证后台脱钩任务仍会完成快照重扫并升级发送 SIGKILL。
    let kill_fut = kill_process_tree_verified(agent_pid, target_pid);
    tokio::pin!(kill_fut);
    let mut saw_term = false;
    let wait_term = tokio::time::timeout(Duration::from_secs(2), async {
        loop {
            tokio::select! {
                _ = &mut kill_fut => break,
                line = lines.next_line() => {
                    if let Ok(Some(text)) = line
                        && text.trim() == "GOT_TERM"
                    {
                        saw_term = true;
                        break;
                    }
                }
            }
        }
    })
    .await;
    assert!(wait_term.is_ok(), "等待 GOT_TERM 超时");
    assert!(saw_term, "目标进程应先收到 SIGTERM 再取消外层 Future");
    // 此处离开 `kill_fut` 作用域即模拟网关客户端在 350ms 宽限期断连取消。

    tokio::time::timeout(Duration::from_secs(3), async {
        loop {
            if crate::process_identity(target_pid).await.is_none() {
                break;
            }
            tokio::task::yield_now().await;
        }
    })
    .await
    .map_err(|_| format!("外层 Future 取消后屏蔽 SIGTERM 的目标进程 {target_pid} 逃逸存活"))?;

    crate::terminate(&mut agent).await;
    Ok(())
}

#[tokio::test]
async fn non_leader_target_spawning_grandchild_in_term_trap_and_exiting_fast_is_reaped() {
    struct FastExitOps {
        snaps: std::sync::Mutex<std::collections::VecDeque<Vec<ProcessRecord>>>,
        last: std::sync::Mutex<Vec<ProcessRecord>>,
        calls: std::sync::Mutex<Vec<(u32, ProcessSignal)>>,
    }

    impl TreeKillOps for FastExitOps {
        async fn snapshot(&self) -> Option<Vec<ProcessRecord>> {
            let next = self.snaps.lock().expect("snaps").pop_front();
            match next {
                Some(rows) => {
                    *self.last.lock().expect("last") = rows.clone();
                    Some(rows)
                }
                None => Some(self.last.lock().expect("last").clone()),
            }
        }

        async fn identity(&self, pid: u32) -> Option<(u32, String)> {
            self.last
                .lock()
                .expect("last")
                .iter()
                .find(|r| r.pid == pid && !r.zombie)
                .map(|r| (r.pgid, r.started.clone()))
        }

        fn send_pid(&self, pid: u32, signal: ProcessSignal) -> io::Result<()> {
            self.calls.lock().expect("calls").push((pid, signal));
            if signal == ProcessSignal::Kill {
                self.last.lock().expect("last").retain(|r| r.pid != pid);
            }
            Ok(())
        }

        fn send_group(&self, _pgid: u32, _signal: ProcessSignal) -> io::Result<()> {
            panic!("不得向包含 root 的共享进程组发送 group 信号");
        }
    }

    // 初始：101 是非组长（pgid=100），104 是基线兄弟，108 是基线旧孤儿（ppid=1, pgid=100）。
    let snap0 = parse_process_records_with_stat(
        "50 1 50 Ss Mon Dec 5 10:00:00 2026\n\
         100 50 100 Ss Mon Dec 5 10:00:01 2026\n\
         101 100 100 S Mon Dec 5 10:00:02 2026\n\
         104 100 100 S Mon Dec 5 10:00:02 2026\n\
         108 1 100 S Mon Dec 5 10:00:01 2026\n",
    );
    // 阶段 2 快照：101 收到 SIGTERM 后在 trap 内派生同组孙进程 102 并快退（先处于未回收僵尸态 Z，
    // 内核已将 102 过继为 ppid=1, pgid=100），仍必须触发同组孤儿补扫并终止 102。
    let snap1 = parse_process_records_with_stat(
        "50 1 50 Ss Mon Dec 5 10:00:00 2026\n\
         100 50 100 Ss Mon Dec 5 10:00:01 2026\n\
         101 100 100 Z Mon Dec 5 10:00:02 2026\n\
         102 1 100 S Mon Dec 5 10:00:03 2026\n\
         104 100 100 S Mon Dec 5 10:00:02 2026\n\
         108 1 100 S Mon Dec 5 10:00:01 2026\n",
    );
    // 全机快照不是同一瞬间拍的：可能 101 仍在列，而它刚派生的 102 已经过继。
    let mut torn = snap1.clone();
    for r in torn.iter_mut().filter(|r| r.pid == 101) {
        r.zombie = false;
    }
    for snaps in [vec![snap0.clone(), snap1.clone()], vec![snap0, torn, snap1]] {
        let ops = FastExitOps {
            last: std::sync::Mutex::new(snaps[0].clone()),
            snaps: std::sync::Mutex::new(snaps.into()),
            calls: std::sync::Mutex::new(Vec::new()),
        };
        let policy = KillPolicy {
            term_grace: Duration::from_millis(20),
            poll_step: Duration::from_millis(1),
            ..ZERO_POLICY
        };
        kill_process_tree_with(&ops, 50, 100, 101, policy)
            .await
            .expect("快退派生的同组孙进程必须被补扫并终止");
        let calls = ops.calls.lock().expect("calls").clone();
        assert_eq!(
            calls,
            vec![(101, ProcessSignal::Term), (102, ProcessSignal::Kill)]
        );
    }
}

#[cfg(unix)]
#[tokio::test]
async fn real_non_leader_fast_exit_trap_grandchild_is_reaped() -> Result<(), String> {
    use std::path::Path;
    use std::process::Stdio;
    use tokio::io::{AsyncBufReadExt, BufReader};

    let script = r#"
        exec 3<&0
        /bin/cat <&3 >/dev/null &
        sibling=$!
        /bin/sh -c '
            trap "/bin/cat <&3 >/dev/null & echo \"GRAND \$!\"; exit 0" TERM
            echo "TARGET $$"
            while :; do read _ <&3 || :; done
        ' &
        mid=$!
        echo "SIBLING $sibling"
        wait $mid 2>/dev/null
        wait $sibling 2>/dev/null
    "#;
    let mut agent = crate::agent_command(Path::new("/bin/sh"), Path::new("."))
        .args(["-c", script])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .map_err(|e| format!("启动模拟 Agent 失败: {e}"))?;
    let _stdin_keepalive = agent.stdin.take();
    let agent_pid = agent.id().ok_or("缺少 Agent PID")?;
    let stdout = agent.stdout.take().ok_or("缺少 stdout")?;
    let mut lines = BufReader::new(stdout).lines();

    let mut target_pid = 0u32;
    let mut sibling_pid = 0u32;
    for _ in 0..2 {
        let line = tokio::time::timeout(Duration::from_secs(2), lines.next_line())
            .await
            .map_err(|_| "等待初始 PID 超时".to_owned())?
            .map_err(|e| e.to_string())?
            .ok_or("stdout 提前结束")?;
        if let Some(rest) = line.strip_prefix("TARGET ") {
            target_pid = rest.trim().parse().map_err(|_| "解析 TARGET 失败")?;
        } else if let Some(rest) = line.strip_prefix("SIBLING ") {
            sibling_pid = rest.trim().parse().map_err(|_| "解析 SIBLING 失败")?;
        }
    }
    assert!(target_pid > 1 && sibling_pid > 1);

    kill_process_tree_verified(agent_pid, target_pid)
        .await
        .map_err(|e| format!("kill_process_tree_verified 失败: {e}"))?;

    let grand_line = tokio::time::timeout(Duration::from_secs(2), lines.next_line())
        .await
        .map_err(|_| "等待 GRAND PID 超时".to_owned())?
        .map_err(|e| e.to_string())?
        .ok_or("未收到 GRAND PID")?;
    let grand_pid: u32 = grand_line
        .strip_prefix("GRAND ")
        .ok_or_else(|| format!("非预期输出: {grand_line}"))?
        .trim()
        .parse()
        .map_err(|_| format!("解析 GRAND PID 失败: {grand_line}"))?;

    tokio::time::timeout(Duration::from_secs(2), async {
        loop {
            if crate::process_identity(grand_pid).await.is_none() {
                break;
            }
            tokio::task::yield_now().await;
        }
    })
    .await
    .map_err(|_| format!("非组长快退 trap 派生的孙进程 {grand_pid} 未被回收"))?;
    assert!(crate::process_identity(agent_pid).await.is_some());
    assert!(crate::process_identity(sibling_pid).await.is_some());

    crate::terminate(&mut agent).await;
    Ok(())
}

#[test]
fn missing_initial_group_leader_blocks_bare_pgid_sweep() {
    // target(101) 所属非根组长 200 在初始快照中已不存在，绝不按裸 PGID 200 补扫未知孤儿 202。
    let snap0 = parse_process_records_with_stat(
        "50 1 50 Ss Mon Dec 5 10:00:00 2026\n\
         100 50 100 Ss Mon Dec 5 10:00:01 2026\n\
         101 100 200 S Mon Dec 5 10:00:02 2026\n",
    );
    let subtree = collect_verified_subtree_top_down(50, 100, 101, &snap0).expect("初始子树");
    let subtree_pids: HashSet<u32> = subtree.iter().map(|r| r.pid).collect();
    let mut ctx = TreeContext::from_snapshot(50, 100, subtree[0].clone(), &snap0, &subtree_pids)
        .expect("ctx");
    let mut tracked: HashMap<u32, ProcessRecord> =
        subtree.into_iter().map(|r| (r.pid, r)).collect();
    let snap1 = parse_process_records_with_stat(
        "50 1 50 Ss Mon Dec 5 10:00:00 2026\n\
         100 50 100 Ss Mon Dec 5 10:00:01 2026\n\
         202 1 200 S Mon Dec 5 10:00:03 2026\n",
    );
    assert!(expand_live_tracked(&mut ctx, &mut tracked, &snap1).is_empty());
}

#[test]
fn expand_live_tracked_blocks_double_pid_reuse_chain() {
    let snap0 = parse_process_records_with_stat(
        "50 1 50 Ss Mon Dec 5 10:00:00 2026\n\
         100 50 100 Ss Mon Dec 5 10:00:01 2026\n\
         101 100 100 S Mon Dec 5 10:00:02 2026\n\
         102 101 100 S Mon Dec 5 10:00:02 2026\n",
    );
    let subtree = collect_verified_subtree_top_down(50, 100, 101, &snap0).expect("初始子树");
    let subtree_pids: HashSet<u32> = subtree.iter().map(|r| r.pid).collect();
    let mut ctx = TreeContext::from_snapshot(50, 100, subtree[0].clone(), &snap0, &subtree_pids)
        .expect("ctx");
    let mut tracked: HashMap<u32, ProcessRecord> =
        subtree.into_iter().map(|r| (r.pid, r)).collect();

    // 101 被无关进程复用（started 改变），102 挂到 101 名下且自举 pgid=102，不得借未核验的 101 放宽。
    let snap1 = parse_process_records_with_stat(
        "50 1 50 Ss Mon Dec 5 10:00:00 2026\n\
         101 999 101 S Mon Dec 5 10:00:09 2026\n\
         102 101 102 S Mon Dec 5 10:00:02 2026\n",
    );
    assert!(expand_live_tracked(&mut ctx, &mut tracked, &snap1).is_empty());
    assert!(!tracked.contains_key(&101));
    assert!(!tracked.contains_key(&102));
}

#[tokio::test]
async fn target_becoming_zombie_before_signal_without_other_descendants_returns_not_found() {
    struct ZombifyingOps {
        snap: Vec<ProcessRecord>,
    }

    impl TreeKillOps for ZombifyingOps {
        async fn snapshot(&self) -> Option<Vec<ProcessRecord>> {
            Some(self.snap.clone())
        }

        async fn identity(&self, _pid: u32) -> Option<(u32, String)> {
            None
        }

        async fn identity_raw(&self, pid: u32) -> Option<(u32, bool, String)> {
            self.snap
                .iter()
                .find(|r| r.pid == pid)
                .map(|r| (r.pgid, true, r.started.clone()))
        }

        fn send_pid(&self, _pid: u32, _signal: ProcessSignal) -> io::Result<()> {
            Err(io::Error::other("僵尸目标不应发信号"))
        }

        fn send_group(&self, _pgid: u32, _signal: ProcessSignal) -> io::Result<()> {
            Err(io::Error::other("僵尸目标不应发信号"))
        }
    }

    let snap = parse_process_records_with_stat(
        "50 1 50 Ss Mon Dec 5 10:00:00 2026\n\
         100 50 100 Ss Mon Dec 5 10:00:01 2026\n\
         101 100 101 S Mon Dec 5 10:00:02 2026\n",
    );
    let ops = ZombifyingOps { snap };
    let res = kill_process_tree_with(&ops, 50, 100, 101, ZERO_POLICY).await;
    assert_eq!(
        res.expect_err("目标独自僵尸化应返回 NotFound").kind(),
        io::ErrorKind::NotFound
    );
}
