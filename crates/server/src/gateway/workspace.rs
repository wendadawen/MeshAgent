//! 工作区 RPC 分发：将文件浏览、Git 视图、进程树观测与宿主机浏览器实况路由至 `workspace` 底座。

use std::path::PathBuf;

use mesh_protocol::{Command, ErrorCode, ErrorPayload, Reply, RpcResult};

use crate::gateway::AppState;
use crate::gateway::router::{fail, ok};
use crate::workspace::proc_tree;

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

/// 解析会话对应的根会话归属 ID（父会话及其子会话共享同一标签归属，拒绝空会话或已归档会话）。
async fn session_owner_id(state: &AppState, session_id: &str) -> Result<String, ErrorPayload> {
    let sid = session_id.trim();
    if sid.is_empty() {
        return Err(ErrorPayload::new(
            ErrorCode::InvalidInput,
            "缺少网页标签归属会话",
        ));
    }
    let session = state
        .sessions
        .get_session(sid)
        .await
        .map_err(ErrorPayload::from)?;
    if session.archived {
        return Err(ErrorCode::SessionArchived.into());
    }
    Ok(session.parent_id.unwrap_or(session.id))
}

/// 根会话归档时统一释放其及直属子会话关联的共享浏览器标签、托管后台任务与 `bg-tokens` 凭据。
pub(super) async fn cleanup_if_archived(state: &AppState, session_id: &str, committed: bool) {
    // 子项级联或协作轮次收尾可能在父会话已提交后报错，以数据库为准。
    if !committed {
        match state.store.get_session(session_id).await {
            Ok(Some(session)) if session.archived => {}
            Err(err) => {
                tracing::warn!(session_id, %err, "核实归档提交状态失败");
                return;
            }
            _ => return,
        }
    }
    state.bg_mcp.revoke_session(session_id);
    tokio::join!(state.web_preview.close_tabs_for_owner(session_id), async {
        state.bg_tasks.stop_for_session(session_id).await;
        match state.store.list_child_sessions(session_id, true).await {
            Ok(children) => {
                for child in children {
                    state.bg_mcp.revoke_session(&child.id);
                    state.bg_tasks.stop_for_session(&child.id).await;
                }
            }
            Err(err) => tracing::warn!(session_id, %err, "归档后查询子会话资源失败"),
        }
    });
}

/// 分发全部工作区指令。
pub(crate) async fn dispatch(state: &AppState, conn_id: uuid::Uuid, command: Command) -> RpcResult {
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
        } => {
            let root = match session_root_dir(state, &session_id).await {
                Ok(dir) => dir,
                Err(err) => return fail(err),
            };
            match state.git.git_diff(&root, path.as_deref(), staged).await {
                Ok((diff, truncated)) => ok(Reply::WorkspaceGitDiff { diff, truncated }),
                Err(err) => fail(err),
            }
        }
        Command::WorkspaceGitCommit {
            session_id,
            sha,
            path,
        } => {
            let root = match session_root_dir(state, &session_id).await {
                Ok(dir) => dir,
                Err(err) => return fail(err),
            };
            match state
                .git
                .git_commit_detail(&root, &sha, path.as_deref())
                .await
            {
                Ok(detail) => ok(Reply::WorkspaceGitCommit(detail)),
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
        Command::WebBrowserEnsure { session_id } => {
            let owner = match session_owner_id(state, &session_id).await {
                Ok(o) => o,
                Err(err) => return fail(err),
            };
            match state.web_preview.ensure_browser(&owner).await {
                Ok(info) => ok(Reply::WebBrowser(info)),
                Err(err) => fail(err),
            }
        }
        Command::WebCdpTargets { port, session_id } => {
            let owner = match session_owner_id(state, &session_id).await {
                Ok(o) => o,
                Err(err) => return fail(err),
            };
            match state.web_preview.cdp_targets(port, &owner).await {
                Ok(targets) => ok(Reply::WebCdpTargets { targets }),
                Err(err) => fail(err),
            }
        }
        Command::WebCdpNewTab {
            port,
            url,
            session_id,
        } => {
            let owner = match session_owner_id(state, &session_id).await {
                Ok(o) => o,
                Err(err) => return fail(err),
            };
            match state
                .web_preview
                .cdp_new_tab(port, url.as_deref(), &owner)
                .await
            {
                Ok(target) => ok(Reply::WebCdpTarget(target)),
                Err(err) => fail(err),
            }
        }
        Command::WebCdpCloseTab { port, target_id } => {
            match state.web_preview.cdp_close_tab(port, &target_id).await {
                Ok(()) => ok(Reply::Ok),
                Err(err) => fail(err),
            }
        }
        Command::WebBrowserFocus {
            port,
            target_id,
            session_id,
            action,
        } => {
            let owner = match session_owner_id(state, &session_id).await {
                Ok(o) => o,
                Err(err) => return fail(err),
            };
            match state
                .web_preview
                .focus_browser_tab(port, &target_id, &owner, action)
                .await
            {
                Ok(()) => ok(Reply::Ok),
                Err(err) => fail(err),
            }
        }
        Command::WebCdpAttach {
            session_id,
            tab_id,
            ws_url,
            max_width,
            max_height,
            device_scale_factor,
            mobile,
        } => {
            let owner = match session_owner_id(state, &session_id).await {
                Ok(o) => o,
                Err(err) => return fail(err),
            };
            let viewport = crate::workspace::CdpViewport::from_request(
                max_width,
                max_height,
                device_scale_factor,
                mobile,
            );
            match state
                .web_preview
                .cdp_attach(conn_id, &session_id, &owner, &tab_id, &ws_url, viewport)
                .await
            {
                Ok(()) => ok(Reply::Ok),
                Err(err) => fail(err),
            }
        }
        Command::WebCdpResize {
            tab_id,
            width,
            height,
            device_scale_factor,
            mobile,
        } => {
            let viewport = crate::workspace::CdpViewport::from_request(
                width,
                height,
                device_scale_factor,
                mobile,
            );
            match state.web_preview.cdp_resize(&tab_id, viewport).await {
                Ok(()) => ok(Reply::Ok),
                Err(err) => fail(err),
            }
        }
        Command::WebCdpDetach { tab_id } => {
            state
                .web_preview
                .cdp_detach_for_conn(conn_id, &tab_id)
                .await;
            ok(Reply::Ok)
        }
        Command::WebCdpInput { tab_id, input } => {
            match state.web_preview.cdp_input(&tab_id, input).await {
                Ok(()) => ok(Reply::Ok),
                Err(err) => fail(err),
            }
        }
        Command::WebCdpNavigate { tab_id, action } => {
            match state.web_preview.cdp_navigate(&tab_id, action).await {
                Ok(()) => ok(Reply::Ok),
                Err(err) => fail(err),
            }
        }
        Command::WebCdpExtractSelection { tab_id } => {
            match state.web_preview.cdp_extract_selection(&tab_id).await {
                Ok(text) => ok(Reply::WebCdpText { text }),
                Err(err) => fail(err),
            }
        }
        _ => fail(ErrorPayload::new(ErrorCode::InvalidInput, "未知工作区指令")),
    }
}
