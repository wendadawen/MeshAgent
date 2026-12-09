//! 后台常驻 CLI 子进程观测与启停：查询 PID / 进程树内存 / 闲置时长，支持手动唤醒与休眠。

use std::collections::{HashMap, VecDeque};
use std::time::Duration;

use mesh_protocol::{Session, SessionProcessInfo};
use tokio::process::Command;

use crate::sessions::SessionError;
use crate::sessions::engine::{self, now_ms};
use crate::sessions::live::{is_busy, provider_err};
use crate::sessions::manager::{SessionManager, sweep_idle};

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
        if live.inner.lock().await.session.archived {
            return Err(SessionError::InvalidInput(
                "已归档会话不支持唤醒，请先取消归档".into(),
            ));
        }
        live.ensure_driver(&self.engine).await?;
        let driver = live.inner.lock().await.driver.clone();
        let Some(driver) = driver else {
            return Err(SessionError::Provider("会话驱动未就绪".into()));
        };
        driver.warm_up().await.map_err(provider_err)?;
        let now = now_ms();
        let session = {
            let mut state = live.inner.lock().await;
            state.session.process_alive = true;
            state.mark_active(now);
            state.driver_started_at.get_or_insert(now);
            state.session.clone()
        };
        engine::publish_session(&self.engine, &session).await?;
        Ok(session)
    }

    /// 手动休眠单个会话的空闲后台 CLI 子进程（运行中、待审批或活跃排队时拒绝）。
    pub async fn sleep_session(&self, session_id: &str) -> Result<Session, SessionError> {
        let live = self.live_for(session_id).await?;
        {
            let state = live.inner.lock().await;
            let active_queue = !state.queue.is_empty() && !state.hold_queue;
            if is_busy(state.session.status)
                || active_queue
                || !state.pending.is_empty()
                || !state.pending_questions.is_empty()
            {
                return Err(SessionError::Busy);
            }
        }
        live.detach_if_idle(&self.engine, None).await;
        let session = live.inner.lock().await.session.clone();
        Ok(session)
    }

    /// 一键休眠当前 Hub 下全部空闲的常驻 CLI 子进程。
    pub async fn sleep_idle_sessions(&self) -> u32 {
        sweep_idle(&self.lives, &self.engine, Duration::ZERO).await as u32
    }
}

/// 一次 `ps` 采样汇总目标 PID 及其所有子孙进程的常驻内存总和（字节）。
async fn snapshot_rss_map(pids: &[u32]) -> HashMap<u32, u64> {
    if pids.is_empty() {
        return HashMap::new();
    }
    let output = match tokio::time::timeout(
        Duration::from_secs(3),
        Command::new("ps")
            .args(["-axo", "pid=,ppid=,rss="])
            .output(),
    )
    .await
    {
        Ok(Ok(out)) if out.status.success() => out.stdout,
        _ => return HashMap::new(),
    };
    let text = String::from_utf8_lossy(&output);
    let table = PsTable::parse(&text);
    let mut map = HashMap::with_capacity(pids.len());
    for &pid in pids {
        if let Some(bytes) = table.tree_rss_bytes(pid) {
            map.insert(pid, bytes);
        }
    }
    map
}

struct PsTable {
    rss_kb: HashMap<u32, u64>,
    children: HashMap<u32, Vec<u32>>,
}

impl PsTable {
    /// 单次解析 `ps -axo pid=,ppid=,rss=` 输出，避免多进程查询时重复 O(P×N) 扫描。
    fn parse(ps_output: &str) -> Self {
        let mut rss_kb: HashMap<u32, u64> = HashMap::new();
        let mut children: HashMap<u32, Vec<u32>> = HashMap::new();
        for line in ps_output.lines() {
            let mut parts = line.split_whitespace();
            let Some(pid) = parts.next().and_then(|s| s.parse::<u32>().ok()) else {
                continue;
            };
            let Some(ppid) = parts.next().and_then(|s| s.parse::<u32>().ok()) else {
                continue;
            };
            let Some(kb) = parts.next().and_then(|s| s.parse::<u64>().ok()) else {
                continue;
            };
            rss_kb.insert(pid, kb);
            children.entry(ppid).or_default().push(pid);
        }
        Self { rss_kb, children }
    }

    fn tree_rss_bytes(&self, root_pid: u32) -> Option<u64> {
        if !self.rss_kb.contains_key(&root_pid) {
            return None;
        }
        let mut visited = std::collections::HashSet::new();
        let mut total_kb = 0u64;
        let mut queue = VecDeque::from([root_pid]);
        while let Some(pid) = queue.pop_front() {
            if !visited.insert(pid) {
                continue;
            }
            if let Some(&kb) = self.rss_kb.get(&pid) {
                total_kb = total_kb.saturating_add(kb);
                if let Some(kids) = self.children.get(&pid) {
                    queue.extend(kids.iter().copied());
                }
            }
        }
        Some(total_kb.saturating_mul(1024))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sums_rss_for_root_and_descendant_processes() {
        let sample = "\
            100    1   10240\n\
            200  100   40960\n\
            201  200    2048\n\
            300    1   99999\n";
        let table = PsTable::parse(sample);
        assert_eq!(
            table.tree_rss_bytes(100),
            Some((10240 + 40960 + 2048) * 1024)
        );
        assert_eq!(table.tree_rss_bytes(300), Some(99999 * 1024));
        assert_eq!(table.tree_rss_bytes(999), None);
    }
}
