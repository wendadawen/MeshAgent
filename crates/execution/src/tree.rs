//! 子进程树先在父进程仍存活时确认，再发取消。仅凭进程名、cwd、进程组不能判断任务归属。

use std::time::Duration;
use tokio::process::Child;
use tokio::time::timeout;

use nix::{
    sys::signal::{Signal, killpg},
    unistd::Pid,
};

/// 先对独立进程组请求退出，超时才强制结束。另建进程组的后代由快照单独处理。
pub async fn terminate(child: &mut Child) {
    terminate_with_turn(child, None).await;
}

/// 停机会话时把本轮已验证的脱离工具合入整树快照，终止根进程后再统一复核身份。
pub async fn terminate_with_turn(child: &mut Child, before: Option<&Children>) {
    if let Some(pid) = child.id().filter(|p| *p > 1 && *p <= i32::MAX as u32) {
        let mut children = Children::for_shutdown(pid, before).await;
        let group = Pid::from_raw(pid as i32);
        let _ = killpg(group, Signal::SIGTERM);
        let exited = timeout(Duration::from_millis(400), child.wait())
            .await
            .is_ok();
        if !exited {
            match children.as_mut() {
                Some(captured) => captured.refresh().await,
                None => children = Children::for_shutdown(pid, before).await,
            }
        }
        let _ = killpg(group, Signal::SIGKILL);
        if let Some(children) = children
            && (!exited || !children.is_empty())
        {
            children.reap().await;
        }
    }
    let _ = child.start_kill();
    let _ = timeout(Duration::from_secs(2), child.wait()).await;
}

pub use snapshot::Children;

mod snapshot {
    use nix::{
        sys::signal::{Signal, kill},
        unistd::Pid,
    };
    use std::collections::{HashMap, HashSet};
    use std::sync::Mutex;
    use std::time::Duration;
    use tokio::process::Command;
    use tokio::time::timeout;

    #[derive(Clone, Debug, PartialEq, Eq, Hash)]
    struct Identity {
        pid: u32,
        group: u32,
        started: String,
    }
    type Processes = HashMap<u32, (u32, Identity)>;

    /// 只读取 PID、父子关系、组号和启动时间；不扫描命令正文或其他进程的环境变量。
    async fn processes() -> Option<Processes> {
        let result = timeout(
            Duration::from_secs(1),
            Command::new("/bin/ps")
                .args(["-axo", "pid=,ppid=,pgid=,lstart="])
                .env("LC_ALL", "C")
                .env("TZ", "UTC")
                .kill_on_drop(true)
                .output(),
        )
        .await
        .ok()?
        .ok()?;
        if !result.status.success() {
            return None;
        }
        Some(parse(&String::from_utf8_lossy(&result.stdout)))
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
        let mut protected = HashSet::from([owner]);
        let mut cur = owner;
        while let Some((ppid, _)) = all.get(&cur) {
            if *ppid <= 1 || !protected.insert(*ppid) {
                break;
            }
            cur = *ppid;
        }
        protected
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

    pub struct Children {
        root: Identity,
        members: HashSet<Identity>,
        // 由 since 继承的基线常驻 PID；在取消至回收窗口内继续排除，避免误伤常驻子进程。
        baseline: HashSet<u32>,
        // 仅随本次基线存活；不将曾经归属的进程当成新的树根。
        observed: Mutex<HashSet<Identity>>,
    }
    impl Children {
        fn from_snapshot(pid: u32, owner: u32, all: &Processes) -> Option<Self> {
            let (parent, root) = all.get(&pid)?;
            if *parent != owner || root.group != pid {
                return None;
            }
            let protected = owner_ancestors(owner, all);
            let mut by_parent: HashMap<u32, Vec<&Identity>> = HashMap::new();
            for (parent, p) in all.values() {
                by_parent.entry(*parent).or_default().push(p);
            }
            let mut members = HashSet::new();
            let mut todo = vec![pid];
            while let Some(parent) = todo.pop() {
                if let Some(children) = by_parent.remove(&parent) {
                    for child in children {
                        if child.pid != pid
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
            })
        }

        pub async fn capture(pid: Option<u32>) -> Option<Self> {
            Self::from_snapshot(pid?, std::process::id(), &processes().await?)
        }

        pub(super) async fn for_shutdown(pid: u32, before: Option<&Self>) -> Option<Self> {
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
            let mut members = before.members.clone();
            if let Ok(observed) = before.observed.lock() {
                members.extend(observed.iter().cloned());
            }
            Some(Self {
                root: before.root.clone(),
                members,
                baseline: HashSet::new(),
                observed: Mutex::default(),
            })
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
            Some(current)
        }

        pub(super) async fn refresh(&mut self) {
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

        pub(super) fn is_empty(&self) -> bool {
            self.members.is_empty()
        }

        fn reap_plan(&self, owner: u32, now: &Processes) -> Vec<u32> {
            let protected = owner_ancestors(owner, now);
            let mut targets = HashSet::new();
            for p in &self.members {
                if p.pid != self.root.pid
                    && !protected.contains(&p.pid)
                    && !self.baseline.contains(&p.pid)
                    && now.get(&p.pid).is_some_and(|(_, live)| live == p)
                    && !is_under_peer_of_root(p.pid, &self.root, owner, now)
                {
                    targets.insert(p.pid);
                }
            }
            if let Some(current) = Self::from_snapshot(self.root.pid, owner, now)
                && current.root == self.root
            {
                for p in current.members {
                    if !self.baseline.contains(&p.pid) {
                        targets.insert(p.pid);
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
                let _ = kill(Pid::from_raw(pid as i32), Signal::SIGKILL);
            }
        }
    }

    #[cfg(test)]
    mod tests {
        use super::*;
        #[test]
        fn shutdown_reaps_verified_detached_tools_and_residents_but_not_reused_pids() {
            let start = parse("100 10 100 cli\n101 100 101 resident");
            let before = Children::from_snapshot(100, 10, &start).expect("轮次基线");
            let observed = parse(
                "100 10 100 cli\n101 100 101 resident\n102 100 102 tool\n103 100 103 tool\n104 100 104 tool",
            );
            before.since_snapshot(10, &observed).expect("工具启动");
            let stop = parse(
                "100 10 100 cli\n101 100 101 resident\n102 1 102 tool\n103 1 103 reused\n104 10 104 tool",
            );
            let tree =
                Children::shutdown_snapshot(100, 10, &stop, Some(&before)).expect("停机前快照");
            let after =
                parse("101 1 101 resident\n102 1 102 tool\n103 1 103 reused\n104 1 104 tool");
            assert_eq!(tree.reap_plan(10, &after), vec![101, 102]);
        }

        #[test]
        fn observed_orphans_must_keep_their_identity_and_turn() {
            let baseline = parse("100 10 100 cli\n101 100 100 resident");
            let before = Children::from_snapshot(100, 10, &baseline).expect("基线");
            let during = parse(
                "100 10 100 cli\n101 100 101 resident\n102 100 100 wrapper\n103 102 103 tool\n104 102 104 tool\n105 102 105 tool",
            );
            before.since_snapshot(10, &during).expect("工具仍在树内");
            let after = parse(
                "100 10 100 cli\n101 100 101 resident\n103 1 103 tool\n104 1 104 reused\n105 1 106 tool\n106 103 103 unknown\n107 10 107 peer\n108 100 108 new",
            );
            let got = before.since_snapshot(10, &after).expect("取消");
            assert_eq!(
                got.members.iter().map(|p| p.pid).collect::<HashSet<_>>(),
                HashSet::from([103, 108])
            );
            assert!(
                before
                    .since_snapshot(10, &parse("100 10 100 replacement\n103 1 103 tool"))
                    .is_none()
            );
            let next = Children::from_snapshot(100, 10, &after).expect("下一轮");
            assert!(
                next.since_snapshot(10, &after)
                    .expect("取消")
                    .members
                    .is_empty()
            );
        }

        #[test]
        fn ancestry_includes_detached_tools_not_peer_jobs_or_reused_pids() {
            let all = parse(
                "100 10 100 start0\n101 100 100 start1\n102 101 102 start2\n103 102 102 start3\n104 10 104 start4\n105 104 105 start5\n",
            );
            let got = Children::from_snapshot(100, 10, &all).expect("CLI");
            assert_eq!(
                got.members.iter().map(|p| p.pid).collect::<HashSet<_>>(),
                HashSet::from([101, 102, 103])
            );
            assert!(Children::from_snapshot(101, 10, &all).is_none());
            let recycled = parse("102 1 102 other-start");
            assert!(!got.members.contains(&recycled[&102].1));
        }

        #[test]
        fn reap_plan_catches_late_and_regrouped_children_under_root_and_orders_top_down() {
            let baseline = parse("100 10 100 cli\n101 100 100 resident");
            let before = Children::from_snapshot(100, 10, &baseline).expect("基线");
            let during = parse(
                "100 10 100 cli\n101 100 101 resident\n102 100 100 shell\n103 102 103 detached",
            );
            let turn = before.since_snapshot(10, &during).expect("取消前");
            // 取消到回收窗口内：102 仍在根树下但已换组并新派生 109；103 已脱离父树但身份未变；101 换组但属基线。
            let now = parse(
                "100 10 100 cli\n101 100 101 resident\n102 100 102 shell\n103 1 103 detached\n107 10 107 peer\n109 102 109 late",
            );
            let plan = turn.reap_plan(10, &now);
            assert_eq!(
                plan.iter().copied().collect::<HashSet<_>>(),
                HashSet::from([102, 103, 109])
            );
            let pos_parent = plan.iter().position(|&pid| pid == 102).expect("父工具");
            let pos_child = plan.iter().position(|&pid| pid == 109).expect("孙工具");
            assert!(
                pos_parent < pos_child,
                "应先结束父进程再结束子进程: {plan:?}"
            );
        }

        #[test]
        fn reap_plan_orders_detached_chain_parents_before_children() {
            let baseline = parse("100 10 100 cli");
            let before = Children::from_snapshot(100, 10, &baseline).expect("基线");
            let during =
                parse("100 10 100 cli\n102 100 102 wrap\n103 102 102 mid\n104 103 104 leaf");
            let turn = before.since_snapshot(10, &during).expect("采样");
            let detached =
                parse("100 10 100 cli\n102 1 102 wrap\n103 102 102 mid\n104 103 104 leaf");
            assert_eq!(turn.reap_plan(10, &detached), vec![102, 103, 104]);
        }

        #[test]
        fn same_second_pid_reuse_under_peer_or_replaced_root_is_rejected() {
            let baseline = parse("100 10 100 cli");
            let before = Children::from_snapshot(100, 10, &baseline).expect("基线");
            let during =
                parse("100 10 100 cli\n103 100 103 tool\n104 100 104 tool\n105 100 105 tool");
            let turn = before.since_snapshot(10, &during).expect("采样");
            // 103 被 Hub 直接托管任务同秒复用，104 被另一会话 200 的子进程同秒复用，105 仍为已脱离后代。
            let peer_reused = parse(
                "100 10 100 cli\n200 10 200 other_cli\n103 10 103 tool\n104 200 104 tool\n105 1 105 tool",
            );
            let second = before.since_snapshot(10, &peer_reused).expect("二次采样");
            assert_eq!(
                second.members.iter().map(|p| p.pid).collect::<HashSet<_>>(),
                HashSet::from([105])
            );
            assert_eq!(turn.reap_plan(10, &peer_reused), vec![105]);

            // 根进程被同秒替换后，新根下的 103 与新子进程 110 都不能回收；仅已核实的脱离 105 可回收。
            let replaced_root = parse(
                "100 10 100 replacement\n103 100 103 tool\n105 1 105 tool\n110 100 110 fresh",
            );
            assert_eq!(turn.reap_plan(10, &replaced_root), vec![105]);
        }

        #[test]
        fn owner_ancestors_and_cycles_are_never_targeted() {
            // 父链 5 -> 10(owner) -> 100(root)；若异常快照把祖先 5 挂到根子树下，绝不可误伤父进程链。
            let normal = parse(
                "5 1 5 terminal\n10 5 10 hub\n100 10 100 cli\n102 100 102 a\n103 102 103 b\n104 103 104 c",
            );
            let captured = Children::from_snapshot(100, 10, &normal).expect("快照");
            assert_eq!(captured.reap_plan(10, &normal), vec![102, 103, 104]);

            // 祖先 5 出现在 root 子树内时被保护，不影响正常后代 104。
            let ancestor_under_root =
                parse("5 100 5 terminal\n10 5 10 hub\n100 10 100 cli\n104 100 104 c");
            assert_eq!(captured.reap_plan(10, &ancestor_under_root), vec![104]);

            // 脱离后的异常父子环 102 <-> 103 不能导致死循环，且不误伤 5/10/100。
            let cyclic =
                parse("5 1 5 terminal\n10 5 10 hub\n100 10 100 cli\n102 103 102 a\n103 102 103 b");
            let plan = captured.reap_plan(10, &cyclic);
            assert!(!plan.contains(&5) && !plan.contains(&10) && !plan.contains(&100));
            assert_eq!(
                plan.into_iter().collect::<HashSet<_>>(),
                HashSet::from([102, 103])
            );
        }

        #[test]
        fn refresh_merges_sigterm_window_descendants_without_losing_verified_orphans() {
            let initial = parse("100 10 100 cli\n101 100 100 child\n102 100 102 detached");
            let mut captured = Children::from_snapshot(100, 10, &initial).expect("初采");
            let grace = parse(
                "100 10 100 cli\n101 100 101 child\n102 1 102 detached\n103 100 103 spawned\n104 10 104 peer",
            );
            captured.refresh_snapshot(10, &grace);
            // 随后 100 被 SIGKILL 结束，reap_plan 应同时命中换组的 101、脱离的 102 与宽限期新生的 103，不碰 104。
            let after_kill =
                parse("101 1 101 child\n102 1 102 detached\n103 1 103 spawned\n104 10 104 peer");
            assert_eq!(captured.reap_plan(10, &after_kill), vec![101, 102, 103]);
        }

        #[test]
        fn shutdown_snapshot_reaps_detached_baseline_residents_under_same_root() {
            let start = parse("100 10 100 cli\n101 100 101 mcp\n105 100 105 old_mcp");
            let before = Children::from_snapshot(100, 10, &start).expect("轮次基线");
            // 停机前常驻独立进程组 MCP 101 已重挂到 ppid=1，105 已被其他进程复用。
            let stop = parse("100 10 100 cli\n101 1 101 mcp\n102 100 102 tool\n105 1 105 reused");
            let tree = Children::shutdown_snapshot(100, 10, &stop, Some(&before)).expect("停机");
            let after = parse("101 1 101 mcp\n102 1 102 tool\n105 1 105 reused\n109 10 109 peer");
            assert_eq!(tree.reap_plan(10, &after), vec![101, 102]);
        }

        #[test]
        fn shutdown_snapshot_falls_back_when_root_already_exited() {
            let start = parse("100 10 100 cli\n101 100 101 mcp");
            let before = Children::from_snapshot(100, 10, &start).expect("轮次基线");
            let during =
                parse("100 10 100 cli\n101 100 101 mcp\n102 100 102 tool\n103 100 103 tool");
            before.since_snapshot(10, &during).expect("记录本轮后代");
            // 根进程 100 已退出不可见：应合并基线常驻 101 与本轮观测 102，并拒绝复用 PID 103 与同级 104。
            let exited = parse("101 1 101 mcp\n102 1 102 tool\n103 1 103 reused\n104 10 104 peer");
            assert!(Children::shutdown_snapshot(999, 10, &exited, Some(&before)).is_none());
            let fallback =
                Children::shutdown_snapshot(100, 10, &exited, Some(&before)).expect("退化停机");
            assert_eq!(fallback.reap_plan(10, &exited), vec![101, 102]);
        }
    }
}
