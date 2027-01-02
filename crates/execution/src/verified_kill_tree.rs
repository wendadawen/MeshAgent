//! `verified_kill` 进程快照索引、父链兄弟判定与重扫子树扩展（复用 `tree_index::ProcessIndex` 与不动点核验）。

use std::collections::{HashMap, HashSet, VecDeque};

use crate::proc_ops::{ProcessRecord, is_valid_user_pid};
use crate::tree_index::{ProcessIndex, fixed_point_verified};

pub(super) struct TreeContext {
    pub(super) owner: u32,
    pub(super) root_pid: u32,
    pub(super) root_started: String,
    pub(super) target: ProcessRecord,
    /// `target` 在初始快照中自 `target.ppid` 沿父链至 `root_pid`（含）的合法祖先集合。
    pub(super) target_ancestors: HashSet<u32>,
    /// 初始快照中 `target.pgid` 对应组长的启动标识（用于识别快退后组长 PID 是否被复用）。
    pub(super) target_pgid_started: Option<String>,
    /// 全程排除已确认的同组兄弟及其后代，避免父链消失后错误认领。
    pub(super) other_members: HashSet<(u32, String)>,
}

impl TreeContext {
    pub(super) fn from_snapshot(
        owner: u32,
        root_pid: u32,
        target: ProcessRecord,
        records: &[ProcessRecord],
        subtree_pids: &HashSet<u32>,
    ) -> Option<Self> {
        let by_pid: HashMap<u32, &ProcessRecord> = records.iter().map(|r| (r.pid, r)).collect();
        let root_started = by_pid.get(&root_pid)?.started.clone();
        let target_pgid_started = by_pid.get(&target.pgid).map(|r| r.started.clone());
        let other_members = records
            .iter()
            .filter(|r| {
                r.pgid == target.pgid && r.pid != target.pid && !subtree_pids.contains(&r.pid)
            })
            .map(|r| (r.pid, r.started.clone()))
            .collect();
        let mut target_ancestors = HashSet::new();
        let mut cur = target.ppid;
        while cur > 1 && target_ancestors.insert(cur) {
            if cur == root_pid {
                break;
            }
            let Some(&rec) = by_pid.get(&cur) else {
                break;
            };
            cur = rec.ppid;
        }
        Some(Self {
            owner,
            root_pid,
            root_started,
            target,
            target_ancestors,
            target_pgid_started,
            other_members,
        })
    }

    fn is_target_pgid_unreused(&self, idx: &SnapshotIndex<'_>) -> bool {
        match (
            self.target_pgid_started.as_deref(),
            idx.inner.by_pid.get(&self.target.pgid),
        ) {
            (Some(expected), Some(live)) => live.started == expected,
            // 初始快照未观测到组长身份时绝不盲扫裸 PGID，防止复用误杀。
            (None, _) => false,
            (Some(_), None) => true,
        }
    }
}

pub(super) struct SnapshotIndex<'a> {
    inner: ProcessIndex<'a>,
}

impl<'a> SnapshotIndex<'a> {
    pub(super) fn build(owner: u32, records: &'a [ProcessRecord]) -> Self {
        Self {
            inner: ProcessIndex::build(owner, records.iter()),
        }
    }

    /// 原始 `root_pid` 是否仍存活、仍为 `owner` 直接子进程且启动标识未变。
    fn is_original_root_alive(&self, ctx: &TreeContext) -> bool {
        self.inner
            .by_pid
            .get(&ctx.root_pid)
            .is_some_and(|r| r.ppid == ctx.owner && !r.zombie && r.started == ctx.root_started)
    }

    /// 进程是否沿父链回到 `owner` 或 `root_pid` 且未经过任何已验证目标节点（兄弟分支）。
    fn is_under_peer(&self, pid: u32, ctx: &TreeContext, verified: &HashSet<u32>) -> bool {
        self.inner.is_under_peer(
            pid,
            ctx.owner,
            ctx.root_pid,
            self.is_original_root_alive(ctx),
            Some(ctx.target.pid),
            Some(verified),
        )
    }

    /// 进程是否仍位于原始存活 `root_pid` 子树下。
    fn is_under_live_root(&self, pid: u32, ctx: &TreeContext) -> bool {
        self.inner.is_descendant_of_live_root(
            pid,
            ctx.owner,
            ctx.root_pid,
            self.is_original_root_alive(ctx),
        )
    }

    /// 重扫 `ctx.target` 时的父进程合法性校验。
    fn is_valid_target_parent(&self, live: &ProcessRecord, ctx: &TreeContext) -> bool {
        if live.ppid <= 1 {
            !(ctx.target.ppid == ctx.root_pid && self.is_original_root_alive(ctx))
        } else {
            ctx.target_ancestors.contains(&live.ppid)
        }
    }

    /// 对原独立组长（`orig.pgid == orig.pid`）严格要求 `live.pgid == orig.pgid`；
    /// 非独立组长允许保持原组、自举成为独立组长（且父进程已过继或已通过不动点核验），或仍位于原始存活 `root_pid` 下。
    fn matches_pgid_or_self_promoted(
        &self,
        orig: &ProcessRecord,
        live: &ProcessRecord,
        ctx: &TreeContext,
        verified_pids: &HashSet<u32>,
    ) -> bool {
        if orig.pgid == orig.pid {
            live.pgid == orig.pgid
        } else {
            live.pgid == orig.pgid
                || self.is_under_live_root(live.pid, ctx)
                || (live.pgid == live.pid && (live.ppid <= 1 || verified_pids.contains(&live.ppid)))
        }
    }

    /// 核对向独立进程组 `pgid` 发送组信号是否安全（复用 `ProcessIndex::is_safe_group_with`）。
    pub(super) fn is_safe_group(
        &self,
        pgid: u32,
        ctx: &TreeContext,
        verified: &HashSet<u32>,
    ) -> bool {
        self.inner
            .is_safe_group_with(pgid, ctx.root_pid, None, false, |pid| {
                self.is_under_peer(pid, ctx, verified)
            })
    }

    /// 对安全独立进程组补扫同组孤儿/存活成员，绝不纳入受保护链或兄弟分支。
    fn collect_safe_group_members(
        &self,
        ctx: &TreeContext,
        pgids: &[u32],
        nodes: &mut HashSet<u32>,
    ) {
        for &pgid in pgids {
            if !self.is_safe_group(pgid, ctx, nodes) {
                continue;
            }
            if let Some(members) = self.inner.by_pgid.get(&pgid) {
                for rec in members {
                    if rec.pid != ctx.root_pid
                        && !self.inner.protected.contains(&rec.pid)
                        && !self.is_under_peer(rec.pid, ctx, nodes)
                    {
                        nodes.insert(rec.pid);
                    }
                }
            }
        }
    }

    /// 从已有种子出发沿 `ppid` 边向下收集全部合法后代。
    fn expand_ppid_descendants(&self, ctx: &TreeContext, nodes: &mut HashSet<u32>) {
        let mut queue: VecDeque<u32> = nodes.iter().copied().collect();
        while let Some(parent) = queue.pop_front() {
            if let Some(kids) = self.inner.by_parent.get(&parent) {
                for kid in kids {
                    if is_valid_user_pid(kid.pid)
                        && kid.pid != ctx.root_pid
                        && !self.inner.protected.contains(&kid.pid)
                        && !self.is_under_peer(kid.pid, ctx, nodes)
                        && nodes.insert(kid.pid)
                    {
                        queue.push_back(kid.pid);
                    }
                }
            }
        }
    }
}

/// 在归属 `owner -> root_pid` 的会话进程树内，自顶向下收集以 `target_pid` 为根的子树。
pub(super) fn collect_verified_subtree_top_down(
    owner: u32,
    root_pid: u32,
    target_pid: u32,
    records: &[ProcessRecord],
) -> Option<Vec<ProcessRecord>> {
    if !is_valid_user_pid(root_pid) || !is_valid_user_pid(target_pid) || target_pid == root_pid {
        return None;
    }
    let idx = SnapshotIndex::build(owner, records);
    if !idx
        .inner
        .by_pid
        .get(&root_pid)
        .is_some_and(|r| r.ppid == owner)
        || idx.inner.protected.contains(&root_pid)
        || idx.inner.protected.contains(&target_pid)
    {
        return None;
    }
    let mut session_seen = idx.inner.protected.clone();
    let mut queue = VecDeque::from([root_pid]);
    let mut found = false;
    while let Some(pid) = queue.pop_front() {
        if !is_valid_user_pid(pid) || !session_seen.insert(pid) {
            continue;
        }
        if pid == target_pid {
            found = true;
            break;
        }
        if let Some(kids) = idx.inner.by_parent.get(&pid) {
            queue.extend(kids.iter().map(|r| r.pid));
        }
    }
    if !found {
        return None;
    }
    let &target_rec = idx.inner.by_pid.get(&target_pid)?;
    let initial_seed = HashSet::from([target_pid]);
    let ctx =
        TreeContext::from_snapshot(owner, root_pid, target_rec.clone(), records, &initial_seed)?;
    let mut collected = HashSet::from([target_pid]);
    let mut visited_leaders = HashSet::new();
    loop {
        let before = collected.len();
        idx.expand_ppid_descendants(&ctx, &mut collected);
        let leaders: Vec<u32> = collected
            .iter()
            .filter_map(|pid| idx.inner.by_pid.get(pid))
            .filter(|rec| rec.pgid == rec.pid && rec.pid != root_pid)
            .map(|rec| rec.pid)
            .filter(|pid| visited_leaders.insert(*pid))
            .collect();
        if !leaders.is_empty() {
            idx.collect_safe_group_members(&ctx, &leaders, &mut collected);
        }
        if collected.len() == before {
            break;
        }
    }

    let mut out: Vec<ProcessRecord> = collected
        .into_iter()
        .filter_map(|pid| idx.inner.by_pid.get(&pid).map(|r| (*r).clone()))
        .collect();
    idx.inner.sort_top_down(target_pid, &mut out);
    (!out.is_empty()).then_some(out)
}

/// 基于最新全机快照通过不动点复核 `tracked` 成员身份、合并窗口期新派生后代与未复用同组孤儿，
/// 并驱逐当前快照中已出现但未通过核验的 `tracked` 条目以防降级误杀。
pub(super) fn expand_live_tracked(
    ctx: &mut TreeContext,
    tracked: &mut HashMap<u32, ProcessRecord>,
    now: &[ProcessRecord],
) -> Vec<ProcessRecord> {
    let idx = SnapshotIndex::build(ctx.owner, now);
    // 与 `tree_index::verified_tracked_pids` 一致的不动点核验：阻断双 PID 复用链借未核验父节点放宽 self_promoted。
    let mut seeds = fixed_point_verified(
        tracked.values(),
        |orig| orig.pid,
        |orig, verified| {
            let Some(&live) = idx.inner.by_pid.get(&orig.pid) else {
                return false;
            };
            let is_target = orig.pid == ctx.target.pid;
            live.pid != ctx.root_pid
                && !idx.inner.protected.contains(&live.pid)
                && live.started == orig.started
                && (!is_target || idx.is_valid_target_parent(live, ctx))
                && !idx.is_under_peer(live.pid, ctx, verified)
                && idx.matches_pgid_or_self_promoted(orig, live, ctx, verified)
        },
    );
    idx.expand_ppid_descendants(ctx, &mut seeds);

    // 非组长目标或已跟踪同组节点在 SIGTERM 宽限期内快退（含僵尸态 Z）时，补扫未复用同组孤儿。
    // 同组其他分支也有成员退出时，孤儿的来源无法确认，保留这些进程。
    let peers_intact = ctx.other_members.iter().all(|(pid, started)| {
        idx.inner
            .by_pid
            .get(pid)
            .is_some_and(|r| !r.zombie && &r.started == started)
    });
    let has_exited_same_group = peers_intact
        && ctx.target.pgid != ctx.target.pid
        && is_valid_user_pid(ctx.target.pgid)
        && !idx.inner.protected.contains(&ctx.target.pgid)
        && ctx.is_target_pgid_unreused(&idx)
        && tracked.values().any(|r| {
            r.pgid == ctx.target.pgid
                && idx
                    .inner
                    .by_pid
                    .get(&r.pid)
                    .is_none_or(|live| live.zombie || live.started != r.started)
        });
    if has_exited_same_group && let Some(group_members) = idx.inner.by_pgid.get(&ctx.target.pgid) {
        for rec in group_members {
            if !rec.zombie
                && rec.ppid <= 1
                && rec.pid != ctx.root_pid
                && is_valid_user_pid(rec.pid)
                && !idx.inner.protected.contains(&rec.pid)
                && !ctx.other_members.contains(&(rec.pid, rec.started.clone()))
                && !idx.is_under_peer(rec.pid, ctx, &seeds)
            {
                seeds.insert(rec.pid);
            }
        }
        idx.expand_ppid_descendants(ctx, &mut seeds);
    }

    // 快照不是同一瞬间拍的：目标还在列、它刚派生的进程却可能已经过继。途中新出现的孤儿来源未定，不算兄弟。
    if let Some(group) = idx.inner.by_pgid.get(&ctx.target.pgid) {
        ctx.other_members.extend(
            group
                .iter()
                .filter(|r| r.ppid > 1 && !seeds.contains(&r.pid) && !tracked.contains_key(&r.pid))
                .map(|r| (r.pid, r.started.clone())),
        );
    }

    let mut unreused_leaders: Vec<u32> = tracked
        .values()
        .filter(|r| r.pgid == r.pid && r.pid != ctx.root_pid)
        .filter(|r| match idx.inner.by_pid.get(&r.pid) {
            None => true,
            Some(live) => {
                live.started == r.started
                    && live.pgid == r.pgid
                    && !idx.is_under_peer(live.pid, ctx, &seeds)
                    && (r.pid != ctx.target.pid || idx.is_valid_target_parent(live, ctx))
            }
        })
        .map(|r| r.pid)
        .collect();
    for &pid in &seeds {
        if pid != ctx.root_pid
            && idx.inner.by_pid.get(&pid).is_some_and(|r| r.pgid == r.pid)
            && !unreused_leaders.contains(&pid)
        {
            unreused_leaders.push(pid);
        }
    }
    idx.collect_safe_group_members(ctx, &unreused_leaders, &mut seeds);
    idx.expand_ppid_descendants(ctx, &mut seeds);

    tracked.retain(|pid, _| seeds.contains(pid) || !idx.inner.by_pid.contains_key(pid));

    let mut live = Vec::new();
    for pid in seeds {
        if let Some(&rec) = idx.inner.by_pid.get(&pid) {
            tracked.insert(pid, rec.clone());
            if !rec.zombie {
                live.push(rec.clone());
            }
        }
    }
    idx.inner.sort_top_down(ctx.target.pid, &mut live);
    live
}
