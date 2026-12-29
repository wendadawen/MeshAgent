//! `verified_kill` 进程快照索引、父链兄弟判定与重扫子树扩展。

use std::collections::{HashMap, HashSet, VecDeque};

use crate::collect_ancestors;
use crate::proc_ops::{ProcessRecord, is_valid_user_pid, process_depth};

pub(super) struct TreeContext {
    pub(super) owner: u32,
    pub(super) root_pid: u32,
    pub(super) root_started: String,
    pub(super) target: ProcessRecord,
    /// `target` 在初始快照中自 `target.ppid` 沿父链至 `root_pid`（含）的合法祖先集合。
    pub(super) target_ancestors: HashSet<u32>,
    /// 初始快照中 `target.pgid` 对应组长的启动标识（用于识别快退后组长 PID 是否被复用）。
    pub(super) target_pgid_started: Option<String>,
    /// 初始快照中同属 `target.pgid` 但不属于目标初始子树的基线成员（防止快退补扫误伤兄弟/旧孤儿）。
    pub(super) baseline_same_group: HashSet<(u32, String)>,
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
        let baseline_same_group = records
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
            baseline_same_group,
        })
    }

    fn is_target_pgid_unreused(&self, idx: &SnapshotIndex<'_>) -> bool {
        match (
            self.target_pgid_started.as_deref(),
            idx.by_pid.get(&self.target.pgid),
        ) {
            (Some(expected), Some(live)) => live.started == expected,
            // 初始快照未观测到组长身份时绝不盲扫裸 PGID，防止复用误杀。
            (None, _) => false,
            (Some(_), None) => true,
        }
    }
}

pub(super) struct SnapshotIndex<'a> {
    records: &'a [ProcessRecord],
    by_pid: HashMap<u32, &'a ProcessRecord>,
    by_parent: HashMap<u32, Vec<u32>>,
    protected: HashSet<u32>,
}

impl<'a> SnapshotIndex<'a> {
    pub(super) fn build(owner: u32, records: &'a [ProcessRecord]) -> Self {
        let by_pid: HashMap<u32, &'a ProcessRecord> = records.iter().map(|r| (r.pid, r)).collect();
        let protected = collect_ancestors(owner, |pid| by_pid.get(&pid).map(|r| r.ppid));
        let mut by_parent: HashMap<u32, Vec<u32>> = HashMap::new();
        for rec in records {
            by_parent.entry(rec.ppid).or_default().push(rec.pid);
        }
        Self {
            records,
            by_pid,
            by_parent,
            protected,
        }
    }

    /// 原始 `root_pid` 是否仍存活、仍为 `owner` 直接子进程且启动标识未变。
    fn is_original_root_alive(&self, ctx: &TreeContext) -> bool {
        self.by_pid
            .get(&ctx.root_pid)
            .is_some_and(|r| r.ppid == ctx.owner && !r.zombie && r.started == ctx.root_started)
    }

    /// 进程是否沿父链回到 `owner` 或 `root_pid` 且未经过任何已验证目标节点（兄弟分支）。
    ///
    /// 仅当原始 `root_pid` 仍存活且身份一致时才在 `cur == ctx.root_pid` 处短路；
    /// 若 `root_pid` 已退出并被新会话复用，则继续上行至 `ctx.owner` 判定为兄弟会话。
    fn is_under_peer(&self, pid: u32, ctx: &TreeContext, verified: &HashSet<u32>) -> bool {
        let original_root_alive = self.is_original_root_alive(ctx);
        let (mut cur, mut seen) = (pid, HashSet::new());
        while seen.insert(cur) {
            if cur != pid && verified.contains(&cur) {
                return false;
            }
            if cur == ctx.root_pid && original_root_alive {
                return pid != ctx.target.pid;
            }
            if cur == ctx.owner {
                return true;
            }
            let Some(&rec) = self.by_pid.get(&cur) else {
                return false;
            };
            if rec.ppid <= 1 {
                return false;
            }
            cur = rec.ppid;
        }
        false
    }

    /// 进程是否仍位于原始存活 `root_pid` 子树下。
    fn is_under_live_root(&self, pid: u32, ctx: &TreeContext) -> bool {
        if !self.is_original_root_alive(ctx) {
            return false;
        }
        let (mut cur, mut seen) = (pid, HashSet::new());
        while seen.insert(cur) {
            let Some(&rec) = self.by_pid.get(&cur) else {
                return false;
            };
            if rec.ppid == ctx.root_pid {
                return true;
            }
            if rec.ppid <= 1 || rec.ppid == ctx.owner {
                return false;
            }
            cur = rec.ppid;
        }
        false
    }

    /// 重扫 `ctx.target` 时的父进程合法性校验：
    /// - 若 `live.ppid <= 1`，仅当非「直属原根且原根仍存活」时放行（允许中间父进程或原根退出后的孤儿）；
    /// - 否则要求 `live.ppid` 属于 `target` 初始合法祖先链，拦截同根兄弟节点同秒复用 `target_pid`。
    fn is_valid_target_parent(&self, live: &ProcessRecord, ctx: &TreeContext) -> bool {
        if live.ppid <= 1 {
            !(ctx.target.ppid == ctx.root_pid && self.is_original_root_alive(ctx))
        } else {
            ctx.target_ancestors.contains(&live.ppid)
        }
    }

    /// 对原独立组长（`orig.pgid == orig.pid`）严格要求 `live.pgid == orig.pgid`；
    /// 非独立组长允许保持原组、调 `setsid()`/`setpgid(0,0)` 自举成为独立组长（且父进程已过继或仍在树内），
    /// 或仍位于原始存活 `root_pid` 下。
    fn matches_pgid_or_self_promoted(
        &self,
        orig: &ProcessRecord,
        live: &ProcessRecord,
        ctx: &TreeContext,
        tracked_pids: Option<&HashSet<u32>>,
    ) -> bool {
        if orig.pgid == orig.pid {
            live.pgid == orig.pgid
        } else {
            live.pgid == orig.pgid
                || self.is_under_live_root(live.pid, ctx)
                || (live.pgid == live.pid
                    && (live.ppid <= 1
                        || tracked_pids.is_some_and(|pids| pids.contains(&live.ppid))))
        }
    }

    /// 核对向独立进程组 `pgid` 发送组信号是否安全（绝不含宿主祖先、`root_pid` 或同级兄弟）。
    pub(super) fn is_safe_group(
        &self,
        pgid: u32,
        ctx: &TreeContext,
        verified: &HashSet<u32>,
    ) -> bool {
        if pgid == ctx.root_pid || !is_valid_user_pid(pgid) || self.protected.contains(&pgid) {
            return false;
        }
        !self.records.iter().any(|rec| {
            rec.pgid == pgid
                && (rec.pid == ctx.root_pid
                    || self.protected.contains(&rec.pid)
                    || self.is_under_peer(rec.pid, ctx, verified))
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
            for rec in self.records {
                if rec.pgid == pgid
                    && rec.pid != ctx.root_pid
                    && !self.protected.contains(&rec.pid)
                    && !self.is_under_peer(rec.pid, ctx, nodes)
                {
                    nodes.insert(rec.pid);
                }
            }
        }
    }

    /// 从已有种子出发沿 `ppid` 边向下收集全部合法后代。
    fn expand_ppid_descendants(&self, ctx: &TreeContext, nodes: &mut HashSet<u32>) {
        let mut queue: VecDeque<u32> = nodes.iter().copied().collect();
        while let Some(parent) = queue.pop_front() {
            if let Some(kids) = self.by_parent.get(&parent) {
                for &kid in kids {
                    if is_valid_user_pid(kid)
                        && kid != ctx.root_pid
                        && !self.protected.contains(&kid)
                        && !self.is_under_peer(kid, ctx, nodes)
                        && nodes.insert(kid)
                    {
                        queue.push_back(kid);
                    }
                }
            }
        }
    }

    fn sort_top_down(&self, target_pid: u32, items: &mut [ProcessRecord]) {
        items.sort_by_key(|rec| {
            (
                usize::from(rec.pid != target_pid),
                process_depth(rec.pid, |p| self.by_pid.get(&p).map(|r| r.ppid)),
                rec.pid,
            )
        });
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
    if !idx.by_pid.get(&root_pid).is_some_and(|r| r.ppid == owner)
        || idx.protected.contains(&root_pid)
        || idx.protected.contains(&target_pid)
    {
        return None;
    }
    let mut session_seen = idx.protected.clone();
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
        if let Some(kids) = idx.by_parent.get(&pid) {
            queue.extend(kids.iter().copied());
        }
    }
    if !found {
        return None;
    }
    let &target_rec = idx.by_pid.get(&target_pid)?;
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
            .filter_map(|pid| idx.by_pid.get(pid))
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
        .filter_map(|pid| idx.by_pid.get(&pid).map(|r| (*r).clone()))
        .collect();
    idx.sort_top_down(target_pid, &mut out);
    (!out.is_empty()).then_some(out)
}

/// 基于最新全机快照复核 `tracked` 成员身份、合并窗口期新派生后代与未复用同组孤儿，
/// 并驱逐当前快照中已出现但未通过核验的 `tracked` 条目以防降级误杀。
pub(super) fn expand_live_tracked(
    ctx: &TreeContext,
    tracked: &mut HashMap<u32, ProcessRecord>,
    now: &[ProcessRecord],
) -> Vec<ProcessRecord> {
    let idx = SnapshotIndex::build(ctx.owner, now);
    let tracked_pids: HashSet<u32> = tracked.keys().copied().collect();
    let mut seeds = HashSet::new();
    if idx.by_pid.get(&ctx.target.pid).is_some_and(|live| {
        live.started == ctx.target.started
            && live.pid != ctx.root_pid
            && !idx.protected.contains(&live.pid)
            && !idx.is_under_peer(live.pid, ctx, &seeds)
            && idx.is_valid_target_parent(live, ctx)
            && idx.matches_pgid_or_self_promoted(&ctx.target, live, ctx, Some(&tracked_pids))
    }) {
        seeds.insert(ctx.target.pid);
        idx.expand_ppid_descendants(ctx, &mut seeds);
    }
    for orig in tracked.values() {
        if orig.pid == ctx.target.pid || seeds.contains(&orig.pid) {
            continue;
        }
        if let Some(&live) = idx.by_pid.get(&orig.pid)
            && live.pid != ctx.root_pid
            && !idx.protected.contains(&live.pid)
            && live.started == orig.started
            && !idx.is_under_peer(live.pid, ctx, &seeds)
            && idx.matches_pgid_or_self_promoted(orig, live, ctx, Some(&tracked_pids))
        {
            seeds.insert(live.pid);
        }
    }
    // 非组长目标或已跟踪同组节点在 SIGTERM 宽限期内快退（含尚未被父进程 wait 回收的僵尸态 Z）时，
    // 其在 trap 中派生的同组孙进程已被内核过继为 `ppid <= 1` 且保留原 `pgid`；排除基线与已复用组长后补扫。
    let has_exited_same_group = ctx.target.pgid != ctx.target.pid
        && is_valid_user_pid(ctx.target.pgid)
        && !idx.protected.contains(&ctx.target.pgid)
        && ctx.is_target_pgid_unreused(&idx)
        && tracked.values().any(|r| {
            r.pgid == ctx.target.pgid
                && idx
                    .by_pid
                    .get(&r.pid)
                    .is_none_or(|live| live.zombie || live.started != r.started)
        });
    if has_exited_same_group {
        for rec in now {
            if !rec.zombie
                && rec.ppid <= 1
                && rec.pgid == ctx.target.pgid
                && rec.pid != ctx.root_pid
                && is_valid_user_pid(rec.pid)
                && !idx.protected.contains(&rec.pid)
                && !ctx
                    .baseline_same_group
                    .contains(&(rec.pid, rec.started.clone()))
                && !idx.is_under_peer(rec.pid, ctx, &seeds)
            {
                seeds.insert(rec.pid);
            }
        }
        idx.expand_ppid_descendants(ctx, &mut seeds);
    }
    let mut unreused_leaders: Vec<u32> = tracked
        .values()
        .filter(|r| r.pgid == r.pid && r.pid != ctx.root_pid)
        .filter(|r| match idx.by_pid.get(&r.pid) {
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
    // 纳入本轮新自举为独立组长的成员，立即补扫其可能已 double-fork 的同组孤儿。
    for &pid in &seeds {
        if pid != ctx.root_pid
            && idx.by_pid.get(&pid).is_some_and(|r| r.pgid == r.pid)
            && !unreused_leaders.contains(&pid)
        {
            unreused_leaders.push(pid);
        }
    }
    idx.collect_safe_group_members(ctx, &unreused_leaders, &mut seeds);
    idx.expand_ppid_descendants(ctx, &mut seeds);

    // 驱逐当前快照中已出现但未通过身份核验的 PID（发生复用），避免后续降级路径误杀。
    tracked.retain(|pid, _| seeds.contains(pid) || !idx.by_pid.contains_key(pid));

    let mut live = Vec::new();
    for pid in seeds {
        if let Some(&rec) = idx.by_pid.get(&pid) {
            tracked.insert(pid, rec.clone());
            if !rec.zombie {
                live.push(rec.clone());
            }
        }
    }
    idx.sort_top_down(ctx.target.pid, &mut live);
    live
}
