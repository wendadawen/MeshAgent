//! 工作区 RPC 分发：将文件浏览、Git 视图、远程 PTY、进程树观测与宿主机浏览器实况路由至 `workspace` 底座。

use std::path::{Path, PathBuf};

use mesh_protocol::{Command, ErrorCode, ErrorPayload, Event, Reply, RpcResult};

use crate::gateway::AppState;
use crate::workspace::{external_files, proc_tree};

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
        _ => fail(ErrorPayload::new(ErrorCode::InvalidInput, "未知工作区指令")),
    }
}

/// 统一处理工作区文件与受控项目外文件只读预览：
/// 1. 相对路径统一先去首尾空白再做规范化与越界/敏感凭据硬拦截（失败即拒，绝不放行）；
/// 2. 绝对/主目录路径：先过敏感凭据硬黑名单，再依次放行「项目内 / Agent 产物目录 / 本会话提及文件（非管理员仅采信真实工具记录）」。
async fn read_workspace_file_scoped(
    state: &AppState,
    is_admin: bool,
    session_id: &str,
    path: &str,
) -> RpcResult {
    let root = match session_root_dir(state, session_id, false).await {
        Ok(dir) => dir,
        Err(err) => return fail(err),
    };
    let data_dir = Path::new(&state.meta.data_dir);
    let trimmed = path.trim();
    if !external_files::is_absolute_path_str(trimmed) {
        let rel = trimmed.trim_start_matches('/');
        if rel.is_empty() {
            return fail(ErrorPayload::new(
                ErrorCode::InvalidInput,
                "文件路径不能为空",
            ));
        }
        if Path::new(rel).components().any(|c| {
            matches!(
                c,
                std::path::Component::ParentDir
                    | std::path::Component::RootDir
                    | std::path::Component::Prefix(_)
            )
        }) {
            return fail(ErrorPayload::new(
                ErrorCode::InvalidInput,
                format!("禁止越界访问路径: {rel}"),
            ));
        }
        let Ok(canon_root) = tokio::fs::canonicalize(&root).await else {
            return fail(ErrorPayload::new(ErrorCode::NotFound, "工作目录不存在"));
        };
        let canon = match tokio::fs::canonicalize(canon_root.join(rel)).await {
            Ok(p) => p,
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
                return fail(ErrorPayload::new(ErrorCode::NotFound, rel));
            }
            Err(err) => {
                return fail(ErrorPayload::new(ErrorCode::InvalidInput, err.to_string()));
            }
        };
        if !canon.starts_with(&canon_root) {
            return fail(ErrorPayload::new(
                ErrorCode::InvalidInput,
                format!("路径超出项目根目录范围: {rel}"),
            ));
        }
        if external_files::is_sensitive_path(&canon, data_dir) {
            return fail(ErrorPayload::new(
                ErrorCode::FileAccessDenied,
                "禁止预览受保护的敏感凭据路径",
            ));
        }
        return match state.fs.read_file(&root, rel).await {
            Ok(file) => ok(Reply::WorkspaceFile(file)),
            Err(err) => fail(err),
        };
    }

    let expanded = match external_files::expand_tilde_path(trimmed) {
        Ok(p) => p,
        Err(err) => return fail(err),
    };
    if external_files::is_sensitive_path(&expanded, data_dir) {
        return fail(ErrorPayload::new(
            ErrorCode::FileAccessDenied,
            if trimmed.to_ascii_lowercase().ends_with(".canvas.tsx") {
                "画布位于受保护的编辑器内部目录，请让生成画布的 Agent 将单个画布文件导出到当前项目目录后预览"
            } else {
                "禁止预览受保护的敏感凭据路径"
            },
        ));
    }
    let canon = match tokio::fs::canonicalize(&expanded).await {
        Ok(p) => p,
        Err(_) => {
            return fail(ErrorPayload::new(
                ErrorCode::FileAccessDenied,
                "仅允许预览当前项目目录、Agent 报告目录或本会话中提及的文件",
            ));
        }
    };
    if external_files::is_sensitive_path(&canon, data_dir) {
        return fail(ErrorPayload::new(
            ErrorCode::FileAccessDenied,
            "禁止预览受保护的敏感凭据路径",
        ));
    }
    if let Ok(canon_root) = tokio::fs::canonicalize(&root).await
        && let Ok(rel) = canon.strip_prefix(&canon_root)
    {
        let rel_str = rel.to_string_lossy().replace('\\', "/");
        return match state.fs.read_file(&root, &rel_str).await {
            Ok(file) => ok(Reply::WorkspaceFile(file)),
            Err(err) => fail(err),
        };
    }

    // 非管理员仅允许访问工作区内文件或受控 Agent 产物目录，严禁借免审工具/文本提及越狱读取宿主机任意文件。
    let allowed = if external_files::is_agent_artifact_path(&canon) {
        true
    } else if is_admin {
        let texts = collect_agent_mentioned_texts(state, session_id).await;
        external_files::is_path_mentioned_in_texts(&canon, trimmed, &texts)
    } else {
        false
    };
    if !allowed {
        return fail(ErrorPayload::new(
            ErrorCode::FileAccessDenied,
            "仅允许预览当前项目目录、Agent 报告目录或本会话中提及的文件",
        ));
    }
    match state.fs.read_external_file(&canon).await {
        Ok(file) => ok(Reply::WorkspaceFile(file)),
        Err(err) => fail(err),
    }
}

/// 仅提取本会话（及其父会话，若有）中由 Agent 产出的文本与工具记录（仅供管理员预览提及路径，严禁采集用户输入）。
async fn collect_agent_mentioned_texts(state: &AppState, session_id: &str) -> Vec<String> {
    let mut ids = vec![session_id.to_owned()];
    if let Ok(session) = state.sessions.get_session(session_id).await
        && let Some(pid) = session.parent_id
    {
        ids.push(pid);
    }
    collect_agent_texts_from_store(state.store.as_ref(), &ids).await
}

async fn collect_agent_texts_from_store(
    store: &dyn crate::storage::Store,
    session_ids: &[String],
) -> Vec<String> {
    let mut texts = Vec::new();
    for sid in session_ids {
        let Ok(events) = store.list_session_events_before(sid, None, 2000).await else {
            continue;
        };
        let mut turn_buf = String::new();
        for env in events {
            match env.event {
                Event::TurnStarted { .. } => {
                    if !turn_buf.is_empty() {
                        texts.push(std::mem::take(&mut turn_buf));
                    }
                }
                Event::TextDelta { text } => turn_buf.push_str(&text),
                Event::ToolStarted { input_summary, .. } if !input_summary.is_empty() => {
                    texts.push(input_summary);
                }
                Event::ToolFinished {
                    output_summary,
                    input_summary,
                    ..
                } => {
                    if let Some(inp) = input_summary
                        && !inp.is_empty()
                    {
                        texts.push(inp);
                    }
                    if !output_summary.is_empty() {
                        texts.push(output_summary);
                    }
                }
                _ => {}
            }
        }
        if !turn_buf.is_empty() {
            texts.push(turn_buf);
        }
    }
    texts
}

#[cfg(test)]
#[path = "workspace_tests.rs"]
mod tests;
