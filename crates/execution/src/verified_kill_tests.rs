//! `verified_kill` 自顶向下进程树安全终止单元测试（确定性白盒模拟 + 轻量真实 Unix 验证）。

use std::collections::{HashMap, HashSet, VecDeque};
use std::io;
use std::sync::Mutex;
use std::time::Duration;

use super::imp::{KillPolicy, TreeKillOps, kill_process_tree_with};
use super::kill_process_tree_verified;
use super::tree_index::{TreeContext, collect_verified_subtree_top_down, expand_live_tracked};
use crate::ProcessSignal;
use crate::proc_ops::{ProcessRecord, parse_process_records, parse_process_records_with_stat};

const ZERO_POLICY: KillPolicy = KillPolicy {
    term_grace: Duration::ZERO,
    kill_grace: Duration::ZERO,
    poll_step: Duration::ZERO,
    max_kill_rounds: 3,
};

#[derive(Debug, PartialEq, Eq)]
enum SignalCall {
    Pid(u32, ProcessSignal),
    Group(u32, ProcessSignal),
}

struct MockOps {
    /// 按调用顺序弹出的快照队列；耗尽后重复最后一次快照，模拟系统状态演进。
    snapshots: Mutex<VecDeque<Option<Vec<ProcessRecord>>>>,
    last_snapshot: Mutex<Vec<ProcessRecord>>,
    /// 拦截特定 `(pid, signal)` 并返回指定 `io::ErrorKind`（例如 `PermissionDenied` 或 `NotFound`）。
    fail_on: HashMap<(u32, bool), io::ErrorKind>,
    /// 记录全部发出的信号调用与顺序。
    calls: Mutex<Vec<SignalCall>>,
    /// 收到 `SIGKILL` 后从 `last_snapshot` 中移除这些 PID（模拟进程随即死亡退出）。
    die_on_kill: HashSet<u32>,
    /// 可选覆盖 `identity(pid)` 返回值，用于模拟快照与发信号间同秒 PID 复用改变 `pgid`。
    identity_override: HashMap<u32, (u32, String)>,
}

impl MockOps {
    fn new(snapshots: Vec<Option<Vec<ProcessRecord>>>) -> Self {
        let initial = snapshots
            .first()
            .and_then(|s| s.clone())
            .unwrap_or_default();
        Self {
            snapshots: Mutex::new(snapshots.into()),
            last_snapshot: Mutex::new(initial),
            fail_on: HashMap::new(),
            calls: Mutex::new(Vec::new()),
            die_on_kill: HashSet::new(),
            identity_override: HashMap::new(),
        }
    }

    fn calls(&self) -> Vec<SignalCall> {
        self.calls
            .lock()
            .expect("calls lock")
            .iter()
            .map(|c| match c {
                SignalCall::Pid(p, s) => SignalCall::Pid(*p, *s),
                SignalCall::Group(g, s) => SignalCall::Group(*g, *s),
            })
            .collect()
    }
}

impl TreeKillOps for MockOps {
    async fn snapshot(&self) -> Option<Vec<ProcessRecord>> {
        let next = self.snapshots.lock().expect("snap lock").pop_front();
        match next {
            Some(Some(rows)) => {
                *self.last_snapshot.lock().expect("last lock") = rows.clone();
                Some(rows)
            }
            Some(None) => None,
            None => Some(self.last_snapshot.lock().expect("last lock").clone()),
        }
    }

    async fn identity(&self, pid: u32) -> Option<(u32, String)> {
        let (pgid, zombie, started) = self.identity_raw(pid).await?;
        (!zombie).then_some((pgid, started))
    }

    async fn identity_raw(&self, pid: u32) -> Option<(u32, bool, String)> {
        if let Some((pgid, started)) = self.identity_override.get(&pid) {
            return Some((*pgid, false, started.clone()));
        }
        self.last_snapshot
            .lock()
            .expect("last lock")
            .iter()
            .find(|r| r.pid == pid)
            .map(|r| (r.pgid, r.zombie, r.started.clone()))
    }

    fn send_pid(&self, pid: u32, signal: ProcessSignal) -> io::Result<()> {
        self.calls
            .lock()
            .expect("calls lock")
            .push(SignalCall::Pid(pid, signal));
        if let Some(&kind) = self.fail_on.get(&(pid, signal == ProcessSignal::Kill)) {
            if kind == io::ErrorKind::NotFound {
                self.last_snapshot
                    .lock()
                    .expect("last lock")
                    .retain(|r| r.pid != pid);
            }
            return Err(io::Error::new(kind, "mock signal error"));
        }
        if signal == ProcessSignal::Kill && self.die_on_kill.contains(&pid) {
            self.last_snapshot
                .lock()
                .expect("last lock")
                .retain(|r| r.pid != pid);
        }
        Ok(())
    }

    fn send_group(&self, pgid: u32, signal: ProcessSignal) -> io::Result<()> {
        self.calls
            .lock()
            .expect("calls lock")
            .push(SignalCall::Group(pgid, signal));
        if let Some(&kind) = self.fail_on.get(&(pgid, signal == ProcessSignal::Kill)) {
            return Err(io::Error::new(kind, "mock group signal error"));
        }
        if signal == ProcessSignal::Kill && self.die_on_kill.contains(&pgid) {
            self.last_snapshot
                .lock()
                .expect("last lock")
                .retain(|r| r.pgid != pgid);
        }
        Ok(())
    }
}

#[test]
fn collect_subtree_orders_top_down_and_protects_root_siblings_and_ancestors() {
    let rows = parse_process_records(
        "5 1 5 terminal\n\
         50 5 50 hub\n\
         100 50 100 agent\n\
         101 100 100 wrapper\n\
         102 101 100 mid\n\
         103 102 100 leaf\n\
         104 100 100 sibling\n",
    );
    let subtree =
        collect_verified_subtree_top_down(50, 100, 101, &rows).expect("应收集 101 自顶向下子树");
    let pids: Vec<u32> = subtree.iter().map(|r| r.pid).collect();
    assert_eq!(pids, vec![101, 102, 103]);
    assert!(collect_verified_subtree_top_down(50, 100, 100, &rows).is_none());
    assert!(collect_verified_subtree_top_down(50, 100, 50, &rows).is_none());
    assert!(collect_verified_subtree_top_down(50, 100, 5, &rows).is_none());
}

#[test]
fn expand_live_tracked_blocks_same_second_peer_pid_reuse_and_skips_zombies() {
    let initial = parse_process_records_with_stat(
        "50 1 50 Ss Mon Dec 5 10:00:00 2026\n\
         100 50 100 Ss Mon Dec 5 10:00:01 2026\n\
         101 100 100 S Mon Dec 5 10:00:02 2026\n\
         102 101 100 S Mon Dec 5 10:00:02 2026\n\
         103 101 100 S Mon Dec 5 10:00:02 2026\n\
         104 100 100 S Mon Dec 5 10:00:02 2026\n",
    );
    let subtree = collect_verified_subtree_top_down(50, 100, 101, &initial).expect("初始子树");
    let subtree_pids: HashSet<u32> = subtree.iter().map(|r| r.pid).collect();
    let mut ctx = TreeContext::from_snapshot(50, 100, subtree[0].clone(), &initial, &subtree_pids)
        .expect("ctx");
    let mut tracked: HashMap<u32, ProcessRecord> =
        subtree.into_iter().map(|r| (r.pid, r)).collect();

    // 101 已变僵尸，102 被兄弟进程 104 同秒复用，103 仍过继到 ppid=1 且身份一致，105 为 103 新派生孙进程。
    let next = parse_process_records_with_stat(
        "50 1 50 Ss Mon Dec 5 10:00:00 2026\n\
         100 50 100 Ss Mon Dec 5 10:00:01 2026\n\
         101 100 100 Z Mon Dec 5 10:00:02 2026\n\
         102 104 100 S Mon Dec 5 10:00:02 2026\n\
         103 1 100 S Mon Dec 5 10:00:02 2026\n\
         104 100 100 S Mon Dec 5 10:00:02 2026\n\
         105 103 105 S Mon Dec 5 10:00:03 2026\n",
    );
    let live = expand_live_tracked(&mut ctx, &mut tracked, &next);
    let pids: Vec<u32> = live.iter().map(|r| r.pid).collect();
    assert_eq!(pids, vec![103, 105]);
}

#[tokio::test]
async fn top_down_term_then_rescan_catches_newly_spawned_grandchildren_on_sigkill() {
    let snap0 = parse_process_records(
        "50 1 50 hub\n100 50 100 agent\n101 100 100 sh\n102 101 100 worker\n104 100 100 sibling",
    );
    // SIGTERM 宽限期内：101 抗拒退出并新派生了 103；102 已退出。
    let snap1 = parse_process_records(
        "50 1 50 hub\n100 50 100 agent\n101 100 100 sh\n103 101 100 late_child\n104 100 100 sibling",
    );
    // 第 1 轮 SIGKILL 杀掉 101/103 的瞬间，103 又派生出 105（过继到 ppid=1 前已被重扫捕获）。
    let snap2 = parse_process_records(
        "50 1 50 hub\n100 50 100 agent\n103 1 100 late_child\n105 103 105 grand\n104 100 100 sibling",
    );
    let snap3 = parse_process_records("50 1 50 hub\n100 50 100 agent\n104 100 100 sibling");

    let mut ops = MockOps::new(vec![Some(snap0), Some(snap1), Some(snap2), Some(snap3)]);
    ops.die_on_kill.extend([101, 103, 105]);

    kill_process_tree_with(&ops, 50, 100, 101, ZERO_POLICY)
        .await
        .expect("应逐轮自顶向下收清整棵子树");

    assert_eq!(
        ops.calls(),
        vec![
            SignalCall::Pid(101, ProcessSignal::Term),
            SignalCall::Pid(102, ProcessSignal::Term),
            SignalCall::Pid(101, ProcessSignal::Kill),
            SignalCall::Pid(103, ProcessSignal::Kill),
            // 105 为安全独立进程组组长（pgid == 105），应优先走 Group 信号一并清理同组；且已杀的 103 不重复发信号。
            SignalCall::Group(105, ProcessSignal::Kill),
        ]
    );
}

#[tokio::test]
async fn group_leader_sharing_group_with_peer_falls_back_to_pid_signal() {
    // 异常快照：101 为独立组长，但同级兄弟 104 也落在 pgid=101，必须降级为单进程信号保护兄弟进程。
    let snap0 = parse_process_records(
        "50 1 50 hub\n100 50 100 agent\n101 100 101 sh\n104 100 101 peer_same_pgid",
    );
    let snap_gone =
        parse_process_records("50 1 50 hub\n100 50 100 agent\n104 100 101 peer_same_pgid");
    let ops = MockOps::new(vec![Some(snap0), Some(snap_gone)]);
    kill_process_tree_with(&ops, 50, 100, 101, ZERO_POLICY)
        .await
        .expect("应退回单进程 SIGTERM 完成终止");
    assert_eq!(ops.calls(), vec![SignalCall::Pid(101, ProcessSignal::Term)]);
}

#[tokio::test]
async fn sigkill_permission_error_is_exposed_without_aborting_sibling_cleanup() {
    let snap0 = parse_process_records(
        "50 1 50 hub\n100 50 100 agent\n101 100 100 sh\n102 101 100 child_ok",
    );
    let snap_after_kill = parse_process_records("50 1 50 hub\n100 50 100 agent\n101 100 100 sh");
    let mut ops = MockOps::new(vec![
        Some(snap0.clone()),
        Some(snap0),
        Some(snap_after_kill),
    ]);
    ops.fail_on
        .insert((101, true), io::ErrorKind::PermissionDenied);
    ops.die_on_kill.insert(102);

    let err = kill_process_tree_with(&ops, 50, 100, 101, ZERO_POLICY)
        .await
        .expect_err("不可忽视的 SIGKILL 错误必须向上暴露");
    assert_eq!(err.kind(), io::ErrorKind::PermissionDenied);
    // 即使 101 SIGKILL 失败，102 仍应继续收到 SIGKILL 被清理，避免留下半截孤儿子树。
    assert!(
        ops.calls()
            .contains(&SignalCall::Pid(102, ProcessSignal::Kill))
    );
}

#[tokio::test]
async fn sigterm_permission_error_on_target_still_cleans_descendants() {
    let snap0 = parse_process_records(
        "50 1 50 hub\n100 50 100 agent\n101 100 100 sh\n102 101 100 child_ok",
    );
    let snap_after_term = parse_process_records("50 1 50 hub\n100 50 100 agent\n101 100 100 sh");
    let mut ops = MockOps::new(vec![
        Some(snap0.clone()),
        Some(snap_after_term.clone()),
        Some(snap_after_term),
    ]);
    // 阶段 1 对 target_pid(101) 发 SIGTERM 失败时，不能提前 return，必须继续向 102 发 SIGTERM 并暴露错误。
    ops.fail_on
        .insert((101, false), io::ErrorKind::PermissionDenied);
    ops.fail_on
        .insert((101, true), io::ErrorKind::PermissionDenied);

    let err = kill_process_tree_with(&ops, 50, 100, 101, ZERO_POLICY)
        .await
        .expect_err("target_pid 权限错误必须向上暴露");
    assert_eq!(err.kind(), io::ErrorKind::PermissionDenied);
    assert!(
        ops.calls()
            .contains(&SignalCall::Pid(102, ProcessSignal::Term)),
        "阶段 1 遇 target_pid 错误后仍应继续清理其余子孙"
    );
}

#[tokio::test]
async fn same_second_target_pid_reuse_by_peer_session_or_hub_never_killpgs_peer() {
    // 初始：50(hub) -> 100(agent) -> 101(独立进程组长 pgid=101) -> 102(子进程 pgid=101)
    let snap0 = parse_process_records_with_stat(
        "50 1 50 Ss Mon Dec 5 10:00:00 2026\n\
         100 50 100 Ss Mon Dec 5 10:00:01 2026\n\
         101 100 101 S Mon Dec 5 10:00:02 2026\n\
         102 101 101 S Mon Dec 5 10:00:02 2026\n\
         200 50 200 Ss Mon Dec 5 10:00:01 2026\n",
    );
    // SIGTERM 后：原 101 已退出，同秒内兄弟会话 200 派生新进程复用了 PID 101 且同样自成组长（pgid=101），
    // 还派生了兄弟后代 201（pgid=101）；原 102 过继到 ppid=1 且仍存活。
    let snap1 = parse_process_records_with_stat(
        "50 1 50 Ss Mon Dec 5 10:00:00 2026\n\
         100 50 100 Ss Mon Dec 5 10:00:01 2026\n\
         200 50 200 Ss Mon Dec 5 10:00:01 2026\n\
         101 200 101 S Mon Dec 5 10:00:02 2026\n\
         201 101 101 S Mon Dec 5 10:00:02 2026\n\
         102 1 101 S Mon Dec 5 10:00:02 2026\n",
    );
    let snap2 = parse_process_records_with_stat(
        "50 1 50 Ss Mon Dec 5 10:00:00 2026\n\
         100 50 100 Ss Mon Dec 5 10:00:01 2026\n\
         200 50 200 Ss Mon Dec 5 10:00:01 2026\n\
         101 200 101 S Mon Dec 5 10:00:02 2026\n\
         201 101 101 S Mon Dec 5 10:00:02 2026\n",
    );

    let mut ops = MockOps::new(vec![Some(snap0.clone()), Some(snap1), Some(snap2)]);
    ops.die_on_kill.insert(102);

    kill_process_tree_with(&ops, 50, 100, 101, ZERO_POLICY)
        .await
        .expect("应仅安全清理残留旧后代 102");

    let calls = ops.calls();
    // 阶段 3 绝对禁止对已由兄弟会话接管的 101 发送 SIGKILL 或 Group(101) 群杀，也绝不可伤及 201。
    assert!(!calls.contains(&SignalCall::Pid(101, ProcessSignal::Kill)));
    assert!(!calls.contains(&SignalCall::Group(101, ProcessSignal::Kill)));
    assert!(!calls.contains(&SignalCall::Pid(201, ProcessSignal::Kill)));
    assert!(calls.contains(&SignalCall::Pid(102, ProcessSignal::Kill)));

    // 同步验证：被 Hub(50) 直接同秒复用 PID 101 时同样不入 seeds、不入 unreused_leaders。
    let subtree = collect_verified_subtree_top_down(50, 100, 101, &snap0).expect("初始子树");
    let subtree_pids: HashSet<u32> = subtree.iter().map(|r| r.pid).collect();
    let mut ctx = TreeContext::from_snapshot(50, 100, subtree[0].clone(), &snap0, &subtree_pids)
        .expect("ctx");
    let mut tracked: HashMap<u32, ProcessRecord> =
        subtree.into_iter().map(|r| (r.pid, r)).collect();
    let hub_reused = parse_process_records_with_stat(
        "50 1 50 Ss Mon Dec 5 10:00:00 2026\n\
         100 50 100 Ss Mon Dec 5 10:00:01 2026\n\
         101 50 101 S Mon Dec 5 10:00:02 2026\n\
         202 101 101 S Mon Dec 5 10:00:02 2026\n",
    );
    let live = expand_live_tracked(&mut ctx, &mut tracked, &hub_reused);
    assert!(
        live.is_empty(),
        "Hub 直接同秒复用的目标 PID 绝不能被误纳入: {live:?}"
    );
    assert!(
        !tracked.contains_key(&101),
        "未通过核验的复用 PID 必须立即从 tracked 驱逐"
    );
}

#[tokio::test]
async fn replaced_root_same_root_sibling_reuse_and_pgid_mismatch_are_blocked() {
    let initial = parse_process_records_with_stat(
        "50 1 50 Ss Mon Dec 5 10:00:00 2026\n\
         100 50 100 Ss Mon Dec 5 10:00:01 2026\n\
         101 100 101 S Mon Dec 5 10:00:02 2026\n\
         104 100 100 S Mon Dec 5 10:00:02 2026\n",
    );
    let subtree = collect_verified_subtree_top_down(50, 100, 101, &initial).expect("初始子树");
    let subtree_pids: HashSet<u32> = subtree.iter().map(|r| r.pid).collect();
    let mut ctx = TreeContext::from_snapshot(50, 100, subtree[0].clone(), &initial, &subtree_pids)
        .expect("ctx");

    // 1. root_pid(100) 被新会话替换（root_started 变化），其下复用 101 必须判为兄弟会话并驱逐。
    let mut tracked_a: HashMap<u32, ProcessRecord> =
        subtree.iter().map(|r| (r.pid, r.clone())).collect();
    let replaced_root = parse_process_records_with_stat(
        "50 1 50 Ss Mon Dec 5 10:00:00 2026\n\
         100 50 100 Ss Mon Dec 5 10:00:05 2026\n\
         101 100 101 S Mon Dec 5 10:00:02 2026\n",
    );
    assert!(expand_live_tracked(&mut ctx, &mut tracked_a, &replaced_root).is_empty());
    assert!(!tracked_a.contains_key(&101));

    // 2. 同根兄弟 104 复用 101、直属原根仍存活却 ppid=1、以及原独立组长 pgid 变化，均必须拒绝并驱逐。
    for bad in [
        "50 1 50 Ss Mon Dec 5 10:00:00 2026\n100 50 100 Ss Mon Dec 5 10:00:01 2026\n104 100 100 S Mon Dec 5 10:00:02 2026\n101 104 101 S Mon Dec 5 10:00:02 2026\n",
        "50 1 50 Ss Mon Dec 5 10:00:00 2026\n100 50 100 Ss Mon Dec 5 10:00:01 2026\n101 1 101 S Mon Dec 5 10:00:02 2026\n",
        "50 1 50 Ss Mon Dec 5 10:00:00 2026\n100 50 100 Ss Mon Dec 5 10:00:01 2026\n101 100 999 S Mon Dec 5 10:00:02 2026\n",
    ] {
        let mut tracked_b: HashMap<u32, ProcessRecord> =
            subtree.iter().map(|r| (r.pid, r.clone())).collect();
        let rows = parse_process_records_with_stat(bad);
        assert!(expand_live_tracked(&mut ctx, &mut tracked_b, &rows).is_empty());
        assert!(!tracked_b.contains_key(&101));
    }

    // 3. 发信号前 identity 复核发现 pgid 突变（同秒复用至其他组）必须放弃发信号；降级 fallback 不重复杀已发信号节点。
    let snap0 =
        parse_process_records("50 1 50 hub\n100 50 100 agent\n101 100 100 sh\n102 101 100 kid");
    let mut ops_pgid = MockOps::new(vec![Some(snap0.clone()), Some(snap0)]);
    ops_pgid
        .identity_override
        .insert(102, (999, "kid".to_owned()));
    kill_process_tree_with(&ops_pgid, 50, 100, 101, ZERO_POLICY)
        .await
        .expect("pgid 不匹配时应安全跳过");
    assert!(
        !ops_pgid
            .calls()
            .contains(&SignalCall::Pid(102, ProcessSignal::Term))
    );
    assert!(
        !ops_pgid
            .calls()
            .contains(&SignalCall::Pid(102, ProcessSignal::Kill))
    );

    let snap_fb =
        parse_process_records("50 1 50 hub\n100 50 100 agent\n101 100 100 sh\n102 101 100 kid");
    let mut ops_fb = MockOps::new(vec![Some(snap_fb.clone()), Some(snap_fb), None]);
    ops_fb.die_on_kill.insert(102);
    kill_process_tree_with(&ops_fb, 50, 100, 101, ZERO_POLICY)
        .await
        .expect("fallback 跳过已发 SIGKILL 节点");
    assert_eq!(
        ops_fb
            .calls()
            .iter()
            .filter(|c| **c == SignalCall::Pid(101, ProcessSignal::Kill))
            .count(),
        1
    );
}

#[tokio::test]
async fn stage1_term_error_returns_ok_when_sigkill_clears_subtree() {
    let snap0 = parse_process_records("50 1 50 hub\n100 50 100 agent\n101 100 100 sh");
    let snap_gone = parse_process_records("50 1 50 hub\n100 50 100 agent");
    let mut ops = MockOps::new(vec![Some(snap0.clone()), Some(snap0), Some(snap_gone)]);
    ops.fail_on
        .insert((101, false), io::ErrorKind::PermissionDenied);
    ops.die_on_kill.insert(101);
    kill_process_tree_with(&ops, 50, 100, 101, ZERO_POLICY)
        .await
        .expect("阶段 3 已彻底清净子树时不应因阶段 1 SIGTERM 瞬态报错误失败");
}

#[tokio::test]
async fn sigkill_race_not_found_after_process_exits_is_not_treated_as_error() {
    let snap0 = parse_process_records("50 1 50 hub\n100 50 100 agent\n101 100 100 sh");
    let snap_gone = parse_process_records("50 1 50 hub\n100 50 100 agent");
    let mut ops = MockOps::new(vec![Some(snap0.clone()), Some(snap0), Some(snap_gone)]);
    // 模拟发 SIGKILL 瞬间目标已退出（ESRCH / NotFound），二次复核确认消失。
    ops.fail_on.insert((101, true), io::ErrorKind::NotFound);

    kill_process_tree_with(&ops, 50, 100, 101, ZERO_POLICY)
        .await
        .expect("进程刚好退出导致的 SIGKILL ESRCH 不应误报为失败");
}

#[tokio::test]
async fn rejects_invalid_or_root_target_pids() {
    let err_sys = kill_process_tree_verified(100, 1)
        .await
        .expect_err("PID 1 必须拒绝");
    assert_eq!(err_sys.kind(), io::ErrorKind::InvalidInput);

    let err_root = kill_process_tree_verified(100, 100)
        .await
        .expect_err("root 自身必须拒绝");
    assert_eq!(err_root.kind(), io::ErrorKind::InvalidInput);
}

#[cfg(unix)]
#[tokio::test]
async fn verified_kill_reaps_term_ignoring_non_leader_subtree_without_hurting_root_or_sibling()
-> Result<(), String> {
    use std::path::Path;
    use std::process::Stdio;
    use tokio::io::{AsyncBufReadExt, BufReader};

    // 模拟 Agent（独立进程组）下运行兄弟进程与一个忽略 SIGTERM 的非组长中继 + 孙进程。
    // 非交互式 POSIX sh 会将未重定向的后台命令 stdin 绑到 /dev/null，需显式通过 fd 3 继承管道保活（零 sleep）。
    let script = r#"
        exec 3<&0
        /bin/cat <&3 >/dev/null &
        sibling=$!
        /bin/sh -c 'trap "" TERM; /bin/cat <&3 >/dev/null & echo "LEAF $!"; wait' &
        mid=$!
        echo "ROOT_CHILDREN $mid $sibling"
        wait $mid 2>/dev/null
        wait $sibling 2>/dev/null
    "#;
    let mut cmd = crate::agent_command(Path::new("/bin/sh"), Path::new("."));
    cmd.args(["-c", script])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null());
    let mut agent = cmd
        .spawn()
        .map_err(|e| format!("启动模拟 Agent 失败: {e}"))?;
    let _stdin_keepalive = agent.stdin.take();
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
        } else if let Some(rest) = line.strip_prefix("LEAF ") {
            leaf_pid = rest.trim().parse().map_err(|_| "解析 leaf_pid 失败")?;
        }
    }
    assert!(mid_pid > 1 && sibling_pid > 1 && leaf_pid > 1);

    kill_process_tree_verified(agent_pid, mid_pid)
        .await
        .map_err(|e| format!("kill_process_tree_verified 失败: {e}"))?;

    tokio::time::timeout(Duration::from_secs(2), async {
        loop {
            if crate::process_identity(mid_pid).await.is_none()
                && crate::process_identity(leaf_pid).await.is_none()
            {
                break;
            }
            tokio::task::yield_now().await;
        }
    })
    .await
    .map_err(|_| format!("目标 {mid_pid} 或其孙进程 {leaf_pid} 未被彻底回收"))?;

    assert!(
        crate::process_identity(agent_pid).await.is_some(),
        "Agent 主进程不得被误杀"
    );
    assert!(
        crate::process_identity(sibling_pid).await.is_some(),
        "兄弟子进程不得被误杀"
    );

    crate::terminate(&mut agent).await;
    Ok(())
}

#[tokio::test]
async fn sibling_orphan_during_confirm_is_never_signaled() {
    let snap = |suffix: &str| {
        Some(parse_process_records(&format!(
            "50 1 50 owner\n100 50 100 root\n{suffix}"
        )))
    };
    let mut ops = MockOps::new(vec![
        snap("101 100 100 target\n102 100 100 sibling"),
        snap("102 100 100 sibling\n103 102 100 worker"),
        snap("103 1 100 worker"),
    ]);
    ops.die_on_kill.insert(103);
    kill_process_tree_with(&ops, 50, 100, 101, ZERO_POLICY)
        .await
        .expect("kill");
    assert_eq!(ops.calls(), [SignalCall::Pid(101, ProcessSignal::Term)]);
}
