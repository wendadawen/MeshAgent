//! 子会话并发槽位调度与 FIFO 排队出队（原子占槽，杜绝 TOCTOU 超发与状态机撕裂）。

use std::collections::{HashMap, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Instant;

use mesh_protocol::{RosterRow, Session, SessionStatus};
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

/// 派发新子会话；在单一临界区内原子判定槽位并占位，满槽时自动排入 FIFO 队列。
pub(super) async fn spawn_or_queue_child(
    coord: &Arc<TeamCoordinator>,
    parent: &Session,
    row: &RosterRow,
    title: String,
    task: String,
    use_worktree: bool,
) -> Result<serde_json::Value, String> {
    let reserved_child_id = {
        let mut state = coord.state.lock().await;
        if state.running_count(&parent.id, &row.id) >= usize::from(row.count) {
            let queue_id = format!("q-{}", &Uuid::new_v4().to_string()[..8]);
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
            let position = state.queued_count(&parent.id, &row.id);
            return Ok(serde_json::json!({
                "status": "queued",
                "queue_id": queue_id,
                "row_id": row.id,
                "position": position,
                "message": "该编组行并发槽位已满，任务已排入队列，前序子会话完成后将自动启动"
            }));
        }
        let child_id = Uuid::new_v4().to_string();
        state.running_children.insert(
            child_id.clone(),
            RunningChild {
                parent_id: parent.id.clone(),
                row_id: row.id.clone(),
                last_output_at: Instant::now(),
                last_wake_at: None,
            },
        );
        child_id
    };

    let child = match launch_reserved_child(
        coord,
        parent,
        row,
        reserved_child_id.clone(),
        title,
        task,
        use_worktree,
    )
    .await
    {
        Ok(session) => session,
        Err(err) => {
            coord
                .state
                .lock()
                .await
                .running_children
                .remove(&reserved_child_id);
            drain_row_queue(coord, &parent.id, &row.id).await;
            return Err(err);
        }
    };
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

/// 向已有子会话续发消息（保留原上下文）；若该子会话正在运行或该行并发槽位已满则统一排入编组队列，
/// 避免直接写入 `LiveState.queue` 引发槽位提前释放与第二轮脱管。
pub(super) async fn send_or_queue_followup(
    coord: &Arc<TeamCoordinator>,
    parent: &Session,
    child: &Session,
    row: &RosterRow,
    message: String,
) -> Result<serde_json::Value, String> {
    let child_busy = matches!(
        child.status,
        SessionStatus::Running | SessionStatus::WaitingApproval
    );
    {
        let mut state = coord.state.lock().await;
        let already_running = child_busy || state.running_children.contains_key(&child.id);
        let full = state.running_count(&parent.id, &row.id) >= usize::from(row.count);
        if already_running || full {
            let queue_id = format!("q-{}", &Uuid::new_v4().to_string()[..8]);
            state.queued_tasks.push_back(QueuedChildTask {
                queue_id: queue_id.clone(),
                parent_id: parent.id.clone(),
                row_id: row.id.clone(),
                kind: ChildTaskKind::FollowUp {
                    child_id: child.id.clone(),
                    message,
                },
            });
            let position = state.queued_count(&parent.id, &row.id);
            return Ok(serde_json::json!({
                "status": "queued",
                "queue_id": queue_id,
                "child_id": child.id,
                "position": position,
                "message": if already_running {
                    "目标子会话正在执行当前轮次，续聊消息已排入队列，将在本轮完成后自动接续"
                } else {
                    "该编组行并发槽位已满，续聊消息已排入队列"
                }
            }));
        }
        state.running_children.insert(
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
        coord.state.lock().await.running_children.remove(&child.id);
        drain_row_queue(coord, &parent.id, &row.id).await;
        return Err(format!("向子会话发送续聊消息失败: {err}"));
    }
    Ok(serde_json::json!({
        "status": "sent",
        "child_id": child.id,
        "title": child.title
    }))
}

async fn launch_reserved_child(
    coord: &Arc<TeamCoordinator>,
    parent: &Session,
    row: &RosterRow,
    child_id: String,
    title: String,
    task: String,
    use_worktree: bool,
) -> Result<Session, String> {
    let mut cwd = parent.cwd.clone();
    let mut worktree_branch = None;
    let mut worktree_base_branch = None;
    let mut created_worktree: Option<(PathBuf, PathBuf, String)> = None;

    if use_worktree {
        let Some(parent_cwd) = parent.cwd.as_deref().filter(|s| !s.trim().is_empty()) else {
            return Err(
                "父会话没有项目目录，无法启用隔离 worktree；请传 use_worktree: false".into(),
            );
        };
        let parent_path = PathBuf::from(parent_cwd);
        let Some(repo_root) = coord
            .git
            .repo_root(&parent_path)
            .await
            .map_err(|err| err.to_string())?
        else {
            return Err(
                "父会话目录不是有效 Git 仓库，无法启用隔离 worktree；请传 use_worktree: false"
                    .into(),
            );
        };
        let short_parent: String = parent.id.chars().take(8).collect();
        let short_child: String = child_id.chars().take(8).collect();
        let branch = format!("mesh/{short_parent}-{short_child}");
        let wt_dir = worktree_dir_for(&coord.data_dir, &child_id);
        let handle = coord
            .git
            .create_worktree(&repo_root, &wt_dir, &branch)
            .await
            .map_err(|err| err.to_string())?;
        let child_cwd =
            resolve_worktree_subdir(&parent_path, &repo_root, &handle.worktree_dir).await;
        cwd = Some(child_cwd.to_string_lossy().into_owned());
        worktree_branch = Some(handle.branch.clone());
        worktree_base_branch = Some(handle.base_branch);
        created_worktree = Some((repo_root, wt_dir, handle.branch));
    }

    // 落盘前复核父会话仍未归档，防止与父会话归档级联竞态产生逃逸子会话。
    let latest_parent = coord
        .sessions
        .get_session(&parent.id)
        .await
        .map_err(|err| format!("父会话状态异常: {err}"))?;
    if latest_parent.archived {
        rollback_worktree(coord, created_worktree).await;
        return Err("父会话已归档，取消启动子会话".into());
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

    let permission = row.permission.unwrap_or(latest_parent.permission);
    let session = match coord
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
            context_tier: row.context_tier.clone(),
            cwd,
            worktree_branch,
            worktree_base_branch,
            permission,
        })
        .await
    {
        Ok(session) => session,
        Err(err) => {
            rollback_worktree(coord, created_worktree).await;
            return Err(format!("创建子会话失败: {err}"));
        }
    };

    if let Err(err) = coord
        .sessions
        .send_message(&child_id, &task, Vec::new(), false)
        .await
    {
        let _ = coord.sessions.stop_and_archive_session(&child_id).await;
        rollback_worktree(coord, created_worktree).await;
        return Err(format!("启动子会话首轮失败: {err}"));
    }
    Ok(session)
}

async fn resolve_worktree_subdir(
    parent_path: &Path,
    repo_root: &Path,
    worktree_dir: &Path,
) -> PathBuf {
    let parent_canon = tokio::fs::canonicalize(parent_path)
        .await
        .unwrap_or_else(|_| parent_path.to_path_buf());
    let root_canon = tokio::fs::canonicalize(repo_root)
        .await
        .unwrap_or_else(|_| repo_root.to_path_buf());
    if let Ok(rel) = parent_canon.strip_prefix(&root_canon)
        && !rel.as_os_str().is_empty()
    {
        let sub = worktree_dir.join(rel);
        if sub.is_dir() {
            return sub;
        }
    }
    worktree_dir.to_path_buf()
}

async fn rollback_worktree(
    coord: &Arc<TeamCoordinator>,
    created: Option<(PathBuf, PathBuf, String)>,
) {
    if let Some((repo_root, wt_dir, branch)) = created {
        let _ = coord
            .git
            .remove_worktree(&repo_root, &wt_dir, &branch, true)
            .await;
    }
}

/// 推演子会话隔离 worktree 磁盘目录：`~/.meshagent/sessions/<child_id>/worktree/`。
pub(super) fn worktree_dir_for(data_dir: &Path, child_id: &str) -> PathBuf {
    data_dir.join("sessions").join(child_id).join("worktree")
}

enum ReservedDequeued {
    Spawn {
        child_id: String,
        title: String,
        task: String,
        use_worktree: bool,
    },
    FollowUp {
        child_id: String,
        message: String,
    },
}

/// 释放某个编组行的并发槽位后，按 FIFO 顺序原子占位并启动下一项可运行的排队子任务。
pub(super) async fn drain_row_queue(coord: &Arc<TeamCoordinator>, parent_id: &str, row_id: &str) {
    let Ok(parent) = coord.sessions.get_session(parent_id).await else {
        return;
    };
    if parent.archived {
        return;
    }
    let Some(row) = parent.roster.rows.iter().find(|r| r.id == row_id).cloned() else {
        // 编组行已被删除时顺带清理该行孤儿排队任务。
        coord
            .state
            .lock()
            .await
            .queued_tasks
            .retain(|t| !(t.parent_id == parent_id && t.row_id == row_id));
        return;
    };
    loop {
        let next_reserved = {
            let mut state = coord.state.lock().await;
            if state.running_count(parent_id, row_id) >= usize::from(row.count) {
                None
            } else if let Some(pos) = state.queued_tasks.iter().position(|t| {
                if t.parent_id != parent_id || t.row_id != row_id {
                    return false;
                }
                match &t.kind {
                    ChildTaskKind::Spawn { .. } => true,
                    ChildTaskKind::FollowUp { child_id, .. } => {
                        !state.running_children.contains_key(child_id)
                    }
                }
            }) {
                let item = state.queued_tasks.remove(pos);
                item.map(|queued| match queued.kind {
                    ChildTaskKind::Spawn {
                        title,
                        task,
                        use_worktree,
                    } => {
                        let child_id = Uuid::new_v4().to_string();
                        state.running_children.insert(
                            child_id.clone(),
                            RunningChild {
                                parent_id: parent_id.to_owned(),
                                row_id: row_id.to_owned(),
                                last_output_at: Instant::now(),
                                last_wake_at: None,
                            },
                        );
                        ReservedDequeued::Spawn {
                            child_id,
                            title,
                            task,
                            use_worktree,
                        }
                    }
                    ChildTaskKind::FollowUp { child_id, message } => {
                        state.running_children.insert(
                            child_id.clone(),
                            RunningChild {
                                parent_id: parent_id.to_owned(),
                                row_id: row_id.to_owned(),
                                last_output_at: Instant::now(),
                                last_wake_at: None,
                            },
                        );
                        ReservedDequeued::FollowUp { child_id, message }
                    }
                })
            } else {
                None
            }
        };
        let Some(reserved) = next_reserved else {
            break;
        };
        match reserved {
            ReservedDequeued::Spawn {
                child_id,
                title,
                task,
                use_worktree,
            } => {
                if let Err(err) = launch_reserved_child(
                    coord,
                    &parent,
                    &row,
                    child_id.clone(),
                    title.clone(),
                    task,
                    use_worktree,
                )
                .await
                {
                    coord.state.lock().await.running_children.remove(&child_id);
                    warn!(parent_id, row_id, "排队子任务启动失败: {err}");
                    let _ = coord
                        .sessions
                        .send_system_message(
                            parent_id,
                            format!("[系统通知] 排队子任务「{title}」启动失败：{err}"),
                        )
                        .await;
                }
            }
            ReservedDequeued::FollowUp { child_id, message } => {
                let ok_to_send = coord
                    .sessions
                    .get_session(&child_id)
                    .await
                    .is_ok_and(|child| !child.archived);
                if !ok_to_send {
                    coord.state.lock().await.running_children.remove(&child_id);
                    continue;
                }
                if let Err(err) = coord
                    .sessions
                    .send_message(&child_id, &message, Vec::new(), false)
                    .await
                {
                    coord.state.lock().await.running_children.remove(&child_id);
                    warn!(parent_id, child_id, "排队续聊消息发送失败: {err}");
                    let _ = coord
                        .sessions
                        .send_system_message(
                            parent_id,
                            format!("[系统通知] 子会话 {child_id} 排队续聊启动失败：{err}"),
                        )
                        .await;
                }
            }
        }
    }
}
