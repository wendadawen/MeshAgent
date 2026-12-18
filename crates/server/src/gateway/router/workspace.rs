//! 工作区 Git / Worktree / 文件路由：从 `router.rs` 与 `gateway/workspace.rs` 拆分，保持单文件清晰精简。

use std::path::PathBuf;

use mesh_protocol::{Command, ErrorCode, ErrorPayload, Reply, RpcResult};

use super::{fail, ok};
use crate::gateway::AppState;

async fn session_root_dir(state: &AppState, session_id: &str) -> Result<PathBuf, ErrorPayload> {
    state
        .sessions
        .session_working_dir(session_id)
        .await
        .map_err(ErrorPayload::from)
}

async fn active_session_cwds(state: &AppState) -> Vec<String> {
    state
        .sessions
        .list_sessions(false, None)
        .await
        .unwrap_or_default()
        .into_iter()
        .filter_map(|s| s.cwd)
        .collect()
}

/// 若指令属于工作区 Git / 分支总改动 / Worktree 管理则直接处理，否则原样交回后续路由。
pub(super) async fn dispatch_if_git_or_worktree(
    state: &AppState,
    command: Command,
) -> Result<RpcResult, Box<Command>> {
    match command {
        Command::WorkspaceGitGraph {
            session_id,
            limit,
            branch,
            search,
        } => {
            let root = match session_root_dir(state, &session_id).await {
                Ok(dir) => dir,
                Err(err) => return Ok(fail(err)),
            };
            let res = state
                .git
                .git_graph(
                    &root,
                    limit.unwrap_or(80),
                    branch.as_deref(),
                    search.as_deref(),
                )
                .await;
            Ok(match res {
                Ok(data) => ok(Reply::WorkspaceGitGraph {
                    current_branch: data.current_branch,
                    dirty_files: data.dirty_files,
                    dirty_dirs: data.dirty_dirs,
                    repo_root: data.repo_root,
                    branches: data.branches,
                    commits: data.commits,
                }),
                Err(err) => fail(err),
            })
        }
        Command::WorkspaceGitDiff {
            session_id,
            path,
            staged,
            ignore_whitespace,
        } => {
            let root = match session_root_dir(state, &session_id).await {
                Ok(dir) => dir,
                Err(err) => return Ok(fail(err)),
            };
            Ok(
                match state
                    .git
                    .git_diff(&root, path.as_deref(), staged, ignore_whitespace)
                    .await
                {
                    Ok((diff, truncated)) => ok(Reply::WorkspaceGitDiff { diff, truncated }),
                    Err(err) => fail(err),
                },
            )
        }
        Command::WorkspaceGitCommit {
            session_id,
            sha,
            path,
            ignore_whitespace,
        } => {
            let root = match session_root_dir(state, &session_id).await {
                Ok(dir) => dir,
                Err(err) => return Ok(fail(err)),
            };
            Ok(
                match state
                    .git
                    .git_commit_detail(&root, &sha, path.as_deref(), ignore_whitespace)
                    .await
                {
                    Ok(detail) => ok(Reply::WorkspaceGitCommit(detail)),
                    Err(err) => fail(err),
                },
            )
        }
        Command::WorkspaceGitBranchDiff {
            session_id,
            base_ref,
            path,
            ignore_whitespace,
        } => {
            let root = match session_root_dir(state, &session_id).await {
                Ok(dir) => dir,
                Err(err) => return Ok(fail(err)),
            };
            Ok(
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
                },
            )
        }
        Command::WorkspaceWorktreeList { session_id } => {
            let root = match session_root_dir(state, &session_id).await {
                Ok(dir) => dir,
                Err(err) => return Ok(fail(err)),
            };
            let cwds = active_session_cwds(state).await;
            Ok(match state.git.list_worktrees(&root, &cwds).await {
                Ok(worktrees) => ok(Reply::WorkspaceWorktrees { worktrees }),
                Err(err) => fail(err),
            })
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
                    Err(err) => return Ok(fail(err)),
                };
                if session.archived {
                    return Ok(fail(ErrorCode::SessionArchived));
                }
                if session.parent_id.is_some() {
                    return Ok(fail(ErrorPayload::new(
                        ErrorCode::InvalidInput,
                        "子会话不能单独绑定隔离 Worktree",
                    )));
                }
                if matches!(
                    session.status,
                    mesh_protocol::SessionStatus::Running
                        | mesh_protocol::SessionStatus::WaitingApproval
                ) {
                    return Ok(fail(ErrorPayload::new(
                        ErrorCode::SessionBusy,
                        "会话运行中暂不能切换工作目录，请等待当前轮次结束",
                    )));
                }
            }
            let root = match session_root_dir(state, &session_id).await {
                Ok(dir) => dir,
                Err(err) => return Ok(fail(err)),
            };
            let mut info = match state
                .git
                .create_worktree(&root, branch_name.as_deref(), base_ref.as_deref())
                .await
            {
                Ok(info) => info,
                Err(err) => return Ok(fail(err)),
            };
            if bind_session {
                if let Err(err) = state
                    .sessions
                    .set_session_cwd(&session_id, info.path.clone())
                    .await
                {
                    return Ok(fail(err));
                }
                info.active_sessions = info.active_sessions.saturating_add(1);
            }
            Ok(ok(Reply::WorkspaceWorktreeCreated(info)))
        }
        Command::WorkspaceWorktreeRemove { session_id, path } => {
            let root = match session_root_dir(state, &session_id).await {
                Ok(dir) => dir,
                Err(err) => return Ok(fail(err)),
            };
            let cwds = active_session_cwds(state).await;
            Ok(match state.git.remove_worktree(&root, &path, &cwds).await {
                Ok((removed, reason)) => ok(Reply::WorkspaceWorktreeRemoved { removed, reason }),
                Err(err) => fail(err),
            })
        }
        Command::WorkspaceWorktreePrune { session_id } => {
            let root = match session_root_dir(state, &session_id).await {
                Ok(dir) => dir,
                Err(err) => return Ok(fail(err)),
            };
            let cwds = active_session_cwds(state).await;
            Ok(match state.git.prune_worktrees(&root, &cwds).await {
                Ok((removed, skipped)) => ok(Reply::WorkspaceWorktreePruned { removed, skipped }),
                Err(err) => fail(err),
            })
        }
        other => Err(Box::new(other)),
    }
}

/// 分发从 `router.rs` 下沉的外部 MCP 配置与服务日志读取指令。
pub(super) async fn dispatch_misc(state: &AppState, command: Command) -> RpcResult {
    match command {
        Command::ListExternalMcps => list_external_mcps_reply(state).await,
        Command::SaveExternalMcp { server } => {
            let normalized = match crate::gateway::mcp::validate_and_normalize_mcp(server) {
                Ok(item) => item,
                Err(error) => return fail(error),
            };
            if let Err(error) = state.store.save_external_mcp(&normalized).await {
                return fail(error);
            }
            after_mcp_change(state).await
        }
        Command::DeleteExternalMcp { name } => {
            let trimmed = name.trim();
            match state.store.delete_external_mcp(trimmed).await {
                Ok(true) => {}
                Ok(false) => {
                    return fail(ErrorPayload::new(
                        ErrorCode::NotFound,
                        format!("外部 MCP 不存在: {trimmed}"),
                    ));
                }
                Err(error) => return fail(error),
            }
            after_mcp_change(state).await
        }
        Command::ReadServerLog { tail_lines } => {
            let dir = PathBuf::from(&state.meta.data_dir);
            let lines = tail_lines.unwrap_or(400);
            match tokio::task::spawn_blocking(move || {
                crate::logging::read_server_log_tail(&dir, lines)
            })
            .await
            {
                Ok(Ok((path, content, truncated, size_bytes))) => ok(Reply::ServerLog {
                    path,
                    content,
                    truncated,
                    size_bytes,
                }),
                Ok(Err(err)) => fail(ErrorPayload::new(ErrorCode::Workspace, err)),
                Err(err) => fail(ErrorPayload::new(ErrorCode::Workspace, err.to_string())),
            }
        }
        _ => fail(ErrorPayload::new(ErrorCode::InvalidInput, "未知指令")),
    }
}

async fn list_external_mcps_reply(state: &AppState) -> RpcResult {
    match state.store.list_external_mcps().await {
        Ok(servers) => ok(Reply::ExternalMcps { servers }),
        Err(error) => fail(error),
    }
}

async fn after_mcp_change(state: &AppState) -> RpcResult {
    state.sessions.mark_all_mcp_dirty().await;
    super::notify_hub(state, mesh_protocol::HubScope::Mcps).await;
    list_external_mcps_reply(state).await
}
