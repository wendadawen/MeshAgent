//! 子进程树先在父进程仍存活时确认，再发取消。仅凭进程名、cwd、进程组不能判断任务归属。
use std::time::Duration;
use tokio::process::Child;
use tokio::time::timeout;

#[cfg(unix)]
use nix::{
    sys::signal::{Signal, killpg},
    unistd::Pid,
};

/// 先对独立进程组请求退出，超时才强制结束。另建进程组的后代由快照单独处理。
pub async fn terminate(child: &mut Child) {
    #[cfg(unix)]
    if let Some(pid) = child.id().filter(|p| *p > 1 && *p <= i32::MAX as u32) {
        let children = Children::capture(Some(pid)).await;
        let group = Pid::from_raw(pid as i32);
        let _ = killpg(group, Signal::SIGTERM);
        let _ = timeout(Duration::from_millis(400), child.wait()).await;
        let _ = killpg(group, Signal::SIGKILL);
        if let Some(children) = children {
            children.reap().await;
        }
    }
    let _ = child.start_kill();
    let _ = timeout(Duration::from_secs(2), child.wait()).await;
}

#[cfg(not(unix))]
pub struct Children;
#[cfg(not(unix))]
impl Children {
    pub async fn capture(_: Option<u32>) -> Option<Self> {
        None
    }
    pub async fn since(&self) -> Option<Self> {
        None
    }
    pub async fn reap(self) {}
}

#[cfg(unix)]
pub use snapshot::Children;

#[cfg(unix)]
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

    pub struct Children {
        root: Identity,
        members: HashSet<Identity>,
        // 仅随本次基线存活；不将曾经归属的进程当成新的树根。
        observed: Mutex<HashSet<Identity>>,
    }
    impl Children {
        fn from_snapshot(pid: u32, owner: u32, all: &Processes) -> Option<Self> {
            let (parent, root) = all.get(&pid)?;
            if *parent != owner || root.group != pid {
                return None;
            }
            let mut by_parent: HashMap<u32, Vec<&Identity>> = HashMap::new();
            for (parent, p) in all.values() {
                by_parent.entry(*parent).or_default().push(p);
            }
            let mut members = HashSet::new();
            let mut todo = vec![pid];
            while let Some(parent) = todo.pop() {
                if let Some(children) = by_parent.remove(&parent) {
                    for child in children {
                        if child.pid != pid && child.pid != owner && members.insert(child.clone()) {
                            todo.push(child.pid);
                        }
                    }
                }
            }
            Some(Self {
                root: root.clone(),
                members,
                observed: Mutex::default(),
            })
        }

        pub async fn capture(pid: Option<u32>) -> Option<Self> {
            Self::from_snapshot(pid?, std::process::id(), &processes().await?)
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
            observed.retain(|p| all.get(&p.pid).is_some_and(|(_, live)| live == p));
            observed.extend(current.members.drain());
            current.members.clone_from(&observed);
            Some(current)
        }

        /// 取消可能导致工具被重新托管。复核 PID、启动时间及组号，绝不按组误杀无关进程。
        pub async fn reap(self) {
            if self.members.is_empty() {
                return;
            }
            let Some(now) = processes().await else {
                return;
            };
            for p in self.members {
                if now.get(&p.pid).is_some_and(|(_, live)| *live == p) {
                    let _ = kill(Pid::from_raw(p.pid as i32), Signal::SIGKILL);
                }
            }
        }
    }

    #[cfg(test)]
    mod tests {
        use super::*;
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
    }
}
