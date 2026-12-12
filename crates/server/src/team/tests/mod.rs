mod dispatch_reservation;
mod history;
mod routing;
mod turn_origin;

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use mesh_protocol::{
    ApprovalDecision, Event, ExternalMcpServer, PermissionMode, ProviderKind, RosterRow,
    SessionRoster, TurnKind,
};
use mesh_providers::{MockDriver, ProviderRegistry};
use serde_json::json;
use tokio::sync::{Mutex, broadcast};
use uuid::Uuid;

use super::TeamCoordinator;
use crate::sessions::{CreateSessionParams, SessionManager};
use crate::storage::{SqliteStore, Store};
use crate::workspace::{GitOps, WorkspaceError, WorktreeHandle, WorktreeSummary};

/// 纯内存 Fake `GitOps`：单测零外部 `git` 子进程，精确记录 worktree 创建、合并与归档清理行为。
#[derive(Default)]
pub(super) struct FakeGitOps {
    git_roots: Mutex<HashMap<PathBuf, PathBuf>>,
    pub(super) removed: Mutex<Vec<(String, bool)>>,
    pub(super) archive_failure: Mutex<Option<String>>,
    pub(super) merged: Mutex<Vec<(String, Option<String>)>>,
}

impl FakeGitOps {
    async fn register_repo(&self, dir: &Path) {
        self.git_roots
            .lock()
            .await
            .insert(dir.to_path_buf(), dir.to_path_buf());
    }
}

#[async_trait]
impl GitOps for FakeGitOps {
    async fn repo_root(&self, dir: &Path) -> Result<Option<PathBuf>, WorkspaceError> {
        let roots = self.git_roots.lock().await;
        for (prefix, root) in roots.iter() {
            if dir.starts_with(prefix) {
                return Ok(Some(root.clone()));
            }
        }
        Ok(None)
    }

    async fn create_worktree(
        &self,
        repo_root: &Path,
        worktree_dir: &Path,
        branch: &str,
    ) -> Result<WorktreeHandle, WorkspaceError> {
        tokio::fs::create_dir_all(worktree_dir)
            .await
            .map_err(|e| WorkspaceError::Io(e.to_string()))?;
        Ok(WorktreeHandle {
            repo_root: repo_root.to_path_buf(),
            worktree_dir: worktree_dir.to_path_buf(),
            branch: branch.to_owned(),
            base_branch: "main".to_owned(),
        })
    }

    async fn summarize_worktree(
        &self,
        _repo_root: &Path,
        _worktree_dir: &Path,
        branch: &str,
    ) -> Result<WorktreeSummary, WorkspaceError> {
        Ok(WorktreeSummary {
            branch: branch.to_owned(),
            base_branch: "main".to_owned(),
            dirty_files: vec!["M src/lib.rs".into()],
            commits_ahead: 1,
            diff_stat: "1 file changed".into(),
        })
    }

    async fn merge_worktree(
        &self,
        _repo_root: &Path,
        worktree_dir: &Path,
        branch: &str,
        expected_base_branch: Option<&str>,
        _commit_message: &str,
    ) -> Result<String, WorkspaceError> {
        self.merged
            .lock()
            .await
            .push((branch.to_owned(), expected_base_branch.map(str::to_owned)));
        let _ = tokio::fs::remove_dir_all(worktree_dir).await;
        Ok(format!("merged {branch}"))
    }

    async fn remove_worktree(
        &self,
        _repo_root: &Path,
        worktree_dir: &Path,
        branch: &str,
        delete_branch: bool,
    ) -> Result<(), WorkspaceError> {
        self.removed
            .lock()
            .await
            .push((branch.to_owned(), delete_branch));
        if let Some(detail) = self.archive_failure.lock().await.clone() {
            return Err(WorkspaceError::Git(detail));
        }
        let _ = tokio::fs::remove_dir_all(worktree_dir).await;
        Ok(())
    }

    async fn git_graph(
        &self,
        _dir: &Path,
        _limit: u32,
        _branch: Option<&str>,
        _search: Option<&str>,
    ) -> Result<crate::workspace::GitGraphData, WorkspaceError> {
        Ok(crate::workspace::GitGraphData {
            current_branch: Some("main".into()),
            dirty_count: 0,
            dirty_files: Vec::new(),
            branches: Vec::new(),
            commits: Vec::new(),
        })
    }

    async fn git_diff(
        &self,
        _dir: &Path,
        _path: Option<&str>,
        _staged: bool,
    ) -> Result<(String, bool), WorkspaceError> {
        Ok((String::new(), false))
    }

    async fn git_commit_detail(
        &self,
        _dir: &Path,
        sha: &str,
    ) -> Result<mesh_protocol::GitCommitDetail, WorkspaceError> {
        Err(WorkspaceError::NotFound(sha.to_owned()))
    }
}

pub(super) async fn wait_ev<F>(
    rx: &mut broadcast::Receiver<mesh_protocol::EventEnvelope>,
    mut pred: F,
) -> Result<mesh_protocol::EventEnvelope, String>
where
    F: FnMut(&mesh_protocol::EventEnvelope) -> bool,
{
    let deadline = tokio::time::Instant::now() + Duration::from_secs(6);
    loop {
        let remain = deadline.saturating_duration_since(tokio::time::Instant::now());
        if remain.is_zero() {
            return Err("等待总控事件超时".into());
        }
        match tokio::time::timeout(remain, rx.recv()).await {
            Ok(Ok(env)) if pred(&env) => return Ok(env),
            Ok(Ok(_)) => continue,
            Ok(Err(broadcast::error::RecvError::Lagged(_))) => continue,
            Ok(Err(err)) => return Err(format!("事件通道关闭: {err}")),
            Err(_) => return Err("等待总控事件超时".into()),
        }
    }
}

pub(super) type Harness = (
    Arc<SqliteStore>,
    Arc<SessionManager>,
    Arc<TeamCoordinator>,
    Arc<FakeGitOps>,
    PathBuf,
    PathBuf,
);

pub(super) async fn make_harness(escalation_timeout: Duration) -> Result<Harness, String> {
    let base = std::env::temp_dir().join(format!("mesh-team-test-{}", Uuid::new_v4()));
    let data_dir = base.join("data");
    let repo_dir = base.join("repo");
    tokio::fs::create_dir_all(&data_dir)
        .await
        .map_err(|e| e.to_string())?;
    tokio::fs::create_dir_all(&repo_dir)
        .await
        .map_err(|e| e.to_string())?;

    let store = Arc::new(
        SqliteStore::open_in_memory()
            .await
            .map_err(|e| e.to_string())?,
    );
    let mut providers = ProviderRegistry::new();
    providers.register(Arc::new(MockDriver::new()));
    let sessions = Arc::new(SessionManager::new(
        Arc::clone(&store) as Arc<dyn Store>,
        Arc::new(providers),
        data_dir.clone(),
    ));
    let git = Arc::new(FakeGitOps::default());
    git.register_repo(&repo_dir).await;
    let coord = TeamCoordinator::start_with_timing(
        Arc::clone(&sessions),
        Arc::clone(&git) as Arc<dyn GitOps>,
        data_dir.clone(),
        escalation_timeout,
        Duration::from_secs(60),
    )
    .await
    .map_err(|e| e.to_string())?;
    sessions
        .set_extra_mcp_provider(coord.extra_mcp_provider())
        .await;
    sessions
        .set_auto_approve_tool(coord.auto_approve_tool_checker())
        .await;
    Ok((store, sessions, coord, git, repo_dir, base))
}

pub(super) fn mock_roster(
    count: u8,
    perm: Option<PermissionMode>,
    wake_mins: u32,
) -> SessionRoster {
    SessionRoster {
        rows: vec![RosterRow {
            id: "worker".into(),
            provider: ProviderKind::Mock,
            model: "mock-fast".into(),
            effort: Some("medium".into()),
            fast: false,
            thinking: false,
            context_tier: None,
            permission: perm,
            count,
        }],
        silent_wake_minutes: wake_mins,
    }
}

#[tokio::test]
async fn warm_driver_set_roster_never_deadlocks_and_reloads_mcps() -> Result<(), String> {
    let (store, sessions, coord, _, repo_dir, base) = make_harness(Duration::from_secs(5)).await?;
    let mut rx = sessions.subscribe();
    let parent = sessions
        .create_session(CreateSessionParams {
            provider: ProviderKind::Mock,
            model: Some("mock-fast".into()),
            effort: None,
            fast: false,
            thinking: false,
            context_tier: None,
            cwd: Some(repo_dir.to_string_lossy().into_owned()),
            title: Some("热进程切换编组".into()),
            permission: Some(PermissionMode::Ask),
            roster: None,
        })
        .await
        .map_err(|e| e.to_string())?;

    // 先跑一轮让热常驻驱动处于存活空闲态，验证无编组时不挂 mesh_team。
    sessions
        .send_message(&parent.id, "[mcps]", Vec::new(), false)
        .await
        .map_err(|e| e.to_string())?;
    let ev1 = wait_ev(&mut rx, |e| {
        e.session_id.as_deref() == Some(parent.id.as_str())
            && matches!(&e.event, Event::TextDelta { text } if text.contains("mcps="))
    })
    .await?;
    assert!(matches!(&ev1.event, Event::TextDelta { text } if text.ends_with("mcps=")));
    wait_ev(&mut rx, |e| {
        e.session_id.as_deref() == Some(parent.id.as_str())
            && matches!(e.event, Event::TurnFinished { ok: true, .. })
    })
    .await?;

    // 关键回归：热进程空闲时切换「空 → 非空」编组必须在超时内返回（原 P0-1 必死锁）且自动挂载 mesh_team。
    let updated = tokio::time::timeout(
        Duration::from_secs(2),
        sessions.set_session_roster(&parent.id, mock_roster(2, None, 5)),
    )
    .await
    .map_err(|_| "热进程空闲态 SetSessionRoster 发生死锁".to_string())?
    .map_err(|e| e.to_string())?;
    assert_eq!(updated.roster.rows.len(), 1);

    // 额外保存外部 MCP 并 mark_all_mcp_dirty，下轮应同时看到外部 MCP 与内置 mesh_team。
    store
        .save_external_mcp(&ExternalMcpServer {
            name: "docs".into(),
            command: "npx".into(),
            args: vec![],
            env: vec![],
        })
        .await
        .map_err(|e| e.to_string())?;
    sessions.mark_all_mcp_dirty().await;

    sessions
        .send_message(&parent.id, "[mcps]", Vec::new(), false)
        .await
        .map_err(|e| e.to_string())?;
    let ev2 = wait_ev(&mut rx, |e| {
        e.session_id.as_deref() == Some(parent.id.as_str())
            && matches!(&e.event, Event::TextDelta { text } if text.contains("mcps="))
    })
    .await?;
    assert!(matches!(
        &ev2.event,
        Event::TextDelta { text } if text.contains("docs") && text.contains("mesh_team")
    ));
    wait_ev(&mut rx, |e| {
        e.session_id.as_deref() == Some(parent.id.as_str())
            && matches!(e.event, Event::TurnFinished { ok: true, .. })
    })
    .await?;

    // 校验伪造工具名不会绕过 Ask 审批，仅内置精确白名单工具才会免审。
    sessions
        .send_message(
            &parent.id,
            "[need_approval:evil_mesh_team_exec]",
            Vec::new(),
            false,
        )
        .await
        .map_err(|e| e.to_string())?;
    let spoof = wait_ev(&mut rx, |e| {
        e.session_id.as_deref() == Some(parent.id.as_str())
            && matches!(e.event, Event::ApprovalRequested { .. })
    })
    .await?;
    if let Event::ApprovalRequested { request } = spoof.event {
        sessions
            .respond_approval(&parent.id, &request.id, ApprovalDecision::Deny)
            .await
            .map_err(|e| e.to_string())?;
    }
    wait_ev(&mut rx, |e| {
        e.session_id.as_deref() == Some(parent.id.as_str())
            && matches!(e.event, Event::TurnFinished { .. })
    })
    .await?;

    sessions
        .send_message(
            &parent.id,
            "[need_approval:mcp__mesh_team__mesh_team_list_roster]",
            Vec::new(),
            false,
        )
        .await
        .map_err(|e| e.to_string())?;
    wait_ev(&mut rx, |e| {
        e.session_id.as_deref() == Some(parent.id.as_str())
            && matches!(e.event, Event::TurnFinished { ok: true, .. })
    })
    .await?;

    coord.shutdown();
    let _ = tokio::fs::remove_dir_all(&base).await;
    Ok(())
}

#[tokio::test]
async fn concurrency_send_to_child_single_layer_and_true_archive_cascade() -> Result<(), String> {
    let (_, sessions, coord, git, repo_dir, base) = make_harness(Duration::from_secs(5)).await?;
    let mut rx = sessions.subscribe();
    let parent = sessions
        .create_session(CreateSessionParams {
            provider: ProviderKind::Mock,
            model: Some("mock-fast".into()),
            effort: None,
            fast: false,
            thinking: false,
            context_tier: None,
            cwd: Some(repo_dir.to_string_lossy().into_owned()),
            title: Some("编排测试".into()),
            permission: Some(PermissionMode::Auto),
            roster: Some(mock_roster(1, Some(PermissionMode::Auto), 5)),
        })
        .await
        .map_err(|e| e.to_string())?;

    // 1. 派发运行中的慢子会话 child1（带 worktree），并发槽位=1。
    let r1: serde_json::Value = serde_json::from_str(
        &coord
            .call_tool(
                &parent.id,
                "mesh_team_spawn_child",
                &json!({ "row_id": "worker", "title": "子任务1", "task": "[slow] work1", "use_worktree": true }),
            )
            .await?,
    )
    .map_err(|e| e.to_string())?;
    assert_eq!(r1["status"], "started");
    let child1 = r1["child_id"].as_str().unwrap_or("").to_owned();
    let child1_branch = r1["worktree_branch"].as_str().unwrap_or("").to_owned();
    assert!(!child1_branch.is_empty());

    // 单层约束：子会话禁止调用总控工具与配置编组。
    assert!(
        coord
            .call_tool(&child1, "mesh_team_list_roster", &json!({}))
            .await
            .is_err()
    );
    assert!(
        sessions
            .set_session_roster(&child1, mock_roster(1, None, 5))
            .await
            .is_err()
    );

    // 2. 向运行中子会话发 send_to_child 必须排入编组队列，不直接撕裂槽位。
    let follow: serde_json::Value = serde_json::from_str(
        &coord
            .call_tool(
                &parent.id,
                "mesh_team_send_to_child",
                &json!({ "child_id": child1, "message": "追问二轮" }),
            )
            .await?,
    )
    .map_err(|e| e.to_string())?;
    assert_eq!(follow["status"], "queued");

    // 3. 打断 child1 后，排队的追问应自动接续运行并完工，同时唤醒父会话（TurnKind::System）。
    let _ = coord
        .call_tool(
            &parent.id,
            "mesh_team_stop_child",
            &json!({ "child_id": child1, "archive": false }),
        )
        .await?;
    wait_ev(&mut rx, |e| {
        e.session_id.as_deref() == Some(child1.as_str())
            && matches!(&e.event, Event::TextDelta { text } if text.contains("追问二轮"))
    })
    .await?;
    wait_ev(&mut rx, |e| {
        e.session_id.as_deref() == Some(child1.as_str())
            && matches!(e.event, Event::TurnFinished { ok: true, .. })
    })
    .await?;
    wait_ev(&mut rx, |e| {
        e.session_id.as_deref() == Some(parent.id.as_str())
            && matches!(
                e.event,
                Event::TurnStarted {
                    kind: TurnKind::System,
                    ..
                }
            )
    })
    .await?;

    // 4. 合并 child1 worktree 应核对 base_branch="main" 并清空 worktree_branch。
    let merged: serde_json::Value = serde_json::from_str(
        &coord
            .call_tool(
                &parent.id,
                "mesh_team_worktree_merge",
                &json!({ "child_id": child1, "commit_message": "merge c1" }),
            )
            .await?,
    )
    .map_err(|e| e.to_string())?;
    assert_eq!(merged["status"], "merged");
    assert_eq!(
        git.merged.lock().await.as_slice(),
        &[(child1_branch, Some("main".to_owned()))]
    );
    assert!(
        sessions
            .get_session(&child1)
            .await
            .map_err(|e| e.to_string())?
            .worktree_branch
            .is_none()
    );

    // 5. 真·父会话归档级联：同时存在运行中子会话 child2（含未合并 worktree）+ 排队任务 q3。
    let r2: serde_json::Value = serde_json::from_str(
        &coord
            .call_tool(
                &parent.id,
                "mesh_team_spawn_child",
                &json!({ "row_id": "worker", "title": "运行中子2", "task": "[slow] active", "use_worktree": true }),
            )
            .await?,
    )
    .map_err(|e| e.to_string())?;
    let child2 = r2["child_id"].as_str().unwrap_or("").to_owned();
    let child2_branch = r2["worktree_branch"].as_str().unwrap_or("").to_owned();
    let q3: serde_json::Value = serde_json::from_str(
        &coord
            .call_tool(
                &parent.id,
                "mesh_team_spawn_child",
                &json!({ "row_id": "worker", "title": "排队子3", "task": "queued task" }),
            )
            .await?,
    )
    .map_err(|e| e.to_string())?;
    assert_eq!(q3["status"], "queued");

    sessions
        .archive_session(&parent.id, true, git.as_ref())
        .await
        .map_err(|e| e.to_string())?;
    wait_ev(&mut rx, |e| {
        e.session_id.as_deref() == Some(child2.as_str())
            && matches!(&e.event, Event::SessionUpdated { session } if session.archived)
    })
    .await?;
    assert!(
        coord.state.lock().await.queued_tasks.is_empty(),
        "父会话归档后排队任务必须全部取消"
    );
    assert!(
        git.removed
            .lock()
            .await
            .iter()
            .any(|(b, del)| b == &child2_branch && !del),
        "未合并 worktree 必须清理目录且保留分支（delete_branch = false）"
    );

    coord.shutdown();
    let _ = tokio::fs::remove_dir_all(&base).await;
    Ok(())
}
