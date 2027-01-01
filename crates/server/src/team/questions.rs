//! 协作待决提问去重键与兜底上报定时器状态（单锁原子托管，消除双锁空窗与孤儿定时器）。

use std::collections::hash_map::Entry;
use std::collections::{HashMap, HashSet};

use tokio::task::AbortHandle;

use crate::team::{QuestionKey, TeamCoordinator};

/// 统一托管待决提问去重键与兜底上报定时器状态。
#[derive(Default)]
pub(super) struct QuestionTrack {
    /// 已成功唤醒父会话（或正在兜底重试中）的提问键。
    pub(super) notified: HashSet<QuestionKey>,
    /// 按提问去重记录已挂载兜底定时器的 `(代际令牌, 取消句柄)`；上报在途期间保持 `(token, None)`。
    pub(super) armed: HashMap<QuestionKey, (u64, Option<AbortHandle>)>,
    next_token: u64,
    #[cfg(test)]
    pub(super) fail_escalate_remaining: usize,
}

impl QuestionTrack {
    fn next_token(&mut self) -> u64 {
        self.next_token = self.next_token.wrapping_add(1).max(1);
        self.next_token
    }

    fn reserve_if_vacant(&mut self, key: QuestionKey) -> Option<u64> {
        if let Entry::Vacant(_) = self.armed.entry(key.clone()) {
            let token = self.next_token();
            self.armed.insert(key, (token, None));
            Some(token)
        } else {
            None
        }
    }
}

impl TeamCoordinator {
    /// 在单锁内预插入去重键；返回 `true` 表示本次为新唤醒，`false` 表示此前已记录。
    pub(super) fn begin_question_wake(&self, key: QuestionKey) -> bool {
        crate::util::lock_unpoisoned(&self.questions)
            .notified
            .insert(key)
    }

    /// 确认唤醒仍在 `notified` 内且协调器未停机时，原子预留兜底定时器令牌。
    pub(super) fn confirm_wake_and_reserve(&self, key: &QuestionKey) -> Option<u64> {
        let mut q = crate::util::lock_unpoisoned(&self.questions);
        if self.is_stopping() || !q.notified.contains(key) {
            return None;
        }
        q.reserve_if_vacant(key.clone())
    }

    /// 回滚 `notified` 去重键；仅当本次确由本方移除、调用方要求挂兜底且未停机时原子预留令牌。
    pub(super) fn rollback_wake_and_maybe_reserve(
        &self,
        key: &QuestionKey,
        reserve: bool,
    ) -> Option<u64> {
        let mut q = crate::util::lock_unpoisoned(&self.questions);
        let removed = q.notified.remove(key);
        if removed && reserve && !self.is_stopping() {
            q.reserve_if_vacant(key.clone())
        } else {
            None
        }
    }

    pub(super) fn try_reserve_escalation(&self, key: QuestionKey) -> Option<u64> {
        let mut q = crate::util::lock_unpoisoned(&self.questions);
        if self.is_stopping() {
            return None;
        }
        q.reserve_if_vacant(key)
    }

    pub(super) fn is_escalation_token_current(&self, key: &QuestionKey, token: u64) -> bool {
        crate::util::lock_unpoisoned(&self.questions)
            .armed
            .get(key)
            .is_some_and(|(cur, _)| *cur == token)
    }

    /// 仅当旧令牌仍为当前槽位且未停机时，在单锁内原位轮换令牌并同步写入新一代 `AbortHandle`。
    /// 仅 `slot.take()` 丢弃旧句柄而不调用 `prev.abort()`，避免当前运行中的定时器任务自杀。
    pub(super) fn rotate_and_arm_escalation(
        &self,
        key: &QuestionKey,
        expected_token: u64,
        spawn_next: impl FnOnce(u64) -> AbortHandle,
    ) -> bool {
        let mut q = crate::util::lock_unpoisoned(&self.questions);
        if self.is_stopping() {
            return false;
        }
        if !q
            .armed
            .get(key)
            .is_some_and(|(cur, _)| *cur == expected_token)
        {
            return false;
        }
        let next = q.next_token();
        if let Some((cur_token, slot)) = q.armed.get_mut(key) {
            *cur_token = next;
            let _ = slot.take();
            let handle = spawn_next(next);
            *slot = Some(handle);
            true
        } else {
            false
        }
    }

    #[cfg(test)]
    pub(super) fn rotate_escalation_token(
        &self,
        key: &QuestionKey,
        expected_token: u64,
    ) -> Option<u64> {
        let mut q = crate::util::lock_unpoisoned(&self.questions);
        if self.is_stopping() {
            return None;
        }
        let next = q.next_token();
        let (cur_token, slot) = q.armed.get_mut(key)?;
        if *cur_token != expected_token {
            return None;
        }
        *cur_token = next;
        let _ = slot.take();
        Some(next)
    }

    pub(super) fn attach_escalation_handle(
        &self,
        key: &QuestionKey,
        token: u64,
        handle: AbortHandle,
    ) {
        let mut q = crate::util::lock_unpoisoned(&self.questions);
        if self.is_stopping() {
            if q.armed.get(key).is_some_and(|(cur, _)| *cur == token) {
                q.armed.remove(key);
            }
            handle.abort();
            return;
        }
        if let Some((cur_token, slot)) = q.armed.get_mut(key)
            && *cur_token == token
        {
            if let Some(prev) = slot.replace(handle) {
                prev.abort();
            }
        } else {
            handle.abort();
        }
    }

    /// 仅当令牌与当前槽位匹配时摘除定时器；返回 `false` 表示该代已失效，不得触碰新定时器或去重键。
    pub(super) fn finish_escalation_timer(&self, key: &QuestionKey, token: u64) -> bool {
        let mut q = crate::util::lock_unpoisoned(&self.questions);
        if q.armed.get(key).is_some_and(|(cur, _)| *cur == token) {
            q.armed.remove(key);
            true
        } else {
            false
        }
    }

    /// 单锁原子完成：仅当令牌仍为当前槽位时，同时摘除定时器占位并移除 `notified` 去重键。
    pub(super) fn finish_escalation_and_remove_notified(
        &self,
        key: &QuestionKey,
        token: u64,
    ) -> bool {
        let mut q = crate::util::lock_unpoisoned(&self.questions);
        if q.armed.get(key).is_some_and(|(cur, _)| *cur == token) {
            q.armed.remove(key);
            q.notified.remove(key);
            true
        } else {
            false
        }
    }

    pub(super) fn clear_question_key(&self, key: &QuestionKey) {
        let handle = {
            let mut q = crate::util::lock_unpoisoned(&self.questions);
            q.notified.remove(key);
            q.armed.remove(key).and_then(|(_, h)| h)
        };
        if let Some(h) = handle {
            h.abort();
        }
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
        let mut keys = q.notified.clone();
        keys.extend(q.armed.keys().cloned());
        keys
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
        let handles: Vec<AbortHandle> = {
            let mut q = crate::util::lock_unpoisoned(&self.questions);
            q.notified.retain(|key| !drop_pred(key));
            let mut handles = Vec::new();
            q.armed.retain(|key, (_, slot)| {
                if drop_pred(key) {
                    if let Some(h) = slot.take() {
                        handles.push(h);
                    }
                    false
                } else {
                    true
                }
            });
            handles
        };
        for h in handles {
            h.abort();
        }
    }
}

#[cfg(test)]
mod tests {
    use crate::team::tests::make_harness;
    use mesh_protocol::PermissionMode;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, Ordering};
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
        let tok1 = h
            .coord
            .try_reserve_escalation(key.clone())
            .ok_or("首次预留应返回令牌")?;
        let completed = Arc::new(AtomicBool::new(false));
        let flag = Arc::clone(&completed);
        let handle = tokio::spawn(async move {
            std::future::pending::<()>().await;
            flag.store(true, Ordering::SeqCst);
        });
        let abort = handle.abort_handle();
        h.coord.attach_escalation_handle(&key, tok1, abort);
        h.coord.remove_notified_question("c1", "q1");
        assert!(handle.await.is_err());
        assert!(!completed.load(Ordering::SeqCst));

        // 新一代定时器取代后，旧令牌的 finish/attach/rotate 绝不得误删或覆盖新一代。
        let tok2 = h
            .coord
            .try_reserve_escalation(key.clone())
            .ok_or("新一代预留应返回令牌")?;
        assert_ne!(tok1, tok2);
        crate::util::lock_unpoisoned(&h.coord.questions)
            .notified
            .insert(key.clone());
        assert!(!h.coord.finish_escalation_timer(&key, tok1));
        assert!(h.coord.rotate_escalation_token(&key, tok1).is_none());
        assert!(
            crate::util::lock_unpoisoned(&h.coord.questions)
                .notified
                .contains(&key)
        );
        assert!(
            crate::util::lock_unpoisoned(&h.coord.questions)
                .armed
                .contains_key(&key)
        );
        let stale_handle = tokio::spawn(std::future::pending::<()>());
        let stale_abort = stale_handle.abort_handle();
        h.coord.attach_escalation_handle(&key, tok1, stale_abort);
        assert!(stale_handle.await.is_err());
        assert!(h.coord.finish_escalation_and_remove_notified(&key, tok2));
        assert!(
            !crate::util::lock_unpoisoned(&h.coord.questions)
                .notified
                .contains(&key)
        );
        assert!(
            !crate::util::lock_unpoisoned(&h.coord.questions)
                .armed
                .contains_key(&key)
        );
        Ok(())
    }

    #[tokio::test]
    async fn rotate_and_arm_does_not_self_abort_running_task() -> Result<(), String> {
        let h = make_harness(Duration::from_secs(5)).await?;
        let key = ("c-self".to_owned(), "q-self".to_owned(), 9i64);
        let tok1 = h
            .coord
            .try_reserve_escalation(key.clone())
            .ok_or("预留失败")?;
        let coord = Arc::clone(&h.coord);
        let key_task = key.clone();
        let (ready_tx, ready_rx) = tokio::sync::oneshot::channel();
        let task = tokio::spawn(async move {
            let _ = ready_rx.await;
            let ok = coord.rotate_and_arm_escalation(&key_task, tok1, |_| {
                tokio::spawn(std::future::pending::<()>()).abort_handle()
            });
            // 轮换后跨越 .await 不得被自身句柄提前中止。
            tokio::task::yield_now().await;
            ok
        });
        h.coord
            .attach_escalation_handle(&key, tok1, task.abort_handle());
        let _ = ready_tx.send(());
        let rotated = task.await.map_err(|e| format!("任务不应自杀: {e}"))?;
        assert!(rotated);
        h.coord.clear_question_key(&key);
        Ok(())
    }

    #[tokio::test]
    async fn single_lock_prevents_orphan_timer_on_concurrent_clear_and_stopping()
    -> Result<(), String> {
        let h = make_harness(Duration::from_secs(5)).await?;
        let key = ("c-race".to_owned(), "q-race".to_owned(), 7i64);
        assert!(h.coord.begin_question_wake(key.clone()));
        // 模拟唤醒期间并发清理移除了去重键，随后 Ok(true) / Err(Busy) 不得再挂孤儿定时器。
        h.coord.remove_notified_question("c-race", "q-race");
        assert!(h.coord.confirm_wake_and_reserve(&key).is_none());
        assert!(
            h.coord
                .rollback_wake_and_maybe_reserve(&key, true)
                .is_none()
        );
        assert!(
            !crate::util::lock_unpoisoned(&h.coord.questions)
                .armed
                .contains_key(&key)
        );

        // 停机态不得预留或挂载任何新兜底定时器。
        assert!(h.coord.begin_question_wake(key.clone()));
        h.coord.shutdown();
        assert!(h.coord.try_reserve_escalation(key.clone()).is_none());
        assert!(h.coord.confirm_wake_and_reserve(&key).is_none());
        assert!(
            h.coord
                .rollback_wake_and_maybe_reserve(&key, true)
                .is_none()
        );
        assert!(
            !crate::util::lock_unpoisoned(&h.coord.questions)
                .armed
                .contains_key(&key)
        );
        Ok(())
    }
}
