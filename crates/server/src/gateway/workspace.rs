//! 统一工作区 RPC 处理函数：文件浏览、Git 视图、进程树观测与托管后台任务（由 `router/mod.rs` 穷尽分派）。

use std::path::PathBuf;

use mesh_protocol::{ErrorPayload, Reply};

use crate::gateway::AppState;
use crate::workspace::{GitDiffQuery, proc_tree};

#[path = "workspace_files.rs"]
mod files;
pub(super) use files::read_lines;
use files::{read_workspace_file_chunk, read_workspace_file_scoped};

/// 解析指定会话的工作区根目录（无项目会话与子会话共享主会话沙箱目录，复用会话层唯一真源）。
async fn session_root_dir(state: &AppState, session_id: &str) -> Result<PathBuf, ErrorPayload> {
    state
        .sessions
        .session_working_dir(session_id)
        .await
        .map_err(ErrorPayload::from)
}

/// 回收单个归档子会话的后台任务、后台凭据与托管浏览器标签页（绝不触碰父会话的 `web_proxy`）。
pub(crate) async fn cleanup_child_resources(
    bg_mcp: &crate::workspace::BgMcpServer,
    bg_tasks: &crate::workspace::BackgroundTaskManager,
    web_preview: &crate::workspace::WebPreviewManager,
    child_id: &str,
) {
    // 先置位 `closed_sessions` 再吊销令牌，封堵与并发 `ensure_driver` 重签令牌的竞态窗。
    bg_tasks.stop_for_session(child_id).await;
    bg_mcp.revoke_session(child_id);
    web_preview.cleanup_session_owner(child_id).await;
}

async fn collect_descendants(
    state: &AppState,
    root_id: &str,
    include_archived: bool,
) -> Vec<mesh_protocol::Session> {
    let mut seen = std::collections::HashSet::from([root_id.to_owned()]);
    let mut queue = std::collections::VecDeque::from([root_id.to_owned()]);
    let mut out = Vec::new();
    while let Some(parent_id) = queue.pop_front() {
        match state
            .sessions
            .list_child_sessions(&parent_id, include_archived)
            .await
        {
            Ok(children) => {
                for child in children {
                    if seen.insert(child.id.clone()) {
                        queue.push_back(child.id.clone());
                        out.push(child);
                    }
                }
            }
            Err(err) => tracing::warn!(parent_id, %err, "遍历子孙会话失败"),
        }
    }
    out
}

async fn is_session_active(state: &AppState, session_id: &str) -> bool {
    match state.sessions.get_stored_session(session_id).await {
        Ok(Some(session)) => !session.archived,
        Ok(None) => false,
        Err(err) => {
            tracing::warn!(session_id, %err, "核实会话活跃状态失败");
            false
        }
    }
}

/// 取消归档收尾：按已落盘状态 BFS 恢复未归档父会话与多级活跃子孙的后台任务、`bg_mcp` 与代理令牌签发资格。
pub(super) async fn reopen_if_active(state: &AppState, session_id: &str) {
    if !is_session_active(state, session_id).await {
        return;
    }
    state.bg_tasks.reopen_session(session_id);
    state.bg_mcp.reopen_session(session_id);
    if let Some(hook) = &state.on_session_unarchived {
        hook(session_id);
    }
    if let Some(proxy) = &state.web_proxy {
        proxy.reopen_owner(session_id);
    }
    let descendants = collect_descendants(state, session_id, false).await;
    for child in descendants {
        // 逐个重开前复核 `!archived`，防止并发归档后被反向复活。
        if !is_session_active(state, session_id).await {
            return;
        }
        if is_session_active(state, &child.id).await {
            state.bg_tasks.reopen_session(&child.id);
            state.bg_mcp.reopen_session(&child.id);
        }
    }
}

/// 根会话归档时 BFS 释放自身与全部多级子孙的托管后台任务、凭据、CDP 代理归属与在途网页推流。
pub(super) async fn cleanup_if_archived(state: &AppState, session_id: &str) {
    match state.sessions.get_stored_session(session_id).await {
        Ok(Some(session)) if session.archived => {}
        Ok(_) => return,
        Err(err) => {
            tracing::warn!(session_id, %err, "核实归档提交状态失败");
            return;
        }
    }
    if let Some(proxy) = &state.web_proxy {
        proxy.revoke_owner(session_id);
    }
    tokio::join!(state.web_preview.cleanup_session_owner(session_id), async {
        // 先置位 `closed_sessions` 再吊销 `bg_mcp` 令牌，避免与并发 `ensure_driver` 竞态重签。
        state.bg_tasks.stop_for_session(session_id).await;
        state.bg_mcp.revoke_session(session_id);
        let descendants = collect_descendants(state, session_id, true).await;
        for child in descendants {
            cleanup_child_resources(
                &state.bg_mcp,
                &state.bg_tasks,
                &state.web_preview,
                &child.id,
            )
            .await;
        }
    });
}

pub(super) async fn read_file(
    state: &AppState,
    session_id: &str,
    path: &str,
) -> Result<Reply, ErrorPayload> {
    read_workspace_file_scoped(state, session_id, path).await
}

pub(super) async fn read_file_chunk(
    state: &AppState,
    session_id: &str,
    path: &str,
    offset: u64,
    revision: Option<&str>,
) -> Result<Reply, ErrorPayload> {
    read_workspace_file_chunk(state, session_id, path, offset, revision).await
}

pub(super) async fn list_dirs(
    state: &AppState,
    path: Option<&str>,
    after: Option<String>,
) -> Result<Reply, ErrorPayload> {
    let listing = state.fs.dirs_page(path, after).await?;
    let selection_error = state
        .sessions
        .validate_project_dir(&listing.current)
        .await
        .err()
        .map(|error| ErrorPayload::from(error).detail);
    Ok(Reply::Dirs {
        next: listing.next,
        current: listing.current,
        parent: listing.parent,
        entries: listing.entries,
        selection_error,
    })
}

pub(super) async fn list_files(
    state: &AppState,
    session_id: &str,
    path: Option<&str>,
    after: Option<String>,
) -> Result<Reply, ErrorPayload> {
    let root = session_root_dir(state, session_id).await?;
    let (entries, next) = state.fs.files_page(&root, path, after).await?;
    Ok(Reply::WorkspaceFiles { entries, next })
}

pub(super) async fn search_files(
    state: &AppState,
    session_id: &str,
    query: &str,
    conn: uuid::Uuid,
) -> Result<Reply, ErrorPayload> {
    let root = session_root_dir(state, session_id).await?;
    let (matches, truncated) = state.fs.search_for(&root, query, conn, session_id).await?;
    Ok(Reply::WorkspaceSearch { matches, truncated })
}

pub(super) async fn git_graph(
    state: &AppState,
    session_id: &str,
    limit: Option<u32>,
    branch: Option<&str>,
    search: Option<&str>,
    base_ref: Option<&str>,
) -> Result<Reply, ErrorPayload> {
    let root = session_root_dir(state, session_id).await?;
    let data = state
        .git
        .git_graph(&root, limit.unwrap_or(80), branch, search, base_ref)
        .await?;
    Ok(Reply::WorkspaceGitGraph {
        current_branch: data.current_branch,
        repo_prefix: data.repo_prefix,
        dirty_files: data.dirty_files,
        dirty_dirs: data.dirty_dirs,
        detached_sha: data.detached_sha,
        branches: data.branches,
        commits: data.commits,
        total_commits: data.total_commits,
    })
}

pub(super) async fn git_diff(
    state: &AppState,
    session_id: &str,
    query: GitDiffQuery<'_>,
) -> Result<Reply, ErrorPayload> {
    let root = session_root_dir(state, session_id).await?;
    let res = state.git.git_diff(&root, query).await?;
    Ok(Reply::WorkspaceGitDiff {
        diff: res.diff,
        truncated: res.truncated,
        source: res.source,
        has_unstaged: res.has_unstaged,
        has_staged: res.has_staged,
        commit: res.commit,
    })
}

pub(super) async fn git_commit(
    state: &AppState,
    session_id: &str,
    sha: &str,
    path: Option<&str>,
) -> Result<Reply, ErrorPayload> {
    let root = session_root_dir(state, session_id).await?;
    let detail = state.git.git_commit_detail(&root, sha, path).await?;
    Ok(Reply::WorkspaceGitCommit(detail))
}

pub(super) async fn git_compare(
    state: &AppState,
    session_id: &str,
    base_ref: Option<&str>,
    path: Option<&str>,
    include_diff: bool,
) -> Result<Reply, ErrorPayload> {
    let root = session_root_dir(state, session_id).await?;
    let detail = state
        .git
        .git_compare(&root, base_ref, path, include_diff)
        .await?;
    Ok(Reply::WorkspaceGitCompare(detail))
}

pub(super) async fn session_process_tree(
    state: &AppState,
    session_id: &str,
) -> Result<Reply, ErrorPayload> {
    state.sessions.get_session(session_id).await?;
    let agent_pid = state.sessions.agent_pid(session_id).await;
    let processes = proc_tree::list_session_processes(agent_pid).await;
    Ok(Reply::SessionProcessTree { processes })
}

pub(super) async fn kill_session_process(
    state: &AppState,
    session_id: &str,
    pid: u32,
) -> Result<Reply, ErrorPayload> {
    state.sessions.get_session(session_id).await?;
    let agent_pid = state.sessions.agent_pid(session_id).await;
    proc_tree::kill_session_child_process(agent_pid, pid).await?;
    Ok(Reply::Ok)
}

pub(super) async fn bg_task_list(
    state: &AppState,
    session_id: &str,
) -> Result<Reply, ErrorPayload> {
    state.sessions.get_session(session_id).await?;
    let tasks = state.bg_tasks.list(session_id).await;
    Ok(Reply::BgTasks { tasks })
}

pub(super) async fn bg_task_log(
    state: &AppState,
    session_id: &str,
    task_id: String,
) -> Result<Reply, ErrorPayload> {
    state.sessions.get_session(session_id).await?;
    let (log, truncated) = state
        .bg_tasks
        .read_log(session_id, &task_id, 16_384)
        .await?;
    Ok(Reply::BgTaskLog {
        task_id,
        log,
        truncated,
    })
}

pub(super) async fn bg_task_stop(
    state: &AppState,
    session_id: &str,
    task_id: &str,
) -> Result<Reply, ErrorPayload> {
    state.sessions.get_session(session_id).await?;
    let task = state.bg_tasks.stop(session_id, task_id).await?;
    if task.status != mesh_protocol::BgTaskStatus::Stopped {
        return Err(ErrorPayload::new(
            mesh_protocol::ErrorCode::InvalidInput,
            "任务已结束，无法撤回",
        ));
    }
    Ok(Reply::Ok)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::gateway::tests::{seed_session, test_app_state};
    use mesh_protocol::PermissionMode;

    #[tokio::test]
    async fn reopen_if_active_restores_parent_and_unarchived_children_only()
    -> Result<(), Box<dyn std::error::Error>> {
        let (dir, base) = test_app_state().await?;
        let proxy = crate::workspace::WebCdpProxy::start(base.web_preview.clone()).await?;
        let state = std::sync::Arc::new(AppState {
            sessions: std::sync::Arc::clone(&base.sessions),
            fs: std::sync::Arc::clone(&base.fs),
            git: std::sync::Arc::clone(&base.git),
            web_preview: base.web_preview.clone(),
            web_proxy: Some(std::sync::Arc::clone(&proxy)),
            bg_tasks: std::sync::Arc::clone(&base.bg_tasks),
            bg_mcp: std::sync::Arc::clone(&base.bg_mcp),
            ephemeral_tx: base.ephemeral_tx.clone(),
            providers: std::sync::Arc::clone(&base.providers),
            auth: std::sync::Arc::clone(&base.auth),
            store: std::sync::Arc::clone(&base.store),
            settings: crate::gateway::settings::SettingsService::load(
                std::sync::Arc::clone(&base.store),
                "TestHub".into(),
            )
            .await?,
            discovery: crate::gateway::Discovery::new(crate::gateway::DiscoveryMeta {
                path: base.discovery.path.clone(),
                ws_url: "ws://127.0.0.1:0".into(),
                listen_addr: "127.0.0.1:0".into(),
                node_id: base.meta.node_id.clone(),
                pub_key: base.auth.pub_key_base64(),
                pid: std::process::id(),
                version: base.meta.version.clone(),
                embedded: false,
            }),
            meta: crate::gateway::ServerMeta {
                node_id: base.meta.node_id.clone(),
                version: base.meta.version.clone(),
                platform: base.meta.platform.clone(),
                data_dir: base.meta.data_dir.clone(),
                log_path: base.meta.log_path.clone(),
            },
            listen_addr: base.listen_addr.clone(),
            stop_request: std::sync::Arc::clone(&base.stop_request),
            pre_hello_conns: std::sync::Arc::new(tokio::sync::Semaphore::new(8)),
            unauth_conns: std::sync::Arc::new(tokio::sync::Semaphore::new(8)),
            shutdown_rx: base.shutdown_rx.clone(),
            idempotency: std::sync::Arc::clone(&base.idempotency),
            detached_tasks: std::sync::Arc::clone(&base.detached_tasks),
            archive_locks: crate::util::KeyedLocks::default(),
            focus: crate::gateway::focus::FocusRegistry::default(),
            desktop_browser_conn: std::sync::Mutex::new(None),
            lan_addrs: crate::gateway::LanAddrsSnapshot::default(),
            on_session_unarchived: None,
        });
        let parent = seed_session("p-reopen", None, PermissionMode::Auto, false);
        let child_ok = seed_session("c-ok", Some("p-reopen"), PermissionMode::Auto, false);
        let grand_ok = seed_session("gc-ok", Some("c-ok"), PermissionMode::Auto, false);
        let child_still_archived =
            seed_session("c-arch", Some("p-reopen"), PermissionMode::Auto, true);
        let grand_under_arch = seed_session("gc-arch", Some("c-arch"), PermissionMode::Auto, false);
        for s in [
            &parent,
            &child_ok,
            &grand_ok,
            &child_still_archived,
            &grand_under_arch,
        ] {
            state.store.save_session(s).await?;
            state.bg_tasks.stop_for_session(&s.id).await;
            state.bg_mcp.revoke_session(&s.id);
            assert!(state.bg_tasks.is_session_closed(&s.id));
            assert!(
                state
                    .bg_mcp
                    .mcp_for_session(&s.id, dir.path.clone())
                    .is_none()
            );
        }
        proxy.revoke_owner("p-reopen");
        assert!(proxy.mcp_for_owner("p-reopen", &dir.path).is_none());

        // 父会话归档时 reopen_if_active 必须直接返回，不得误恢复活跃子孙。
        let archived_parent = seed_session("p-reopen", None, PermissionMode::Auto, true);
        state.store.save_session(&archived_parent).await?;
        reopen_if_active(&state, "p-reopen").await;
        assert!(state.bg_tasks.is_session_closed("c-ok"));
        assert!(state.bg_tasks.is_session_closed("gc-ok"));

        // 恢复父会话后 BFS 应一并恢复活跃子会话与活跃孙会话，跳过已归档中间节点及其子孙。
        state.store.save_session(&parent).await?;
        reopen_if_active(&state, "p-reopen").await;
        for id in ["p-reopen", "c-ok", "gc-ok"] {
            assert!(!state.bg_tasks.is_session_closed(id));
            assert!(state.bg_mcp.mcp_for_session(id, dir.path.clone()).is_some());
        }
        for id in ["c-arch", "gc-arch"] {
            assert!(state.bg_tasks.is_session_closed(id));
            assert!(state.bg_mcp.mcp_for_session(id, dir.path.clone()).is_none());
        }
        assert!(proxy.mcp_for_owner("p-reopen", &dir.path).is_some());

        // 归档父会话后 cleanup_if_archived 应 BFS 清理全部多级子孙（含 gc-ok 与 gc-arch）。
        state.store.save_session(&archived_parent).await?;
        cleanup_if_archived(&state, "p-reopen").await;
        for id in ["p-reopen", "c-ok", "gc-ok", "c-arch", "gc-arch"] {
            assert!(state.bg_tasks.is_session_closed(id));
            assert!(state.bg_mcp.mcp_for_session(id, dir.path.clone()).is_none());
        }
        assert!(proxy.mcp_for_owner("p-reopen", &dir.path).is_none());
        proxy.shutdown_handle().notify_waiters();
        Ok(())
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
                    send_key: None,
                },
            )
            .await
            .unwrap();

        // 并发交替发起多组归档与解档任务，全部按 session_id 原子串行，状态与 bg_tasks 闸门必须始终一致。
        let mut handles = Vec::new();
        for i in 0..8 {
            handles.push(crate::gateway::router::spawn_archive(
                state.clone(),
                None,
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
        let _ =
            crate::gateway::router::spawn_archive(state.clone(), None, parent.id.clone(), false)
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
