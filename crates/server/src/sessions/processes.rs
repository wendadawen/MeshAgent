//! 后台常驻 CLI 子进程观测与启停：查询 PID / 进程树内存 / 闲置时长，支持手动唤醒与休眠。

use std::collections::{HashMap, HashSet, VecDeque};

use mesh_execution::{ProcessSnapshot, snapshot_processes};
use mesh_protocol::{Session, SessionProcessInfo};

use crate::sessions::SessionError;
use crate::sessions::live::is_busy;
use crate::sessions::manager::SessionManager;
use crate::util::now_ms;

impl SessionManager {
    /// 列出当前 Hub 下所有存活的后台常驻 CLI 子进程快照。
    pub async fn list_processes(&self) -> Vec<SessionProcessInfo> {
        let lives = {
            let map = self.lives.lock().await;
            map.values().cloned().collect::<Vec<_>>()
        };
        struct Candidate {
            session: Session,
            pid: Option<u32>,
            last_active_at: i64,
            started_at: i64,
        }
        let mut alive_items = Vec::new();
        for live in lives {
            let (session, driver, last_active_at, started_at) = {
                let state = live.inner.lock().await;
                (
                    state.session.clone(),
                    state.driver.clone(),
                    state.last_active_at,
                    state.driver_started_at,
                )
            };
            let Some(driver) = driver else {
                continue;
            };
            let status = driver.process_status().await;
            if !status.alive {
                continue;
            }
            alive_items.push(Candidate {
                session,
                pid: status.pid,
                last_active_at,
                started_at: started_at.unwrap_or(last_active_at),
            });
        }
        let pids: Vec<u32> = alive_items.iter().filter_map(|item| item.pid).collect();
        let rss_map = snapshot_rss_map(&pids).await;
        let mut out: Vec<SessionProcessInfo> = alive_items
            .into_iter()
            .map(|item| SessionProcessInfo {
                session_id: item.session.id,
                session_title: item.session.title,
                provider: item.session.provider,
                model: item.session.model,
                status: item.session.status,
                pid: item.pid,
                memory_bytes: item.pid.and_then(|pid| rss_map.get(&pid).copied()),
                last_active_at: item.last_active_at,
                started_at: item.started_at,
            })
            .collect();
        out.sort_by(|a, b| {
            let a_busy = is_busy(a.status);
            let b_busy = is_busy(b.status);
            b_busy
                .cmp(&a_busy)
                .then_with(|| b.last_active_at.cmp(&a.last_active_at))
        });
        out
    }

    /// 手动启动（预热）单个会话的后台 CLI 子进程，直到握手完成。
    pub async fn wake_session(&self, session_id: &str) -> Result<Session, SessionError> {
        let live = self.live_for(session_id).await?;
        let _action = live.action.lock().await;
        let already_running = {
            let state = live.inner.lock().await;
            if state.session.archived {
                return Err(SessionError::Archived);
            }
            if state.cold_launching() || (is_busy(state.session.status) && state.driver.is_none()) {
                return Err(SessionError::Busy);
            }
            is_busy(state.session.status) && state.driver.is_some()
        };
        drop(_action);
        if !already_running {
            live.ensure_driver_warm(&self.engine).await?;
        }
        let _action = live.action.lock().await;
        if live.inner.lock().await.session.archived {
            return Err(SessionError::Archived);
        }
        let driver = live.inner.lock().await.driver.clone();
        let Some(driver) = driver else {
            return Err(SessionError::Provider("会话驱动未就绪".into()));
        };
        let alive = driver.process_status().await.alive;
        let now = now_ms();
        let (rev, session, changed) = {
            let mut state = live.inner.lock().await;
            let changed = state.session.process_alive != alive;
            state.session.process_alive = alive;
            state.mark_active(now);
            if alive {
                state.driver_started_at.get_or_insert(now);
            } else {
                state.driver_started_at = None;
            }
            let (rev, snap) = state.snapshot();
            (rev, snap, changed)
        };
        if changed {
            live.persist_snapshot(&self.engine, rev, &session, None)
                .await?;
        }
        Ok(self.engine.enrich(session).await)
    }

    /// 手动休眠单个会话的空闲后台 CLI 子进程（运行中、待审批或活跃排队时拒绝）。
    pub async fn sleep_session(&self, session_id: &str) -> Result<Session, SessionError> {
        let live = self.live_for(session_id).await?;
        let _action = live.action.lock().await;
        if !live.inner.lock().await.can_detach_driver() {
            return Err(SessionError::Busy);
        }
        live.detach_if_idle_locked(&self.engine, None).await;
        let session = live.inner.lock().await.session.clone();
        Ok(self.engine.enrich(session).await)
    }
}

/// 复用 `mesh_execution::snapshot_processes` 单次采样，汇总目标 PID 及其所有子孙进程的常驻内存总和（字节）。
async fn snapshot_rss_map(pids: &[u32]) -> HashMap<u32, u64> {
    if pids.is_empty() {
        return HashMap::new();
    }
    let Some(rows) = snapshot_processes().await else {
        return HashMap::new();
    };
    collect_rss_by_root(pids, &rows)
}

fn collect_rss_by_root(pids: &[u32], rows: &[ProcessSnapshot]) -> HashMap<u32, u64> {
    let mut mem_by_pid: HashMap<u32, u64> = HashMap::with_capacity(rows.len());
    let mut children: HashMap<u32, Vec<u32>> = HashMap::new();
    for row in rows {
        mem_by_pid.insert(row.pid, row.memory_bytes);
        children.entry(row.ppid).or_default().push(row.pid);
    }
    let mut map = HashMap::with_capacity(pids.len());
    for &root in pids {
        if !mem_by_pid.contains_key(&root) {
            continue;
        }
        let mut visited = HashSet::new();
        let mut total = 0u64;
        let mut queue = VecDeque::from([root]);
        while let Some(pid) = queue.pop_front() {
            if !visited.insert(pid) {
                continue;
            }
            if let Some(&bytes) = mem_by_pid.get(&pid) {
                total = total.saturating_add(bytes);
                if let Some(kids) = children.get(&pid) {
                    queue.extend(kids.iter().copied());
                }
            }
        }
        map.insert(root, total);
    }
    map
}

#[cfg(test)]
mod tests {
    use super::*;
    use mesh_execution::parse_process_snapshot;

    #[test]
    fn sums_rss_for_root_and_descendant_processes() {
        let sample = "\
            100 1 100 0 10240 00:01 Sat Dec 5 13:34:05 2026 root\n\
            200 100 100 0 40960 00:01 Sat Dec 5 13:34:05 2026 child\n\
            201 200 100 0 2048 00:01 Sat Dec 5 13:34:05 2026 leaf\n\
            300 1 300 0 99999 00:01 Sat Dec 5 13:34:05 2026 other\n";
        let rows = parse_process_snapshot(sample);
        let map = collect_rss_by_root(&[100, 300, 999], &rows);
        assert_eq!(map.get(&100), Some(&((10240 + 40960 + 2048) * 1024)));
        assert_eq!(map.get(&300), Some(&(99999 * 1024)));
        assert_eq!(map.get(&999), None);
    }
}
