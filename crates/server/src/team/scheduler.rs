//! 子会话并发槽位调度与 FIFO 排队出队（原子预留唯一 `turn_id`，杜绝 TOCTOU 超发与用户轮混用）。

use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use mesh_protocol::{RosterRow, Session};
use tracing::warn;
use uuid::Uuid;

use crate::sessions::{CreateChildParams, SessionError};
use crate::team::TeamCoordinator;
use crate::team::state::{ChildTaskKind, is_session_busy};

pub(super) enum InitialDispatch {
    Started(Session),
    /// 子会话刚落盘即被用户直聊占用：不归档、不打断用户轮，改入协作队列待本轮完成后接续。
    Busy {
        session: Session,
        task: String,
    },
}

/// 派发新子会话；在单一临界区内原子判定槽位并预留唯一 `turn_id`，满槽时自动排入 FIFO 队列。
pub(super) async fn spawn_or_queue_child(
    coord: &Arc<TeamCoordinator>,
    parent: &Session,
    row: &RosterRow,
    title: String,
    task: String,
    use_worktree: bool,
) -> Result<serde_json::Value, String> {
    let (reserved_child_id, turn_id) = {
        let mut state = coord.state.lock().await;
        if state.running_count(&parent.id, &row.id) >= usize::from(row.count) {
            let (queue_id, position) = state.push_queued_task(
                &parent.id,
                &row.id,
                ChildTaskKind::Spawn {
                    title,
                    task,
                    use_worktree,
                },
                false,
            );
            return Ok(serde_json::json!({
                "status": "queued",
                "queue_id": queue_id,
                "row_id": row.id,
                "position": position,
                "message": "该编组行并发槽位已满，任务已排入队列，前序子会话完成后将自动启动"
            }));
        }
        let child_id = Uuid::new_v4().to_string();
        let turn_id = state.reserve_parent_turn(&parent.id, &row.id, &child_id);
        (child_id, turn_id)
    };

    let turn_id_str = turn_id.to_string();
    match launch_reserved_child(
        coord,
        parent,
        row,
        reserved_child_id.clone(),
        turn_id,
        title,
        task,
        use_worktree,
    )
    .await
    {
        Ok(InitialDispatch::Started(child)) => Ok(serde_json::json!({
            "status": "started",
            "child_id": child.id,
            "title": child.title,
            "row_id": row.id,
            "provider": child.provider,
            "model": child.model,
            "worktree_branch": child.worktree_branch,
            "cwd": child.cwd,
        })),
        Ok(InitialDispatch::Busy { session, task }) => {
            let (queue_id, position, child_now_idle) = requeue_busy_followup(
                coord,
                &parent.id,
                &row.id,
                &session.id,
                &turn_id_str,
                task,
                false,
            )
            .await;
            if child_now_idle {
                drain_row_queue(coord, &parent.id, &row.id).await;
            }
            Ok(serde_json::json!({
                "status": "queued",
                "queue_id": queue_id,
                "child_id": session.id,
                "title": session.title,
                "row_id": row.id,
                "position": position,
                "message": "子会话刚创建即有用户轮次执行中，首轮任务已排入协作队列，将在本轮完成后自动接续"
            }))
        }
        Err(err) => {
            coord
                .state
                .lock()
                .await
                .release_reservation(&reserved_child_id, &turn_id_str);
            drain_row_queue(coord, &parent.id, &row.id).await;
            Err(err)
        }
    }
}

/// 向已有子会话续发消息（保留原上下文）；子会话正忙或满槽时仅走协作队列，不写入用户队列。
pub(super) async fn send_or_queue_followup(
    coord: &Arc<TeamCoordinator>,
    parent: &Session,
    child: &Session,
    row: &RosterRow,
    message: String,
) -> Result<serde_json::Value, String> {
    let child_busy = is_session_busy(child.status);
    let turn_id = {
        let mut state = coord.state.lock().await;
        let already_running = child_busy || state.is_child_busy(&child.id);
        let full = state.running_count(&parent.id, &row.id) >= usize::from(row.count);
        if already_running || full {
            let (queue_id, position) = state.push_queued_task(
                &parent.id,
                &row.id,
                ChildTaskKind::FollowUp {
                    child_id: child.id.clone(),
                    message,
                },
                false,
            );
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
        state.reserve_parent_turn(&parent.id, &row.id, &child.id)
    };

    let turn_id_str = turn_id.to_string();
    match coord
        .sessions
        .dispatch_child_turn(&parent.id, &child.id, turn_id, &message)
        .await
    {
        Ok(()) => Ok(serde_json::json!({
            "status": "sent",
            "child_id": child.id,
            "title": child.title
        })),
        Err(SessionError::Busy) => {
            let (queue_id, position, child_now_idle) = requeue_busy_followup(
                coord,
                &parent.id,
                &row.id,
                &child.id,
                &turn_id_str,
                message,
                false,
            )
            .await;
            if child_now_idle {
                drain_row_queue(coord, &parent.id, &row.id).await;
            }
            Ok(serde_json::json!({
                "status": "queued",
                "queue_id": queue_id,
                "child_id": child.id,
                "position": position,
                "message": "目标子会话正在执行当前轮次，续聊消息已排入队列，将在本轮完成后自动接续"
            }))
        }
        Err(err) => {
            coord
                .state
                .lock()
                .await
                .release_reservation(&child.id, &turn_id_str);
            drain_row_queue(coord, &parent.id, &row.id).await;
            Err(format!("向子会话发送续聊消息失败: {err}"))
        }
    }
}

#[allow(clippy::too_many_arguments)]
async fn launch_reserved_child(
    coord: &Arc<TeamCoordinator>,
    parent: &Session,
    row: &RosterRow,
    child_id: String,
    turn_id: Uuid,
    title: String,
    task: String,
    use_worktree: bool,
) -> Result<InitialDispatch, String> {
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
        let wt_dir = coord.sessions.child_worktree_dir(&child_id);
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
            id: child_id,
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

    dispatch_initial_child_turn(coord, &parent.id, session, turn_id, task).await
}

/// 新建子会话落盘后发起首轮父派工：若恰被用户直聊占用则保留子会话和用户轮，不归档不打断。
pub(super) async fn dispatch_initial_child_turn(
    coord: &Arc<TeamCoordinator>,
    parent_id: &str,
    session: Session,
    turn_id: Uuid,
    task: String,
) -> Result<InitialDispatch, String> {
    match coord
        .sessions
        .dispatch_child_turn(parent_id, &session.id, turn_id, &task)
        .await
    {
        Ok(()) => Ok(InitialDispatch::Started(session)),
        Err(SessionError::Busy) => Ok(InitialDispatch::Busy { session, task }),
        Err(SessionError::Archived) => Err("启动子会话首轮失败: 会话已归档".into()),
        Err(err) => {
            // 子会话已落盘，归档会保留快照分支；不能再按未创建成功的目录回滚。
            if let Err(archive_error) = coord
                .sessions
                .archive_managed_child(&session, coord.git.as_ref())
                .await
            {
                return Err(format!("启动子会话首轮失败: {err}；{archive_error}"));
            }
            Err(format!("启动子会话首轮失败: {err}"))
        }
    }
}

/// 派工遇 `Busy` 时释放预留、改入协作队列，并检查用户轮是否已恰好收尾以防排队悬停。
pub(super) async fn requeue_busy_followup(
    coord: &Arc<TeamCoordinator>,
    parent_id: &str,
    row_id: &str,
    child_id: &str,
    turn_id: &str,
    message: String,
    push_front: bool,
) -> (String, usize, bool) {
    let (queue_id, position) = {
        let mut state = coord.state.lock().await;
        state.release_reservation(child_id, turn_id);
        state.push_queued_task(
            parent_id,
            row_id,
            ChildTaskKind::FollowUp {
                child_id: child_id.to_owned(),
                message,
            },
            push_front,
        )
    };
    let child_now_idle = coord
        .sessions
        .get_session(child_id)
        .await
        .is_ok_and(|child| !child.archived && !is_session_busy(child.status));
    if child_now_idle {
        coord.state.lock().await.direct_turns.remove(child_id);
    }
    (queue_id, position, child_now_idle)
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

enum ReservedDequeued {
    Spawn {
        child_id: String,
        turn_id: Uuid,
        title: String,
        task: String,
        use_worktree: bool,
    },
    FollowUp {
        child_id: String,
        turn_id: Uuid,
        message: String,
    },
}

/// 释放某个编组行的并发槽位后，按 FIFO 顺序原子预留唯一 `turn_id` 并启动下一项可运行的排队子任务。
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
    let mut skipped_children: HashSet<String> = HashSet::new();
    loop {
        let next_reserved = {
            let mut state = coord.state.lock().await;
            if state.running_count(parent_id, row_id) >= usize::from(row.count) {
                None
            } else if let Some(pos) = state.next_runnable_pos(parent_id, row_id, &skipped_children)
            {
                state
                    .queued_tasks
                    .remove(pos)
                    .map(|queued| match queued.kind {
                        ChildTaskKind::Spawn {
                            title,
                            task,
                            use_worktree,
                        } => {
                            let child_id = Uuid::new_v4().to_string();
                            let turn_id = state.reserve_parent_turn(parent_id, row_id, &child_id);
                            ReservedDequeued::Spawn {
                                child_id,
                                turn_id,
                                title,
                                task,
                                use_worktree,
                            }
                        }
                        ChildTaskKind::FollowUp { child_id, message } => {
                            let turn_id = state.reserve_parent_turn(parent_id, row_id, &child_id);
                            ReservedDequeued::FollowUp {
                                child_id,
                                turn_id,
                                message,
                            }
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
                turn_id,
                title,
                task,
                use_worktree,
            } => {
                let turn_id_str = turn_id.to_string();
                match launch_reserved_child(
                    coord,
                    &parent,
                    &row,
                    child_id.clone(),
                    turn_id,
                    title.clone(),
                    task,
                    use_worktree,
                )
                .await
                {
                    Ok(InitialDispatch::Started(_)) => {}
                    Ok(InitialDispatch::Busy { session, task }) => {
                        let (_, _, child_now_idle) = requeue_busy_followup(
                            coord,
                            parent_id,
                            row_id,
                            &session.id,
                            &turn_id_str,
                            task,
                            true,
                        )
                        .await;
                        if !child_now_idle {
                            skipped_children.insert(session.id);
                        }
                    }
                    Err(err) => {
                        coord
                            .state
                            .lock()
                            .await
                            .release_reservation(&child_id, &turn_id_str);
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
            }
            ReservedDequeued::FollowUp {
                child_id,
                turn_id,
                message,
            } => {
                let turn_id_str = turn_id.to_string();
                match coord
                    .sessions
                    .dispatch_child_turn(parent_id, &child_id, turn_id, &message)
                    .await
                {
                    Ok(()) => {}
                    Err(SessionError::Busy) => {
                        let (_, _, child_now_idle) = requeue_busy_followup(
                            coord,
                            parent_id,
                            row_id,
                            &child_id,
                            &turn_id_str,
                            message,
                            true,
                        )
                        .await;
                        if !child_now_idle {
                            skipped_children.insert(child_id);
                        }
                    }
                    Err(SessionError::Archived | SessionError::NotFound(_)) => {
                        let mut state = coord.state.lock().await;
                        state.release_reservation(&child_id, &turn_id_str);
                        state.drop_followups_for_child(&child_id);
                    }
                    Err(err) => {
                        coord
                            .state
                            .lock()
                            .await
                            .release_reservation(&child_id, &turn_id_str);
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
}
