//! 待父裁决提问升级上报：复用 `commit_session_event` 先落盘后改内存，防瞬态写库失败丢失提问。

use std::sync::Arc;

use mesh_protocol::Event;

use crate::sessions::SessionError;
use crate::sessions::live::LiveSession;
use crate::sessions::manager::SessionManager;

impl SessionManager {
    /// 将子会话待父会话裁决的提问升级上报给人（幂等：已处理或已上报返回 `Ok(false)`）。
    pub async fn escalate_request(
        &self,
        session_id: &str,
        request_id: &str,
    ) -> Result<bool, SessionError> {
        self.escalate_request_inner(session_id, request_id, None, None)
            .await
    }

    /// 受限入口：在子会话 `action` 锁内复核 `parent_id` 归属后再上报待父裁决请求（不持双锁）。
    pub async fn escalate_owned_child_request(
        &self,
        parent_id: &str,
        child_id: &str,
        request_id: &str,
    ) -> Result<bool, SessionError> {
        self.escalate_request_inner(child_id, request_id, Some(parent_id), None)
            .await
    }

    /// 获取直属子会话活跃实例；若处于冷态但存储中仍存在对应的 `deferred + awaiting_parent` 提问，按需装载。
    pub(super) async fn load_owned_child_live_for_question(
        &self,
        parent_id: &str,
        child_id: &str,
        question_id: &str,
    ) -> Result<Option<Arc<LiveSession>>, SessionError> {
        if let Some(live) = self.existing_owned_child_live(parent_id, child_id).await? {
            return Ok(Some(live));
        }
        let deferred =
            crate::sessions::records::load_pending_deferred_questions(&self.engine, child_id).await;
        if deferred
            .iter()
            .any(|q| q.id == question_id && q.deferred && q.awaiting_parent)
        {
            Ok(Some(self.live_for(child_id).await?))
        } else {
            Ok(None)
        }
    }

    pub(crate) async fn escalate_question_generation(
        &self,
        sid: &str,
        qid: &str,
        created_at: i64,
    ) -> Result<bool, SessionError> {
        self.escalate_request_inner(sid, qid, None, Some(created_at))
            .await
    }
    async fn escalate_request_inner(
        &self,
        session_id: &str,
        request_id: &str,
        expected_parent: Option<&str>,
        created_at: Option<i64>,
    ) -> Result<bool, SessionError> {
        let live = if let Some(parent_id) = expected_parent {
            let Some(live) = self
                .load_owned_child_live_for_question(parent_id, session_id, request_id)
                .await?
            else {
                return Ok(false);
            };
            live
        } else {
            self.live_for(session_id).await?
        };
        let _action = live.action.lock().await;
        if let Some(parent_id) = expected_parent {
            Self::check_owned_child(&live.inner.lock().await.session, parent_id)?;
            self.ensure_active_top_parent(parent_id).await?;
        }
        if let Some(at) = created_at
            && !live
                .inner
                .lock()
                .await
                .pending_questions
                .iter()
                .any(|q| q.id == request_id && q.created_at == at && q.awaiting_parent)
        {
            return Ok(false);
        }
        let mut escalated = false;
        // 仅在 SQLite 事务提交成功后才修改内存 `awaiting_parent` 与 `pending_summary`，
        // 确保瞬态写库失败后退避重试仍能命中待升级提问。
        let res = live
            .commit_session_event(
                &self.engine,
                Some(Event::RequestEscalated {
                    request_id: request_id.to_owned(),
                }),
                |state| {
                    let mut next_questions = state.pending_questions.clone();
                    let mut hit = false;
                    for item in &mut next_questions {
                        if item.id == request_id && item.awaiting_parent {
                            item.awaiting_parent = false;
                            hit = true;
                        }
                    }
                    if !hit {
                        return Err(SessionError::Idle);
                    }
                    let mut next = state.session.clone();
                    next.pending_summary = crate::sessions::pump::compute_pending_summary(
                        &state.pending,
                        &next_questions,
                    );
                    Ok(next)
                },
                |state, _saved| {
                    for item in &mut state.pending_questions {
                        if item.id == request_id && item.awaiting_parent {
                            item.awaiting_parent = false;
                            escalated = true;
                        }
                    }
                    if escalated {
                        crate::sessions::pump::sync_pending_summary(state);
                    }
                },
            )
            .await;
        match res {
            Ok(_) => Ok(escalated),
            Err(SessionError::Idle) => Ok(false),
            Err(err) => Err(err),
        }
    }
}

#[cfg(test)]
mod tests {
    use mesh_protocol::{PermissionMode, ProviderKind, QuestionItem, QuestionRequest};

    use crate::sessions::records::CreateParams;
    use crate::sessions::test_support::{TestHub, TestResult};
    use crate::sessions::{CreateChildParams, SessionError};

    #[tokio::test]
    async fn escalate_request_keeps_awaiting_parent_on_sqlite_error_and_succeeds_on_retry()
    -> TestResult {
        let hub = TestHub::with_mock("escalate-atomic").await?;
        let m = &hub.manager;
        let parent = m
            .create_session(CreateParams {
                provider: ProviderKind::Mock,
                model: Some("mock-a".into()),
                effort: None,
                fast: false,
                thinking: false,
                context_tier: None,
                cwd: None,
                title: Some("父".into()),
                permission: Some(PermissionMode::Auto),
            })
            .await?;
        let child = m
            .create_child_session(CreateChildParams {
                id: "child-esc-atomic".into(),
                parent_id: parent.id.clone(),
                title: "子".into(),
                provider: ProviderKind::Mock,
                model: "mock-a".into(),
                effort: None,
                fast: false,
                thinking: false,
                context_tier: None,
                cwd: None,
                permission: PermissionMode::Auto,
            })
            .await?;
        let child_live = m.live_for(&child.id).await?;
        {
            let mut st = child_live.inner.lock().await;
            st.pending_questions.push(QuestionRequest {
                id: "q-esc-1".into(),
                session_id: child.id.clone(),
                items: vec![QuestionItem {
                    id: "item-1".into(),
                    prompt: "请确认方案".into(),
                    options: Vec::new(),
                    multi_select: false,
                    required: false,
                    allow_text: true,
                }],
                deferred: true,
                awaiting_parent: true,
                created_at: 10,
            });
            crate::sessions::pump::sync_pending_summary(&mut st);
            // 通过溢出 SQLite i64 的 context_used 触发真实持久化失败。
            st.session.context_used = Some(u64::MAX);
        }

        let err = m.escalate_request(&child.id, "q-esc-1").await;
        assert!(matches!(err, Err(SessionError::Storage(_))));
        {
            let st = child_live.inner.lock().await;
            assert!(st.pending_questions[0].awaiting_parent);
            assert!(st.session.pending_summary.is_none());
        }

        // 恢复合法字段后重试，升级必须成功落盘并更新内存；再次调用幂等返回 Ok(false)。
        let mut rx = m.subscribe();
        child_live.inner.lock().await.session.context_used = Some(128);
        assert!(m.escalate_request(&child.id, "q-esc-1").await?);
        {
            let st = child_live.inner.lock().await;
            assert!(!st.pending_questions[0].awaiting_parent);
            assert_eq!(st.session.pending_summary.as_deref(), Some("请确认方案"));
        }
        let mut saw_event = false;
        while let Ok(env) = rx.try_recv() {
            if matches!(
                env.event,
                mesh_protocol::Event::RequestEscalated { ref request_id }
                    if request_id == "q-esc-1"
            ) {
                saw_event = true;
            }
        }
        assert!(saw_event);
        assert!(!m.escalate_request(&child.id, "q-esc-1").await?);
        m.shutdown_all().await;
        Ok(())
    }
}
