//! `tree` 进程快照归属判定、安全同组扩展与已观测成员保留策略。

use std::collections::{HashMap, HashSet};

use crate::collect_ancestors;
use crate::proc_ops::{ProcessRecord, is_valid_user_pid};

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub(super) struct Identity {
    pub(super) pid: u32,
    pub(super) group: u32,
    pub(super) started: String,
}

impl Identity {
    pub(super) fn from_record(rec: &ProcessRecord) -> Self {
        Self {
            pid: rec.pid,
            group: rec.pgid,
            started: rec.started.clone(),
        }
    }

    pub(super) fn matches(&self, rec: &ProcessRecord) -> bool {
        rec.pid == self.pid && rec.pgid == self.group && rec.started == self.started
    }

    /// 精确匹配，或原非组长后代（`self.group != self.pid`）在同一起动时间内自举成为独立组长（`setsid()`/`setpgid(0,0)`）。
    pub(super) fn matches_or_self_promoted(&self, rec: &ProcessRecord) -> bool {
        rec.pid == self.pid
            && rec.started == self.started
            && (rec.pgid == self.group || (self.group != self.pid && rec.pgid == self.pid))
    }
}

pub(super) type Processes = HashMap<u32, ProcessRecord>;

/// 收集当前进程（owner）及其全部祖先，避免异常快照下误伤父进程链。
pub(super) fn owner_ancestors(owner: u32, all: &Processes) -> HashSet<u32> {
    collect_ancestors(owner, |pid| all.get(&pid).map(|r| r.ppid))
}

/// 进程若沿父链回到 owner 却未经过当前仍有效的 root，说明属于其他会话、新根或独立托管任务。
pub(super) fn is_under_peer_of_root(
    pid: u32,
    root: &Identity,
    owner: u32,
    all: &Processes,
) -> bool {
    let root_alive = all
        .get(&root.pid)
        .is_some_and(|live| live.ppid == owner && root.matches(live));
    let mut cur = pid;
    let mut seen = HashSet::new();
    while seen.insert(cur) {
        if root_alive && cur == root.pid {
            return false;
        }
        if cur == owner {
            return true;
        }
        let Some(rec) = all.get(&cur) else {
            return false;
        };
        if rec.ppid <= 1 {
            return false;
        }
        cur = rec.ppid;
    }
    false
}

/// 核对独立进程组 `pgid` 的存活成员是否全部可归属当前树（不含根、宿主祖先、基线或兄弟分支）。
fn is_safe_same_group(
    pgid: u32,
    root: &Identity,
    owner: u32,
    protected: &HashSet<u32>,
    baseline: &HashSet<u32>,
    all: &Processes,
    by_pgid: &HashMap<u32, Vec<&ProcessRecord>>,
) -> bool {
    if pgid == root.pid
        || !is_valid_user_pid(pgid)
        || protected.contains(&pgid)
        || baseline.contains(&pgid)
    {
        return false;
    }
    let Some(group_members) = by_pgid.get(&pgid) else {
        return false;
    };
    !group_members.iter().any(|rec| {
        rec.pid == root.pid
            || protected.contains(&rec.pid)
            || baseline.contains(&rec.pid)
            || is_under_peer_of_root(rec.pid, root, owner, all)
    })
}

/// 进程是否仍位于未替换的原始 `root` 子树下（用于识别同根树内换组的已观测工具）。
pub(super) fn is_descendant_of_live_root(
    pid: u32,
    root: &Identity,
    owner: u32,
    all: &Processes,
) -> bool {
    if pid == root.pid {
        return false;
    }
    let root_alive = all
        .get(&root.pid)
        .is_some_and(|live| live.ppid == owner && root.matches(live));
    if !root_alive {
        return false;
    }
    let mut cur = pid;
    let mut seen = HashSet::new();
    while seen.insert(cur) {
        let Some(rec) = all.get(&cur) else {
            return false;
        };
        if rec.ppid == root.pid {
            return true;
        }
        if rec.ppid <= 1 {
            return false;
        }
        cur = rec.ppid;
    }
    false
}

pub(super) struct ExpandCtx<'a> {
    pub(super) root: &'a Identity,
    pub(super) owner: u32,
    pub(super) protected: &'a HashSet<u32>,
    pub(super) baseline: &'a HashSet<u32>,
    pub(super) all: &'a Processes,
}

impl ExpandCtx<'_> {
    pub(super) fn is_eligible(&self, pid: u32) -> bool {
        pid != self.root.pid
            && !self.protected.contains(&pid)
            && !self.baseline.contains(&pid)
            && !is_under_peer_of_root(pid, self.root, self.owner, self.all)
    }

    pub(super) fn is_safe_group(
        &self,
        pgid: u32,
        by_pgid: &HashMap<u32, Vec<&ProcessRecord>>,
    ) -> bool {
        is_safe_same_group(
            pgid,
            self.root,
            self.owner,
            self.protected,
            self.baseline,
            self.all,
            by_pgid,
        )
    }

    pub(super) fn push_if_eligible(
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
    pub(super) fn expand(
        &self,
        by_parent: &mut HashMap<u32, Vec<&ProcessRecord>>,
        by_pgid: &mut HashMap<u32, Vec<&ProcessRecord>>,
        todo_parents: &mut Vec<u32>,
        todo_leaders: &mut Vec<u32>,
        mut on_member: impl FnMut(&ProcessRecord) -> bool,
    ) {
        while !todo_parents.is_empty() || !todo_leaders.is_empty() {
            while let Some(parent) = todo_parents.pop() {
                if let Some(children) = by_parent.remove(&parent) {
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
                if !self.is_safe_group(leader, by_pgid) {
                    continue;
                }
                if let Some(group_members) = by_pgid.remove(&leader) {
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
pub(super) fn verified_tracked_pids(
    members: &HashSet<Identity>,
    root: &Identity,
    owner: u32,
    all: &Processes,
    baseline: &HashSet<u32>,
) -> HashSet<u32> {
    let protected = owner_ancestors(owner, all);
    let mut verified = HashSet::new();
    loop {
        let mut added = false;
        for p in members {
            if p.pid == root.pid
                || baseline.contains(&p.pid)
                || protected.contains(&p.pid)
                || verified.contains(&p.pid)
                || is_under_peer_of_root(p.pid, root, owner, all)
            {
                continue;
            }
            let Some(live) = all.get(&p.pid) else {
                continue;
            };
            let exact = p.matches(live);
            let under_live_root =
                live.started == p.started && is_descendant_of_live_root(p.pid, root, owner, all);
            let self_promoted = p.group != p.pid
                && p.matches_or_self_promoted(live)
                && (live.ppid <= 1 || verified.contains(&live.ppid));
            if exact || under_live_root || self_promoted {
                verified.insert(p.pid);
                added = true;
            }
        }
        if !added {
            break;
        }
    }
    verified
}

pub(super) fn retain_tracked_members(
    members: &HashSet<Identity>,
    root: &Identity,
    owner: u32,
    all: &Processes,
    baseline: &HashSet<u32>,
) -> HashSet<Identity> {
    let protected = owner_ancestors(owner, all);
    let mut by_pgid: HashMap<u32, Vec<&ProcessRecord>> = HashMap::new();
    for rec in all.values() {
        by_pgid.entry(rec.pgid).or_default().push(rec);
    }
    let ctx = ExpandCtx {
        root,
        owner,
        protected: &protected,
        baseline,
        all,
    };
    let tracked_pids = verified_tracked_pids(members, root, owner, all, baseline);
    members
        .iter()
        .filter_map(|p| {
            if !ctx.is_eligible(p.pid) {
                return None;
            }
            match all.get(&p.pid) {
                Some(live) if p.matches(live) => Some(p.clone()),
                // 自举为独立组长后更新组号，确保其后续退出时仍可追踪同组孤儿。
                Some(live)
                    if p.group != p.pid
                        && p.matches_or_self_promoted(live)
                        && (live.ppid <= 1
                            || tracked_pids.contains(&live.ppid)
                            || is_descendant_of_live_root(p.pid, root, owner, all)) =>
                {
                    Some(Identity::from_record(live))
                }
                None if p.group == p.pid
                    && by_pgid.contains_key(&p.pid)
                    && ctx.is_safe_group(p.pid, &by_pgid) =>
                {
                    Some(p.clone())
                }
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
        // 101 被复用为无关进程（ppid=999, pgid=101, started 改变）；
        // 102 在同秒内挂到 101 名下且自举 pgid=102，不得借未核验的 101 放宽 self_promoted。
        let now: Processes = [
            (10, rec(10, 1, 10, "hub")),
            (101, rec(101, 999, 101, "reused-101")),
            (102, rec(102, 101, 102, "orig-102")),
        ]
        .into_iter()
        .collect();
        let baseline = HashSet::new();
        assert!(verified_tracked_pids(&members, &root, 10, &now, &baseline).is_empty());
        assert!(retain_tracked_members(&members, &root, 10, &now, &baseline).is_empty());

        // 若 101 身份仍匹配且 ppid=1（合法自举），则不动点仍须同时保留 101 与 102。
        let valid_chain: Processes = [
            (10, rec(10, 1, 10, "hub")),
            (101, rec(101, 1, 101, "orig-101")),
            (102, rec(102, 101, 102, "orig-102")),
        ]
        .into_iter()
        .collect();
        assert_eq!(
            verified_tracked_pids(&members, &root, 10, &valid_chain, &baseline),
            HashSet::from([101, 102])
        );
    }
}
