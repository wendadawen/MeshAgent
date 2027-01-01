//! 待父处理提问快照与代答校验。
use crate::sessions::live::LiveSession;
use crate::sessions::{SessionError, SessionManager};
use mesh_protocol::{QuestionRequest, Session};
use std::collections::HashSet;
use std::sync::Arc;
/// 直属未归档子会话中等待父会话处理的待决提问快照（直接查询内存活跃态 `lives`，无影子状态）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PendingCollabQuestion {
    pub parent_id: String,
    pub child_id: String,
    pub child_title: String,
    pub request_id: String,
    pub prompt: String,
    pub deferred: bool,
    pub created_at: i64,
}

impl PendingCollabQuestion {
    fn snapshot(session: &Session, parent_id: &str, q: &QuestionRequest) -> Self {
        let mut lines = Vec::new();
        for (index, item) in q.items.iter().enumerate() {
            let mut line = format!("{}. {}", index + 1, item.prompt);
            if !item.options.is_empty() {
                line.push_str(if item.multi_select {
                    "（多选）"
                } else {
                    "（单选）"
                });
                for opt in &item.options {
                    line.push_str(&format!("\n  - {} [{}]", opt.label, opt.id));
                }
            }
            lines.push(line);
        }
        if lines.len() > 1 {
            lines.push("请按题号逐行回答，每行以题号和点加空格开头。".into());
        }
        Self {
            parent_id: parent_id.to_owned(),
            child_id: session.id.clone(),
            child_title: session.title.clone(),
            request_id: q.id.clone(),
            prompt: lines.join("\n"),
            deferred: q.deferred,
            created_at: q.created_at,
        }
    }
}

pub(in crate::sessions) fn check_parent_answer(
    q: &QuestionRequest,
    answer: &str,
    provider: mesh_protocol::ProviderKind,
) -> Result<(), SessionError> {
    if q.items.len() > 1 {
        for number in 1..=q.items.len() {
            let prefix = format!("{number}. ");
            if !answer.lines().any(|l| {
                l.strip_prefix(&prefix)
                    .is_some_and(|s| !s.trim().is_empty())
            }) {
                return Err(SessionError::InvalidInput(format!(
                    "请按题号逐行回答，缺少第 {number} 题的答案"
                )));
            }
        }
    } else if provider == mesh_protocol::ProviderKind::Agy
        && !q.deferred
        && let Some(item) = q.items.first()
        && !item.multi_select
        && !item.options.is_empty()
        && !item
            .options
            .iter()
            .any(|opt| opt.id == answer || opt.label.eq_ignore_ascii_case(answer))
    {
        return Err(SessionError::InvalidInput(
            "请使用所列选项的 ID 或原文回答，或转交给人处理".into(),
        ));
    }
    Ok(())
}

impl SessionManager {
    /// 按单个已知 `child_id` 精确查询其未归档待父处理提问，避免回扫全表或其他兄弟子会话。
    pub async fn list_collab_pending_questions_for_child(
        &self,
        child_id: &str,
    ) -> Vec<PendingCollabQuestion> {
        let live = self.lives.lock().await.get(child_id).cloned();
        if let Some(live) = live {
            let state = live.inner.lock().await;
            if state.session.archived || state.pending_questions.is_empty() {
                return Vec::new();
            }
            let Some(ref pid) = state.session.parent_id else {
                return Vec::new();
            };
            let mut items: Vec<PendingCollabQuestion> = state
                .pending_questions
                .iter()
                .filter(|q| q.awaiting_parent)
                .map(|q| PendingCollabQuestion::snapshot(&state.session, pid, q))
                .collect();
            sort_pending_questions(&mut items);
            return items;
        }
        let Ok(session) = self.stored_session(child_id).await else {
            return Vec::new();
        };
        if session.archived {
            return Vec::new();
        }
        let Some(ref pid) = session.parent_id else {
            return Vec::new();
        };
        let deferred =
            crate::sessions::records::load_pending_deferred_questions(&self.engine, child_id).await;
        let mut items: Vec<PendingCollabQuestion> = deferred
            .into_iter()
            .filter(|q| q.awaiting_parent)
            .map(|q| PendingCollabQuestion::snapshot(&session, pid, &q))
            .collect();
        sort_pending_questions(&mut items);
        items
    }

    /// 权威只读查询待父会话处理的子会话提问列表（先查内存活跃态 `lives`，再仅补扫含提问事件的冷子会话）：
    /// - `parent_id = Some(pid)`：仅查该父会话下含提问事件的未归档直属子会话；
    /// - `parent_id = None`：仅查存在提问事件的未归档子会话，消除 N+1 全表 `UNION ALL`。
    ///
    /// 按 `(created_at, child_id, request_id)` 升序排列。
    pub async fn list_collab_pending_questions(
        &self,
        parent_id: Option<&str>,
    ) -> Vec<PendingCollabQuestion> {
        let snapshot: Vec<Arc<LiveSession>> = self.lives.lock().await.values().cloned().collect();
        let mut items = Vec::new();
        let mut seen_ids = HashSet::with_capacity(snapshot.len());
        for live in snapshot {
            let state = live.inner.lock().await;
            seen_ids.insert(state.session.id.clone());
            if state.session.archived || state.pending_questions.is_empty() {
                continue;
            }
            let Some(ref pid) = state.session.parent_id else {
                continue;
            };
            if parent_id.is_some_and(|expected| expected != pid.as_str()) {
                continue;
            }
            for q in state.pending_questions.iter().filter(|q| q.awaiting_parent) {
                items.push(PendingCollabQuestion::snapshot(&state.session, pid, q));
            }
        }
        match self
            .engine
            .store
            .list_child_sessions_with_questions(parent_id)
            .await
        {
            Ok(sessions) => {
                for session in sessions {
                    if session.archived || seen_ids.contains(&session.id) {
                        continue;
                    }
                    let Some(ref pid) = session.parent_id else {
                        continue;
                    };
                    let deferred = crate::sessions::records::load_pending_deferred_questions(
                        &self.engine,
                        &session.id,
                    )
                    .await;
                    for q in deferred.into_iter().filter(|q| q.awaiting_parent) {
                        items.push(PendingCollabQuestion::snapshot(&session, pid, &q));
                    }
                }
            }
            Err(err) => {
                tracing::warn!("list_collab_pending_questions 扫描冷子会话失败: {err}");
            }
        }
        sort_pending_questions(&mut items);
        items
    }
}
fn sort_pending_questions(items: &mut [PendingCollabQuestion]) {
    items.sort_by(|a, b| {
        a.created_at
            .cmp(&b.created_at)
            .then_with(|| a.child_id.cmp(&b.child_id))
            .then_with(|| a.request_id.cmp(&b.request_id))
    });
}
