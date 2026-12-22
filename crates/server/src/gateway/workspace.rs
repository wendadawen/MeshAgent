//! 统一工作区 RPC 分发：文件浏览、Git 视图、进程树观测与托管后台任务。

use std::path::PathBuf;

use mesh_protocol::{Command, ErrorCode, ErrorPayload, Reply};

use crate::gateway::AppState;
use crate::workspace::{GitDiffQuery, proc_tree};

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

/// 回收单个归档子会话的后台凭据、后台任务与网页预览推流（绝不触碰父会话的 `web_proxy`）。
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

/// 根会话归档时释放托管后台任务、凭据、CDP 代理归属与在途网页推流。
pub(super) async fn cleanup_if_archived(state: &AppState, session_id: &str) {
    match state.sessions.get_stored_session(session_id).await {
        Ok(Some(session)) if session.archived => {}
        Ok(_) => return,
        Err(err) => {
            tracing::warn!(session_id, %err, "核实归档提交状态失败");
            return;
        }
    }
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
}

/// 分发全部工作区指令（目录、文件、Git、Worktree、进程树与后台任务）。
pub(crate) async fn dispatch(state: &AppState, command: Command) -> Result<Reply, ErrorPayload> {
    match command {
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
        Command::ListDirs { path } => {
            let listing = state.fs.list_dirs(path.as_deref()).await?;
            let selection_error = state
                .sessions
                .validate_project_dir(&listing.current)
                .await
                .err()
                .map(|error| ErrorPayload::from(error).detail);
            Ok(Reply::Dirs {
                current: listing.current,
                parent: listing.parent,
                entries: listing.entries,
                selection_error,
            })
        }
        Command::WorkspaceListFiles { session_id, path } => {
            let root = session_root_dir(state, &session_id).await?;
            let entries = state.fs.list_files(&root, path.as_deref()).await?;
            Ok(Reply::WorkspaceFiles { entries })
        }
        Command::WorkspaceSearchFiles { session_id, query } => {
            let root = session_root_dir(state, &session_id).await?;
            let matches = state.fs.search_files(&root, &query).await?;
            Ok(Reply::WorkspaceSearch { matches })
        }
        Command::WorkspaceGitGraph {
            session_id,
            limit,
            branch,
            search,
        } => {
            let root = session_root_dir(state, &session_id).await?;
            let data = state
                .git
                .git_graph(
                    &root,
                    limit.unwrap_or(80),
                    branch.as_deref(),
                    search.as_deref(),
                )
                .await?;
            Ok(Reply::WorkspaceGitGraph {
                current_branch: data.current_branch,
                repo_prefix: data.repo_prefix,
                dirty_files: data.dirty_files,
                dirty_dirs: data.dirty_dirs,
                branches: data.branches,
                commits: data.commits,
            })
        }
        Command::WorkspaceGitDiff {
            session_id,
            path,
            scope,
            path_in_repo,
            base_sha,
            head_sha,
            ignore_whitespace,
        } => {
            let root = session_root_dir(state, &session_id).await?;
            let res = state
                .git
                .git_diff(
                    &root,
                    GitDiffQuery {
                        path: path.as_deref(),
                        scope,
                        path_in_repo,
                        base_sha: base_sha.as_deref(),
                        head_sha: head_sha.as_deref(),
                        ignore_whitespace,
                    },
                )
                .await?;
            Ok(Reply::WorkspaceGitDiff {
                diff: res.diff,
                truncated: res.truncated,
                source: res.source,
                has_unstaged: res.has_unstaged,
                has_staged: res.has_staged,
                commit: res.commit,
            })
        }
        Command::WorkspaceGitCommit {
            session_id,
            sha,
            path,
            ignore_whitespace,
        } => {
            let root = session_root_dir(state, &session_id).await?;
            let detail = state
                .git
                .git_commit_detail(&root, &sha, path.as_deref(), ignore_whitespace)
                .await?;
            Ok(Reply::WorkspaceGitCommit(detail))
        }
        Command::WorkspaceGitBranchDiff {
            session_id,
            base_ref,
            path,
            ignore_whitespace,
        } => {
            let root = session_root_dir(state, &session_id).await?;
            let detail = state
                .git
                .git_branch_diff(
                    &root,
                    base_ref.as_deref(),
                    path.as_deref(),
                    ignore_whitespace,
                )
                .await?;
            Ok(Reply::WorkspaceGitBranchDiff(detail))
        }
        Command::SessionProcessTree { session_id } => {
            state.sessions.get_session(&session_id).await?;
            let agent_pid = state.sessions.agent_pid(&session_id).await;
            let processes = proc_tree::list_session_processes(agent_pid).await;
            Ok(Reply::SessionProcessTree { processes })
        }
        Command::KillSessionProcess { session_id, pid } => {
            state.sessions.get_session(&session_id).await?;
            let agent_pid = state.sessions.agent_pid(&session_id).await;
            proc_tree::kill_session_child_process(agent_pid, pid).await?;
            Ok(Reply::Ok)
        }
        Command::BgTaskList { session_id } => {
            state.sessions.get_session(&session_id).await?;
            let tasks = state.bg_tasks.list(&session_id).await;
            Ok(Reply::BgTasks { tasks })
        }
        Command::BgTaskLog {
            session_id,
            task_id,
        } => {
            state.sessions.get_session(&session_id).await?;
            let (log, truncated) = state
                .bg_tasks
                .read_log(&session_id, &task_id, 16_384)
                .await?;
            Ok(Reply::BgTaskLog {
                task_id,
                log,
                truncated,
            })
        }
        Command::BgTaskStop {
            session_id,
            task_id,
        } => {
            state.sessions.get_session(&session_id).await?;
            state.bg_tasks.stop(&session_id, &task_id).await?;
            Ok(Reply::Ok)
        }
        _ => Err(ErrorPayload::new(ErrorCode::InvalidInput, "未知工作区指令")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::gateway::tests::{seed_session, test_app_state};
    use mesh_protocol::PermissionMode;

    #[tokio::test]
    async fn reopen_if_active_restores_parent_and_unarchived_children_only() {
        let (_dir, state) = test_app_state().await.unwrap();
        let parent = seed_session("p-reopen", None, PermissionMode::Auto, false);
        let child_ok = seed_session("c-ok", Some("p-reopen"), PermissionMode::Auto, false);
        let child_still_archived =
            seed_session("c-arch", Some("p-reopen"), PermissionMode::Auto, true);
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
