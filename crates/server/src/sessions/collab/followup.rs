//! 异步提问和后台完工沿原派工续轮。普通直聊及其定时器始终独立。

use mesh_protocol::{CollabTurnStatus, Event};
use std::sync::Arc;
use uuid::Uuid;

use super::CollabDispatch;
use crate::sessions::SessionError;
use crate::sessions::engine::{self, Engine};
use crate::sessions::live::LiveSession;
use crate::sessions::manager::SessionManager;
use crate::workspace::{BackgroundTaskManager, BgWakeNotice};

impl Engine {
    pub(in crate::sessions) async fn answer_dispatch(
        &self,
        live: &LiveSession,
        qid: &str,
    ) -> Result<Option<CollabDispatch>, SessionError> {
        let Some(pid) = live.inner.lock().await.session.parent_id.clone() else {
            return Ok(None);
        };
        // 谁来回答都不改变归属。按原始提问事件判断来源，出队和冷启动也走同一入口。
        let mut end = None;
        loop {
            let events = self
                .store
                .list_session_events_range_by_types_desc(
                    &live.id,
                    None,
                    end,
                    &["question_requested"],
                    32,
                )
                .await
                .map_err(engine::map_store)?;
            let Some(seq) = events.last().map(|e| e.seq) else {
                return Ok(None);
            };
            for event in events {
                if let Event::QuestionRequested { request } = event.event
                    && request.id == qid
                {
                    return if request.awaiting_parent {
                        self.next_dispatch(&pid, &live.id, Uuid::new_v4())
                            .await
                            .map(Some)
                    } else {
                        Ok(None)
                    };
                }
            }
            end = Some(seq.saturating_sub(1));
        }
    }

    pub(super) async fn waiting_for_background(&self, sid: &str, turn: &str) -> bool {
        match self.background() {
            Some(bg) => bg.waiting_for_dispatch(sid, turn).await,
            None => false,
        }
    }
}

impl SessionManager {
    /// 后台任务有变化时重发会话，各端据此显示值守中的会话。未驻留的会话只广播，不加载也不重写。
    async fn publish_background_load(&self, sid: &str) {
        if self.engine.is_shutting_down() {
            return;
        }
        let live = self.lives.lock().await.get(sid).cloned();
        let result = match live {
            Some(live) => live
                .commit_session_update(&self.engine, |state| Ok(state.session.clone()), |_, _| {})
                .await
                .map(|_| ()),
            None => match self.get_session(sid).await {
                Ok(session) if !session.archived => {
                    let session = Box::new(session);
                    let event = Event::SessionUpdated { session };
                    crate::sessions::engine::publish(&self.engine, Some(sid), event)
                        .await
                        .map(|_| ())
                }
                _ => Ok(()),
            },
        };
        if let Err(err) = result {
            tracing::warn!(session_id = sid, "更新会话后台任务数失败: {err}");
        }
    }

    pub(crate) fn bind_background_tasks(self: &Arc<Self>, bg: &Arc<BackgroundTaskManager>) {
        let _ = self.engine.background.set(Arc::downgrade(bg));
        let manager = Arc::downgrade(self);
        let mut changes = bg.subscribe_changes();
        tokio::spawn(async move {
            use tokio::sync::broadcast::error::RecvError;
            loop {
                let changed = changes.recv().await;
                let Some(manager) = manager.upgrade() else {
                    return;
                };
                let sessions: Vec<String> = match changed {
                    Ok(env) => env.session_id.into_iter().collect(),
                    Err(RecvError::Lagged(_)) => {
                        manager.lives.lock().await.keys().cloned().collect()
                    }
                    Err(RecvError::Closed) => return,
                };
                for sid in sessions {
                    manager.publish_background_load(&sid).await;
                }
            }
        });
        let manager = Arc::downgrade(self);
        bg.set_dispatch_source(Arc::new(move |sid| {
            let manager = manager.clone();
            Box::pin(async move {
                let s = manager.upgrade()?;
                let live = s.lives.lock().await.get(&sid).cloned()?;
                let state = live.inner.lock().await;
                state
                    .current_turn
                    .as_ref()
                    .filter(|t| t.dispatched)
                    .map(|t| t.id.clone())
            })
        }));
        let manager = Arc::downgrade(self);
        bg.set_wake_callback(Arc::new(move |notice| {
            let manager = manager.clone();
            Box::pin(async move {
                let Some(s) = manager.upgrade() else {
                    return Err("会话服务已停止".into());
                };
                match s.deliver_background(notice).await {
                    Ok(()) | Err(SessionError::Archived | SessionError::NotFound(_)) => Ok(()),
                    Err(err) => Err(err.to_string()),
                }
            })
        }));
    }

    pub(super) async fn deliver_background(
        &self,
        notice: BgWakeNotice,
    ) -> Result<(), SessionError> {
        let sid = &notice.session_id;
        if let Some(ticket) = notice.resume {
            return self.fire_resume(sid, &ticket).await;
        }
        let Some(source) = notice.dispatch_id else {
            return self
                .send_system_message(sid, notice.message)
                .await
                .map(|_| ());
        };
        let child = self.get_session(sid).await?;
        let Some(pid) = child.parent_id else {
            return Ok(());
        };
        let Some(turn) = self
            .engine
            .store
            .get_collab_turn(&pid, sid, Some(&source))
            .await
            .map_err(engine::map_store)?
        else {
            return Ok(());
        };
        match turn.status {
            CollabTurnStatus::Interrupted => return Ok(()),
            CollabTurnStatus::Running => return Err(SessionError::Busy),
            _ => {}
        }
        self.dispatch_child(
            &pid,
            sid,
            Uuid::new_v4(),
            &notice.message,
            super::DispatchSource::Background,
        )
        .await
        .map(|_| ())
    }
}
