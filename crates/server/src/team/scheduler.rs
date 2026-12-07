//! 子会话并发槽位调度与 FIFO 排队出队。

use std::collections::{HashMap, VecDeque};
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Instant;

use mesh_protocol::{RosterRow, Session};
use tracing::warn;
use uuid::Uuid;

use crate::sessions::CreateChildParams;
use crate::team::TeamCoordinator;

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
    pub last_output_at: Instant,
    pub last_wake_at: Option<Instant>,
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
    pub running_children: HashMap<String, RunningChild>,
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
}

/// 派发新子会话；若该行并发槽位已满则自动排入 FIFO 队列。
pub(super) async fn spawn_or_queue_child(
    coord: &Arc<TeamCoordinator>,
    parent: &Session,
    row: &RosterRow,
    title: String,
    task: String,
    use_worktree: bool,
) -> Result<serde_json::Value, String> {
    let should_queue = {
        let state = coord.state.lock().await;
        state.running_count(&parent.id, &row.id) >= usize::from(row.count)
    };
    if should_queue {
        let queue_id = format!("q-{}", &Uuid::new_v4().to_string()[..8]);
        let position = {
            let mut state = coord.state.lock().await;
            state.queued_tasks.push_back(QueuedChildTask {
                queue_id: queue_id.clone(),
                parent_id: parent.id.clone(),
                row_id: row.id.clone(),
                kind: ChildTaskKind::Spawn {
                    title,
                    task,
                    use_worktree,
                },
            });
            state.queued_count(&parent.id, &row.id)
        };
        return Ok(serde_json::json!({
            "status": "queued",
            "queue_id": queue_id,
            "row_id": row.id,
            "position": position,
            "message": "该编组行并发槽位已满，任务已排入队列，前序子会话完成后将自动启动"
        }));
    }
    let child = launch_new_child(coord, parent, row, title, task, use_worktree).await?;
    Ok(serde_json::json!({
        "status": "started",
        "child_id": child.id,
        "title": child.title,
        "row_id": row.id,
        "provider": child.provider,
        "model": child.model,
        "worktree_branch": child.worktree_branch,
        "cwd": child.cwd,
    }))
}

/// 向已有子会话续发消息（保留原上下文）；若子会话空闲且该行并发槽位已满则排入队列。
pub(super) async fn send_or_queue_followup(
    coord: &Arc<TeamCoordinator>,
    parent: &Session,
    child: &Session,
    row: &RosterRow,
    message: String,
) -> Result<serde_json::Value, String> {
    let (already_running, should_queue) = {
        let state = coord.state.lock().await;
        let running = state.running_children.contains_key(&child.id);
        let full = !running && state.running_count(&parent.id, &row.id) >= usize::from(row.count);
        (running, full)
    };
    if should_queue {
        let queue_id = format!("q-{}", &Uuid::new_v4().to_string()[..8]);
        let position = {
            let mut state = coord.state.lock().await;
            state.queued_tasks.push_back(QueuedChildTask {
                queue_id: queue_id.clone(),
                parent_id: parent.id.clone(),
                row_id: row.id.clone(),
                kind: ChildTaskKind::FollowUp {
                    child_id: child.id.clone(),
                    message,
                },
            });
            state.queued_count(&parent.id, &row.id)
        };
        return Ok(serde_json::json!({
            "status": "queued",
            "queue_id": queue_id,
            "child_id": child.id,
            "position": position
        }));
    }
    if !already_running {
        coord.state.lock().await.running_children.insert(
            child.id.clone(),
            RunningChild {
                parent_id: parent.id.clone(),
                row_id: row.id.clone(),
                last_output_at: Instant::now(),
                last_wake_at: None,
            },
        );
    }
    if let Err(err) = coord
        .sessions
        .send_message(&child.id, &message, Vec::new(), false)
        .await
    {
        if !already_running {
            coord.state.lock().await.running_children.remove(&child.id);
        }
        return Err(format!("向子会话发送续聊消息失败: {err}"));
    }
    Ok(serde_json::json!({
        "status": "sent",
        "child_id": child.id,
        "title": child.title
    }))
}

async fn launch_new_child(
    coord: &Arc<TeamCoordinator>,
    parent: &Session,
    row: &RosterRow,
    title: String,
    task: String,
    use_worktree: bool,
) -> Result<Session, String> {
    let child_id = Uuid::new_v4().to_string();
    let mut cwd = parent.cwd.clone();
    let mut worktree_branch = None;

    if use_worktree && let Some(parent_cwd) = parent.cwd.as_deref() {
        let parent_path = PathBuf::from(parent_cwd);
        if let Some(repo_root) = coord
            .git
            .repo_root(&parent_path)
            .await
            .map_err(|err| err.to_string())?
        {
            let short_parent: String = parent.id.chars().take(8).collect();
            let short_child: String = child_id.chars().take(8).collect();
            let branch = format!("mesh/{short_parent}-{short_child}");
            let wt_dir = worktree_dir_for(&coord.data_dir, &child_id);
            let handle = coord
                .git
                .create_worktree(&repo_root, &wt_dir, &branch)
                .await
                .map_err(|err| err.to_string())?;
            cwd = Some(handle.worktree_dir.to_string_lossy().into_owned());
            worktree_branch = Some(handle.branch);
        }
    }

    let child_title = if title.trim().is_empty() {
        task.split_whitespace()
            .collect::<Vec<_>>()
            .join(" ")
            .chars()
            .take(24)
            .collect()
    } else {
        title.trim().to_owned()
    };

    let permission = row.permission.unwrap_or(parent.permission);
    let session = coord
        .sessions
        .create_child_session(CreateChildParams {
            id: child_id.clone(),
            parent_id: parent.id.clone(),
            roster_row_id: row.id.clone(),
            title: child_title,
            provider: row.provider,
            model: row.model.clone(),
            effort: row.effort.clone(),
            fast: row.fast,
            thinking: row.thinking,
            cwd,
            worktree_branch: worktree_branch.clone(),
            permission,
        })
        .await
        .map_err(|err| format!("创建子会话失败: {err}"))?;

    coord.state.lock().await.running_children.insert(
        child_id.clone(),
        RunningChild {
            parent_id: parent.id.clone(),
            row_id: row.id.clone(),
            last_output_at: Instant::now(),
            last_wake_at: None,
        },
    );

    if let Err(err) = coord
        .sessions
        .send_message(&child_id, &task, Vec::new(), false)
        .await
    {
        coord.state.lock().await.running_children.remove(&child_id);
        return Err(format!("启动子会话首轮失败: {err}"));
    }
    Ok(session)
}

/// 推演子会话隔离 worktree 磁盘目录：`~/.meshagent/sessions/<child_id>/worktree/`。
pub(super) fn worktree_dir_for(data_dir: &std::path::Path, child_id: &str) -> PathBuf {
    data_dir.join("sessions").join(child_id).join("worktree")
}

/// 释放某个编组行的并发槽位后，按 FIFO 顺序出队并启动下一项排队子任务。
pub(super) async fn drain_row_queue(coord: &Arc<TeamCoordinator>, parent_id: &str, row_id: &str) {
    let Ok(parent) = coord.sessions.get_session(parent_id).await else {
        return;
    };
    if parent.archived {
        return;
    }
    let Some(row) = parent.roster.rows.iter().find(|r| r.id == row_id).cloned() else {
        return;
    };
    loop {
        let next_task = {
            let mut state = coord.state.lock().await;
            if state.running_count(parent_id, row_id) >= usize::from(row.count) {
                None
            } else if let Some(pos) = state
                .queued_tasks
                .iter()
                .position(|t| t.parent_id == parent_id && t.row_id == row_id)
            {
                state.queued_tasks.remove(pos)
            } else {
                None
            }
        };
        let Some(task) = next_task else {
            break;
        };
        match task.kind {
            ChildTaskKind::Spawn {
                title,
                task,
                use_worktree,
            } => {
                if let Err(err) =
                    launch_new_child(coord, &parent, &row, title, task, use_worktree).await
                {
                    warn!(parent_id, row_id, "排队子任务启动失败: {err}");
                }
            }
            ChildTaskKind::FollowUp { child_id, message } => {
                if let Ok(child) = coord.sessions.get_session(&child_id).await
                    && !child.archived
                {
                    let _ = send_or_queue_followup(coord, &parent, &child, &row, message).await;
                }
            }
        }
    }
}
