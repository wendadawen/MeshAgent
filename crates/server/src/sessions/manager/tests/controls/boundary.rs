//! 协作归属与归档边界测试：锁内复核停止/代答/升级、脱离竞态保护、禁止单归档子会话与零 Git 写入。

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use async_trait::async_trait;
use mesh_protocol::{Event, GitCommitDetail, PermissionMode, ProviderKind, SessionStatus};
use tokio::sync::Notify;
use uuid::Uuid;

use super::super::extra::mock_params;
use super::{TestResult, question_manager, spawn_child, start_blocked, wait_done, wait_ev};
use crate::sessions::{CreateChildParams, SessionError};
use crate::storage::Store;
use crate::workspace::{GitGraphData, GitOps, WorkspaceError, WorktreeHandle, WorktreeSummary};

/// 禁止归档触发任何 Git 动作的探针实现：任一方法被调用都计数并报错。
#[derive(Default)]
struct ForbidGitOps {
    calls: AtomicUsize,
}

impl ForbidGitOps {
    fn reject(&self, op: &str) -> WorkspaceError {
        self.calls.fetch_add(1, Ordering::SeqCst);
        WorkspaceError::Git(format!("归档路径严禁调用 Git: {op}"))
    }
}

#[async_trait]
impl GitOps for ForbidGitOps {
    async fn repo_root(&self, _: &Path) -> Result<Option<PathBuf>, WorkspaceError> {
        Err(self.reject("repo_root"))
    }
    async fn create_worktree(
        &self,
        _: &Path,
        _: &Path,
        _: &str,
    ) -> Result<WorktreeHandle, WorkspaceError> {
        Err(self.reject("create_worktree"))
    }
    async fn summarize_worktree(
        &self,
        _: &Path,
        _: &Path,
        _: &str,
    ) -> Result<WorktreeSummary, WorkspaceError> {
        Err(self.reject("summarize_worktree"))
    }
    async fn merge_worktree(
        &self,
        _: &Path,
        _: &Path,
        _: &str,
        _: Option<&str>,
        _: &str,
    ) -> Result<String, WorkspaceError> {
        Err(self.reject("merge_worktree"))
    }
    async fn remove_worktree(
        &self,
        _: &Path,
        _: &Path,
        _: &str,
        _: bool,
    ) -> Result<(), WorkspaceError> {
        Err(self.reject("remove_worktree"))
    }
    async fn git_graph(
        &self,
        _: &Path,
        _: u32,
        _: Option<&str>,
        _: Option<&str>,
    ) -> Result<GitGraphData, WorkspaceError> {
        Err(self.reject("git_graph"))
    }
    async fn git_diff(
        &self,
        _: &Path,
        _: Option<&str>,
        _: bool,
    ) -> Result<(String, bool), WorkspaceError> {
        Err(self.reject("git_diff"))
    }
    async fn git_commit_detail(
        &self,
        _: &Path,
        _: &str,
    ) -> Result<GitCommitDetail, WorkspaceError> {
        Err(self.reject("git_commit_detail"))
    }
}

#[tokio::test]
async fn interrupt_owned_child_rechecks_ownership_and_guards_midflight_detach() -> TestResult {
    let (entered, release) = (Arc::new(Notify::new()), Arc::new(Notify::new()));
    let (m, store, root, work_dir) =
        question_manager(Some((Arc::clone(&entered), Arc::clone(&release)))).await?;
    let mut rx = m.subscribe();
    let cwd = Some(work_dir.to_string_lossy().into_owned());

    let parent_a = m
        .create_session(mock_params(cwd.clone(), None, None))
        .await?;
    let parent_b = m
        .create_session(mock_params(cwd.clone(), None, None))
        .await?;
    let child_a = spawn_child(&m, &parent_a.id, "A直属子", cwd.clone()).await?;
    let child_race = spawn_child(&m, &parent_a.id, "脱离竞态子", cwd.clone()).await?;
    let detached = spawn_child(&m, &parent_a.id, "已脱离", cwd.clone()).await?;
    m.detach_session(&detached).await?;
    let independent = m.create_session(mock_params(cwd, None, None)).await?;

    for sid in [&child_a, &child_race, &detached, &independent.id] {
        m.send_message(sid, "ask", Vec::new(), false).await?;
        wait_ev(&mut rx, sid, |e| {
            matches!(e, Event::QuestionRequested { .. })
        })
        .await?;
    }

    // 跨父、已脱离与独立会话均被锁内拒绝，绝不误停或暂停其自动继续。
    for (caller, target) in [
        (&parent_b.id, &child_a),
        (&parent_a.id, &detached),
        (&parent_a.id, &independent.id),
    ] {
        assert!(matches!(
            m.interrupt_owned_child(caller, target).await,
            Err(SessionError::InvalidInput(_))
        ));
    }
    assert!(!store.is_auto_continue_paused(&detached).await?);
    assert!(!store.is_auto_continue_paused(&independent.id).await?);
    for sid in [&child_a, &child_race, &detached, &independent.id] {
        assert_eq!(
            m.get_session(sid).await?.status,
            SessionStatus::WaitingApproval
        );
    }

    // `interrupt_session_all` 暂停在第一个子会话打断门控时脱离第二个子会话：
    // 后续循环拿到的旧子列表在锁内复核归属失败，跳过而不误停也不报错。
    let m_bg = Arc::clone(&m);
    let pid = parent_a.id.clone();
    let stop_all = tokio::spawn(async move { m_bg.interrupt_session_all(&pid).await });
    tokio::time::timeout(Duration::from_secs(3), entered.notified()).await?;

    // 哪个子先进入打断取决于列表顺序，先确认谁仍归属且未被锁住，直接脱离 `child_race` 或另一个。
    // 为保证确定性，通过非阻塞 try_lock 找出尚未进入打断的子会话并将其脱离。
    let live_a = m
        .lives
        .lock()
        .await
        .get(&child_a)
        .cloned()
        .ok_or("缺 live_a")?;
    let live_r = m
        .lives
        .lock()
        .await
        .get(&child_race)
        .cloned()
        .ok_or("缺 live_r")?;
    let (interrupted_id, detached_midflight) = if live_a.action.try_lock().is_err() {
        (&child_a, &child_race)
    } else if live_r.action.try_lock().is_err() {
        (&child_race, &child_a)
    } else {
        return Err("预期至少一个子会话持有 action 锁".into());
    };
    m.detach_session(detached_midflight).await?;
    // 脱离后立即用受限入口打断也必须拒绝且不触发打断门控。
    assert!(matches!(
        m.interrupt_owned_child(&parent_a.id, detached_midflight)
            .await,
        Err(SessionError::InvalidInput(_))
    ));

    release.notify_one();
    stop_all.await??;
    wait_done(&mut rx, interrupted_id, true).await?;
    assert_eq!(
        m.get_session(interrupted_id).await?.status,
        SessionStatus::Idle
    );
    assert_eq!(
        m.get_session(detached_midflight).await?.status,
        SessionStatus::WaitingApproval
    );
    assert!(!store.is_auto_continue_paused(detached_midflight).await?);

    // 仍归属但已空闲的子会话返回 Idle，不修改父暂停标记。
    store.set_auto_continue_paused(&parent_a.id, false).await?;
    assert!(matches!(
        m.interrupt_owned_child(&parent_a.id, interrupted_id).await,
        Err(SessionError::Idle)
    ));
    assert!(!store.is_auto_continue_paused(&parent_a.id).await?);

    m.shutdown_all().await;
    let _ = tokio::fs::remove_dir_all(&root).await;
    Ok(())
}

#[tokio::test]
async fn owned_child_question_and_escalate_recheck_ownership_and_archive() -> TestResult {
    let (m, _store, root, work_dir) = question_manager(None).await?;
    let mut rx = m.subscribe();
    let cwd = Some(work_dir.to_string_lossy().into_owned());

    let parent_a = m
        .create_session(mock_params(cwd.clone(), None, None))
        .await?;
    let parent_b = m
        .create_session(mock_params(cwd.clone(), None, None))
        .await?;
    let child_a = spawn_child(&m, &parent_a.id, "A子", cwd.clone()).await?;
    let child_b = spawn_child(&m, &parent_b.id, "B子", cwd).await?;

    for (pid, cid) in [(&parent_a.id, &child_a), (&parent_b.id, &child_b)] {
        m.dispatch_child_turn(pid, cid, Uuid::new_v4(), "ask")
            .await?;
        wait_ev(
            &mut rx,
            cid,
            |e| matches!(e, Event::QuestionRequested { request } if request.awaiting_parent),
        )
        .await?;
    }

    // 跨父代答与上报均在子锁内被拒，不得改变 A 子待父状态。
    assert!(matches!(
        m.respond_owned_child_question(&parent_b.id, &child_a, "q-1", "跨父代答")
            .await,
        Err(SessionError::InvalidInput(_))
    ));
    assert!(matches!(
        m.escalate_owned_child_request(&parent_b.id, &child_a, "q-1")
            .await,
        Err(SessionError::InvalidInput(_))
    ));
    assert!(
        m.get_session_detail(&child_a, None, None)
            .await?
            .pending_questions
            .iter()
            .any(|q| q.id == "q-1" && q.awaiting_parent)
    );

    // A 子脱离后，旧父既不能代答也不能上报（返回错误而非幂等 Ok(false)）；人工仍可回答。
    m.detach_session(&child_a).await?;
    assert!(matches!(
        m.respond_owned_child_question(&parent_a.id, &child_a, "q-1", "旧父代答")
            .await,
        Err(SessionError::InvalidInput(_))
    ));
    assert!(matches!(
        m.escalate_owned_child_request(&parent_a.id, &child_a, "q-1")
            .await,
        Err(SessionError::InvalidInput(_))
    ));
    m.respond_question(&child_a, "q-1", "独立人工答复").await?;
    wait_done(&mut rx, &child_a, false).await?;

    // B 父正常上报后无权再代答；再次上报幂等返回 Ok(false)。
    assert!(
        m.escalate_owned_child_request(&parent_b.id, &child_b, "q-1")
            .await?
    );
    assert!(
        !m.escalate_owned_child_request(&parent_b.id, &child_b, "q-1")
            .await?
    );
    assert!(matches!(
        m.respond_owned_child_question(&parent_b.id, &child_b, "q-1", "升级后抢答")
            .await,
        Err(SessionError::InvalidInput(_))
    ));
    m.respond_question(&child_b, "q-1", "B人工答复").await?;
    wait_done(&mut rx, &child_b, false).await?;

    // 父归档级联子归档后，停止/代答/上报均被拒绝。
    let git = ForbidGitOps::default();
    m.archive_session(&parent_b.id, true, &git).await?;
    assert!(matches!(
        m.interrupt_owned_child(&parent_b.id, &child_b).await,
        Err(SessionError::Archived)
    ));
    assert!(matches!(
        m.respond_owned_child_question(&parent_b.id, &child_b, "q-1", "归档代答")
            .await,
        Err(SessionError::Archived)
    ));
    assert!(matches!(
        m.escalate_owned_child_request(&parent_b.id, &child_b, "q-1")
            .await,
        Err(SessionError::Archived)
    ));

    m.shutdown_all().await;
    let _ = tokio::fs::remove_dir_all(&root).await;
    Ok(())
}

#[tokio::test]
async fn archive_forbids_direct_child_and_preserves_legacy_worktree_without_git() -> TestResult {
    let h = super::super::harness().await?;
    let (m, git, mut rx) = (&h.manager, ForbidGitOps::default(), h.manager.subscribe());
    let cwd = Some(h.dir.to_string_lossy().into_owned());

    let parent = m
        .create_session(mock_params(cwd.clone(), None, None))
        .await?;
    let legacy_child_id = Uuid::new_v4().to_string();
    let legacy_cwd = h.dir.join("legacy-user-dir");
    let legacy_wt_dir = h
        .dir
        .join("sessions")
        .join(&legacy_child_id)
        .join("worktree");
    tokio::fs::create_dir_all(&legacy_cwd).await?;
    tokio::fs::create_dir_all(&legacy_wt_dir).await?;
    let cwd_file = legacy_cwd.join("uncommitted.txt");
    let wt_file = legacy_wt_dir.join("legacy-branch-work.txt");
    tokio::fs::write(&cwd_file, "保留旧用户目录改动").await?;
    tokio::fs::write(&wt_file, "保留旧版隔离目录未合并改动").await?;

    let legacy_child = m
        .create_child_session(CreateChildParams {
            id: legacy_child_id.clone(),
            parent_id: parent.id.clone(),
            roster_row_id: "legacy".into(),
            title: "旧版带分支子会话".into(),
            provider: ProviderKind::Mock,
            model: "fake-model".into(),
            effort: None,
            fast: false,
            thinking: false,
            context_tier: None,
            cwd: Some(legacy_cwd.to_string_lossy().into_owned()),
            worktree_branch: Some("mesh/legacy-feature".into()),
            worktree_base_branch: Some("main".into()),
            permission: PermissionMode::Ask,
        })
        .await?;
    let detached = spawn_child(m, &parent.id, "独立子会话", cwd).await?;
    m.detach_session(&detached).await?;
    start_blocked(m, &mut rx, &legacy_child.id).await?;

    // 禁止单独归档附属子会话，且不得触发任何 Git 调用或停掉子会话。
    assert!(matches!(
        m.archive_session(&legacy_child.id, true, &git).await,
        Err(SessionError::InvalidInput(_))
    ));
    assert_eq!(git.calls.load(Ordering::SeqCst), 0);
    let still_active = m.get_session(&legacy_child.id).await?;
    assert!(!still_active.archived && still_active.status == SessionStatus::WaitingApproval);

    // 归档主会话级联停机并归档附属子会话，全程零 Git 调用，旧目录、分支字段与文件完好保留。
    let archived_parent = m.archive_session(&parent.id, true, &git).await?;
    assert!(archived_parent.archived);
    assert_eq!(git.calls.load(Ordering::SeqCst), 0);
    let archived_child = m.get_session(&legacy_child.id).await?;
    assert!(archived_child.archived && archived_child.status == SessionStatus::Idle);
    assert_eq!(
        archived_child.cwd.as_deref(),
        Some(legacy_cwd.to_string_lossy().as_ref())
    );
    assert_eq!(
        archived_child.worktree_branch.as_deref(),
        Some("mesh/legacy-feature")
    );
    assert_eq!(
        tokio::fs::read_to_string(&cwd_file).await?,
        "保留旧用户目录改动"
    );
    assert_eq!(
        tokio::fs::read_to_string(&wt_file).await?,
        "保留旧版隔离目录未合并改动"
    );
    assert!(!m.get_session(&detached).await?.archived);

    // 已归档附属子会话仍禁止单独归档或单独恢复。
    assert!(matches!(
        m.archive_session(&legacy_child.id, true, &git).await,
        Err(SessionError::InvalidInput(_))
    ));
    assert!(matches!(
        m.archive_session(&legacy_child.id, false, &git).await,
        Err(SessionError::InvalidInput(_))
    ));

    // 已脱离的独立会话可单独归档与恢复，同样不碰 Git。
    assert!(m.archive_session(&detached, true, &git).await?.archived);
    assert!(!m.archive_session(&detached, false, &git).await?.archived);

    // 恢复主会话级联恢复旧版子会话，工作目录与未合并文件仍完好。
    let restored = m.archive_session(&parent.id, false, &git).await?;
    assert!(!restored.archived);
    assert!(!m.get_session(&legacy_child.id).await?.archived);
    assert_eq!(git.calls.load(Ordering::SeqCst), 0);
    assert_eq!(
        tokio::fs::read_to_string(&cwd_file).await?,
        "保留旧用户目录改动"
    );
    assert_eq!(
        tokio::fs::read_to_string(&wt_file).await?,
        "保留旧版隔离目录未合并改动"
    );

    m.shutdown_all().await;
    let _ = tokio::fs::remove_dir_all(&h.dir).await;
    Ok(())
}
