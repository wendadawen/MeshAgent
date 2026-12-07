//! 第 5 期工作区 RPC 分发：将文件浏览、Git 提交图、远程 PTY、后台任务与网页代理/CDP 路由至 `workspace` 底座。

use std::path::PathBuf;

use mesh_protocol::{Command, ErrorCode, ErrorPayload, Reply, RpcResult};

use crate::gateway::AppState;

fn ok(reply: Reply) -> RpcResult {
    RpcResult::Ok(Box::new(reply))
}

fn fail(error: impl Into<ErrorPayload>) -> RpcResult {
    RpcResult::Err(error.into())
}

/// 解析指定会话的工作区根目录（无项目会话自动落到其沙箱目录，确保文件/终端/后台均可用）。
async fn session_root_dir(state: &AppState, session_id: &str) -> Result<PathBuf, ErrorPayload> {
    let session = state
        .sessions
        .get_session(session_id)
        .await
        .map_err(ErrorPayload::from)?;
    if let Some(cwd) = session.cwd.as_deref().filter(|s| !s.trim().is_empty()) {
        return Ok(PathBuf::from(cwd));
    }
    let dir = PathBuf::from(&state.meta.data_dir)
        .join("sessions")
        .join(&session.id)
        .join("workspace");
    if let Err(err) = tokio::fs::create_dir_all(&dir).await {
        return Err(ErrorPayload::new(
            ErrorCode::Workspace,
            format!("创建会话工作区目录失败: {err}"),
        ));
    }
    Ok(dir)
}

/// 分发全部第 5 期工作区指令。
pub(crate) async fn dispatch(state: &AppState, command: Command) -> RpcResult {
    match command {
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
            let root = match session_root_dir(state, &session_id).await {
                Ok(dir) => dir,
                Err(err) => return fail(err),
            };
            match state.fs.read_file(&root, &path).await {
                Ok(file) => ok(Reply::WorkspaceFile(file)),
                Err(err) => fail(err),
            }
        }
        Command::WorkspaceSearchFiles {
            session_id,
            query,
            search_content,
        } => {
            let root = match session_root_dir(state, &session_id).await {
                Ok(dir) => dir,
                Err(err) => return fail(err),
            };
            match state.fs.search_files(&root, &query, search_content).await {
                Ok(matches) => ok(Reply::WorkspaceSearch { matches }),
                Err(err) => fail(err),
            }
        }
        Command::WorkspaceGitGraph { session_id, limit } => {
            let root = match session_root_dir(state, &session_id).await {
                Ok(dir) => dir,
                Err(err) => return fail(err),
            };
            match state.git.git_graph(&root, limit.unwrap_or(80)).await {
                Ok(data) => ok(Reply::WorkspaceGitGraph {
                    current_branch: data.current_branch,
                    dirty_count: data.dirty_count,
                    branches: data.branches,
                    commits: data.commits,
                }),
                Err(err) => fail(err),
            }
        }
        Command::WorkspaceGitCommit { session_id, sha } => {
            let root = match session_root_dir(state, &session_id).await {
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
            let root = match session_root_dir(state, &session_id).await {
                Ok(dir) => dir,
                Err(err) => return fail(err),
            };
            match state.terminals.create(&session_id, &root, cols, rows) {
                Ok(info) => ok(Reply::Terminal(info)),
                Err(err) => fail(err),
            }
        }
        Command::TerminalWrite {
            terminal_id,
            data_base64,
        } => match state.terminals.write(&terminal_id, &data_base64) {
            Ok(()) => ok(Reply::Ok),
            Err(err) => fail(err),
        },
        Command::TerminalResize {
            terminal_id,
            cols,
            rows,
        } => match state.terminals.resize(&terminal_id, cols, rows) {
            Ok(()) => ok(Reply::Ok),
            Err(err) => fail(err),
        },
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
        Command::BgTaskList { session_id } => ok(Reply::BgTasks {
            tasks: state.bg_tasks.list(&session_id).await,
        }),
        Command::BgTaskStart {
            session_id,
            command,
        } => {
            let root = match session_root_dir(state, &session_id).await {
                Ok(dir) => dir,
                Err(err) => return fail(err),
            };
            match state.bg_tasks.start(&session_id, &root, &command).await {
                Ok(task) => ok(Reply::BgTask(task)),
                Err(err) => fail(err),
            }
        }
        Command::BgTaskStop { task_id } => match state.bg_tasks.stop(&task_id).await {
            Ok(task) => ok(Reply::BgTask(task)),
            Err(err) => fail(err),
        },
        Command::BgTaskLog { task_id } => match state.bg_tasks.log(&task_id).await {
            Ok((output, truncated)) => ok(Reply::BgTaskLog { output, truncated }),
            Err(err) => fail(err),
        },
        Command::WebProxyFetch { url } => match state.web_preview.proxy_fetch(&url).await {
            Ok(resp) => ok(Reply::WebProxy(resp)),
            Err(err) => fail(err),
        },
        Command::WebCdpTargets { port } => match state.web_preview.cdp_targets(port).await {
            Ok(targets) => ok(Reply::WebCdpTargets { targets }),
            Err(err) => fail(err),
        },
        Command::WebCdpAttach {
            session_id,
            tab_id,
            ws_url,
            max_width,
            max_height,
        } => match state
            .web_preview
            .cdp_attach(&session_id, &tab_id, &ws_url, max_width, max_height)
            .await
        {
            Ok(()) => ok(Reply::Ok),
            Err(err) => fail(err),
        },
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
        _ => fail(ErrorPayload::new(
            ErrorCode::Unsupported,
            "未知的工作区指令",
        )),
    }
}
