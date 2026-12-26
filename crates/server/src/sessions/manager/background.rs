//! 会话管理器后台守护协程：空闲热进程巡检休眠与活跃会话防休眠守卫同步。

use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{Arc, Mutex as StdMutex, Weak};
use std::time::Duration;

use mesh_protocol::{Event, EventEnvelope};
use tokio::sync::{Mutex, broadcast, watch};
use tokio::task::JoinHandle;

use crate::sessions::engine::Engine;
use crate::sessions::live::{LiveSession, is_busy};
use crate::util::now_ms;
use crate::workspace::keep_awake::{KeepAwake, KeepAwakeGuard};

const IDLE_SWEEP_INTERVAL: Duration = Duration::from_secs(60);

pub(super) fn spawn_keep_awake_watcher(
    lives: Weak<Mutex<HashMap<String, Arc<LiveSession>>>>,
    mut rx: broadcast::Receiver<EventEnvelope>,
    awake_sessions: Weak<StdMutex<HashMap<String, KeepAwakeGuard>>>,
    shutting_down: Arc<AtomicBool>,
    mut stop_rx: watch::Receiver<bool>,
) -> Option<JoinHandle<()>> {
    let Ok(handle) = tokio::runtime::Handle::try_current() else {
        return None;
    };
    Some(handle.spawn(async move {
        loop {
            if shutting_down.load(Ordering::SeqCst) || *stop_rx.borrow() {
                if let Some(map_arc) = awake_sessions.upgrade() {
                    crate::util::lock_unpoisoned(&map_arc).clear();
                }
                break;
            }
            let recv_res = tokio::select! {
                biased;
                changed = stop_rx.changed() => {
                    if changed.is_err() || *stop_rx.borrow() {
                        if let Some(map_arc) = awake_sessions.upgrade() {
                            crate::util::lock_unpoisoned(&map_arc).clear();
                        }
                        break;
                    }
                    continue;
                }
                res = rx.recv() => res,
            };
            match recv_res {
                Ok(env) => {
                    let Event::SessionUpdated { session } = env.event else {
                        continue;
                    };
                    let Some(map_arc) = awake_sessions.upgrade() else {
                        break;
                    };
                    let mut map = crate::util::lock_unpoisoned(&map_arc);
                    if shutting_down.load(Ordering::SeqCst) {
                        map.clear();
                        break;
                    }
                    if !session.archived && is_busy(session.status) {
                        map.entry(session.id)
                            .or_insert_with(|| KeepAwake::global().acquire());
                    } else {
                        map.remove(&session.id);
                    }
                }
                Err(broadcast::error::RecvError::Lagged(_)) => {
                    let (Some(lives_arc), Some(map_arc)) =
                        (lives.upgrade(), awake_sessions.upgrade())
                    else {
                        break;
                    };
                    if shutting_down.load(Ordering::SeqCst) {
                        crate::util::lock_unpoisoned(&map_arc).clear();
                        break;
                    }
                    let snapshot: Vec<(String, Arc<LiveSession>)> = lives_arc
                        .lock()
                        .await
                        .iter()
                        .map(|(k, v)| (k.clone(), Arc::clone(v)))
                        .collect();
                    let mut active_ids = HashSet::new();
                    for (id, live) in snapshot {
                        let st = live.inner.lock().await;
                        if !st.session.archived && is_busy(st.session.status) {
                            active_ids.insert(id);
                        }
                    }
                    let mut map = crate::util::lock_unpoisoned(&map_arc);
                    if shutting_down.load(Ordering::SeqCst) {
                        map.clear();
                        break;
                    }
                    map.retain(|id, _| active_ids.contains(id));
                    for id in active_ids {
                        map.entry(id)
                            .or_insert_with(|| KeepAwake::global().acquire());
                    }
                }
                Err(broadcast::error::RecvError::Closed) => break,
            }
        }
    }))
}

pub(super) fn spawn_idle_reaper(
    lives: Weak<Mutex<HashMap<String, Arc<LiveSession>>>>,
    engine: Engine,
    idle_minutes: Arc<AtomicU32>,
    mut stop_rx: watch::Receiver<bool>,
) -> Option<JoinHandle<()>> {
    let Ok(handle) = tokio::runtime::Handle::try_current() else {
        return None;
    };
    Some(handle.spawn(async move {
        if *stop_rx.borrow() || engine.is_shutting_down() {
            return;
        }
        let mut ticker = tokio::time::interval(IDLE_SWEEP_INTERVAL);
        ticker.tick().await;
        loop {
            tokio::select! {
                biased;
                changed = stop_rx.changed() => {
                    if changed.is_err() || *stop_rx.borrow() {
                        break;
                    }
                    continue;
                }
                _ = ticker.tick() => {}
            }
            if engine.is_shutting_down() {
                break;
            }
            let Some(map) = lives.upgrade() else {
                break;
            };
            let minutes = idle_minutes.load(Ordering::Relaxed);
            if minutes == 0 {
                continue;
            }
            let reaped =
                sweep_idle(&map, &engine, Duration::from_secs(u64::from(minutes) * 60)).await;
            if reaped > 0 {
                tracing::info!("已空闲休眠 {reaped} 个常驻会话进程");
            }
        }
    }))
}

pub(super) async fn sweep_idle(
    lives: &Mutex<HashMap<String, Arc<LiveSession>>>,
    engine: &Engine,
    min_idle: Duration,
) -> usize {
    let snapshot: Vec<(String, Arc<LiveSession>)> = lives
        .lock()
        .await
        .iter()
        .map(|(k, v)| (k.clone(), Arc::clone(v)))
        .collect();
    let mut reaped = 0;
    let mut evict_candidates = Vec::new();
    for (id, live) in snapshot {
        if live.detach_if_idle(engine, Some(min_idle)).await {
            reaped += 1;
        }
        if let Ok(state) = live.inner.try_lock()
            && state.is_evictable()
            && state.idle_elapsed(now_ms()) >= min_idle
        {
            evict_candidates.push(id);
        }
    }
    if !evict_candidates.is_empty() {
        let mut map = lives.lock().await;
        for id in evict_candidates {
            let can_evict = map.get(&id).is_some_and(|live| {
                Arc::strong_count(live) == 1
                    && live.action.try_lock().is_ok()
                    && live.inner.try_lock().is_ok_and(|st| st.is_evictable())
            });
            if can_evict {
                map.remove(&id);
            }
        }
    }
    reaped
}
