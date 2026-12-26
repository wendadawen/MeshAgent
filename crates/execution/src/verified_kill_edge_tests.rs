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
    let ctx = TreeContext::from_snapshot(50, 100, subtree[0].clone(), &initial).expect("ctx");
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
    let live = expand_live_tracked(&ctx, &mut tracked, &next);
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
    assert!(expand_live_tracked(&ctx, &mut tracked_reused, &reused).is_empty());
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

#[cfg(unix)]
#[tokio::test]
async fn cancelling_kill_process_tree_verified_during_sigterm_grace_still_escalates_sigkill()
-> Result<(), String> {
    use std::path::Path;
    use std::process::Stdio;
    use tokio::io::{AsyncBufReadExt, BufReader};

    // 模拟屏蔽 SIGTERM 的子进程：收到 SIGTERM 时打印 GOT_TERM 但不退出，直到被 SIGKILL 结束。
    let script = r#"
        exec 3<&0
        /bin/sh -c 'trap "echo GOT_TERM" TERM; echo "TARGET $$"; /bin/cat <&3 >/dev/null' &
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
