//! 自顶向下且支持重扫快照的可验证进程树安全终止接口。
//!
//! 仅信任当前宿主进程（`owner`）的直接子进程 `root_pid` 下属的受控子树；
//! 先发 `SIGTERM` 等待有界宽限期，超时后重扫快照将残留与窗口期新派生后代自顶向下升级为 `SIGKILL`，
//! 且真实 `SIGKILL` 失败（如权限不足且进程仍存活）会显式返回给调用方而非静默吞掉。

use std::io;

use crate::proc_ops::is_valid_user_pid;

#[cfg(any(unix, test))]
#[path = "verified_kill_tree.rs"]
mod tree_index;

/// 按可验证身份自顶向下终止归属 `root_pid` 子树下的非根目标进程 `target_pid` 及其全部后代。
///
/// - `ErrorKind::InvalidInput`：`target_pid` 为系统关键/非法 PID 或等于 `root_pid`；
/// - `ErrorKind::NotFound`：`root_pid` 非当前进程直接子进程、`target_pid` 不在其子树内或已退出/复用了 PID；
/// - 其他 `io::Error`：向仍存活的已验证目标发送 `SIGTERM`/`SIGKILL` 失败（绝不静默吞掉 `SIGKILL` 错误）。
pub async fn kill_process_tree_verified(root_pid: u32, target_pid: u32) -> io::Result<()> {
    if !is_valid_user_pid(target_pid) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "禁止终止系统关键或非法进程",
        ));
    }
    if target_pid == root_pid {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "不能通过子树接口终止根进程",
        ));
    }
    if !is_valid_user_pid(root_pid) {
        return Err(not_found_error(target_pid));
    }
    #[cfg(unix)]
    {
        imp::kill_real(std::process::id(), root_pid, target_pid).await
    }
    #[cfg(not(unix))]
    {
        Err(io::Error::new(
            io::ErrorKind::Unsupported,
            "当前平台暂不支持进程树安全终止",
        ))
    }
}

fn not_found_error(target_pid: u32) -> io::Error {
    io::Error::new(
        io::ErrorKind::NotFound,
        format!("PID {target_pid} 不在当前会话的进程树内或已退出"),
    )
}

#[cfg(any(unix, test))]
mod imp {
    use std::collections::{HashMap, HashSet};
    use std::io;
    use std::time::Duration;

    use super::not_found_error;
    use super::tree_index::{
        SnapshotIndex, TreeContext, collect_verified_subtree_top_down, expand_live_tracked,
    };
    use crate::ProcessSignal;
    use crate::proc_ops::ProcessRecord;

    #[cfg(unix)]
    const DEFAULT_POLICY: KillPolicy = KillPolicy {
        term_grace: Duration::from_millis(350),
        kill_grace: Duration::from_millis(150),
        poll_step: Duration::from_millis(25),
        max_kill_rounds: 3,
    };

    #[derive(Clone, Copy)]
    pub(super) struct KillPolicy {
        pub(super) term_grace: Duration,
        pub(super) kill_grace: Duration,
        pub(super) poll_step: Duration,
        pub(super) max_kill_rounds: usize,
    }

    pub(super) trait TreeKillOps {
        async fn snapshot(&self) -> Option<Vec<ProcessRecord>>;
        async fn identity(&self, pid: u32) -> Option<(u32, String)>;
        async fn identity_raw(&self, pid: u32) -> Option<(u32, bool, String)> {
            self.identity(pid)
                .await
                .map(|(pgid, started)| (pgid, false, started))
        }
        fn send_pid(&self, pid: u32, signal: ProcessSignal) -> io::Result<()>;
        fn send_group(&self, pgid: u32, signal: ProcessSignal) -> io::Result<()>;
    }

    #[cfg(unix)]
    struct RealOps;

    #[cfg(unix)]
    impl TreeKillOps for RealOps {
        async fn snapshot(&self) -> Option<Vec<ProcessRecord>> {
            crate::proc_ops::snapshot_process_records().await
        }

        async fn identity(&self, pid: u32) -> Option<(u32, String)> {
            crate::process_identity(pid).await
        }

        async fn identity_raw(&self, pid: u32) -> Option<(u32, bool, String)> {
            crate::proc_ops::process_identity_raw(pid).await
        }

        fn send_pid(&self, pid: u32, signal: ProcessSignal) -> io::Result<()> {
            crate::kill_pid(pid, signal)
        }

        fn send_group(&self, pgid: u32, signal: ProcessSignal) -> io::Result<()> {
            crate::kill_group(pgid, signal)
        }
    }

    #[cfg(unix)]
    pub(super) async fn kill_real(owner: u32, root_pid: u32, target_pid: u32) -> io::Result<()> {
        // 脱钩到独立后台任务执行可验证进程树强杀：即使调用方在 SIGTERM 宽限期内因断连取消 Future，
        // 后台任务仍会完成重扫与 SIGKILL 升级，防止屏蔽 SIGTERM 的目标进程逃逸存活。
        let handle = tokio::spawn(async move {
            kill_process_tree_with(&RealOps, owner, root_pid, target_pid, DEFAULT_POLICY).await
        });
        match handle.await {
            Ok(result) => result,
            Err(join_err) => Err(io::Error::other(format!(
                "终止进程树任务异常中断: {join_err}"
            ))),
        }
    }

    pub(super) async fn kill_process_tree_with<O: TreeKillOps>(
        ops: &O,
        owner: u32,
        root_pid: u32,
        target_pid: u32,
        policy: KillPolicy,
    ) -> io::Result<()> {
        let initial_snapshot = ops
            .snapshot()
            .await
            .ok_or_else(|| not_found_error(target_pid))?;
        let initial_subtree =
            collect_verified_subtree_top_down(owner, root_pid, target_pid, &initial_snapshot)
                .ok_or_else(|| not_found_error(target_pid))?;
        let target = initial_subtree
            .first()
            .cloned()
            .ok_or_else(|| not_found_error(target_pid))?;
        let initial_pids: HashSet<u32> = initial_subtree.iter().map(|rec| rec.pid).collect();
        let mut ctx =
            TreeContext::from_snapshot(owner, root_pid, target, &initial_snapshot, &initial_pids)
                .ok_or_else(|| not_found_error(target_pid))?;

        // 发首个信号前再次复核目标身份，防止快照到发信号之间发生 PID 复用；
        // 若目标为僵尸组长（stat=Z）但下挂存活同组孤儿/后代，仍须复核未复用身份并继续清理存活后代。
        let has_live_descendant = initial_subtree
            .iter()
            .any(|rec| rec.pid != target_pid && !rec.zombie);
        if ctx.target.zombie && !has_live_descendant {
            return Err(not_found_error(target_pid));
        }
        match ops.identity_raw(target_pid).await {
            Some((cur_pgid, cur_zombie, cur_started)) => {
                if cur_started != ctx.target.started
                    || (ctx.target.pgid == ctx.target.pid && cur_pgid != ctx.target.pgid)
                    || (cur_zombie && !has_live_descendant)
                {
                    return Err(not_found_error(target_pid));
                }
            }
            None if !ctx.target.zombie => return Err(not_found_error(target_pid)),
            None => {}
        }

        let mut tracked: HashMap<u32, ProcessRecord> = initial_subtree
            .iter()
            .map(|rec| (rec.pid, rec.clone()))
            .collect();
        let initial_index = SnapshotIndex::build(owner, &initial_snapshot);

        // 阶段 1：自顶向下发送 SIGTERM，先掐停父进程防止其在子进程退出瞬间拉起新子进程；
        // 遇 target_pid 报错时记录错误并继续清理其余子孙节点（与阶段 3 一致）。
        let mut first_term_err: Option<io::Error> = None;
        for node in initial_subtree.iter().filter(|rec| !rec.zombie) {
            let safe_group = initial_index.is_safe_group(node.pid, &ctx, &initial_pids);
            if let Err(err) =
                signal_verified_record(ops, &ctx, node, safe_group, ProcessSignal::Term).await
                && node.pid == target_pid
            {
                first_term_err.get_or_insert(err);
            }
        }

        // 阶段 2：在有界宽限期内用单次全机快照重扫整棵子树，发现新后代并尽早退出等待。
        let mut latest = poll_snapshot_until(
            ops,
            &mut ctx,
            &mut tracked,
            (policy.term_grace, policy.poll_step),
            |live| live.is_empty(),
        )
        .await;
        if matches!(&latest, Some((_, live)) if live.is_empty()) {
            // 防止非原子全机快照（macOS allproc / Linux /proc）在目标快退派生孙进程瞬间漏扫，复扫一次确认真正清空。
            if let Some(confirm_now) = ops.snapshot().await {
                let confirm_live = expand_live_tracked(&mut ctx, &mut tracked, &confirm_now);
                if confirm_live.is_empty() {
                    return Ok(());
                }
                latest = Some((confirm_now, confirm_live));
            } else {
                return Ok(());
            }
        }

        // 阶段 3：宽限期满后自顶向下 + 重扫快照升级 SIGKILL，完整暴露不可忽略的 SIGKILL 错误。
        let mut first_kill_err: Option<io::Error> = None;
        let mut signaled: HashSet<(u32, String)> = HashSet::new();
        let mut failed: HashSet<(u32, String)> = HashSet::new();
        let mut subtree_cleared = false;
        let rounds = policy.max_kill_rounds.max(1);

        for round in 0..rounds {
            let (now, live) = match latest.take() {
                Some(pair) => pair,
                None => match ops.snapshot().await {
                    Some(now) => {
                        let live = expand_live_tracked(&mut ctx, &mut tracked, &now);
                        (now, live)
                    }
                    None => {
                        fallback_kill_tracked(
                            ops,
                            &ctx,
                            &tracked,
                            &mut signaled,
                            &mut failed,
                            &mut first_kill_err,
                        )
                        .await;
                        break;
                    }
                },
            };
            if live.is_empty() {
                subtree_cleared = true;
                break;
            }
            let live_pids: HashSet<u32> = live.iter().map(|r| r.pid).collect();
            let index = SnapshotIndex::build(owner, &now);
            for node in &live {
                let key = (node.pid, node.started.clone());
                if failed.contains(&key) || signaled.contains(&key) {
                    continue;
                }
                let safe_group = index.is_safe_group(node.pid, &ctx, &live_pids);
                match signal_verified_record(ops, &ctx, node, safe_group, ProcessSignal::Kill).await
                {
                    Ok(true) => {
                        signaled.insert(key);
                    }
                    Ok(false) => {}
                    Err(err) => {
                        failed.insert(key);
                        first_kill_err.get_or_insert(err);
                    }
                }
            }
            if round + 1 >= rounds {
                break;
            }
            let is_handled = |r: &ProcessRecord| {
                let k = (r.pid, r.started.clone());
                signaled.contains(&k) || failed.contains(&k)
            };
            latest = poll_snapshot_until(
                ops,
                &mut ctx,
                &mut tracked,
                (policy.kill_grace, policy.poll_step),
                |next| {
                    next.is_empty()
                        || next.iter().any(|r| !is_handled(r))
                        || next
                            .iter()
                            .all(|r| failed.contains(&(r.pid, r.started.clone())))
                },
            )
            .await;
            if matches!(&latest, Some((_, next)) if next.is_empty()) {
                subtree_cleared = true;
                break;
            }
            if matches!(&latest, Some((_, next)) if next.iter().all(is_handled)) {
                break;
            }
        }

        if let Some(err) = first_kill_err {
            return Err(err);
        }
        if first_term_err.is_some() && !subtree_cleared {
            let cleared = ops
                .snapshot()
                .await
                .is_some_and(|now| expand_live_tracked(&mut ctx, &mut tracked, &now).is_empty());
            if !cleared {
                return first_term_err.map_or(Ok(()), Err);
            }
        }
        Ok(())
    }

    async fn poll_snapshot_until<O: TreeKillOps>(
        ops: &O,
        ctx: &mut TreeContext,
        tracked: &mut HashMap<u32, ProcessRecord>,
        timing: (Duration, Duration),
        stop_when: impl Fn(&[ProcessRecord]) -> bool,
    ) -> Option<(Vec<ProcessRecord>, Vec<ProcessRecord>)> {
        let (grace, poll_step) = timing;
        let deadline = tokio::time::Instant::now() + grace;
        loop {
            let sampled = ops.snapshot().await.map(|now| {
                let live = expand_live_tracked(ctx, tracked, &now);
                (now, live)
            });
            if matches!(&sampled, Some((_, live)) if stop_when(live)) {
                return sampled;
            }
            if tokio::time::Instant::now() >= deadline || poll_step.is_zero() {
                return sampled;
            }
            tokio::time::sleep(poll_step).await;
        }
    }

    async fn fallback_kill_tracked<O: TreeKillOps>(
        ops: &O,
        ctx: &TreeContext,
        tracked: &HashMap<u32, ProcessRecord>,
        signaled: &mut HashSet<(u32, String)>,
        failed: &mut HashSet<(u32, String)>,
        first_kill_err: &mut Option<io::Error>,
    ) {
        let mut nodes: Vec<&ProcessRecord> = tracked.values().filter(|r| !r.zombie).collect();
        nodes.sort_by_key(|r| (usize::from(r.pid != ctx.target.pid), r.pid));
        for node in nodes {
            let key = (node.pid, node.started.clone());
            if failed.contains(&key) || signaled.contains(&key) {
                continue;
            }
            // 缺少全机快照时无法核实组安全性，保守退回单进程 SIGKILL 避免误伤。
            match signal_verified_record(ops, ctx, node, false, ProcessSignal::Kill).await {
                Ok(true) => {
                    signaled.insert(key);
                }
                Ok(false) => {}
                Err(err) => {
                    failed.insert(key);
                    first_kill_err.get_or_insert(err);
                }
            }
        }
    }

    async fn signal_verified_record<O: TreeKillOps>(
        ops: &O,
        ctx: &TreeContext,
        node: &ProcessRecord,
        safe_group: bool,
        signal: ProcessSignal,
    ) -> io::Result<bool> {
        let Some((cur_pgid, cur_started)) = ops.identity(node.pid).await else {
            return Ok(false);
        };
        if cur_started != node.started
            || !(cur_pgid == node.pgid || (node.pgid != node.pid && cur_pgid == node.pid))
        {
            return Ok(false);
        }
        let res = if safe_group && cur_pgid == node.pid && node.pid != ctx.root_pid {
            ops.send_group(node.pid, signal)
        } else {
            ops.send_pid(node.pid, signal)
        };
        match res {
            Ok(()) => Ok(true),
            Err(err) => {
                if ops
                    .identity(node.pid)
                    .await
                    .is_some_and(|(_, started)| started == node.started)
                {
                    Err(err)
                } else {
                    Ok(false)
                }
            }
        }
    }
}

#[cfg(test)]
#[path = "verified_kill_tests.rs"]
mod tests;

#[cfg(test)]
#[path = "verified_kill_edge_tests.rs"]
mod edge_tests;
