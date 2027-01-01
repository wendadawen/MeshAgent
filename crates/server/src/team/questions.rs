//! 每个待父问题只登记一次，由一个停机可取消的任务按最早截止点上报。
use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::Notify;
use tokio::time::Instant;

use super::{QuestionKey, TeamCoordinator};
use crate::util::{lock_unpoisoned, now_ms};
use crate::workspace::loopback_mcp::arm_shutdown;

#[derive(Default)]
pub(super) struct QuestionTrack {
    pub(super) pending: HashMap<QuestionKey, Deadline>,
    changed: Arc<Notify>,
    #[cfg(test)]
    pub(super) fail_escalate_remaining: usize,
}
pub(super) struct Deadline {
    pub(super) at: Instant,
    pub(super) notified: bool,
    pub(super) attempts: u32,
}

impl TeamCoordinator {
    pub(super) fn start_question_clock(self: &Arc<Self>) {
        let weak = Arc::downgrade(self);
        let changed = lock_unpoisoned(&self.questions).changed.clone();
        let mut stop = arm_shutdown(&self.shutdown);
        tokio::spawn(async move {
            loop {
                let next = {
                    let Some(c) = weak.upgrade() else { return };
                    if c.is_stopping() {
                        return;
                    }
                    let q = lock_unpoisoned(&c.questions);
                    q.pending
                        .iter()
                        .min_by_key(|(_, d)| d.at)
                        .map(|(key, d)| (key.clone(), d.at))
                };
                let wait = async {
                    let Some((key, at)) = next else {
                        return std::future::pending().await;
                    };
                    tokio::time::sleep_until(at).await;
                    key
                };
                let key = tokio::select! {
                    _=&mut stop=>return,
                    _=changed.notified()=>continue,
                    key=wait=>key,
                };
                let Some(c) = weak.upgrade() else { return };
                if !lock_unpoisoned(&c.questions)
                    .pending
                    .get(&key)
                    .is_some_and(|d| d.at <= Instant::now())
                {
                    continue;
                }
                c.escalate_tracked(&key).await;
            }
        });
    }

    pub(super) fn track_question(&self, key: &QuestionKey) -> Option<(bool, Instant)> {
        let mut q = lock_unpoisoned(&self.questions);
        if self.is_stopping() {
            return None;
        }
        if !q.pending.contains_key(key) {
            let elapsed = Duration::from_millis(now_ms().saturating_sub(key.2).max(0) as u64);
            let now = Instant::now();
            let at = now
                .checked_add(self.escalation_timeout.saturating_sub(elapsed))
                .unwrap_or(now);
            q.pending.insert(
                key.clone(),
                Deadline {
                    at,
                    notified: false,
                    attempts: 0,
                },
            );
            q.changed.notify_one();
        }
        q.pending.get(key).map(|d| (d.notified, d.at))
    }

    pub(super) fn mark_notified(&self, key: &QuestionKey) {
        if let Some(d) = lock_unpoisoned(&self.questions).pending.get_mut(key) {
            d.notified = true;
        }
    }

    pub(super) async fn escalate_tracked(&self, key: &QuestionKey) {
        if self.is_stopping() {
            return;
        }
        let success = super::events_wake::escalate(self, key).await;
        let mut q = lock_unpoisoned(&self.questions);
        if success {
            q.pending.remove(key);
        } else if let Some(d) = q.pending.get_mut(key) {
            d.attempts = d.attempts.saturating_add(1);
            d.notified = true;
            let delay = self
                .escalation_timeout
                .saturating_mul(d.attempts)
                .min(Duration::from_secs(30));
            d.at = Instant::now() + delay;
        }
        q.changed.notify_one();
    }

    pub(super) fn clear_question_key(&self, key: &QuestionKey) {
        let mut q = lock_unpoisoned(&self.questions);
        q.pending.remove(key);
        q.changed.notify_one();
    }

    pub(super) fn clear_notified_for_child(&self, child_id: &str) {
        self.clear_matching(|(cid, _, _)| cid == child_id);
    }

    /// 仅清理指定子会话已不再活跃的去重键，保留仍存活的 `deferred` 提问记录以避免重复唤醒与重挂超时器。
    pub(super) async fn prune_notified_for_child(&self, child_id: &str) {
        let prev_keys: HashSet<QuestionKey> = self
            .snapshot_question_keys()
            .into_iter()
            .filter(|(cid, _, _)| cid == child_id)
            .collect();
        if prev_keys.is_empty() {
            return;
        }
        let active: HashSet<QuestionKey> = self
            .sessions
            .list_collab_pending_questions_for_child(child_id)
            .await
            .into_iter()
            .map(|q| (q.child_id, q.request_id, q.created_at))
            .collect();
        self.retain_notified_questions(&prev_keys, &active);
    }

    pub(super) fn remove_notified_question(&self, child_id: &str, request_id: &str) {
        self.clear_matching(|(cid, rid, _)| cid == child_id && rid == request_id);
    }

    /// 快照当前已记录的提问去重键集合（单锁原子获取，避免双锁撕裂）。
    pub(super) fn snapshot_question_keys(&self) -> HashSet<QuestionKey> {
        let q = crate::util::lock_unpoisoned(&self.questions);
        q.pending.keys().cloned().collect()
    }

    /// 清空全部提问去重键并中止全部在途兜底定时器（全局派工授权关闭时调用）。
    pub(super) fn clear_all_question_keys(&self) {
        self.clear_matching(|_| true);
    }

    /// 广播滞后恢复时仅剔除「查询前已存在但当前不再活跃」的过期键（`prev_keys \ active`），
    /// 绝不误删查询期间并发新写入的提问键。
    pub(super) fn retain_notified_questions(
        &self,
        prev_keys: &HashSet<QuestionKey>,
        active: &HashSet<QuestionKey>,
    ) {
        self.clear_matching(|key| prev_keys.contains(key) && !active.contains(key));
    }

    fn clear_matching(&self, drop_pred: impl Fn(&QuestionKey) -> bool) {
        let mut q = lock_unpoisoned(&self.questions);
        q.pending.retain(|key, _| !drop_pred(key));
        q.changed.notify_one();
    }
}

#[cfg(test)]
mod tests {
    use crate::team::tests::make_harness;
    use mesh_protocol::PermissionMode;
    use std::time::Duration;

    #[tokio::test]
    async fn revoked_parent_blocks_token_reissue_and_clear_aborts_escalation_timer()
    -> Result<(), String> {
        let h = make_harness(Duration::from_secs(5)).await?;
        h.grant_mock_fast().await?;
        let parent = h.create_parent("父", PermissionMode::Auto).await?;
        assert!(!h.coord.mcp_for_session(&parent).is_empty());
        h.coord.revoke_session_token(&parent.id);
        assert!(h.coord.mcp_for_session(&parent).is_empty());
        h.coord.allow_session_token(&parent.id);
        assert!(!h.coord.mcp_for_session(&parent).is_empty());

        let key = ("c1".to_owned(), "q1".to_owned(), 1i64);
        h.coord.track_question(&key);
        h.coord.remove_notified_question("c1", "q1");
        assert!(h.coord.snapshot_question_keys().is_empty());
        Ok(())
    }

    #[tokio::test]
    async fn retry_keeps_original_generation_and_does_not_cancel_clock() -> Result<(), String> {
        let h = make_harness(Duration::from_secs(30)).await?;
        let key = ("c".into(), "q".into(), crate::util::now_ms());
        let newer = ("c".into(), "q".into(), key.2 + 1);
        let first = h.coord.track_question(&key);
        assert_eq!(first, h.coord.track_question(&key));
        h.coord.track_question(&newer);
        h.coord.clear_question_key(&key);
        h.coord.mark_notified(&key);
        assert_eq!(
            h.coord.snapshot_question_keys(),
            std::collections::HashSet::from([newer])
        );
        Ok(())
    }

    #[tokio::test]
    async fn clear_and_stopping_prevent_orphan_deadlines() -> Result<(), String> {
        let h = make_harness(Duration::from_secs(30)).await?;
        let key = ("c".into(), "q".into(), crate::util::now_ms());
        h.coord.track_question(&key);
        h.coord.remove_notified_question("c", "q");
        h.coord.mark_notified(&key);
        assert!(h.coord.snapshot_question_keys().is_empty());
        h.coord.track_question(&key);
        h.coord.shutdown();
        assert!(h.coord.track_question(&key).is_none());
        assert!(h.coord.snapshot_question_keys().is_empty());
        Ok(())
    }
}
