//! 活跃会话快照、归档单事务落盘与驱动卸载退役：保证版本单调提交与广播序号严格递增。

use std::sync::Arc;
use std::time::Duration;

use mesh_protocol::{Event, Session, SessionStatus};
use mesh_providers::DriverSession;

use super::{LiveSession, SessionSnapshot, TakenDriver};
use crate::sessions::SessionError;
use crate::sessions::engine::{self, Engine};
use crate::sessions::queue_state::QueueGate;
use crate::util::now_ms;

/// 等待旧驱动 `stop()` 退出的有界超时，避免单点挂起死锁 `live.action` 或队头阻塞全局收割。
pub(in crate::sessions) const STOP_DRIVER_TIMEOUT: Duration = Duration::from_secs(3);

impl LiveSession {
    /// 单事务提交归档/恢复（含 `SessionUpdated` 与可选的 `TurnFinished`/`QueueUpdated`），
    /// 仅在数据库落盘成功后精准更新内存字段与清理队列/待决审批，绝不覆写并发状态或提前丢态。
    pub(in crate::sessions) async fn commit_archive(
        &self,
        engine: &Engine,
        next: &Session,
        mut extra_events: Vec<Event>,
        archiving: bool,
    ) -> Result<Session, SessionError> {
        let mut last = self.persist_gate.lock().await;
        let mut enriched = next.clone();
        engine.enrich_session(&mut enriched).await;
        let mut events = Vec::with_capacity(1 + extra_events.len());
        events.push(Event::SessionUpdated {
            session: Box::new(enriched),
        });
        events.append(&mut extra_events);
        let _guard = engine.publish_lock.lock().await;
        let saved = engine
            .store
            .save_session_events(next, events)
            .await
            .map_err(engine::map_store)?;
        let committed = {
            let mut state = self.inner.lock().await;
            if archiving {
                let _ = state.finish_turn_state(false, true);
                state.queue.clear();
                state.system_queue.clear();
                state.pending.clear();
                state.pending_questions.clear();
                state.gate = QueueGate::Open;
                state.consecutive_agent_exits = 0;
                state.session.archived = true;
                state.session.pinned_at = None;
                state.session.status = SessionStatus::Idle;
                state.session.process_alive = false;
                state.session.pending_summary = None;
                state.session.unread = false;
                state.session.updated_at = next.updated_at;
            } else {
                state.session.archived = false;
                state.session.status = SessionStatus::Idle;
                state.session.unread = false;
                state.session.updated_at = next.updated_at;
            }
            *last = state.advance_rev();
            state.session.clone()
        };
        for envelope in saved {
            let _ = engine.events.send(envelope);
        }
        Ok(committed)
    }

    /// 会话内有序提交。历史快照可以丢弃，独立的审批、上下文等业务事件仍须发布。
    pub(in crate::sessions) async fn persist_snapshot(
        &self,
        engine: &Engine,
        rev: u64,
        session: &Session,
        event: Option<Event>,
    ) -> Result<(), SessionError> {
        let mut last = self.persist_gate.lock().await;
        if rev < *last {
            if let Some(event) = event {
                engine::publish(engine, Some(&session.id), event).await?;
            }
            return Ok(());
        }
        let mut enriched = session.clone();
        engine.enrich_session(&mut enriched).await;
        let _guard = engine.publish_lock.lock().await;
        let mut events = Vec::with_capacity(2);
        events.extend(event);
        events.push(Event::SessionUpdated {
            session: Box::new(enriched),
        });
        let saved = engine
            .store
            .save_session_events(session, events)
            .await
            .map_err(engine::map_store)?;
        *last = rev;
        for envelope in saved {
            let _ = engine.events.send(envelope);
        }
        Ok(())
    }

    pub(in crate::sessions) async fn detach_if_idle(
        &self,
        engine: &Engine,
        min_idle: Option<Duration>,
    ) -> bool {
        let _action = match min_idle {
            Some(_) => match self.action.try_lock() {
                Ok(guard) => guard,
                Err(_) => return false,
            },
            None => self.action.lock().await,
        };
        self.detach_if_idle_locked(engine, min_idle).await
    }

    /// 非阻塞尝试卸载空闲驱动（无法立刻拿到 `action` 锁则跳过，供全量标脏与按厂商回收消除队头阻塞）。
    pub(in crate::sessions) async fn try_detach_if_idle(&self, engine: &Engine) -> bool {
        let Ok(_action) = self.action.try_lock() else {
            return false;
        };
        self.detach_if_idle_locked(engine, None).await
    }

    /// 在调用方已持有 `self.action` 锁的前提下，空闲时卸载并停止底层驱动（避免事件泵自死锁）。
    pub(in crate::sessions) async fn detach_if_idle_locked(
        &self,
        engine: &Engine,
        min_idle: Option<Duration>,
    ) -> bool {
        let taken = {
            let mut state = self.inner.lock().await;
            if state.driver.is_none() || !state.can_detach_driver() {
                return false;
            }
            if let Some(limit) = min_idle
                && state.idle_elapsed(now_ms()) < limit
            {
                return false;
            }
            state.take_driver()
        };
        self.retire_and_persist(engine, taken, true).await
    }

    /// 退役已摘除的驱动并立即持久化广播离线快照，返回是否真有驱动被回收。
    pub(in crate::sessions) async fn retire_and_persist(
        &self,
        engine: &Engine,
        taken: TakenDriver,
        wait: bool,
    ) -> bool {
        let had_driver = taken.0.is_some();
        if let Some((rev, session)) = retire_driver(taken, wait).await
            && let Err(err) = self.persist_snapshot(engine, rev, &session, None).await
        {
            tracing::warn!(session_id = %session.id, "持久化驱动离线快照失败: {err}");
        }
        had_driver
    }

    async fn detach_driver(&self, wait: bool) -> Option<SessionSnapshot> {
        let taken = self.inner.lock().await.take_driver();
        retire_driver(taken, wait).await
    }

    pub(in crate::sessions) async fn force_stop(&self) {
        let _ = self.detach_driver(true).await;
    }

    /// 立即分离旧驱动并在后台异步终止子进程，返回需广播的离线快照（供事件泵异常中止时无阻塞回收）。
    pub(in crate::sessions) async fn detach_driver_async(&self) -> Option<SessionSnapshot> {
        self.detach_driver(false).await
    }

    /// 先在有界短超时内等待旧驱动退出，超时则交由已派生的后台任务继续兜底收尾。
    pub(in crate::sessions) async fn detach_driver_bounded(&self, timeout: Duration) {
        let (driver, _) = self.inner.lock().await.take_driver();
        if let Some(driver) = driver {
            stop_driver_bounded(driver, timeout).await;
        }
    }
}

/// 所有摘除旧驱动入口的统一收尾：回收进程（`wait` 决定是否有界等待退出）并交还待广播的离线快照。
async fn retire_driver((driver, snapshot): TakenDriver, wait: bool) -> Option<SessionSnapshot> {
    if let Some(driver) = driver {
        if wait {
            stop_driver_bounded(driver, STOP_DRIVER_TIMEOUT).await;
        } else {
            spawn_stop_driver(driver);
        }
    }
    snapshot
}

/// 有界等待驱动停止：超时后交由已派生任务后台兜底，绝不永久持锁卡死调用方。
pub(in crate::sessions) async fn stop_driver_bounded(
    driver: Arc<dyn DriverSession>,
    timeout: Duration,
) {
    let handle = tokio::spawn(stop_driver(driver));
    if tokio::time::timeout(timeout, handle).await.is_err() {
        tracing::warn!(
            timeout_ms = timeout.as_millis() as u64,
            "关闭驱动超时，已交由后台继续收尾"
        );
    }
}

pub(in crate::sessions) fn spawn_stop_driver(driver: Arc<dyn DriverSession>) {
    tokio::spawn(stop_driver(driver));
}

pub(in crate::sessions) async fn stop_driver(driver: Arc<dyn DriverSession>) {
    if let Err(err) = driver.stop().await {
        tracing::warn!("关闭多余驱动失败: {err}");
    }
}
