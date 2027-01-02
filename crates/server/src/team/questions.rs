//! 待父提问的唯一计时：5 分钟无人回答由 Hub 代答；父会话等用户期间暂停。
//! 计时与“已交给父会话”的标记落盘，重启后沿用。
use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use std::time::Duration;

use serde::{Deserialize, Serialize};
use tokio::sync::Notify;
use tokio::time::Instant;
use tracing::{debug, warn};

use super::{QuestionKey, TeamCoordinator};
use crate::sessions::SessionError;
use crate::util::{lock_unpoisoned, now_ms};
use crate::workspace::loopback_mcp::arm_shutdown;

pub(super) const ANSWER_TIMEOUT: Duration = Duration::from_secs(300);
/// 恢复计时后至少留给父会话转达用户决定的时间。
const RELAY_GRACE: Duration = Duration::from_secs(60);
/// 子会话暂时接不了代答时的复查间隔。
const ANSWER_RETRY: Duration = Duration::from_secs(15);

impl Question {
    /// 还没交给父会话，且仍需要它回答。
    pub(super) fn awaiting_delivery(&self) -> bool {
        !self.delivered && matches!(self.clock, Clock::Due(_) | Clock::Paused(_))
    }
}

#[derive(Default)]
pub(super) struct QuestionTrack {
    pub(super) pending: HashMap<QuestionKey, Question>,
    changed: Arc<Notify>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Clock {
    Due(Instant),
    Paused(Duration),
    /// 子会话被手动停下，不再代答以免把它拉起来。
    Stopped,
    Answered,
}

#[derive(Debug, Clone, Copy)]
pub(super) struct Question {
    pub(super) clock: Clock,
    /// 已交给父会话，不再重复插入或唤醒。
    pub(super) delivered: bool,
    /// 插话结果不明后只等空闲唤醒。
    pub(super) may_steer: bool,
}

#[derive(Serialize, Deserialize)]
struct Saved {
    key: QuestionKey,
    delivered: bool,
    stopped: bool,
    due_at: Option<i64>,
    left_ms: Option<u64>,
}

fn millis(d: Duration) -> u64 {
    u64::try_from(d.as_millis()).unwrap_or(u64::MAX)
}

fn after(delay: Duration) -> Clock {
    let now = Instant::now();
    Clock::Due(now.checked_add(delay).unwrap_or(now))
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
                        .filter_map(|(key, item)| match item.clock {
                            Clock::Due(at) => Some((at, key)),
                            _ => None,
                        })
                        .min()
                        .map(|(at, key)| (key.clone(), at))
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
                c.expire_question(&key).await;
            }
        });
    }

    /// 到期：父会话在等用户则暂停，否则由 Hub 代答。
    async fn expire_question(&self, key: &QuestionKey) {
        let (child_id, request_id, created_at) = key;
        let parent_id = match self.sessions.get_session(child_id).await {
            Ok(child) => child.parent_id.filter(|_| !child.archived),
            Err(_) => None,
        };
        let Some(parent_id) = parent_id else {
            self.remove_question(child_id, request_id);
            return;
        };
        let lock = self.parent_wake_locks.get_or_create(&parent_id);
        {
            let _guard = lock.lock().await;
            if !matches!(
                self.question(key),
                Some(Question { clock: Clock::Due(at), .. }) if at <= Instant::now()
            ) {
                // 等锁期间已暂停、结束或改期。
            } else if self.sessions.waiting_for_user(&parent_id).await {
                self.pause_question(key, true).await;
            } else {
                match self
                    .sessions
                    .answer_question_as_hub(child_id, request_id, *created_at)
                    .await
                {
                    // 异步提问要等投递确认，期间保留记录，重启后未确认的会补发。
                    Ok(true) => {
                        self.update_question(key, |q| q.clock = Clock::Answered);
                        self.save_questions().await;
                    }
                    Ok(false) => self.remove_question(child_id, request_id),
                    Err(err @ (SessionError::Busy | SessionError::Storage(_))) => {
                        debug!(child_id, request_id, "代答子提问稍后重试: {err}");
                        self.update_question(key, |q| q.clock = after(ANSWER_RETRY));
                    }
                    Err(err) => {
                        warn!(child_id, request_id, "代答子提问失败: {err}");
                        self.update_question(key, |q| q.clock = after(ANSWER_TIMEOUT));
                    }
                }
            }
        }
        drop(lock);
        self.parent_wake_locks.prune(&parent_id);
    }

    pub(super) fn track_question(&self, key: &QuestionKey) -> Option<Question> {
        let mut q = lock_unpoisoned(&self.questions);
        if self.is_stopping() {
            return None;
        }
        if !q.pending.contains_key(key) {
            let elapsed = Duration::from_millis(now_ms().saturating_sub(key.2).max(0) as u64);
            q.pending.insert(
                key.clone(),
                Question {
                    clock: after(ANSWER_TIMEOUT.saturating_sub(elapsed)),
                    delivered: false,
                    may_steer: true,
                },
            );
            q.changed.notify_one();
        }
        q.pending.get(key).copied()
    }

    pub(super) fn has_undelivered_question(&self) -> bool {
        lock_unpoisoned(&self.questions)
            .pending
            .values()
            .any(|q| q.awaiting_delivery())
    }

    pub(super) fn question(&self, key: &QuestionKey) -> Option<Question> {
        lock_unpoisoned(&self.questions).pending.get(key).copied()
    }

    pub(super) fn update_question(&self, key: &QuestionKey, edit: impl FnOnce(&mut Question)) {
        let mut q = lock_unpoisoned(&self.questions);
        if let Some(item) = q.pending.get_mut(key) {
            edit(item);
        }
        q.changed.notify_one();
    }

    pub(super) async fn mark_delivered(&self, key: &QuestionKey) {
        self.update_question(key, |q| q.delivered = true);
        self.save_questions().await;
    }

    /// 父会话已回答：不再重复交给它。记录等 `QuestionResolved` 清除，投递失败仍会超时代答。
    pub(super) async fn mark_parent_answered(&self, child_id: &str, request_id: &str) {
        for key in self.snapshot_question_keys() {
            if key.0 == child_id && key.1 == request_id {
                self.mark_delivered(&key).await;
            }
        }
    }

    pub(super) async fn pause_question(&self, key: &QuestionKey, paused: bool) {
        let Some(item) = self.question(key) else {
            return;
        };
        let clock = match (item.clock, paused) {
            (Clock::Due(at), true) => Clock::Paused(at.saturating_duration_since(Instant::now())),
            (Clock::Paused(left), false) => after(left.max(RELAY_GRACE)),
            _ => return,
        };
        self.update_question(key, |q| q.clock = clock);
        self.save_questions().await;
    }

    /// 子会话被手动停下后，遗留的异步提问留在原处等人处理。
    pub(super) async fn stop_child_clocks(&self, child_id: &str) {
        if self.sessions.is_shutting_down() {
            return;
        }
        let pending = self
            .sessions
            .list_collab_pending_questions_for_child(child_id)
            .await;
        if pending.is_empty() {
            return;
        }
        for item in pending {
            let key = (item.child_id, item.request_id, item.created_at);
            self.track_question(&key);
            self.update_question(&key, |q| q.clock = Clock::Stopped);
        }
        self.save_questions().await;
    }

    /// 代答那一轮投递失败、提问仍在时重新计时。
    pub(super) async fn rearm_answered(&self, child_id: &str) {
        let mut hit = false;
        for key in self.snapshot_question_keys() {
            if key.0 == child_id
                && self
                    .question(&key)
                    .is_some_and(|q| q.clock == Clock::Answered)
            {
                self.update_question(&key, |q| q.clock = after(ANSWER_TIMEOUT));
                hit = true;
            }
        }
        if hit {
            self.save_questions().await;
        }
    }

    async fn save_questions(&self) {
        let _saving = self.question_saving.lock().await;
        let now = Instant::now();
        let saved: Vec<Saved> = lock_unpoisoned(&self.questions)
            .pending
            .iter()
            .map(|(key, item)| Saved {
                key: key.clone(),
                delivered: item.delivered,
                stopped: item.clock == Clock::Stopped,
                due_at: match item.clock {
                    Clock::Due(at) => Some(
                        now_ms().saturating_add(
                            i64::try_from(millis(at.saturating_duration_since(now)))
                                .unwrap_or(i64::MAX),
                        ),
                    ),
                    _ => None,
                },
                left_ms: match item.clock {
                    Clock::Paused(left) => Some(millis(left)),
                    _ => None,
                },
            })
            .collect();
        // 停机先置位再清表；取完快照再查，避免把清空后的表写回去。
        if self.is_stopping() {
            return;
        }
        let result = match serde_json::to_string(&saved) {
            Ok(json) => self.sessions.save_question_clocks(&json).await,
            Err(err) => {
                warn!("编码子提问计时失败: {err}");
                return;
            }
        };
        if let Err(err) = result {
            warn!("保存子提问计时失败: {err}");
        }
    }

    pub(super) async fn load_questions(&self) {
        let saved = match self.sessions.load_question_clocks().await {
            Ok(Some(json)) => serde_json::from_str::<Vec<Saved>>(&json).unwrap_or_else(|err| {
                warn!("子提问计时记录损坏，重新计时: {err}");
                Vec::new()
            }),
            Ok(None) => return,
            Err(err) => {
                warn!("读取子提问计时失败: {err}");
                return;
            }
        };
        let mut q = lock_unpoisoned(&self.questions);
        for item in saved {
            let clock = if item.stopped {
                Clock::Stopped
            } else if let Some(left) = item.left_ms {
                Clock::Paused(Duration::from_millis(left))
            } else {
                // 没有到期时间的是未确认送达的代答，立即重试。
                let left = item
                    .due_at
                    .map_or(0, |at| at.saturating_sub(now_ms()).max(0));
                after(Duration::from_millis(left as u64))
            };
            q.pending.insert(
                item.key,
                Question {
                    clock,
                    delivered: item.delivered,
                    may_steer: true,
                },
            );
        }
        q.changed.notify_one();
    }

    pub(super) fn clear_for_child(&self, child_id: &str) {
        self.clear_matching(|(cid, _, _)| cid == child_id);
    }

    /// 仅清理指定子会话已结束的提问。
    pub(super) async fn prune_for_child(&self, child_id: &str) {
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
        self.retain_questions(&prev_keys, &active);
    }

    pub(super) fn remove_question(&self, child_id: &str, request_id: &str) {
        self.clear_matching(|(cid, rid, _)| cid == child_id && rid == request_id);
    }

    pub(super) fn snapshot_question_keys(&self) -> HashSet<QuestionKey> {
        let q = lock_unpoisoned(&self.questions);
        q.pending.keys().cloned().collect()
    }

    pub(super) fn clear_all_question_keys(&self) {
        self.clear_matching(|_| true);
    }

    /// 广播滞后恢复时仅剔除「查询前已存在但当前不再活跃」的过期键（`prev_keys \ active`），
    /// 绝不误删查询期间并发新写入的提问键。
    pub(super) fn retain_questions(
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
