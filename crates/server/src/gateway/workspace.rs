//! 统一工作区 RPC 分发：文件浏览、Git 视图、Worktree 管理、进程树观测与托管后台任务。

use std::path::{Path, PathBuf};

use mesh_protocol::{Command, ErrorCode, ErrorPayload, Reply, RpcResult};

use crate::gateway::AppState;
use crate::gateway::router::{fail, ok};
use crate::workspace::{proc_tree, worktree};

#[path = "workspace_files.rs"]
mod files;
use files::{read_workspace_file_chunk, read_workspace_file_scoped};

/// 解析指定会话的工作区根目录（无项目会话与子会话共享主会话沙箱目录，复用会话层唯一真源）。
async fn session_root_dir(state: &AppState, session_id: &str) -> Result<PathBuf, ErrorPayload> {
    state
        .sessions
        .session_working_dir(session_id)
        .await
        .map_err(ErrorPayload::from)
}

async fn active_session_cwds(state: &AppState) -> Result<Vec<String>, ErrorPayload> {
    let sessions = state
        .sessions
        .list_sessions(false, None)
        .await
        .map_err(ErrorPayload::from)?;
    Ok(sessions.into_iter().filter_map(|s| s.cwd).collect())
}

/// 回收单个归档子会话的后台凭据、后台任务与网页预览推流（绝不触碰父会话的 `web_proxy` 与 worktree）。
pub(crate) async fn cleanup_child_resources(
    bg_mcp: &crate::workspace::BgMcpServer,
    bg_tasks: &crate::workspace::BackgroundTaskManager,
    web_preview: &crate::workspace::WebPreviewManager,
    child_id: &str,
) {
    bg_mcp.revoke_session(child_id);
    bg_tasks.stop_for_session(child_id).await;
    web_preview.detach_for_session(child_id).await;
}

/// 取消归档收尾：无论整体是否部分报错，均按当前已落盘状态恢复未归档父会话与全部未归档子会话的后台任务闸门。
pub(super) async fn reopen_if_active(state: &AppState, session_id: &str) {
    match state.sessions.get_stored_session(session_id).await {
        Ok(Some(session)) if !session.archived => state.bg_tasks.reopen_session(session_id),
        Ok(_) => {}
        Err(err) => tracing::warn!(session_id, %err, "核实取消归档提交状态失败"),
    }
    match state.sessions.list_child_sessions(session_id, false).await {
        Ok(children) => {
            for child in children {
                state.bg_tasks.reopen_session(&child.id);
            }
        }
        Err(err) => tracing::warn!(session_id, %err, "取消归档后查询活跃子会话失败"),
    }
}

/// 根会话归档时释放托管后台任务、凭据、CDP 代理归属、在途网页推流与干净的受管 Worktree。
pub(super) async fn cleanup_if_archived(state: &AppState, session_id: &str) {
    let archived_session = match state.sessions.get_stored_session(session_id).await {
        Ok(Some(session)) if session.archived => session,
        Ok(_) => return,
        Err(err) => {
            tracing::warn!(session_id, %err, "核实归档提交状态失败");
            return;
        }
    };
    state.bg_mcp.revoke_session(session_id);
    if let Some(proxy) = &state.web_proxy {
        proxy.revoke_owner(session_id);
    }
    tokio::join!(state.web_preview.detach_for_session(session_id), async {
        state.bg_tasks.stop_for_session(session_id).await;
        match state.sessions.list_child_sessions(session_id, true).await {
            Ok(children) => {
                for child in children {
                    cleanup_child_resources(
                        &state.bg_mcp,
                        &state.bg_tasks,
                        &state.web_preview,
                        &child.id,
                    )
                    .await;
                }
            }
            Err(err) => tracing::warn!(session_id, %err, "归档后查询子会话资源失败"),
        }
    });
    if archived_session.parent_id.is_none()
        && let Some(cwd) = archived_session
            .cwd
            .as_deref()
            .filter(|s| !s.trim().is_empty())
    {
        match active_session_cwds(state).await {
            Ok(active_cwds) => {
                match worktree::cleanup_archived_worktree(Path::new(cwd), &active_cwds).await {
                    Ok((true, _)) => {
                        tracing::info!(session_id, cwd, "已安全回收归档会话的受管 Worktree")
                    }
                    Ok((false, _)) => {}
                    Err(err) => {
                        tracing::warn!(session_id, cwd, "回收归档会话受管 Worktree 失败: {err}")
                    }
                }
            }
            Err(err) => {
                tracing::warn!(session_id, cwd, %err, "查询活跃会话工作目录失败，中止归档 Worktree 回收");
            }
        }
    }
}

/// 分发全部工作区指令（目录、文件、Git、Worktree、进程树与后台任务）。
pub(crate) async fn dispatch(state: &AppState, command: Command) -> RpcResult {
    match command {
        Command::ListDirs { path } => {
            let listing = match state.fs.list_dirs(path.as_deref()).await {
                Ok(listing) => listing,
                Err(error) => return fail(error),
            };
            let selection_error = state
                .sessions
                .validate_project_dir(&listing.current)
                .await
                .err()
                .map(|error| ErrorPayload::from(error).detail);
            ok(Reply::Dirs {
                current: listing.current,
                parent: listing.parent,
                entries: listing.entries,
                selection_error,
            })
        }
        Command::WorkspaceListFiles { session_id, path } => {
            let root = match session_root_dir(state, &session_id).await {
                Ok(dir) => dir,
                Err(err) => return fail(err),
            };
            match state.fs.list_files(&root, path.as_deref()).await {
                Ok(entries) => ok(Reply::WorkspaceFiles { entries }),
                Err(err) => fail(err),
            }
        }
        Command::WorkspaceReadFile { session_id, path } => {
            read_workspace_file_scoped(state, &session_id, &path).await
        }
        Command::WorkspaceReadFileChunk {
            session_id,
            path,
            offset,
            revision,
        } => {
            read_workspace_file_chunk(state, &session_id, &path, offset, revision.as_deref()).await
        }
        Command::WorkspaceSearchFiles { session_id, query } => {
            let root = match session_root_dir(state, &session_id).await {
                Ok(dir) => dir,
                Err(err) => return fail(err),
            };
            match state.fs.search_files(&root, &query).await {
                Ok(matches) => ok(Reply::WorkspaceSearch { matches }),
                Err(err) => fail(err),
            }
        }
        Command::WorkspaceGitGraph {
            session_id,
            limit,
            branch,
            search,
        } => {
            let root = match session_root_dir(state, &session_id).await {
                Ok(dir) => dir,
                Err(err) => return fail(err),
            };
            match state
                .git
                .git_graph(
                    &root,
                    limit.unwrap_or(80),
                    branch.as_deref(),
                    search.as_deref(),
                )
                .await
            {
                Ok(data) => ok(Reply::WorkspaceGitGraph {
                    current_branch: data.current_branch,
                    dirty_files: data.dirty_files,
                    dirty_dirs: data.dirty_dirs,
                    repo_root: data.repo_root,
                    branches: data.branches,
                    commits: data.commits,
                }),
                Err(err) => fail(err),
            }
        }
        Command::WorkspaceGitDiff {
            session_id,
            path,
            staged,
            ignore_whitespace,
        } => {
            let root = match session_root_dir(state, &session_id).await {
                Ok(dir) => dir,
                Err(err) => return fail(err),
            };
            match state
                .git
                .git_diff(&root, path.as_deref(), staged, ignore_whitespace)
                .await
            {
                Ok((diff, truncated)) => ok(Reply::WorkspaceGitDiff { diff, truncated }),
                Err(err) => fail(err),
            }
        }
        Command::WorkspaceGitCommit {
            session_id,
            sha,
            path,
            ignore_whitespace,
        } => {
            let root = match session_root_dir(state, &session_id).await {
                Ok(dir) => dir,
                Err(err) => return fail(err),
            };
            match state
                .git
                .git_commit_detail(&root, &sha, path.as_deref(), ignore_whitespace)
                .await
            {
                Ok(detail) => ok(Reply::WorkspaceGitCommit(detail)),
                Err(err) => fail(err),
            }
        }
        Command::WorkspaceGitBranchDiff {
            session_id,
            base_ref,
            path,
            ignore_whitespace,
        } => {
            let root = match session_root_dir(state, &session_id).await {
                Ok(dir) => dir,
                Err(err) => return fail(err),
            };
            match state
                .git
                .git_branch_diff(
                    &root,
                    base_ref.as_deref(),
                    path.as_deref(),
                    ignore_whitespace,
                )
                .await
            {
                Ok(detail) => ok(Reply::WorkspaceGitBranchDiff(detail)),
                Err(err) => fail(err),
            }
        }
        Command::WorkspaceWorktreeList { session_id } => {
            let root = match session_root_dir(state, &session_id).await {
                Ok(dir) => dir,
                Err(err) => return fail(err),
            };
            let cwds = match active_session_cwds(state).await {
                Ok(cwds) => cwds,
                Err(err) => return fail(err),
            };
            match state.git.list_worktrees(&root, &cwds).await {
                Ok(worktrees) => ok(Reply::WorkspaceWorktrees { worktrees }),
                Err(err) => fail(err),
            }
        }
        Command::WorkspaceWorktreeCreate {
            session_id,
            branch_name,
            base_ref,
            bind_session,
        } => {
            if bind_session {
                let session = match state.sessions.get_session(&session_id).await {
                    Ok(s) => s,
                    Err(err) => return fail(err),
                };
                if session.archived {
                    return fail(ErrorCode::SessionArchived);
                }
                if session.parent_id.is_some() {
                    return fail(ErrorPayload::new(
                        ErrorCode::InvalidInput,
                        "子会话不能单独绑定隔离 Worktree",
                    ));
                }
                if matches!(
                    session.status,
                    mesh_protocol::SessionStatus::Running
                        | mesh_protocol::SessionStatus::WaitingApproval
                ) {
                    return fail(ErrorPayload::new(
                        ErrorCode::SessionBusy,
                        "会话运行中暂不能切换工作目录，请等待当前轮次结束",
                    ));
                }
            }
            let root = match session_root_dir(state, &session_id).await {
                Ok(dir) => dir,
                Err(err) => return fail(err),
            };
            let mut info = match state
                .git
                .create_worktree(&root, branch_name.as_deref(), base_ref.as_deref())
                .await
            {
                Ok(info) => info,
                Err(err) => return fail(err),
            };
            if bind_session {
                if let Err(err) = state
                    .sessions
                    .set_session_cwd(&session_id, info.path.clone())
                    .await
                {
                    if let Err(rollback_err) =
                        state.git.remove_worktree(&root, &info.path, &[]).await
                    {
                        tracing::warn!(
                            path = %info.path,
                            "绑定 Worktree 失败后回滚删除失败: {rollback_err}"
                        );
                    }
                    return fail(err);
                }
                info.active_sessions = info.active_sessions.saturating_add(1);
            }
            ok(Reply::WorkspaceWorktreeCreated(info))
        }
        Command::WorkspaceWorktreeRemove { session_id, path } => {
            let root = match session_root_dir(state, &session_id).await {
                Ok(dir) => dir,
                Err(err) => return fail(err),
            };
            let cwds = match active_session_cwds(state).await {
                Ok(cwds) => cwds,
                Err(err) => return fail(err),
            };
            match state.git.remove_worktree(&root, &path, &cwds).await {
                Ok((removed, reason)) => ok(Reply::WorkspaceWorktreeRemoved { removed, reason }),
                Err(err) => fail(err),
            }
        }
        Command::WorkspaceWorktreePrune { session_id } => {
            let root = match session_root_dir(state, &session_id).await {
                Ok(dir) => dir,
                Err(err) => return fail(err),
            };
            let cwds = match active_session_cwds(state).await {
                Ok(cwds) => cwds,
                Err(err) => return fail(err),
            };
            match state.git.prune_worktrees(&root, &cwds).await {
                Ok((removed, skipped)) => ok(Reply::WorkspaceWorktreePruned { removed, skipped }),
                Err(err) => fail(err),
            }
        }
        Command::SessionProcessTree { session_id } => {
            if let Err(err) = state.sessions.get_session(&session_id).await {
                return fail(err);
            }
            let agent_pid = state.sessions.agent_pid(&session_id).await;
            let processes = proc_tree::list_session_processes(agent_pid).await;
            ok(Reply::SessionProcessTree { processes })
        }
        Command::KillSessionProcess { session_id, pid } => {
            if let Err(err) = state.sessions.get_session(&session_id).await {
                return fail(err);
            }
            let agent_pid = state.sessions.agent_pid(&session_id).await;
            match proc_tree::kill_session_child_process(agent_pid, pid).await {
                Ok(()) => ok(Reply::Ok),
                Err(err) => fail(err),
            }
        }
        Command::BgTaskList { session_id } => {
            if let Err(err) = state.sessions.get_session(&session_id).await {
                return fail(err);
            }
            let tasks = state.bg_tasks.list(&session_id).await;
            ok(Reply::BgTasks { tasks })
        }
        Command::BgTaskLog {
            session_id,
            task_id,
        } => {
            if let Err(err) = state.sessions.get_session(&session_id).await {
                return fail(err);
            }
            match state.bg_tasks.read_log(&session_id, &task_id, 16_384).await {
                Ok((log, truncated)) => ok(Reply::BgTaskLog {
                    task_id,
                    log,
                    truncated,
                }),
                Err(err) => fail(err),
            }
        }
        Command::BgTaskStop {
            session_id,
            task_id,
        } => {
            if let Err(err) = state.sessions.get_session(&session_id).await {
                return fail(err);
            }
            match state.bg_tasks.stop(&session_id, &task_id).await {
                Ok(_) => ok(Reply::Ok),
                Err(err) => fail(err),
            }
        }
        _ => fail(ErrorPayload::new(ErrorCode::InvalidInput, "未知工作区指令")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use mesh_protocol::{PermissionMode, ProviderKind, Session, SessionStatus};

    fn test_session(id: &str, parent_id: Option<&str>, archived: bool) -> Session {
        Session {
            id: id.into(),
            title: id.into(),
            provider: ProviderKind::Mock,
            model: "mock-fast".into(),
            effort: None,
            fast: false,
            thinking: false,
            context_tier: None,
            agent_models: Default::default(),
            cwd: None,
            permission: PermissionMode::Auto,
            status: SessionStatus::Idle,
            external_id: None,
            parent_id: parent_id.map(str::to_owned),
            archived,
            unread: false,
            pinned_at: None,
            context_used: None,
            context_limit: 0,
            auto_compact_threshold: None,
            process_alive: false,
            created_at: 1,
            updated_at: 1,
        }
    }

    #[tokio::test]
    async fn reopen_if_active_restores_parent_and_unarchived_children_only() {
        let (_dir, state) = crate::gateway::tests::test_app_state().await.unwrap();
        let parent = test_session("p-reopen", None, false);
        let child_ok = test_session("c-ok", Some("p-reopen"), false);
        let child_still_archived = test_session("c-arch", Some("p-reopen"), true);
        for s in [&parent, &child_ok, &child_still_archived] {
            state.store.save_session(s).await.unwrap();
            state.bg_tasks.stop_for_session(&s.id).await;
            assert!(state.bg_tasks.is_session_closed(&s.id));
        }

        reopen_if_active(&state, "p-reopen").await;
        assert!(!state.bg_tasks.is_session_closed("p-reopen"));
        assert!(!state.bg_tasks.is_session_closed("c-ok"));
        assert!(state.bg_tasks.is_session_closed("c-arch"));
    }

    #[tokio::test]
    async fn concurrent_archive_unarchive_never_leaves_active_session_closed() {
        let (_dir, state) = crate::gateway::tests::test_app_state().await.unwrap();
        let parent = crate::gateway::tests::new_test_session(&state).await;
        let child = crate::gateway::tests::new_test_child(&state, &parent.id).await;
        state
            .store
            .append_event(
                Some(&child.id),
                mesh_protocol::Event::UserMessage {
                    text: "child history".into(),
                    images: Vec::new(),
                },
            )
            .await
            .unwrap();

        // 并发交替发起多组归档与解档任务，全部按 session_id 原子串行，状态与 bg_tasks 闸门必须始终一致。
        let mut handles = Vec::new();
        for i in 0..8 {
            handles.push(crate::gateway::router::spawn_archive(
                state.clone(),
                parent.id.clone(),
                i % 2 == 0,
            ));
        }
        for h in handles {
            let _ = h.await.unwrap();
        }
        let stored = state.store.get_session(&parent.id).await.unwrap().unwrap();
        assert_eq!(
            state.bg_tasks.is_session_closed(&parent.id),
            stored.archived
        );
        assert_eq!(state.bg_tasks.is_session_closed(&child.id), stored.archived);

        // 最终解档后，父子会话均可正常调度后台定时任务，且 cleanup_if_archived 绝不误封活跃会话。
        let _ = crate::gateway::router::spawn_archive(state.clone(), parent.id.clone(), false)
            .await
            .unwrap();
        cleanup_if_archived(&state, &parent.id).await;
        assert!(
            state
                .bg_tasks
                .schedule_timer(&parent.id, None, 60, "parent-ok".into())
                .await
                .is_ok()
        );
        assert!(
            state
                .bg_tasks
                .schedule_timer(&child.id, None, 60, "child-ok".into())
                .await
                .is_ok()
        );
    }
}
