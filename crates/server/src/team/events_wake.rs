//! 把子会话提问交给父会话：空闲唤醒、执行中插话、等用户时暂停计时。

use std::sync::Arc;
use std::sync::atomic::Ordering;

use tracing::debug;

use crate::sessions::{PendingCollabQuestion, QuestionDelivery};
use crate::team::prompts::format_question_wake_prompt;
use crate::team::{QuestionKey, TeamCoordinator};

pub(super) fn key(item: &PendingCollabQuestion) -> QuestionKey {
    (
        item.child_id.clone(),
        item.request_id.clone(),
        item.created_at,
    )
}

pub(super) async fn on_child_question(coord: &Arc<TeamCoordinator>, child_id: String) {
    let Ok(child) = coord.sessions.get_session(&child_id).await else {
        return;
    };
    if let Some(parent_id) = child.parent_id.filter(|_| !child.archived) {
        sync_parent(coord, &parent_id).await;
    }
}

/// 按父会话现状推进它名下全部待答提问。
pub(super) async fn sync_parent(coord: &Arc<TeamCoordinator>, parent_id: &str) {
    let lock = coord.parent_wake_locks.get_or_create(parent_id);
    {
        let _guard = lock.lock().await;
        sync_parent_locked(coord, parent_id).await;
    }
    drop(lock);
    coord.parent_wake_locks.prune(parent_id);
}

pub(super) async fn sync_parent_locked(coord: &Arc<TeamCoordinator>, parent_id: &str) {
    let pending = coord
        .sessions
        .list_collab_pending_questions(Some(parent_id))
        .await;
    if pending.is_empty() {
        return;
    }
    let waiting = coord.sessions.waiting_for_user(parent_id).await;
    for item in &pending {
        let key = key(item);
        coord.track_question(&key);
        coord.pause_question(&key, waiting).await;
    }
    if waiting || !coord.delegation_enabled.load(Ordering::SeqCst) {
        return;
    }
    for item in &pending {
        let key = key(item);
        let Some(question) = coord
            .question(&key)
            .filter(|q| item.answerable && q.awaiting_delivery())
        else {
            continue;
        };
        match coord
            .sessions
            .deliver_collab_question(
                parent_id,
                &item.child_id,
                &item.request_id,
                item.created_at,
                &format_question_wake_prompt(item),
                question.may_steer,
            )
            .await
        {
            Ok(QuestionDelivery::Woke | QuestionDelivery::Steered) => {
                coord.mark_delivered(&key).await;
            }
            Ok(QuestionDelivery::Gone) => {
                coord.remove_question(&item.child_id, &item.request_id);
            }
            Ok(QuestionDelivery::SteerUncertain) => {
                coord.update_question(&key, |q| q.may_steer = false);
            }
            // 交不出去的留着，不挡后面的提问。
            Ok(QuestionDelivery::Later) => {}
            Err(err) => {
                debug!(parent = %parent_id, "子提问暂未交给父会话: {err}");
                return;
            }
        }
    }
}
