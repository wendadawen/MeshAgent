//! 协作会话层测试夹具与授权/派工生命周期回归。

mod continue_and_read;
mod deferred_question;
mod followup;
mod live;
mod probe_cache;
mod settle;

use std::collections::BTreeMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use mesh_protocol::{CollabTurnStatus, Event, PermissionMode, ProviderKind, QuestionItem};
use mesh_providers::{DriverEvent, ProviderError, SessionDriver};
use tokio::sync::Mutex;
use uuid::Uuid;

pub(super) use crate::sessions::test_support::TestResult;
pub(super) use crate::sessions::test_support::events::{
    batch_prompt, start_blocked, wait_event, wait_turn_finished,
};
use crate::sessions::test_support::fake_driver::{
    FakeDriver, FakeDriverConfig, TurnContext, TurnHook,
};
use crate::sessions::test_support::{TestHub, mock_delegation_map};

fn collab_turn_hook(ctx: &TurnContext<'_>) -> Result<bool, ProviderError> {
    // 断流续接会在当前提示前拼入恢复前缀，测试指令始终位于末行。
    let cmd = ctx.text.lines().last().unwrap_or(ctx.text);
    if cmd == "[LAUNCH_ERR]" {
        return Err(ProviderError::Process("模拟启动失败".into()));
    }
    if cmd == "[BLOCK]" {
        ctx.emit(DriverEvent::ApprovalRequested {
            approval_id: "ap-1".into(),
            tool_name: "shell".into(),
            summary: "等待审批".into(),
            detail: None,
        });
        return Ok(true);
    }
    if matches!(cmd, "[DEFERRED_Q]" | "[DEFERRED_HOLD]") {
        ctx.emit(DriverEvent::QuestionRequested {
            question_id: "q-def".into(),
            items: vec![QuestionItem {
                id: "q1".into(),
                prompt: "请确认".into(),
                options: Vec::new(),
                multi_select: false,
                required: false,
                allow_text: true,
            }],
            deferred: true,
        });
        if cmd == "[DEFERRED_Q]" {
            ctx.finish(true);
        }
        return Ok(true);
    }
    if cmd == "[CRASH]" {
        ctx.emit(DriverEvent::TextDelta {
            text: "partial-before-crash".into(),
        });
        ctx.close();
        return Ok(true);
    }
    if cmd == "[HOLD]" {
        ctx.emit(DriverEvent::TextDelta {
            text: "before-detach-output".into(),
        });
        return Ok(true);
    }
    if let Some(rest) = cmd.strip_prefix("[LONG:") {
        let chunk = rest.trim_end_matches(']');
        for i in 0..10 {
            ctx.emit(DriverEvent::TextDelta {
                text: format!("{chunk}-{i:02}|"),
            });
        }
        ctx.finish(true);
        return Ok(true);
    }
    if ctx.text.contains("[FAIL]") {
        ctx.finish_err("子任务执行失败");
        return Ok(true);
    }
    ctx.emit(DriverEvent::TextDelta {
        text: format!("out:{}", ctx.text),
    });
    ctx.finish(true);
    Ok(true)
}

pub(super) struct CollabHarness {
    pub(super) hub: TestHub,
    pub(super) fail_open: Arc<AtomicBool>,
    pub(super) fail_send: Arc<AtomicBool>,
    pub(super) sent: Arc<Mutex<Vec<String>>>,
}

impl std::ops::Deref for CollabHarness {
    type Target = TestHub;
    fn deref(&self) -> &Self::Target {
        &self.hub
    }
}

pub(super) async fn setup() -> TestResult<CollabHarness> {
    let fail_open = Arc::new(AtomicBool::new(false));
    let fail_send = Arc::new(AtomicBool::new(false));
    let sent = Arc::new(Mutex::new(Vec::new()));
    let hook: TurnHook = Arc::new(collab_turn_hook);
    let drivers: Vec<Arc<dyn SessionDriver>> = vec![
        Arc::new(FakeDriver::from_config(FakeDriverConfig {
            models: vec!["mock-a".into(), "mock-b".into()],
            default_effort: None,
            supports_image: false,
            native_compact: false,
            fail_open: Arc::clone(&fail_open),
            fail_send: Arc::clone(&fail_send),
            log: Arc::clone(&sent),
            turn_hook: Some(Arc::clone(&hook)),
            ..FakeDriverConfig::new(ProviderKind::Mock)
        })),
        Arc::new(FakeDriver::from_config(FakeDriverConfig {
            models: vec!["gpt-5".into()],
            default_effort: None,
            supports_image: false,
            available: Arc::new(AtomicBool::new(false)),
            native_compact: false,
            turn_hook: Some(hook),
            ..FakeDriverConfig::new(ProviderKind::Codex)
        })),
    ];
    let hub = TestHub::with_drivers("collab-test", drivers).await?;
    Ok(CollabHarness {
        hub,
        fail_open,
        fail_send,
        sent,
    })
}

pub(super) async fn set_delegated(
    h: &CollabHarness,
    map: BTreeMap<ProviderKind, Vec<String>>,
) -> TestResult {
    h.hub.set_delegated(map).await?;
    Ok(())
}

pub(super) async fn create_parent_and_child(
    h: &CollabHarness,
    title: &str,
) -> TestResult<(String, String)> {
    let parent = h
        .create_session(
            ProviderKind::Mock,
            Some("mock-a"),
            Some("主会话"),
            Some(PermissionMode::Auto),
        )
        .await?;
    let child = create_child(h, &parent.id, title, "mock-a", PermissionMode::Auto).await?;
    Ok((parent.id, child))
}

pub(super) async fn create_child(
    h: &CollabHarness,
    parent_id: &str,
    title: &str,
    model: &str,
    permission: PermissionMode,
) -> TestResult<String> {
    Ok(h.hub
        .create_child(parent_id, title, model, permission)
        .await?
        .id)
}

#[tokio::test]
async fn dispatch_records_exact_turns_excludes_direct_chat_and_cleans_launch_failures() -> TestResult
{
    let h = setup().await?;
    set_delegated(&h, mock_delegation_map(&["mock-a"])).await?;
    let (parent_id, child_id) = create_parent_and_child(&h, "研发子").await?;
    let mut rx = h.manager.subscribe();

    // 1. 第 1 轮派工：按准确 turn_id 落盘启动与终态，附着子会话不置 unread。
    let t1 = Uuid::new_v4();
    let started1 = h
        .manager
        .dispatch_collab_turn(&parent_id, &child_id, t1, "task-one")
        .await?;
    assert_eq!(
        (started1.turn_id.as_str(), started1.round),
        (t1.to_string().as_str(), 1)
    );
    assert_eq!(started1.status, CollabTurnStatus::Running);
    assert!(started1.start_seq.is_some());
    let fin1 = wait_turn_finished(&mut rx, &child_id, Some(&t1.to_string())).await?;
    let turns = h
        .manager
        .list_collab_turns(&parent_id, Some(&child_id), false)
        .await?;
    assert_eq!(turns.len(), 1);
    assert_eq!(
        (turns[0].status, turns[0].end_seq, turns[0].handled_at),
        (CollabTurnStatus::Done, Some(fin1.seq), None)
    );
    assert!(!h.manager.get_session(&child_id).await?.unread);

    // 2. 人工直聊子会话：绝不写入 collab_turns，也不污染父读取。
    h.manager
        .send_message(&child_id, "human-private-msg", Vec::new(), false)
        .await?;
    wait_turn_finished(&mut rx, &child_id, None).await?;
    assert_eq!(
        h.manager
            .list_collab_turns(&parent_id, Some(&child_id), false)
            .await?
            .len(),
        1
    );
    let r1 = h
        .manager
        .read_collab_turn(&parent_id, &child_id, None, None)
        .await?;
    assert_eq!(
        (r1.turn.turn_id.as_str(), r1.text.as_str()),
        (t1.to_string().as_str(), "out:task-one")
    );

    // 3. send_turn 启动失败与 open 失败：绝不遗留 Running，同步失败也不触发自动续跑。
    let t_launch = Uuid::new_v4();
    assert!(
        h.manager
            .dispatch_collab_turn(&parent_id, &child_id, t_launch, "[LAUNCH_ERR]")
            .await
            .is_err()
    );
    let rows = h
        .manager
        .list_collab_turns(&parent_id, Some(&child_id), false)
        .await?;
    let failed_row = rows
        .iter()
        .find(|t| t.turn_id == t_launch.to_string())
        .ok_or("缺少失败轮记录")?;
    assert_eq!(failed_row.status, CollabTurnStatus::Error);
    assert!(failed_row.handled_at.is_some());
    assert!(rows.iter().all(|t| t.status != CollabTurnStatus::Running));

    let child2 = create_child(&h, &parent_id, "拉起失败子", "mock-a", PermissionMode::Auto).await?;
    h.fail_open.store(true, Ordering::SeqCst);
    assert!(
        h.manager
            .dispatch_collab_turn(&parent_id, &child2, Uuid::new_v4(), "never-start")
            .await
            .is_err()
    );
    h.fail_open.store(false, Ordering::SeqCst);
    assert!(
        h.manager
            .list_collab_turns(&parent_id, Some(&child2), false)
            .await?
            .is_empty()
    );

    // 4. 运行中打断：记为 Interrupted 且同步置 handled_at；驱动异常退出：闭合为 Error 待父处理。
    let t_int = Uuid::new_v4();
    h.manager
        .dispatch_collab_turn(&parent_id, &child_id, t_int, "[BLOCK]")
        .await?;
    wait_event(&mut rx, |e| {
        e.session_id.as_deref() == Some(child_id.as_str())
            && matches!(e.event, Event::ApprovalRequested { .. })
    })
    .await?;
    h.manager.interrupt_session(&child_id).await?;
    wait_turn_finished(&mut rx, &child_id, Some(&t_int.to_string())).await?;
    let t_crash = Uuid::new_v4();
    h.manager
        .dispatch_collab_turn(&parent_id, &child_id, t_crash, "[CRASH]")
        .await?;
    wait_turn_finished(&mut rx, &child_id, Some(&t_crash.to_string())).await?;
    let all = h
        .manager
        .list_collab_turns(&parent_id, Some(&child_id), false)
        .await?;
    let int_row = all
        .iter()
        .find(|t| t.turn_id == t_int.to_string())
        .ok_or("缺少打断轮")?;
    let crash_row = all
        .iter()
        .find(|t| t.turn_id == t_crash.to_string())
        .ok_or("缺少崩溃轮")?;
    assert_eq!(int_row.status, CollabTurnStatus::Interrupted);
    assert!(int_row.handled_at.is_some());
    assert_eq!(crash_row.status, CollabTurnStatus::Error);
    assert!(crash_row.handled_at.is_none());
    assert!(all.iter().all(|t| t.status != CollabTurnStatus::Running));
    Ok(())
}

#[test]
fn clean_model_ids_trims_drops_empty_and_dedups_in_order() {
    let cleaned = super::clean_model_ids(vec![
        " b ".into(),
        "".into(),
        "a".into(),
        "b".into(),
        "   ".into(),
        "a ".into(),
    ]);
    assert_eq!(cleaned, ["b", "a"]);
}

#[tokio::test]
async fn cold_child_deferred_awaiting_parent_question_wakes_and_escalates() -> TestResult {
    let h = setup().await?;
    set_delegated(&h, mock_delegation_map(&["mock-a"])).await?;
    let (parent_id, child_id) = create_parent_and_child(&h, "冷态异步提问子").await?;
    let child_session = h.manager.get_session(&child_id).await?;
    let req = mesh_protocol::QuestionRequest {
        id: "q-cold".into(),
        session_id: child_id.clone(),
        items: vec![QuestionItem {
            id: "i1".into(),
            prompt: "冷态确认方案".into(),
            options: Vec::new(),
            multi_select: false,
            required: false,
            allow_text: true,
        }],
        deferred: true,
        awaiting_parent: true,
        created_at: 42,
    };
    h.store
        .save_session_events(
            &child_session,
            vec![Event::QuestionRequested { request: req }],
        )
        .await?;
    assert!(!h.manager.lives.lock().await.contains_key(&child_id));

    let mut rx = h.manager.subscribe();
    let woke = h
        .manager
        .try_collab_wake_for_question(&parent_id, &child_id, "q-cold", 42, || {
            Some("请处理冷态子会话提问".into())
        })
        .await?;
    assert!(woke, "冷态子会话待父异步提问不得被唤醒路径静默吞掉");
    assert!(!h.manager.lives.lock().await.contains_key(&child_id));
    wait_event(&mut rx, |e| {
        e.session_id.as_deref() == Some(parent_id.as_str())
            && matches!(e.event, Event::TurnFinished { .. })
    })
    .await?;

    assert!(
        h.manager
            .escalate_owned_child_request(&parent_id, &child_id, "q-cold")
            .await?
    );
    assert!(
        h.manager
            .list_collab_pending_questions(Some(&parent_id))
            .await
            .is_empty()
    );
    let detail = h.manager.get_session_detail(&child_id, None).await?;
    assert_eq!(detail.pending_questions.len(), 1);
    assert!(detail.pending_questions[0].deferred);
    assert!(!detail.pending_questions[0].awaiting_parent);
    Ok(())
}

#[tokio::test]
async fn respond_owned_child_question_allocates_round_after_driver_warmup() -> TestResult {
    let h = setup().await?;
    set_delegated(&h, mock_delegation_map(&["mock-a"])).await?;
    let (parent_id, child_id) = create_parent_and_child(&h, "并发轮号子").await?;
    let child_session = h.manager.get_session(&child_id).await?;
    let req = mesh_protocol::QuestionRequest {
        id: "q-race".into(),
        session_id: child_id.clone(),
        items: Vec::new(),
        deferred: true,
        awaiting_parent: true,
        created_at: 100,
    };
    h.store
        .save_session_events(
            &child_session,
            vec![Event::QuestionRequested { request: req }],
        )
        .await?;
    let child_live = h.manager.live_for(&child_id).await?;
    let init_guard = child_live.driver_init.lock().await;

    let mgr = Arc::clone(&h.manager);
    let (pid, cid) = (parent_id.clone(), child_id.clone());
    let answer_task = tokio::spawn(async move {
        mgr.respond_owned_child_question(&pid, &cid, "q-race", "continue")
            .await
    });

    tokio::time::timeout(std::time::Duration::from_secs(3), async {
        loop {
            let slotted = crate::util::lock_unpoisoned(&h.manager.dispatch_slots)
                .get(&parent_id)
                .is_some_and(|set| set.contains(&child_id));
            if slotted && child_live.action.try_lock().is_ok() {
                break;
            }
            tokio::task::yield_now().await;
        }
    })
    .await
    .map_err(|_| "等待父代答进入预热阶段超时")?;

    h.store
        .upsert_collab_turn(&mesh_protocol::CollabTurn {
            turn_id: Uuid::new_v4().to_string(),
            parent_id: parent_id.clone(),
            child_id: child_id.clone(),
            round: 1,
            status: CollabTurnStatus::Done,
            start_seq: Some(1),
            end_seq: Some(1),
            error: None,
            handled_at: Some(10),
            created_at: 10,
            finished_at: Some(10),
        })
        .await?;
    drop(init_guard);

    let mut rx = h.manager.subscribe();
    tokio::time::timeout(std::time::Duration::from_secs(3), answer_task).await???;
    wait_event(&mut rx, |e| {
        e.session_id.as_deref() == Some(child_id.as_str())
            && matches!(e.event, Event::TurnFinished { ok: true, .. })
    })
    .await?;
    let turns = h
        .store
        .list_collab_turns(&parent_id, Some(&child_id), false)
        .await?;
    assert_eq!(turns.len(), 2);
    assert_eq!(turns[0].round, 1);
    assert_eq!(turns[1].round, 2);
    assert_eq!(turns[1].status, CollabTurnStatus::Done);
    Ok(())
}
