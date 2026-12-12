//! 总控调度内存状态：父会话派发轮次、用户直聊轮次、编组排队与待裁决升级表。

use std::collections::{HashMap, HashSet, VecDeque};
use std::time::Instant;

use mesh_protocol::SessionStatus;

#[derive(Debug, Clone)]
pub(super) enum ChildTaskKind {
    Spawn {
        title: String,
        task: String,
        use_worktree: bool,
    },
    FollowUp {
        child_id: String,
        message: String,
    },
}

#[derive(Debug, Clone)]
pub(super) struct QueuedChildTask {
    pub queue_id: String,
    pub parent_id: String,
    pub row_id: String,
    pub kind: ChildTaskKind,
}

#[derive(Debug, Clone)]
pub(super) struct RunningChild {
    pub parent_id: String,
    pub row_id: String,
    /// 预留给本次父派发的唯一精确轮次号；仅精确匹配的事件才会消费或更新本条目。
    pub turn_id: String,
    /// 收到与 `turn_id` 精确匹配的 `TurnStarted` 后置为 `true`。
    pub started: bool,
    pub last_output_at: Instant,
    pub last_wake_at: Option<Instant>,
}

impl RunningChild {
    pub(super) fn new(parent_id: String, row_id: String, turn_id: String) -> Self {
        Self {
            parent_id,
            row_id,
            turn_id,
            started: false,
            last_output_at: Instant::now(),
            last_wake_at: None,
        }
    }
}

#[derive(Debug, Clone)]
pub(super) struct PendingEscalation {
    pub child_id: String,
    pub parent_id: String,
    pub kind: &'static str,
    pub summary: String,
}

#[derive(Default)]
pub(super) struct TeamState {
    pub queued_tasks: VecDeque<QueuedChildTask>,
    /// 仅记录父会话通过总控工具派发的运行中子会话轮次（完工需唤醒父会话、受看门狗与审批路由管理）。
    pub running_children: HashMap<String, RunningChild>,
    /// 非父会话派发的活跃轮次（`session_id -> turn_id`），用于识别用户直接续聊子会话：
    /// 不触发父会话完工唤醒与看门狗，但让父续聊排队并在该轮结束后接续。
    pub direct_turns: HashMap<String, String>,
    pub pending_escalations: HashMap<String, PendingEscalation>,
}

impl TeamState {
    pub(super) fn running_count(&self, parent_id: &str, row_id: &str) -> usize {
        self.running_children
            .values()
            .filter(|c| c.parent_id == parent_id && c.row_id == row_id)
            .count()
    }

    pub(super) fn queued_count(&self, parent_id: &str, row_id: &str) -> usize {
        self.queued_tasks
            .iter()
            .filter(|t| t.parent_id == parent_id && t.row_id == row_id)
            .count()
    }

    pub(super) fn is_child_busy(&self, child_id: &str) -> bool {
        self.running_children.contains_key(child_id) || self.direct_turns.contains_key(child_id)
    }

    pub(super) fn queued_followup_rows(&self, child_id: &str) -> Vec<(String, String)> {
        let mut rows = Vec::new();
        for task in &self.queued_tasks {
            if matches!(&task.kind, ChildTaskKind::FollowUp { child_id: cid, .. } if cid == child_id)
            {
                let key = (task.parent_id.clone(), task.row_id.clone());
                if !rows.contains(&key) {
                    rows.push(key);
                }
            }
        }
        rows
    }

    pub(super) fn next_runnable_pos(
        &self,
        parent_id: &str,
        row_id: &str,
        skipped_children: &HashSet<String>,
    ) -> Option<usize> {
        self.queued_tasks.iter().position(|t| {
            if t.parent_id != parent_id || t.row_id != row_id {
                return false;
            }
            match &t.kind {
                ChildTaskKind::Spawn { .. } => true,
                ChildTaskKind::FollowUp { child_id, .. } => {
                    !self.is_child_busy(child_id) && !skipped_children.contains(child_id)
                }
            }
        })
    }

    pub(super) fn reserve_parent_turn(
        &mut self,
        parent_id: &str,
        row_id: &str,
        child_id: &str,
    ) -> uuid::Uuid {
        let turn_id = uuid::Uuid::new_v4();
        self.running_children.insert(
            child_id.to_owned(),
            RunningChild::new(parent_id.to_owned(), row_id.to_owned(), turn_id.to_string()),
        );
        turn_id
    }

    pub(super) fn push_queued_task(
        &mut self,
        parent_id: &str,
        row_id: &str,
        kind: ChildTaskKind,
        push_front: bool,
    ) -> (String, usize) {
        let queue_id = format!("q-{}", &uuid::Uuid::new_v4().to_string()[..8]);
        let task = QueuedChildTask {
            queue_id: queue_id.clone(),
            parent_id: parent_id.to_owned(),
            row_id: row_id.to_owned(),
            kind,
        };
        if push_front {
            self.queued_tasks.push_front(task);
        } else {
            self.queued_tasks.push_back(task);
        }
        (queue_id, self.queued_count(parent_id, row_id))
    }

    pub(super) fn release_reservation(&mut self, child_id: &str, turn_id: &str) -> bool {
        if self
            .running_children
            .get(child_id)
            .is_some_and(|entry| entry.turn_id == turn_id)
        {
            self.running_children.remove(child_id);
            true
        } else {
            false
        }
    }

    pub(super) fn drop_followups_for_child(&mut self, child_id: &str) {
        self.queued_tasks.retain(|t| match &t.kind {
            ChildTaskKind::FollowUp { child_id: cid, .. } => cid != child_id,
            ChildTaskKind::Spawn { .. } => true,
        });
    }
}

pub(super) fn is_session_busy(status: SessionStatus) -> bool {
    matches!(
        status,
        SessionStatus::Running | SessionStatus::WaitingApproval
    )
}
