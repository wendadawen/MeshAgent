//! 子进程树先在父进程仍存活时确认，再发取消。仅凭进程名、cwd、进程组不能判断任务归属。

use std::collections::{HashMap, HashSet};
use std::sync::Mutex;
use std::time::Duration;
use tokio::process::Child;
use tokio::time::timeout;

use crate::proc_ops::{ProcessRecord, is_valid_user_pid, process_depth, snapshot_process_records};
use crate::{ProcessSignal, collect_ancestors, kill_group, kill_pid, kill_process_group_now};

/// `reap` 自顶向下收敛重扫最大轮次：捕获杀父瞬间新派生孙进程，同时确保有界退出。
const MAX_REAP_ROUNDS: usize = 3;

/// 先对独立进程组请求退出，超时才强制结束。另建进程组的后代由快照单独处理。
pub async fn terminate(child: &mut Child) {
    terminate_with_turn(child, None).await;
}

/// 停机会话时把本轮已验证的脱离工具合入整树快照，终止根进程后再统一复核身份。
pub async fn terminate_with_turn(child: &mut Child, before: Option<&Children>) {
    if let Some(pid) = child.id().filter(|p| is_valid_user_pid(*p)) {
        let mut children = Children::for_shutdown(pid, before).await;
        // 仅当确认根进程是独立进程组组长时发组信号；非独立进程组子进程回退单进程 SIGTERM，避免 killpg 失效。
        if children.is_some() {
            let _ = kill_group(pid, ProcessSignal::Term);
        } else {
            let _ = kill_pid(pid, ProcessSignal::Term);
        }
        let exited = timeout(Duration::from_millis(400), child.wait())
            .await
            .is_ok();
        if !exited {
            match children.as_mut() {
                Some(captured) => captured.refresh().await,
                None => children = Children::for_shutdown(pid, before).await,
            }
            if children.is_some() {
                kill_process_group_now(pid);
            } else {
                let _ = kill_pid(pid, ProcessSignal::Kill);
            }
        }
        // 无论根进程是否在 400ms 内快退、也不论停机前快照成员是否为空，都必须执行 reap 重扫，
        // 封堵 `for_shutdown` 与 `kill_group`/快退之间新派生同组或后代孙进程的逃逸窗口。
        if let Some(children) = children {
            children.reap().await;
        }
    } else if let Some(before) = before {
        // 根进程已由 `wait`/`try_wait` 回收（`child.id() == None`）时，绝不按裸 PID 盲杀进程组，
        // 仅基于 `before` 构造退化快照复核身份后回收已脱离后代与未复用同组残留。
        before.for_exited_root().reap().await;
    }
    let _ = child.start_kill();
    let _ = timeout(Duration::from_secs(2), child.wait()).await;
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
struct Identity {
    pid: u32,
    group: u32,
    started: String,
}

impl Identity {
    fn from_record(rec: &ProcessRecord) -> Self {
        Self {
            pid: rec.pid,
            group: rec.pgid,
            started: rec.started.clone(),
        }
    }

    fn matches(&self, rec: &ProcessRecord) -> bool {
        rec.pid == self.pid && rec.pgid == self.group && rec.started == self.started
    }

    /// 精确匹配，或原非组长后代（`self.group != self.pid`）在同一起动时间内自举成为独立组长（`setsid()`/`setpgid(0,0)`）。
    fn matches_or_self_promoted(&self, rec: &ProcessRecord) -> bool {
        rec.pid == self.pid
            && rec.started == self.started
            && (rec.pgid == self.group || (self.group != self.pid && rec.pgid == self.pid))
    }
}

type Processes = HashMap<u32, ProcessRecord>;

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

/// 收集当前进程（owner）及其全部祖先，避免异常快照下误伤父进程链。
fn owner_ancestors(owner: u32, all: &Processes) -> HashSet<u32> {
    collect_ancestors(owner, |pid| all.get(&pid).map(|r| r.ppid))
}

/// 进程若沿父链回到 owner 却未经过当前仍有效的 root，说明属于其他会话、新根或独立托管任务。
fn is_under_peer_of_root(pid: u32, root: &Identity, owner: u32, all: &Processes) -> bool {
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
fn is_descendant_of_live_root(pid: u32, root: &Identity, owner: u32, all: &Processes) -> bool {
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

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ReapScope {
    /// 整树停机回收：除已记录成员外，继续扫 `root.pid` 当前全部非基线后代与未复用同组残留。
    Shutdown,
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
        let mut members = HashSet::new();
        let mut todo_parents = vec![root.pid];
        let mut todo_leaders = Vec::new();
        // Unix 独立进程组组长：除沿 ppid 边收集后代外，一并纳入同组存活成员（含已过继 ppid=1 的 worker）。
        if let Some(root_group) = by_pgid.remove(&root.pid) {
            for rec in root_group {
                if rec.pid != root.pid
                    && !protected.contains(&rec.pid)
                    && !is_under_peer_of_root(rec.pid, &root, owner, all)
                    && members.insert(Identity::from_record(rec))
                {
                    todo_parents.push(rec.pid);
                    if rec.pgid == rec.pid {
                        todo_leaders.push(rec.pid);
                    }
                }
            }
        }
        // 不动点扩展：同时沿 ppid 边与已确认独立子组长的安全同组边收集，捕获 setsid 子组长 double-fork 孤儿。
        while !todo_parents.is_empty() || !todo_leaders.is_empty() {
            while let Some(parent) = todo_parents.pop() {
                if let Some(children) = by_parent.remove(&parent) {
                    for child in children {
                        if child.pid != root.pid
                            && !protected.contains(&child.pid)
                            && !is_under_peer_of_root(child.pid, &root, owner, all)
                            && members.insert(Identity::from_record(child))
                        {
                            todo_parents.push(child.pid);
                            if child.pgid == child.pid {
                                todo_leaders.push(child.pid);
                            }
                        }
                    }
                }
            }
            while let Some(leader) = todo_leaders.pop() {
                if !is_safe_same_group(
                    leader,
                    &root,
                    owner,
                    &protected,
                    &empty_baseline,
                    all,
                    &by_pgid,
                ) {
                    continue;
                }
                if let Some(group_members) = by_pgid.remove(&leader) {
                    for rec in group_members {
                        if rec.pid != root.pid
                            && !protected.contains(&rec.pid)
                            && !is_under_peer_of_root(rec.pid, &root, owner, all)
                            && members.insert(Identity::from_record(rec))
                        {
                            todo_parents.push(rec.pid);
                            if rec.pgid == rec.pid && rec.pid != leader {
                                todo_leaders.push(rec.pid);
                            }
                        }
                    }
                }
            }
        }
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

    async fn for_shutdown(pid: u32, before: Option<&Self>) -> Option<Self> {
        Self::shutdown_snapshot(pid, std::process::id(), &processes().await?, before)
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
            scope: ReapScope::Shutdown,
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
        observed.retain(|p| {
            all.get(&p.pid).is_some_and(|live| p.matches(live))
                && !is_under_peer_of_root(p.pid, &self.root, owner, all)
        });
        observed.extend(current.members.drain());
        current.members.clone_from(&observed);
        current.baseline = resident;
        current.scope = ReapScope::Turn;
        Some(current)
    }

    async fn refresh(&mut self) {
        let Some(now) = processes().await else {
            return;
        };
        self.refresh_snapshot(std::process::id(), &now);
    }

    fn refresh_snapshot(&mut self, owner: u32, all: &Processes) {
        let Some(current) = Self::from_snapshot(self.root.pid, owner, all) else {
            return;
        };
        if current.root != self.root {
            return;
        }
        let tracked_pids: HashSet<u32> = self
            .members
            .iter()
            .filter(|m| !self.baseline.contains(&m.pid))
            .map(|m| m.pid)
            .collect();
        let protected = owner_ancestors(owner, all);
        let root = &self.root;
        let baseline = &self.baseline;
        self.members.retain(|p| {
            p.pid != root.pid
                && !protected.contains(&p.pid)
                && !baseline.contains(&p.pid)
                && !is_under_peer_of_root(p.pid, root, owner, all)
                && match all.get(&p.pid) {
                    Some(live) => {
                        p.matches(live)
                            || (p.group != p.pid
                                && p.matches_or_self_promoted(live)
                                && (live.ppid <= 1 || tracked_pids.contains(&live.ppid)))
                    }
                    None => p.group == p.pid,
                }
        });
        self.members.extend(
            current
                .members
                .into_iter()
                .filter(|p| !self.baseline.contains(&p.pid)),
        );
    }

    #[cfg(test)]
    fn is_empty(&self) -> bool {
        self.members.is_empty()
    }

    #[cfg(test)]
    fn reap_plan(&self, owner: u32, now: &Processes) -> Vec<u32> {
        let mut promoted_leaders = HashSet::new();
        self.reap_plan_with(owner, now, &mut promoted_leaders)
    }

    fn reap_plan_with(
        &self,
        owner: u32,
        now: &Processes,
        promoted_leaders: &mut HashSet<u32>,
    ) -> Vec<u32> {
        let protected = owner_ancestors(owner, now);
        let mut by_parent: HashMap<u32, Vec<&ProcessRecord>> = HashMap::new();
        let mut by_pgid: HashMap<u32, Vec<&ProcessRecord>> = HashMap::new();
        for rec in now.values() {
            by_parent.entry(rec.ppid).or_default().push(rec);
            by_pgid.entry(rec.pgid).or_default().push(rec);
        }
        let tracked_pids: HashSet<u32> = self
            .members
            .iter()
            .filter(|m| !self.baseline.contains(&m.pid))
            .map(|m| m.pid)
            .collect();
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
                None => {
                    // 根进程已由 `wait()` 回收且 PID 未被内核复用：
                    // 残留的 `pgid == root.pid` 存活进程均属窗口期遗留同组后代。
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
            }
        }
        // 向下追踪已验证目标派生的后代与安全独立子组长的 double-fork 同组孤儿；
        // 轮次中断绝不重扫 `root.pid` 直接子进程，避免误杀新轮工具。
        let mut todo_parents: Vec<u32> = targets.iter().copied().collect();
        while !todo_parents.is_empty() || !todo_leaders.is_empty() {
            while let Some(parent) = todo_parents.pop() {
                if let Some(children) = by_parent.remove(&parent) {
                    for child in children {
                        if child.pid != self.root.pid
                            && !protected.contains(&child.pid)
                            && !self.baseline.contains(&child.pid)
                            && !is_under_peer_of_root(child.pid, &self.root, owner, now)
                            && targets.insert(child.pid)
                        {
                            todo_parents.push(child.pid);
                            if child.pgid == child.pid {
                                todo_leaders.push(child.pid);
                            }
                        }
                    }
                }
            }
            while let Some(leader) = todo_leaders.pop() {
                if !is_safe_same_group(
                    leader,
                    &self.root,
                    owner,
                    &protected,
                    &self.baseline,
                    now,
                    &by_pgid,
                ) {
                    continue;
                }
                if let Some(group_members) = by_pgid.remove(&leader) {
                    for rec in group_members {
                        if rec.pid != self.root.pid
                            && !protected.contains(&rec.pid)
                            && !self.baseline.contains(&rec.pid)
                            && !is_under_peer_of_root(rec.pid, &self.root, owner, now)
                            && targets.insert(rec.pid)
                        {
                            todo_parents.push(rec.pid);
                            if rec.pgid == rec.pid && rec.pid != leader {
                                todo_leaders.push(rec.pid);
                            }
                        }
                    }
                }
            }
        }
        let mut ordered: Vec<u32> = targets
            .into_iter()
            .filter(|pid| now.get(pid).is_some_and(|rec| !rec.zombie))
            .collect();
        ordered.sort_by_key(|&pid| (process_depth(pid, |p| now.get(&p).map(|r| r.ppid)), pid));
        ordered
    }

    /// 取消可能导致工具被重新托管。复核 PID、启动时间及组号并做有界重扫，绝不按组误杀无关进程。
    pub async fn reap(self) {
        let owner = std::process::id();
        let mut signaled: HashSet<(u32, String)> = HashSet::new();
        let mut promoted_leaders: HashSet<u32> = HashSet::new();
        for _ in 0..MAX_REAP_ROUNDS {
            let Some(now) = processes().await else {
                return;
            };
            let plan = self.reap_plan_with(owner, &now, &mut promoted_leaders);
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
