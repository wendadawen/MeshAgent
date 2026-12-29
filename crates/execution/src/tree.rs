//! 子进程树先在父进程仍存活时确认，再发取消。仅凭进程名、cwd、进程组不能判断任务归属。

use std::collections::{HashMap, HashSet};
use std::sync::Mutex;
use std::time::Duration;
use tokio::process::Child;
use tokio::time::timeout;

#[path = "tree_index.rs"]
mod index;

use crate::proc_ops::{ProcessRecord, is_valid_user_pid, process_depth, snapshot_process_records};
use crate::{ProcessSignal, kill_group, kill_pid};
use index::{
    ExpandCtx, Identity, Processes, is_descendant_of_live_root, is_under_peer_of_root,
    owner_ancestors, retain_tracked_members, verified_tracked_pids,
};

/// `reap` 自顶向下收敛重扫最大轮次：捕获杀父瞬间新派生孙进程，同时确保有界退出。
const MAX_REAP_ROUNDS: usize = 3;

/// 先对独立进程组请求退出，超时才强制结束。另建进程组的后代由快照单独处理。
pub async fn terminate(child: &mut Child) {
    terminate_with_turn(child, None).await;
}

/// 向仍未 `wait()` 回收的目标进程发信号：先尝试进程组，仅当失败（如非独立组长的 `ESRCH`）时回退单进程信号。
fn send_group_or_pid(pid: u32, signal: ProcessSignal) {
    if kill_group(pid, signal).is_err() {
        let _ = kill_pid(pid, signal);
    }
}

/// 停机会话时把本轮已验证的脱离工具合入整树快照，终止根进程后再统一复核身份。
pub async fn terminate_with_turn(child: &mut Child, before: Option<&Children>) {
    terminate_with_turn_using(child, before, processes).await;
}

async fn terminate_with_turn_using<F, Fut>(
    child: &mut Child,
    before: Option<&Children>,
    snapshot: F,
) where
    F: FnMut() -> Fut,
    Fut: std::future::Future<Output = Option<Processes>>,
{
    let mut snapshot = snapshot;
    let owner = std::process::id();
    if let Some(pid) = child.id().filter(|p| is_valid_user_pid(*p)) {
        let mut children = Children::for_shutdown_with(pid, owner, before, &mut snapshot).await;
        // `child.id()` 尚未经 `wait()` 回收时 POSIX 保证不会有无关进程组复用该 PGID；
        // 直接按进程组发信号（独立组长与否与 `/bin/ps` 快照成败解耦），仅失败时回退单进程信号。
        send_group_or_pid(pid, ProcessSignal::Term);
        let exited = timeout(Duration::from_millis(400), child.wait())
            .await
            .is_ok();
        if !exited {
            match children.as_mut() {
                Some(captured) => {
                    if let Some(now) = snapshot().await {
                        captured.refresh_snapshot(owner, &now);
                    }
                }
                None => {
                    children = Children::for_shutdown_with(pid, owner, before, &mut snapshot).await;
                }
            }
            send_group_or_pid(pid, ProcessSignal::Kill);
        }
        // 无论根进程是否在 400ms 内快退、也不论 `/bin/ps` 首轮是否超时失败，
        // 若仍有匹配 `pid` 的 `before` 基线则绝不丢弃，统一执行 reap 重扫回收脱离后代。
        if let Some(children) = children.or_else(|| {
            before
                .filter(|b| b.root.pid == pid)
                .map(Children::for_exited_root)
        }) {
            children.reap_with(owner, &mut snapshot).await;
        }
    } else if let Some(before) = before {
        // 根进程已由 `wait`/`try_wait` 回收（`child.id() == None`）时，绝不按裸 PID 盲杀进程组，
        // 仅基于 `before` 构造退化快照复核身份后回收已脱离后代与未复用同组残留。
        before
            .for_exited_root()
            .reap_with(owner, &mut snapshot)
            .await;
    }
    let _ = child.start_kill();
    let _ = timeout(Duration::from_secs(2), child.wait()).await;
}

fn index_records(records: Vec<ProcessRecord>) -> Processes {
    records.into_iter().map(|r| (r.pid, r)).collect()
}

/// 复用 `proc_ops` 单一真源采集轻量全机进程快照（不扫描命令行正文或环境变量）。
async fn processes() -> Option<Processes> {
    Some(index_records(snapshot_process_records().await?))
}

#[cfg(test)]
fn parse(raw: &str) -> Processes {
    index_records(crate::proc_ops::parse_process_records(raw))
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ReapScope {
    /// 整树停机回收：除已记录成员外，继续扫 `root.pid` 当前全部非基线后代与未复用同组残留。
    Shutdown,
    /// 退化回收（`child.id() == None` 或根进程已退出不可见）：严禁按裸 `pgid == root.pid` 扫杀，
    /// 仅回收 `self.members` 中身份仍匹配的进程及其验证后代。
    ExitedRoot,
    /// 轮次中断回收：仅回收本轮已观测成员及其验证后代，绝不盲扫 `root.pid` 误杀新轮工具。
    Turn,
}

pub struct Children {
    root: Identity,
    members: HashSet<Identity>,
    // 由 since 继承的基线常驻 PID；在取消至回收窗口内继续排除，避免误伤常驻子进程。
    baseline: HashSet<u32>,
    // 仅随本次基线存活；不将曾经归属的进程当成新的树根。
    observed: Mutex<HashSet<Identity>>,
    scope: ReapScope,
}

impl Children {
    fn from_snapshot(pid: u32, owner: u32, all: &Processes) -> Option<Self> {
        let root_rec = all.get(&pid)?;
        if root_rec.ppid != owner || root_rec.pgid != root_rec.pid {
            return None;
        }
        let root = Identity::from_record(root_rec);
        let protected = owner_ancestors(owner, all);
        let mut by_parent: HashMap<u32, Vec<&ProcessRecord>> = HashMap::new();
        let mut by_pgid: HashMap<u32, Vec<&ProcessRecord>> = HashMap::new();
        for rec in all.values() {
            by_parent.entry(rec.ppid).or_default().push(rec);
            by_pgid.entry(rec.pgid).or_default().push(rec);
        }
        let empty_baseline = HashSet::new();
        let ctx = ExpandCtx {
            root: &root,
            owner,
            protected: &protected,
            baseline: &empty_baseline,
            all,
        };
        let mut members = HashSet::new();
        let mut todo_parents = vec![root.pid];
        let mut todo_leaders = Vec::new();
        let mut insert_member = |rec: &ProcessRecord| members.insert(Identity::from_record(rec));
        // Unix 独立进程组组长：除沿 ppid 边收集后代外，一并纳入同组存活成员（含已过继 ppid=1 的 worker）。
        if let Some(root_group) = by_pgid.remove(&root.pid) {
            for rec in root_group {
                ctx.push_if_eligible(
                    rec,
                    &mut todo_parents,
                    &mut todo_leaders,
                    None,
                    &mut insert_member,
                );
            }
        }
        // 不动点扩展：同时沿 ppid 边与已确认独立子组长的安全同组边收集，捕获 setsid 子组长 double-fork 孤儿。
        ctx.expand(
            &mut by_parent,
            &mut by_pgid,
            &mut todo_parents,
            &mut todo_leaders,
            insert_member,
        );
        Some(Self {
            root,
            members,
            baseline: HashSet::new(),
            observed: Mutex::default(),
            scope: ReapScope::Shutdown,
        })
    }

    pub async fn capture(pid: Option<u32>) -> Option<Self> {
        Self::from_snapshot(pid?, std::process::id(), &processes().await?)
    }

    async fn for_shutdown_with<F, Fut>(
        pid: u32,
        owner: u32,
        before: Option<&Self>,
        snapshot: &mut F,
    ) -> Option<Self>
    where
        F: FnMut() -> Fut,
        Fut: std::future::Future<Output = Option<Processes>>,
    {
        Self::shutdown_snapshot(pid, owner, &snapshot().await?, before)
    }

    fn shutdown_snapshot(
        pid: u32,
        owner: u32,
        all: &Processes,
        before: Option<&Self>,
    ) -> Option<Self> {
        if let Some(mut tree) = Self::from_snapshot(pid, owner, all) {
            // 整树停机需一并合入已重挂到 ppid=1 的基线常驻成员与本轮已观测后代，交由 reap_plan 复核身份。
            if let Some(before) = before
                && before.root == tree.root
            {
                tree.members.extend(before.members.iter().cloned());
                if let Some(turn) = before.since_snapshot(owner, all) {
                    tree.members.extend(turn.members);
                }
            }
            return Some(tree);
        }
        // 根进程已不可见时，以基线常驻与本轮观测成员的并集（空 baseline）兜底，交由 reap_plan 复核。
        let before = before.filter(|b| b.root.pid == pid)?;
        Some(before.for_exited_root())
    }

    /// 根进程已退出或被 `wait` 回收时，以基线常驻与本轮已观测成员并集（空 baseline）构造退化回收快照。
    fn for_exited_root(&self) -> Self {
        let mut members = self.members.clone();
        if let Ok(observed) = self.observed.lock() {
            members.extend(observed.iter().cloned());
        }
        Self {
            root: self.root.clone(),
            members,
            baseline: HashSet::new(),
            observed: Mutex::default(),
            scope: ReapScope::ExitedRoot,
        }
    }

    /// 同一基线上多次观察取并集，保留已脱离但身份仍匹配的本轮后代。
    pub async fn since(&self) -> Option<Self> {
        self.since_snapshot(std::process::id(), &processes().await?)
    }

    fn since_snapshot(&self, owner: u32, all: &Processes) -> Option<Self> {
        let mut current = Self::from_snapshot(self.root.pid, owner, all)?;
        if current.root != self.root {
            return None;
        }
        // 基线常驻进程即使换组也不纳入；其 PID 若被复用，宁可本轮漏收。
        let resident: HashSet<_> = self.members.iter().map(|p| p.pid).collect();
        current.members.retain(|p| !resident.contains(&p.pid));
        let mut observed = self.observed.lock().ok()?;
        let mut next = retain_tracked_members(&observed, &self.root, owner, all, &resident);
        next.extend(current.members.drain());
        *observed = next;
        current.members.clone_from(&observed);
        current.baseline = resident;
        current.scope = ReapScope::Turn;
        Some(current)
    }

    fn refresh_snapshot(&mut self, owner: u32, all: &Processes) {
        let Some(current) = Self::from_snapshot(self.root.pid, owner, all) else {
            return;
        };
        if current.root != self.root {
            return;
        }
        let mut next =
            retain_tracked_members(&self.members, &self.root, owner, all, &self.baseline);
        next.extend(
            current
                .members
                .into_iter()
                .filter(|p| !self.baseline.contains(&p.pid)),
        );
        self.members = next;
    }

    #[cfg(test)]
    fn is_empty(&self) -> bool {
        self.members.is_empty()
    }

    #[cfg(test)]
    fn reap_plan(&self, owner: u32, now: &Processes) -> Vec<u32> {
        let mut promoted_leaders = HashSet::new();
        self.reap_plan_with_sweep(owner, now, &mut promoted_leaders, true)
    }

    #[cfg(test)]
    fn reap_plan_with(
        &self,
        owner: u32,
        now: &Processes,
        promoted_leaders: &mut HashSet<u32>,
    ) -> Vec<u32> {
        self.reap_plan_with_sweep(owner, now, promoted_leaders, true)
    }

    fn reap_plan_with_sweep(
        &self,
        owner: u32,
        now: &Processes,
        promoted_leaders: &mut HashSet<u32>,
        allow_root_pgid_sweep: bool,
    ) -> Vec<u32> {
        let protected = owner_ancestors(owner, now);
        let mut by_parent: HashMap<u32, Vec<&ProcessRecord>> = HashMap::new();
        let mut by_pgid: HashMap<u32, Vec<&ProcessRecord>> = HashMap::new();
        for rec in now.values() {
            by_parent.entry(rec.ppid).or_default().push(rec);
            by_pgid.entry(rec.pgid).or_default().push(rec);
        }
        let tracked_pids =
            verified_tracked_pids(&self.members, &self.root, owner, now, &self.baseline);
        let mut targets = HashSet::new();
        let mut todo_leaders: Vec<u32> = promoted_leaders.iter().copied().collect();
        for p in &self.members {
            if p.pid == self.root.pid
                || protected.contains(&p.pid)
                || self.baseline.contains(&p.pid)
                || is_under_peer_of_root(p.pid, &self.root, owner, now)
            {
                continue;
            }
            match now.get(&p.pid) {
                Some(live) => {
                    let under_live_root = live.started == p.started
                        && is_descendant_of_live_root(p.pid, &self.root, owner, now);
                    // 根进程在 SIGTERM 宽限期内快退时，原非组长子进程可能调 `setsid()`/`setpgid(0,0)`
                    // 成为独立组长并过继到 ppid<=1（或其父仍在已跟踪集合中）；保持身份核验后继续回收。
                    let self_promoted = p.group != p.pid
                        && p.matches_or_self_promoted(live)
                        && (live.ppid <= 1 || tracked_pids.contains(&live.ppid));
                    if p.matches(live) || under_live_root || self_promoted {
                        targets.insert(p.pid);
                        if live.pgid == live.pid {
                            todo_leaders.push(live.pid);
                            if self_promoted || under_live_root {
                                promoted_leaders.insert(live.pid);
                            }
                        }
                    }
                }
                None if p.group == p.pid => {
                    // POSIX 保证进程组尚未清空前不会复用该 PGID 对应的 PID；
                    // 已观测独立子组长虽已退出，仍可安全补扫其 double-fork 同组孤儿。
                    todo_leaders.push(p.pid);
                }
                None => {}
            }
        }
        if self.scope == ReapScope::Shutdown {
            match now.get(&self.root.pid) {
                Some(_) => {
                    if let Some(current) = Self::from_snapshot(self.root.pid, owner, now)
                        && current.root == self.root
                    {
                        for p in current.members {
                            if !self.baseline.contains(&p.pid) {
                                targets.insert(p.pid);
                                if p.group == p.pid {
                                    todo_leaders.push(p.pid);
                                }
                            }
                        }
                    }
                }
                None if allow_root_pgid_sweep => {
                    // 仅在首轮重扫且根进程快退窗口内兜底清理一次 `pgid == root.pid`，后续轮次严禁裸扫防 PID 复用。
                    for rec in now.values() {
                        if !rec.zombie
                            && rec.pgid == self.root.pid
                            && rec.pid != self.root.pid
                            && !protected.contains(&rec.pid)
                            && !self.baseline.contains(&rec.pid)
                            && !is_under_peer_of_root(rec.pid, &self.root, owner, now)
                        {
                            targets.insert(rec.pid);
                        }
                    }
                }
                None => {}
            }
        }
        // 向下追踪已验证目标派生的后代与安全独立子组长的 double-fork 同组孤儿；
        // 轮次中断绝不重扫 `root.pid` 直接子进程，避免误杀新轮工具。
        let mut todo_parents: Vec<u32> = targets.iter().copied().collect();
        ExpandCtx {
            root: &self.root,
            owner,
            protected: &protected,
            baseline: &self.baseline,
            all: now,
        }
        .expand(
            &mut by_parent,
            &mut by_pgid,
            &mut todo_parents,
            &mut todo_leaders,
            |rec| targets.insert(rec.pid),
        );
        let mut ordered: Vec<u32> = targets
            .into_iter()
            .filter(|pid| now.get(pid).is_some_and(|rec| !rec.zombie))
            .collect();
        ordered.sort_by_key(|&pid| (process_depth(pid, |p| now.get(&p).map(|r| r.ppid)), pid));
        ordered
    }

    /// 取消可能导致工具被重新托管。复核 PID、启动时间及组号并做有界重扫，绝不按组误杀无关进程。
    pub async fn reap(self) {
        let mut snapshot = processes;
        self.reap_with(std::process::id(), &mut snapshot).await;
    }

    async fn reap_with<F, Fut>(self, owner: u32, snapshot: &mut F)
    where
        F: FnMut() -> Fut,
        Fut: std::future::Future<Output = Option<Processes>>,
    {
        let mut signaled: HashSet<(u32, String)> = HashSet::new();
        let mut promoted_leaders: HashSet<u32> = HashSet::new();
        for round in 0..MAX_REAP_ROUNDS {
            let Some(now) = snapshot().await else {
                return;
            };
            let plan = self.reap_plan_with_sweep(owner, &now, &mut promoted_leaders, round == 0);
            let mut sent_new = false;
            for pid in plan {
                let Some(rec) = now.get(&pid) else {
                    continue;
                };
                if signaled.insert((pid, rec.started.clone())) {
                    let _ = kill_pid(pid, ProcessSignal::Kill);
                    sent_new = true;
                }
            }
            if !sent_new {
                break;
            }
        }
    }
}

#[cfg(test)]
#[path = "tree_tests.rs"]
mod tests;

#[cfg(test)]
mod pgid_sweep_tests {
    use super::*;

    #[test]
    fn shutdown_sweeps_bare_root_pgid_only_on_first_round() {
        let start = parse("10 1 10 hub\n100 10 100 cli\n");
        let captured = Children::shutdown_snapshot(100, 10, &start, None).expect("初采");
        let after = parse("10 1 10 hub\n101 1 100 late_or_reused\n");
        let mut promoted = HashSet::new();
        assert_eq!(
            captured.reap_plan_with_sweep(10, &after, &mut promoted, true),
            vec![101]
        );
        assert!(
            captured
                .reap_plan_with_sweep(10, &after, &mut promoted, false)
                .is_empty(),
            "第 2-3 轮严禁继续按裸 pgid=root.pid 扫杀"
        );
    }
}
