//! 子进程树先在父进程仍存活时确认，再发取消。仅凭进程名、cwd、进程组不能判断任务归属。

use std::collections::{HashMap, HashSet};
use std::sync::Mutex;
use std::time::Duration;
use tokio::process::Child;
use tokio::time::timeout;

use crate::{
    ProcessSignal, collect_ancestors, kill_group, kill_pid, kill_process_group_now,
    proc_ops::query_ps,
};

/// 先对独立进程组请求退出，超时才强制结束。另建进程组的后代由快照单独处理。
pub async fn terminate(child: &mut Child) {
    terminate_with_turn(child, None).await;
}

/// 停机会话时把本轮已验证的脱离工具合入整树快照，终止根进程后再统一复核身份。
pub async fn terminate_with_turn(child: &mut Child, before: Option<&Children>) {
    if let Some(pid) = child.id().filter(|p| *p > 1 && *p <= i32::MAX as u32) {
        let mut children = Children::for_shutdown(pid, before).await;
        let _ = kill_group(pid, ProcessSignal::Term);
        let exited = timeout(Duration::from_millis(400), child.wait())
            .await
            .is_ok();
        if !exited {
            match children.as_mut() {
                Some(captured) => captured.refresh().await,
                None => children = Children::for_shutdown(pid, before).await,
            }
            kill_process_group_now(pid);
        }
        if let Some(children) = children
            && (!exited || !children.is_empty())
        {
            children.reap().await;
        }
    } else if let Some(before) = before {
        // 根进程已由 `wait`/`try_wait` 回收（`child.id() == None`）时，绝不按裸 PID 盲杀进程组，
        // 仅基于 `before` 构造退化快照复核身份后回收已脱离后代。
        let fallback = before.for_exited_root();
        if !fallback.is_empty() {
            fallback.reap().await;
        }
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
type Processes = HashMap<u32, (u32, Identity)>;

/// 只读取 PID、父子关系、组号和启动时间；不扫描命令正文或其他进程的环境变量。
async fn processes() -> Option<Processes> {
    Some(parse(
        &query_ps(&["-eo", "pid=,ppid=,pgid=,lstart="]).await?,
    ))
}

fn parse(raw: &str) -> Processes {
    raw.lines()
        .filter_map(|line| {
            let mut fields = line.split_ascii_whitespace();
            let pid = fields.next()?.parse().ok()?;
            let ppid = fields.next()?.parse().ok()?;
            let group = fields.next()?.parse().ok()?;
            let started = fields.collect::<Vec<_>>().join(" ");
            (!started.is_empty() && pid > 1 && pid <= i32::MAX as u32).then_some((
                pid,
                (
                    ppid,
                    Identity {
                        pid,
                        group,
                        started,
                    },
                ),
            ))
        })
        .collect()
}

/// 收集当前进程（owner）及其全部祖先，避免异常快照下误伤父进程链。
fn owner_ancestors(owner: u32, all: &Processes) -> HashSet<u32> {
    collect_ancestors(owner, |pid| all.get(&pid).map(|(ppid, _)| *ppid))
}

/// 进程若沿父链回到 owner 却未经过当前仍有效的 root，说明属于其他会话、新根或独立托管任务。
fn is_under_peer_of_root(pid: u32, root: &Identity, owner: u32, all: &Processes) -> bool {
    let root_alive = all
        .get(&root.pid)
        .is_some_and(|(ppid, live)| *ppid == owner && live == root);
    let mut cur = pid;
    let mut seen = HashSet::new();
    while seen.insert(cur) {
        if root_alive && cur == root.pid {
            return false;
        }
        if cur == owner {
            return true;
        }
        let Some((ppid, _)) = all.get(&cur) else {
            return false;
        };
        if *ppid <= 1 {
            return false;
        }
        cur = *ppid;
    }
    false
}

/// 按当前快照的祖先深度自顶向下排序，先结束父进程，避免子进程退出瞬间再拉起后续命令。
fn depth_in(pid: u32, all: &Processes) -> usize {
    let mut depth = 0;
    let mut cur = pid;
    let mut seen = HashSet::new();
    while seen.insert(cur) {
        let Some((ppid, _)) = all.get(&cur) else {
            break;
        };
        if *ppid <= 1 {
            break;
        }
        depth += 1;
        cur = *ppid;
    }
    depth
}

/// 进程是否仍位于未替换的原始 `root` 子树下（用于识别同根树内换组的已观测工具）。
fn is_descendant_of_live_root(pid: u32, root: &Identity, owner: u32, all: &Processes) -> bool {
    if pid == root.pid {
        return false;
    }
    let root_alive = all
        .get(&root.pid)
        .is_some_and(|(ppid, live)| *ppid == owner && live == root);
    if !root_alive {
        return false;
    }
    let mut cur = pid;
    let mut seen = HashSet::new();
    while seen.insert(cur) {
        let Some((ppid, _)) = all.get(&cur) else {
            return false;
        };
        if *ppid == root.pid {
            return true;
        }
        if *ppid <= 1 {
            return false;
        }
        cur = *ppid;
    }
    false
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ReapScope {
    /// 整树停机回收：除已记录成员外，继续扫 `root.pid` 当前全部非基线后代。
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
        let (parent, root) = all.get(&pid)?;
        if *parent != owner || root.group != root.pid {
            return None;
        }
        let protected = owner_ancestors(owner, all);
        let mut by_parent: HashMap<u32, Vec<&Identity>> = HashMap::new();
        for (parent, p) in all.values() {
            by_parent.entry(*parent).or_default().push(p);
        }
        let mut members = HashSet::new();
        let mut todo = vec![root.pid];
        // Unix 独立进程组组长：除沿 ppid 边收集后代外，一并纳入同组存活成员（含已过继 ppid=1 的 worker）。
        for (_, p) in all.values() {
            if p.group == root.pid
                && p.pid != root.pid
                && !protected.contains(&p.pid)
                && !is_under_peer_of_root(p.pid, root, owner, all)
                && members.insert(p.clone())
            {
                todo.push(p.pid);
            }
        }
        while let Some(parent) = todo.pop() {
            if let Some(children) = by_parent.remove(&parent) {
                for child in children {
                    if child.pid != root.pid
                        && !protected.contains(&child.pid)
                        && members.insert(child.clone())
                    {
                        todo.push(child.pid);
                    }
                }
            }
        }
        Some(Self {
            root: root.clone(),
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
            all.get(&p.pid).is_some_and(|(_, live)| live == p)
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
        let protected = owner_ancestors(owner, all);
        let root = &self.root;
        let baseline = &self.baseline;
        self.members.retain(|p| {
            p.pid != root.pid
                && !protected.contains(&p.pid)
                && !baseline.contains(&p.pid)
                && all.get(&p.pid).is_some_and(|(_, live)| live == p)
                && !is_under_peer_of_root(p.pid, root, owner, all)
        });
        self.members.extend(
            current
                .members
                .into_iter()
                .filter(|p| !self.baseline.contains(&p.pid)),
        );
    }

    fn is_empty(&self) -> bool {
        self.members.is_empty()
    }

    fn reap_plan(&self, owner: u32, now: &Processes) -> Vec<u32> {
        let protected = owner_ancestors(owner, now);
        let mut targets = HashSet::new();
        for p in &self.members {
            if p.pid == self.root.pid
                || protected.contains(&p.pid)
                || self.baseline.contains(&p.pid)
                || is_under_peer_of_root(p.pid, &self.root, owner, now)
            {
                continue;
            }
            let matched = now.get(&p.pid).is_some_and(|(_, live)| {
                live == p
                    || (live.started == p.started
                        && is_descendant_of_live_root(p.pid, &self.root, owner, now))
            });
            if matched {
                targets.insert(p.pid);
            }
        }
        if self.scope == ReapScope::Shutdown
            && let Some(current) = Self::from_snapshot(self.root.pid, owner, now)
            && current.root == self.root
        {
            for p in current.members {
                if !self.baseline.contains(&p.pid) {
                    targets.insert(p.pid);
                }
            }
        }
        // 向下追踪已验证目标自身派生的新孙进程；轮次中断绝不重扫 `root.pid` 直接子进程，避免误杀新轮工具。
        let mut by_parent: HashMap<u32, Vec<u32>> = HashMap::new();
        for (ppid, ident) in now.values() {
            by_parent.entry(*ppid).or_default().push(ident.pid);
        }
        let mut todo: Vec<u32> = targets.iter().copied().collect();
        while let Some(parent) = todo.pop() {
            if let Some(children) = by_parent.remove(&parent) {
                for child_pid in children {
                    if child_pid != self.root.pid
                        && !protected.contains(&child_pid)
                        && !self.baseline.contains(&child_pid)
                        && !is_under_peer_of_root(child_pid, &self.root, owner, now)
                        && targets.insert(child_pid)
                    {
                        todo.push(child_pid);
                    }
                }
            }
        }
        let mut ordered: Vec<u32> = targets.into_iter().collect();
        ordered.sort_by_key(|&pid| (depth_in(pid, now), pid));
        ordered
    }

    /// 取消可能导致工具被重新托管。复核 PID、启动时间及组号，绝不按组误杀无关进程。
    pub async fn reap(self) {
        let Some(now) = processes().await else {
            return;
        };
        for pid in self.reap_plan(std::process::id(), &now) {
            let _ = kill_pid(pid, ProcessSignal::Kill);
        }
    }
}

#[cfg(test)]
#[path = "tree_tests.rs"]
mod tests;
