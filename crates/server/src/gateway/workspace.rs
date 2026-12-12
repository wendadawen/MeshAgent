//! 工作区 RPC 分发：将文件浏览、Git 视图、远程 PTY、进程树观测与宿主机浏览器实况路由至 `workspace` 底座。

use std::path::{Path, PathBuf};

use mesh_protocol::{Command, ErrorCode, ErrorPayload, Reply, RpcResult};

use crate::gateway::{AppState, auth_policy};
use crate::workspace::{external_files, proc_tree};

#[path = "workspace_files.rs"]
mod files;
use files::{read_workspace_file_chunk, read_workspace_file_scoped, set_workspace_file_shared};

fn ok(reply: Reply) -> RpcResult {
    RpcResult::Ok(Box::new(reply))
}

fn fail(error: impl Into<ErrorPayload>) -> RpcResult {
    RpcResult::Err(error.into())
}

/// 解析指定会话的工作区根目录（无项目会话与子会话共享对应主沙箱目录）。
async fn session_root_dir(
    state: &AppState,
    session_id: &str,
    require_active: bool,
) -> Result<PathBuf, ErrorPayload> {
    let session = state
        .sessions
        .get_session(session_id)
        .await
        .map_err(ErrorPayload::from)?;
    if require_active && session.archived {
        return Err(ErrorPayload::new(
            ErrorCode::InvalidInput,
            "已归档会话不支持启动终端或浏览器实况",
        ));
    }
    if let Some(cwd) = session.cwd.as_deref().filter(|s| !s.trim().is_empty()) {
        return Ok(PathBuf::from(cwd));
    }
    let owner_id = session.parent_id.as_deref().unwrap_or(&session.id);
    let dir = PathBuf::from(&state.meta.data_dir)
        .join("sessions")
        .join(owner_id)
        .join("workspace");
    if let Err(err) = tokio::fs::create_dir_all(&dir).await {
        return Err(ErrorPayload::new(
            ErrorCode::Workspace,
            format!("创建会话工作区目录失败: {err}"),
        ));
    }
    Ok(dir)
}

/// 解析会话对应的根会话归属 ID（父会话及其子会话共享同一标签归属）。
async fn session_owner_id(
    state: &AppState,
    session_id: Option<&str>,
) -> Result<Option<String>, ErrorPayload> {
    let Some(sid) = session_id.map(str::trim).filter(|s| !s.is_empty()) else {
        return Ok(None);
    };
    let session = state
        .sessions
        .get_session(sid)
        .await
        .map_err(ErrorPayload::from)?;
    Ok(Some(session.parent_id.unwrap_or(session.id)))
}

/// 统一释放指定会话关联的终端、CDP 投屏与托管后台任务资源；仅根会话归档时一并关闭共享浏览器标签页。
pub(crate) async fn cleanup_session_resources(state: &AppState, session_id: &str, is_root: bool) {
    state.terminals.close_for_session(session_id);
    state.web_preview.detach_for_session(session_id).await;
    if is_root {
        state.web_preview.close_tabs_for_owner(session_id).await;
    }
    state.bg_tasks.stop_for_session(session_id).await;
}

/// 分发全部工作区指令。
pub(crate) async fn dispatch(state: &AppState, is_admin: bool, command: Command) -> RpcResult {
    match command {
        Command::ListDirs { path } => {
            let listing = match state.fs.list_dirs(path.as_deref()).await {
                Ok(listing) => listing,
                Err(error) => return fail(error),
            };
            let allowed = if is_admin {
                Ok(())
            } else {
                auth_policy::authorize_write_project(state, Path::new(&listing.current))
            };
            let selection_error = match allowed {
                Err(error) => Some(error.detail),
                Ok(()) => state
                    .sessions
                    .validate_project_dir(&listing.current)
                    .await
                    .err()
                    .map(|error| ErrorPayload::from(error).detail),
            };
            ok(Reply::Dirs {
                current: listing.current,
                parent: listing.parent,
                entries: listing.entries,
                selection_error,
            })
        }
        Command::WorkspaceListFiles { session_id, path } => {
            let root = match session_root_dir(state, &session_id, false).await {
                Ok(dir) => dir,
                Err(err) => return fail(err),
            };
            match state.fs.list_files(&root, path.as_deref()).await {
                Ok(entries) => ok(Reply::WorkspaceFiles { entries }),
                Err(err) => fail(err),
            }
        }
        Command::WorkspaceReadFile { session_id, path } => {
            read_workspace_file_scoped(state, is_admin, &session_id, &path).await
        }
        Command::WorkspaceReadFileChunk {
            session_id,
            path,
            offset,
            revision,
        } => {
            read_workspace_file_chunk(
                state,
                is_admin,
                &session_id,
                &path,
                offset,
                revision.as_deref(),
            )
            .await
        }
        Command::WorkspaceSetFileShared {
            session_id,
            path,
            shared,
        } => set_workspace_file_shared(state, is_admin, &session_id, &path, shared).await,
        Command::WorkspaceSearchFiles {
            session_id,
            query,
            search_content,
        } => {
            let root = match session_root_dir(state, &session_id, false).await {
                Ok(dir) => dir,
                Err(err) => return fail(err),
            };
            match state.fs.search_files(&root, &query, search_content).await {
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
            let root = match session_root_dir(state, &session_id, false).await {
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
                    dirty_count: data.dirty_count,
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
            let root = match session_root_dir(state, &session_id, false).await {
                Ok(dir) => dir,
                Err(err) => return fail(err),
            };
            if let Some(raw_p) = path.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
                let rel = raw_p.trim_start_matches('/');
                let data_dir = Path::new(&state.meta.data_dir);
                let joined = root.join(rel);
                let check = tokio::fs::canonicalize(&joined).await.unwrap_or(joined);
                if external_files::is_sensitive_path(&check, data_dir) {
                    return fail(ErrorPayload::new(
                        ErrorCode::FileAccessDenied,
                        "禁止查看受保护的敏感凭据文件差异",
                    ));
                }
            }
            match state.git.git_diff(&root, path.as_deref(), staged).await {
                Ok((diff, truncated)) => ok(Reply::WorkspaceGitDiff { diff, truncated }),
                Err(err) => fail(err),
            }
        }
        Command::WorkspaceGitCommit { session_id, sha } => {
            let root = match session_root_dir(state, &session_id, false).await {
                Ok(dir) => dir,
                Err(err) => return fail(err),
            };
            match state.git.git_commit_detail(&root, &sha).await {
                Ok(detail) => ok(Reply::WorkspaceGitCommit(detail)),
                Err(err) => fail(err),
            }
        }
        Command::TerminalList { session_id } => ok(Reply::Terminals {
            terminals: state.terminals.list(&session_id),
        }),
        Command::TerminalCreate {
            session_id,
            cols,
            rows,
        } => {
            let root = match session_root_dir(state, &session_id, true).await {
                Ok(dir) => dir,
                Err(err) => return fail(err),
            };
            let mgr = state.terminals.clone();
            let res =
                tokio::task::spawn_blocking(move || mgr.create(&session_id, &root, cols, rows))
                    .await;
            match res {
                Ok(Ok(info)) => ok(Reply::Terminal(info)),
                Ok(Err(err)) => fail(err),
                Err(err) => fail(ErrorPayload::new(ErrorCode::Workspace, err.to_string())),
            }
        }
        Command::TerminalWrite {
            terminal_id,
            data_base64,
        } => {
            let mgr = state.terminals.clone();
            let res =
                tokio::task::spawn_blocking(move || mgr.write(&terminal_id, &data_base64)).await;
            match res {
                Ok(Ok(())) => ok(Reply::Ok),
                Ok(Err(err)) => fail(err),
                Err(err) => fail(ErrorPayload::new(ErrorCode::Workspace, err.to_string())),
            }
        }
        Command::TerminalResize {
            terminal_id,
            cols,
            rows,
        } => {
            let mgr = state.terminals.clone();
            let res =
                tokio::task::spawn_blocking(move || mgr.resize(&terminal_id, cols, rows)).await;
            match res {
                Ok(Ok(())) => ok(Reply::Ok),
                Ok(Err(err)) => fail(err),
                Err(err) => fail(ErrorPayload::new(ErrorCode::Workspace, err.to_string())),
            }
        }
        Command::TerminalClose { terminal_id } => match state.terminals.close(&terminal_id) {
            Ok(()) => ok(Reply::Ok),
            Err(err) => fail(err),
        },
        Command::TerminalSnapshot { terminal_id } => match state.terminals.snapshot(&terminal_id) {
            Ok((data_base64, exited, exit_code)) => ok(Reply::TerminalSnapshot {
                data_base64,
                exited,
                exit_code,
            }),
            Err(err) => fail(err),
        },
        Command::SessionProcessTree { session_id } => {
            if let Err(err) = state.sessions.get_session(&session_id).await {
                return fail(err);
            }
            let agent_pid = state.sessions.agent_pid(&session_id).await;
            let term_pids = state.terminals.pids_for_session(&session_id);
            let processes = proc_tree::list_session_processes(agent_pid, &term_pids).await;
            ok(Reply::SessionProcessTree { processes })
        }
        Command::KillSessionProcess { session_id, pid } => {
            if let Err(err) = state.sessions.get_session(&session_id).await {
                return fail(err);
            }
            let agent_pid = state.sessions.agent_pid(&session_id).await;
            let term_pids = state.terminals.pids_for_session(&session_id);
            match proc_tree::kill_session_child_process(agent_pid, &term_pids, pid).await {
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
            let owner = match session_owner_id(state, session_id.as_deref()).await {
                Ok(o) => o,
                Err(err) => return fail(err),
            };
            match state.web_preview.ensure_browser(owner.as_deref()).await {
                Ok(info) => ok(Reply::WebBrowser(info)),
                Err(err) => fail(err),
            }
        }
        Command::WebCdpTargets { port, session_id } => {
            let owner = match session_owner_id(state, session_id.as_deref()).await {
                Ok(o) => o,
                Err(err) => return fail(err),
            };
            match state.web_preview.cdp_targets(port, owner.as_deref()).await {
                Ok(targets) => ok(Reply::WebCdpTargets { targets }),
                Err(err) => fail(err),
            }
        }
        Command::WebCdpNewTab {
            port,
            url,
            session_id,
        } => {
            let owner = match session_owner_id(state, session_id.as_deref()).await {
                Ok(o) => o,
                Err(err) => return fail(err),
            };
            match state
                .web_preview
                .cdp_new_tab(port, url.as_deref(), owner.as_deref())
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
        Command::WebCdpAttach {
            session_id,
            tab_id,
            ws_url,
            max_width,
            max_height,
            device_scale_factor,
            mobile,
        } => {
            if let Err(err) = session_root_dir(state, &session_id, true).await {
                return fail(err);
            }
            let owner = match session_owner_id(state, Some(&session_id)).await {
                Ok(Some(o)) => o,
                Ok(None) => session_id.clone(),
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
                .cdp_attach(&session_id, &owner, &tab_id, &ws_url, viewport)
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
            state.web_preview.cdp_detach(&tab_id).await;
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
        Command::WebCdpExtractText {
            tab_id,
            selection_only,
        } => match state
            .web_preview
            .cdp_extract_text(&tab_id, selection_only)
            .await
        {
            Ok(text) => ok(Reply::WebCdpText { text }),
            Err(err) => fail(err),
        },
        Command::WebDownloadList { session_id } => {
            let owner = match session_owner_id(state, Some(&session_id)).await {
                Ok(Some(owner)) => owner,
                Ok(None) => return fail(ErrorCode::InvalidInput),
                Err(err) => return fail(err),
            };
            ok(Reply::WebDownloads {
                downloads: state.web_preview.list_web_downloads(&owner).await,
            })
        }
        Command::WebDownloadRead {
            session_id,
            download_id,
            offset,
            revision,
        } => {
            let owner = match session_owner_id(state, Some(&session_id)).await {
                Ok(Some(owner)) => owner,
                Ok(None) => return fail(ErrorCode::InvalidInput),
                Err(err) => return fail(err),
            };
            match state
                .web_preview
                .read_web_download(&owner, &download_id, offset, revision.as_deref())
                .await
            {
                Ok(chunk) => ok(Reply::FileChunk(chunk)),
                Err(err) => fail(err),
            }
        }
        Command::WebDownloadRemove {
            session_id,
            download_id,
        } => {
            let owner = match session_owner_id(state, Some(&session_id)).await {
                Ok(Some(owner)) => owner,
                Ok(None) => return fail(ErrorCode::InvalidInput),
                Err(err) => return fail(err),
            };
            match state
                .web_preview
                .remove_web_download(&owner, &download_id)
                .await
            {
                Ok(()) => ok(Reply::Ok),
                Err(err) => fail(err),
            }
        }
        _ => fail(ErrorPayload::new(ErrorCode::InvalidInput, "未知工作区指令")),
    }
}
