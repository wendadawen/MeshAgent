//! 协作普通提问：按子会话和请求 ID 归属，按登记顺序处理。同一请求 ID 可在不同会话重复。

use std::collections::HashSet;
use std::sync::Arc;
use std::sync::atomic::Ordering;

use mesh_protocol::SessionStatus;
use tracing::debug;

use crate::sessions::SessionError;
use crate::team::{TITLE_PREVIEW_CHARS, TeamCoordinator, compact_inline};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum WakeState {
    Initializing,
    Deferred,
    Waking,
    Notified,
}

#[derive(Clone)]
pub(super) struct PendingQuestion {
    pub child_id: String,
    pub parent_id: Option<String>,
    request_id: String,
    prompt: String,
    deferred: bool,
    state: WakeState,
    epoch: u64,
}

/// 只保留尚待父处理的提问。登记号绑定一次具体请求，避免上次的计时器或回调误删同名新请求。
#[derive(Default)]
pub(super) struct QuestionBook {
    next_epoch: u64,
    entries: Vec<PendingQuestion>,
}

impl QuestionBook {
    pub(super) fn current_epoch(&self) -> u64 {
        self.next_epoch
    }

    pub(super) fn find(&self, child: &str, id: &str) -> Option<u64> {
        self.entries
            .iter()
            .find(|q| q.child_id == child && q.request_id == id)
            .map(|q| q.epoch)
    }

    pub(super) fn register_incoming(
        &mut self,
        child_id: &str,
        request_id: &str,
        prompt: &str,
        deferred: bool,
    ) -> Option<u64> {
        if self.find(child_id, request_id).is_some() {
            return None;
        }
        let epoch = self.next_epoch;
        self.next_epoch += 1;
        self.entries.push(PendingQuestion {
            child_id: child_id.into(),
            request_id: request_id.into(),
            parent_id: None,
            prompt: prompt.into(),
            deferred,
            state: WakeState::Initializing,
            epoch,
        });
        Some(epoch)
    }

    pub(super) fn activate(&mut self, epoch: u64, parent: &str) -> Option<PendingQuestion> {
        let q = self
            .entries
            .iter_mut()
            .find(|q| q.epoch == epoch && q.state == WakeState::Initializing)?;
        q.parent_id = Some(parent.into());
        q.state = WakeState::Waking;
        Some(q.clone())
    }

    pub(super) fn finish_wake(&mut self, epoch: u64, next: WakeState) -> bool {
        let Some(q) = self
            .entries
            .iter_mut()
            .find(|q| q.epoch == epoch && q.state == WakeState::Waking)
        else {
            return false;
        };
        q.state = next;
        true
    }

    pub(super) fn claim_deferred_for_parent(&mut self, parent_id: &str) -> Option<PendingQuestion> {
        let q = self.entries.iter_mut().find(|q| {
            q.parent_id.as_deref() == Some(parent_id) && q.state == WakeState::Deferred
        })?;
        q.state = WakeState::Waking;
        Some(q.clone())
    }

    pub(super) fn remove(&mut self, epoch: u64) -> Option<PendingQuestion> {
        let idx = self.entries.iter().position(|q| q.epoch == epoch)?;
        Some(self.entries.remove(idx))
    }

    pub(super) fn resolve(&mut self, child: &str, id: &str) {
        self.entries
            .retain(|q| q.child_id != child || q.request_id != id);
    }

    pub(super) fn clear_for_child(&mut self, child_id: &str, keep_deferred: bool) {
        self.entries
            .retain(|q| q.child_id != child_id || (keep_deferred && q.deferred));
    }

    pub(super) fn take_matching(
        &mut self,
        pred: impl Fn(&PendingQuestion) -> bool,
    ) -> Vec<(String, String)> {
        self.entries
            .extract_if(.., |q| pred(q))
            .map(|q| (q.child_id, q.request_id))
            .collect()
    }

    pub(super) fn prune_before(&mut self, cutoff: u64, live: &HashSet<u64>) {
        self.entries
            .retain(|q| q.epoch >= cutoff || live.contains(&q.epoch));
    }

    pub(super) fn list_for_parent_child(
        &self,
        parent_id: &str,
        child_id: &str,
    ) -> Vec<(String, String)> {
        self.entries
            .iter()
            .filter(|q| q.parent_id.as_deref() == Some(parent_id) && q.child_id == child_id)
            .map(|q| (q.request_id.clone(), q.prompt.clone()))
            .collect()
    }
}

pub(super) async fn on_child_question(coord: &Arc<TeamCoordinator>, child_id: String, epoch: u64) {
    let Ok(child) = coord.sessions.get_session(&child_id).await else {
        coord.questions.lock().await.remove(epoch);
        return;
    };
    let Some(parent_id) = child.parent_id.filter(|_| !child.archived) else {
        escalate_one(coord, epoch).await;
        return;
    };
    let Some(item) = coord.questions.lock().await.activate(epoch, &parent_id) else {
        return;
    };
    let Some(outcome) = dispatch_question_wake(coord, &parent_id, &item, &child.title).await else {
        return;
    };
    let c = Arc::clone(coord);
    tokio::spawn(async move {
        tokio::select! {
            _ = c.shutdown.notified() => (),
            _ = tokio::time::sleep(c.escalation_timeout) => escalate_one(&c, epoch).await,
        }
    });
    // 父轮次可能刚好在唤醒返回 Busy 与登记 Deferred 之间结束。
    if outcome == WakeState::Deferred
        && coord
            .sessions
            .get_session(&parent_id)
            .await
            .is_ok_and(|p| p.status == SessionStatus::Idle)
    {
        try_wake_pending_question_for_parent(coord, &parent_id).await;
    }
}

async fn dispatch_question_wake(
    coord: &TeamCoordinator,
    parent: &str,
    item: &PendingQuestion,
    title: &str,
) -> Option<WakeState> {
    let title = compact_inline(title, TITLE_PREVIEW_CHARS);
    let wake = format!(
        "[协作提问待处理] 子会话「{title}」（child_id: {}）发起普通提问（request_id: {}）：\n{}\n请调用 `mesh_team_decide_request` 回答（action=\"answer\"）或上报给人处理（action=\"escalate\"）；{} 秒内未处理将自动上报给人。",
        item.child_id,
        item.request_id,
        item.prompt,
        coord.escalation_timeout.as_secs()
    );
    let next = match coord
        .sessions
        .try_collab_wake_for_question(parent, &item.child_id, &item.request_id, &wake)
        .await
    {
        Ok(true) => WakeState::Notified,
        Err(SessionError::Busy) => WakeState::Deferred,
        Ok(false) => {
            coord.questions.lock().await.remove(item.epoch);
            return None;
        }
        Err(err) => {
            debug!(parent, "路由子提问失败，转人工: {err}");
            escalate_one(coord, item.epoch).await;
            return None;
        }
    };
    coord
        .questions
        .lock()
        .await
        .finish_wake(item.epoch, next)
        .then_some(next)
}

pub(super) async fn try_wake_pending_question_for_parent(
    coord: &TeamCoordinator,
    parent_id: &str,
) -> bool {
    loop {
        if !coord.delegation_enabled.load(Ordering::SeqCst) {
            escalate_matching_questions(coord, |q| q.parent_id.as_deref() == Some(parent_id)).await;
            return false;
        }
        let Some(item) = coord
            .questions
            .lock()
            .await
            .claim_deferred_for_parent(parent_id)
        else {
            return false;
        };
        let title = coord
            .sessions
            .get_session(&item.child_id)
            .await
            .map(|s| s.title)
            .unwrap_or_default();
        if let Some(state) = dispatch_question_wake(coord, parent_id, &item, &title).await {
            return state == WakeState::Notified;
        }
    }
}

async fn escalate_one(coord: &TeamCoordinator, epoch: u64) {
    let pending = coord.questions.lock().await.remove(epoch);
    if let Some(q) = pending {
        let _ = coord
            .sessions
            .escalate_request(&q.child_id, &q.request_id)
            .await;
    }
}

pub(super) async fn escalate_matching_questions(
    coord: &TeamCoordinator,
    pred: impl Fn(&PendingQuestion) -> bool,
) {
    let targets = coord.questions.lock().await.take_matching(pred);
    for (child_id, req_id) in targets {
        let _ = coord.sessions.escalate_request(&child_id, &req_id).await;
    }
}
