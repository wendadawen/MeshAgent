//! 统一进程快照索引、安全同组判定、不动点身份核验与 `tree` 已观测成员保留策略。

use std::collections::{HashMap, HashSet};

use crate::collect_ancestors;
use crate::proc_ops::{ProcessRecord, is_valid_user_pid, process_depth};

/// 跨 `tree` 与 `verified_kill` 复用的只读进程快照索引（按 PID / PPID / PGID 建索引并预计算宿主祖先保护集）。
pub(crate) struct ProcessIndex<'a> {
    pub(crate) by_pid: HashMap<u32, &'a ProcessRecord>,
    pub(crate) by_parent: HashMap<u32, Vec<&'a ProcessRecord>>,
    pub(crate) by_pgid: HashMap<u32, Vec<&'a ProcessRecord>>,
    pub(crate) protected: HashSet<u32>,
}

impl<'a> ProcessIndex<'a> {
    pub(crate) fn build(owner: u32, records: impl IntoIterator<Item = &'a ProcessRecord>) -> Self {
        let mut by_pid = HashMap::new();
        let mut by_parent: HashMap<u32, Vec<&'a ProcessRecord>> = HashMap::new();
        let mut by_pgid: HashMap<u32, Vec<&'a ProcessRecord>> = HashMap::new();
        for rec in records {
            by_pid.insert(rec.pid, rec);
            by_parent.entry(rec.ppid).or_default().push(rec);
            by_pgid.entry(rec.pgid).or_default().push(rec);
        }
        let protected = collect_ancestors(owner, |pid| by_pid.get(&pid).map(|r| r.ppid));
        Self {
            by_pid,
            by_parent,
            by_pgid,
            protected,
        }
    }

    /// 进程是否沿父链回到 `owner`（或存活 `root_pid` 的兄弟分支）且未经过任何已验证祖先。
    ///
    /// - 当 `target_pid` 为 `None`（`tree` 语义）：`cur == root_pid && root_alive` 视为仍在当前树内（返回 `false`）。
    /// - 当 `target_pid` 为 `Some(t)`（`verified_kill` 语义）：`cur == root_pid && root_alive` 时，仅 `pid == t` 自身不算兄弟。
    pub(crate) fn is_under_peer(
        &self,
        pid: u32,
        owner: u32,
        root_pid: u32,
        root_alive: bool,
        target_pid: Option<u32>,
        verified: Option<&HashSet<u32>>,
    ) -> bool {
        let mut cur = pid;
        let mut seen = HashSet::new();
        while seen.insert(cur) {
            if let Some(v) = verified
                && cur != pid
                && v.contains(&cur)
            {
                return false;
            }
            if root_alive && cur == root_pid {
                return target_pid.is_some_and(|t| pid != t);
            }
            if cur == owner {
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
    pub(crate) fn is_descendant_of_live_root(
        &self,
        pid: u32,
        owner: u32,
        root_pid: u32,
        root_alive: bool,
    ) -> bool {
        if !root_alive || pid == root_pid {
            return false;
        }
        let mut cur = pid;
        let mut seen = HashSet::new();
        while seen.insert(cur) {
            let Some(&rec) = self.by_pid.get(&cur) else {
                return false;
            };
            if rec.ppid == root_pid {
                return true;
            }
            if rec.ppid <= 1 || rec.ppid == owner {
                return false;
            }
            cur = rec.ppid;
        }
        false
    }

    /// 核对向独立进程组 `pgid` 扩展或发送组信号是否安全（不含 `root_pid`、宿主祖先、基线或兄弟分支）。
    pub(crate) fn is_safe_group_with(
        &self,
        pgid: u32,
        root_pid: u32,
        baseline: Option<&HashSet<u32>>,
        require_non_empty: bool,
        is_peer: impl Fn(u32) -> bool,
    ) -> bool {
        if pgid == root_pid
            || !is_valid_user_pid(pgid)
            || self.protected.contains(&pgid)
            || baseline.is_some_and(|b| b.contains(&pgid))
        {
            return false;
        }
        let Some(members) = self.by_pgid.get(&pgid) else {
            return !require_non_empty;
        };
        !members.iter().any(|rec| {
            rec.pid == root_pid
                || self.protected.contains(&rec.pid)
                || baseline.is_some_and(|b| b.contains(&rec.pid))
                || is_peer(rec.pid)
        })
    }

    pub(crate) fn sort_top_down(&self, target_pid: u32, items: &mut [ProcessRecord]) {
        items.sort_by_key(|rec| {
            (
                usize::from(rec.pid != target_pid),
                process_depth(rec.pid, |p| self.by_pid.get(&p).map(|r| r.ppid)),
                rec.pid,
            )
        });
    }
}

/// 通用不动点身份核验：反复收敛通过校验的存活成员 PID 集合，避免双 PID 复用链借未核验父节点放宽 `self_promoted`。
pub(crate) fn fixed_point_verified<T>(
    items: impl IntoIterator<Item = T>,
    mut pid_of: impl FnMut(&T) -> u32,
    mut is_verified: impl FnMut(&T, &HashSet<u32>) -> bool,
) -> HashSet<u32> {
    let entries: Vec<T> = items.into_iter().collect();
    let mut verified = HashSet::new();
    loop {
        let mut added = false;
        for item in &entries {
            let pid = pid_of(item);
            if verified.contains(&pid) {
                continue;
            }
            if is_verified(item, &verified) {
                verified.insert(pid);
                added = true;
            }
        }
        if !added {
            break;
        }
    }
    verified
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub(crate) struct Identity {
    pub(crate) pid: u32,
    pub(crate) group: u32,
    pub(crate) started: String,
}

impl Identity {
    pub(crate) fn from_record(rec: &ProcessRecord) -> Self {
        Self {
            pid: rec.pid,
            group: rec.pgid,
            started: rec.started.clone(),
        }
    }

    pub(crate) fn matches(&self, rec: &ProcessRecord) -> bool {
        rec.pid == self.pid && rec.pgid == self.group && rec.started == self.started
    }

    /// 精确匹配，或原非组长后代（`self.group != self.pid`）在同一起动时间内自举成为独立组长（`setsid()`/`setpgid(0,0)`）。
    pub(crate) fn matches_or_self_promoted(&self, rec: &ProcessRecord) -> bool {
        rec.pid == self.pid
            && rec.started == self.started
            && (rec.pgid == self.group || (self.group != self.pid && rec.pgid == self.pid))
    }
}

pub(crate) type Processes = HashMap<u32, ProcessRecord>;

pub(crate) fn is_root_alive(root: &Identity, owner: u32, idx: &ProcessIndex<'_>) -> bool {
    idx.by_pid
        .get(&root.pid)
        .is_some_and(|live| live.ppid == owner && root.matches(live))
}

pub(crate) struct ExpandCtx<'a> {
    pub(crate) root: &'a Identity,
    pub(crate) owner: u32,
    pub(crate) root_alive: bool,
    pub(crate) baseline: &'a HashSet<u32>,
    pub(crate) idx: &'a ProcessIndex<'a>,
}

impl<'a> ExpandCtx<'a> {
    pub(crate) fn new(
        root: &'a Identity,
        owner: u32,
        baseline: &'a HashSet<u32>,
        idx: &'a ProcessIndex<'a>,
    ) -> Self {
        Self {
            root,
            owner,
            root_alive: is_root_alive(root, owner, idx),
            baseline,
            idx,
        }
    }

    pub(crate) fn is_peer(&self, pid: u32) -> bool {
        self.idx
            .is_under_peer(pid, self.owner, self.root.pid, self.root_alive, None, None)
    }

    pub(crate) fn is_eligible(&self, pid: u32) -> bool {
        pid != self.root.pid
            && !self.idx.protected.contains(&pid)
            && !self.baseline.contains(&pid)
            && !self.is_peer(pid)
    }

    pub(crate) fn is_safe_group(&self, pgid: u32) -> bool {
        self.idx
            .is_safe_group_with(pgid, self.root.pid, Some(self.baseline), true, |pid| {
                self.is_peer(pid)
            })
    }

    pub(crate) fn push_if_eligible(
        &self,
        rec: &ProcessRecord,
        parents: &mut Vec<u32>,
        leaders: &mut Vec<u32>,
        skip_leader: Option<u32>,
        on_member: &mut impl FnMut(&ProcessRecord) -> bool,
    ) {
        if self.is_eligible(rec.pid) && on_member(rec) {
            parents.push(rec.pid);
            if rec.pgid == rec.pid && Some(rec.pid) != skip_leader {
                leaders.push(rec.pid);
            }
        }
    }

    /// 收集已确认种子沿父子边派生的后代及安全独立子组长的 double-fork 同组孤儿（不动点扩展）。
    pub(crate) fn expand(
        &self,
        todo_parents: &mut Vec<u32>,
        todo_leaders: &mut Vec<u32>,
        mut on_member: impl FnMut(&ProcessRecord) -> bool,
    ) {
        let mut visited_parents = HashSet::new();
        let mut visited_leaders = HashSet::new();
        while !todo_parents.is_empty() || !todo_leaders.is_empty() {
            while let Some(parent) = todo_parents.pop() {
                if !visited_parents.insert(parent) {
                    continue;
                }
                if let Some(children) = self.idx.by_parent.get(&parent) {
                    for child in children {
                        self.push_if_eligible(
                            child,
                            todo_parents,
                            todo_leaders,
                            None,
                            &mut on_member,
                        );
                    }
                }
            }
            while let Some(leader) = todo_leaders.pop() {
                if !visited_leaders.insert(leader) || !self.is_safe_group(leader) {
                    continue;
                }
                if let Some(group_members) = self.idx.by_pgid.get(&leader) {
                    for rec in group_members {
                        self.push_if_eligible(
                            rec,
                            todo_parents,
                            todo_leaders,
                            Some(leader),
                            &mut on_member,
                        );
                    }
                }
            }
        }
    }
}

/// 按不动点收敛仍通过身份核验的存活成员 PID 集合，避免双 PID 复用链借 `tracked_pids` 放宽 `self_promoted`。
pub(crate) fn verified_tracked_pids(
    members: &HashSet<Identity>,
    ctx: &ExpandCtx<'_>,
) -> HashSet<u32> {
    fixed_point_verified(
        members.iter(),
        |p| p.pid,
        |p, verified| {
            if !ctx.is_eligible(p.pid) {
                return false;
            }
            let Some(&live) = ctx.idx.by_pid.get(&p.pid) else {
                return false;
            };
            let exact = p.matches(live);
            let under_live_root = live.started == p.started
                && ctx.idx.is_descendant_of_live_root(
                    p.pid,
                    ctx.owner,
                    ctx.root.pid,
                    ctx.root_alive,
                );
            let self_promoted = p.group != p.pid
                && p.matches_or_self_promoted(live)
                && (live.ppid <= 1 || verified.contains(&live.ppid));
            exact || under_live_root || self_promoted
        },
    )
}

pub(crate) fn retain_tracked_members(
    members: &HashSet<Identity>,
    root: &Identity,
    owner: u32,
    all: &Processes,
    baseline: &HashSet<u32>,
) -> HashSet<Identity> {
    let idx = ProcessIndex::build(owner, all.values());
    let ctx = ExpandCtx::new(root, owner, baseline, &idx);
    let tracked_pids = verified_tracked_pids(members, &ctx);
    members
        .iter()
        .filter_map(|p| {
            if !ctx.is_eligible(p.pid) {
                return None;
            }
            match idx.by_pid.get(&p.pid).copied() {
                Some(live) if p.matches(live) => Some(p.clone()),
                // 自举为独立组长后更新组号，确保其后续退出时仍可追踪同组孤儿。
                Some(live)
                    if p.group != p.pid
                        && p.matches_or_self_promoted(live)
                        && (live.ppid <= 1
                            || tracked_pids.contains(&live.ppid)
                            || idx.is_descendant_of_live_root(
                                p.pid,
                                owner,
                                root.pid,
                                ctx.root_alive,
                            )) =>
                {
                    Some(Identity::from_record(live))
                }
                None if p.group == p.pid && ctx.is_safe_group(p.pid) => Some(p.clone()),
                _ => None,
            }
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rec(pid: u32, ppid: u32, pgid: u32, started: &str) -> ProcessRecord {
        ProcessRecord {
            pid,
            ppid,
            pgid,
            zombie: false,
            started: started.to_owned(),
        }
    }

    #[test]
    fn verified_tracked_pids_blocks_double_pid_reuse_chain() {
        let root = Identity {
            pid: 100,
            group: 100,
            started: "root".into(),
        };
        let p_parent = Identity {
            pid: 101,
            group: 100,
            started: "orig-101".into(),
        };
        let p_child = Identity {
            pid: 102,
            group: 100,
            started: "orig-102".into(),
        };
        let members = HashSet::from([p_parent, p_child]);
        let now: Processes = [
            (10, rec(10, 1, 10, "hub")),
            (101, rec(101, 999, 101, "reused-101")),
            (102, rec(102, 101, 102, "orig-102")),
        ]
        .into_iter()
        .collect();
        let baseline = HashSet::new();
        let idx = ProcessIndex::build(10, now.values());
        let ctx = ExpandCtx::new(&root, 10, &baseline, &idx);
        assert!(verified_tracked_pids(&members, &ctx).is_empty());
        assert!(retain_tracked_members(&members, &root, 10, &now, &baseline).is_empty());

        let valid_chain: Processes = [
            (10, rec(10, 1, 10, "hub")),
            (101, rec(101, 1, 101, "orig-101")),
            (102, rec(102, 101, 102, "orig-102")),
        ]
        .into_iter()
        .collect();
        let valid_idx = ProcessIndex::build(10, valid_chain.values());
        let valid_ctx = ExpandCtx::new(&root, 10, &baseline, &valid_idx);
        assert_eq!(
            verified_tracked_pids(&members, &valid_ctx),
            HashSet::from([101, 102])
        );
    }
}
