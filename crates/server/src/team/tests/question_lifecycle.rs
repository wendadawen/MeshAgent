//! 协作提问生命周期回归：子会话打断、失败/退流、同步/异步提问终态、父失败与迟到事件防复活。

use std::sync::Arc;
use std::time::Duration;

use mesh_protocol::{
    ErrorCode, Event, PermissionMode, QuestionItem, QuestionOption, SessionStatus,
};
use mesh_providers::{DriverEvent, SessionDriver};
use serde_json::{Value, json};
use tokio::sync::Notify;
use uuid::Uuid;

use super::{
    FakeDriver, FakeDriverConfig, TeamCoordinator, TeamHarness, count_parent_system_turns,
    count_system_turns, err, make_harness, make_team_harness, wait_question_request,
    wait_session_ev, wait_turn_done, with_gated_parent,
};

/// 在 `MockDriver` 之上附加可控脚本钩子（供提问生命周期与重复完成重放测试共用）。
pub(super) fn scripted_mock_driver(release: Arc<Notify>) -> Arc<dyn SessionDriver> {
    let hook = Arc::new(
        move |ctx: &crate::sessions::test_support::fake_driver::TurnContext<'_>| {
            const MARKERS: [&str; 7] = [
                "[fail_after_question]",
                "[drop_after_question]",
                "[done_without_answer]",
                "[deferred_question]",
                "[fail_on_signal]",
                "[double_finish]",
                "[late_finish_after_stop]",
            ];
            if !MARKERS.iter().any(|k| ctx.text.contains(k)) {
                return Ok(false);
            }
            let text = ctx.text.to_owned();
            let tx_slot = Arc::clone(ctx.tx_slot);
            let late_tx = ctx.clone_tx();
            let release = Arc::clone(&release);
            tokio::spawn(async move {
                let emit = |ev: DriverEvent| {
                    if let Ok(g) = tx_slot.lock()
                        && let Some(s) = g.as_ref()
                    {
                        let _ = s.send(ev);
                    }
                };
                let finish = |ok: bool| DriverEvent::TurnFinished {
                    ok,
                    interrupted: false,
                    error: (!ok).then(|| ErrorCode::TurnFailed.into()),
                    usage: None,
                };
                if text.contains("[double_finish]") {
                    emit(DriverEvent::TextDelta {
                        text: "double-finish-body".into(),
                    });
                    emit(finish(true));
                    emit(finish(true));
                    // 同一管道里的后续事件作为屏障，不靠延时猜测结束帧是否已处理。
                    emit(DriverEvent::ContextUpdated {
                        used: 123,
                        limit: Some(1_000),
                    });
                    return;
                }
                if text.contains("[late_finish_after_stop]") {
                    if let Some(s) = late_tx.as_ref() {
                        let _ = s.send(DriverEvent::TextDelta {
                            text: "before-archive-body".into(),
                        });
                    }
                    release.notified().await;
                    if let Some(s) = late_tx.as_ref() {
                        let _ = s.send(finish(true));
                    }
                    return;
                }
                if text.contains("[fail_on_signal]") {
                    release.notified().await;
                    emit(finish(false));
                    return;
                }
                let deferred = text.contains("[deferred_question]");
                emit(DriverEvent::QuestionRequested {
                    question_id: format!("q-script-{}", Uuid::new_v4()),
                    items: vec![
                        QuestionItem {
                            id: "q1".into(),
                            prompt: "请确认继续方案？".into(),
                            options: vec![QuestionOption {
                                id: "a".into(),
                                label: "继续".into(),
                                description: None,
                            }],
                            multi_select: false,
                            required: false,
                            allow_text: true,
                        },
                        QuestionItem {
                            id: "q2".into(),
                            prompt: "请选择检查项".into(),
                            options: vec![
                                QuestionOption {
                                    id: "lint".into(),
                                    label: "静态检查".into(),
                                    description: None,
                                },
                                QuestionOption {
                                    id: "unit".into(),
                                    label: "单测".into(),
                                    description: None,
                                },
                            ],
                            multi_select: true,
                            required: false,
                            allow_text: true,
                        },
                    ],
                    deferred,
                });
                if deferred {
                    emit(finish(true));
                    return;
                }
                release.notified().await;
                if text.contains("[fail_after_question]") {
                    emit(finish(false));
                } else if text.contains("[done_without_answer]") {
                    emit(finish(true));
                } else if text.contains("[drop_after_question]")
                    && let Ok(mut g) = tx_slot.lock()
                {
                    let _ = g.take();
                }
            });
            Ok(true)
        },
    );
    Arc::new(FakeDriver::from_config(FakeDriverConfig {
        turn_hook: Some(hook),
        ..FakeDriverConfig::wrapping_mock()
    }))
}

async fn make_scripted_harness(
    escalation_timeout: Duration,
) -> Result<(TeamHarness, Arc<Notify>), String> {
    let release = Arc::new(Notify::new());
    let h = make_team_harness(
        escalation_timeout,
        vec![scripted_mock_driver(Arc::clone(&release))],
    )
    .await?;
    Ok((h, release))
}

fn extract_pending_ids(val: &Value) -> Vec<String> {
    val["pending_questions"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|q| q["request_id"].as_str().map(str::to_owned))
        .collect()
}

async fn child_pending_ids(
    coord: &Arc<TeamCoordinator>,
    parent_id: &str,
    child_id: &str,
) -> Result<Vec<String>, String> {
    let raw = coord
        .call_tool(parent_id, "mesh_team_list_children", &json!({}))
        .await?;
    let val: Value = serde_json::from_str(&raw).map_err(err)?;
    let child = val["children"]
        .as_array()
        .ok_or("缺少 children")?
        .iter()
        .find(|c| c["child_id"].as_str() == Some(child_id))
        .ok_or("未找到目标子会话")?;
    Ok(extract_pending_ids(child))
}

async fn read_child_pending_ids(
    coord: &Arc<TeamCoordinator>,
    parent_id: &str,
    child_id: &str,
) -> Result<Vec<String>, String> {
    let raw = coord
        .call_tool(
            parent_id,
            "mesh_team_read_child",
            &json!({ "child_id": child_id }),
        )
        .await?;
    let val: Value = serde_json::from_str(&raw).map_err(err)?;
    Ok(extract_pending_ids(&val))
}

async fn wait_child_pending(
    coord: &Arc<TeamCoordinator>,
    parent_id: &str,
    child_id: &str,
    timeout: Duration,
    mut pred: impl FnMut(&[String]) -> bool,
    label: &str,
) -> Result<(), String> {
    let deadline = tokio::time::Instant::now() + timeout;
    loop {
        let ids = child_pending_ids(coord, parent_id, child_id).await?;
        if pred(&ids) {
            return Ok(());
        }
        if tokio::time::Instant::now() >= deadline {
            return Err(format!("{label}超时，当前 pending_questions={ids:?}"));
        }
        tokio::task::yield_now().await;
    }
}

async fn wait_child_has_question(
    coord: &Arc<TeamCoordinator>,
    parent_id: &str,
    child_id: &str,
    qid: &str,
) -> Result<(), String> {
    wait_child_pending(
        coord,
        parent_id,
        child_id,
        Duration::from_secs(3),
        |ids| ids.iter().any(|x| x == qid),
        "等待子提问入表",
    )
    .await
}

async fn wait_child_no_questions(
    coord: &Arc<TeamCoordinator>,
    parent_id: &str,
    child_id: &str,
    label: &str,
) -> Result<(), String> {
    wait_child_pending(
        coord,
        parent_id,
        child_id,
        Duration::from_secs(2),
        |ids| ids.is_empty(),
        label,
    )
    .await
}

#[tokio::test]
async fn child_interrupt_clears_pending_question_without_spurious_wake() -> Result<(), String> {
    let h = make_harness(Duration::from_secs(30)).await?;
    h.grant_mock_fast().await?;
    let mut rx = h.manager.subscribe();
    let parent = h.create_parent("打断清理父", PermissionMode::Auto).await?;

    with_gated_parent(&h.manager, &mut rx, &parent.id, "放行", async |rx| {
        let (child_id, _) = h
            .spawn_mock_child(&parent.id, "打断子", "[ask_question]")
            .await?;
        let q = wait_question_request(rx, &child_id, Some(true)).await?;
        wait_child_has_question(&h.coord, &parent.id, &child_id, &q.id).await?;

        h.coord
            .call_tool(
                &parent.id,
                "mesh_team_stop_child",
                &json!({ "child_id": child_id }),
            )
            .await?;
        wait_turn_done(rx, &child_id, true).await?;
        wait_child_no_questions(&h.coord, &parent.id, &child_id, "等待打断清理待处理提问").await?;
        assert!(
            read_child_pending_ids(&h.coord, &parent.id, &child_id)
                .await?
                .is_empty()
        );
        Ok(())
    })
    .await?;

    assert_eq!(
        count_parent_system_turns(&h.manager, &mut rx, &parent.id, "after-child-interrupt").await?,
        0,
        "子会话打断后的失效提问不得触发父会话唤醒"
    );
    Ok(())
}

#[tokio::test]
async fn child_failure_driver_exit_and_sync_finish_clear_while_deferred_survives()
-> Result<(), String> {
    let (h, release) = make_scripted_harness(Duration::from_secs(30)).await?;
    h.grant_mock_fast().await?;
    let mut rx = h.manager.subscribe();
    let parent = h.create_parent("失败清理父", PermissionMode::Auto).await?;

    for (title, marker, expect_ok) in [
        ("失败子", "[fail_after_question]", false),
        ("退流子", "[drop_after_question]", false),
        ("同步结束子", "[done_without_answer]", true),
    ] {
        let (cid, tid) = h.spawn_mock_child(&parent.id, title, marker).await?;
        let q = wait_question_request(&mut rx, &cid, Some(true)).await?;
        wait_child_has_question(&h.coord, &parent.id, &cid, &q.id).await?;
        wait_turn_done(&mut rx, &parent.id, false).await?;
        release.notify_one();
        wait_session_ev(&mut rx, &cid, |ev| {
            matches!(ev, Event::TurnFinished { turn_id, ok, .. } if turn_id == &tid && *ok == expect_ok)
        })
        .await?;
        wait_child_no_questions(&h.coord, &parent.id, &cid, title).await?;
        // read_child 会消费协作回执，须先等父会话自动续跑完成，否则抢先读取会使续跑不再发生。
        wait_turn_done(&mut rx, &parent.id, false).await?;
        assert!(
            read_child_pending_ids(&h.coord, &parent.id, &cid)
                .await?
                .is_empty(),
            "{title} 终态后 read_child 不得残留待处理提问"
        );
    }

    let (def_child, def_turn) = h
        .spawn_mock_child(&parent.id, "异步提问子", "[deferred_question]")
        .await?;
    let def_q = wait_question_request(&mut rx, &def_child, Some(true)).await?;
    wait_session_ev(
        &mut rx,
        &def_child,
        |ev| matches!(ev, Event::TurnFinished { turn_id, ok: true, .. } if turn_id == &def_turn),
    )
    .await?;
    wait_child_has_question(&h.coord, &parent.id, &def_child, &def_q.id).await?;
    let pending = h
        .manager
        .list_collab_pending_questions_for_child(&def_child)
        .await;
    let wake = crate::team::prompts::format_question_wake_prompt(&pending[0], 90);
    let list = h
        .call_json(&parent.id, "mesh_team_list_children", &json!({}))
        .await?;
    let read = h
        .call_json(
            &parent.id,
            "mesh_team_read_child",
            &json!({"child_id":def_child}),
        )
        .await?;
    for text in [wake, list.to_string(), read.to_string()] {
        for part in [
            "1. 请确认继续方案",
            "单选",
            "继续",
            "2. 请选择检查项",
            "多选",
            "lint",
            "静态检查",
            "unit",
            "单测",
        ] {
            assert!(text.contains(part), "{part} 缺失 {text}");
        }
    }
    assert!(
        h.manager
            .respond_owned_child_question(&parent.id, &def_child, &def_q.id, "继续")
            .await
            .is_err()
    );
    wait_child_has_question(&h.coord, &parent.id, &def_child, &def_q.id).await?;
    Ok(())
}

#[tokio::test]
async fn parent_failure_escalates_question_without_waking_parent() -> Result<(), String> {
    let (h, release) = make_scripted_harness(Duration::from_secs(30)).await?;
    h.grant_mock_fast().await?;
    let mut rx = h.manager.subscribe();
    let parent = h.create_parent("失败父", PermissionMode::Auto).await?;

    h.manager
        .send_message(&parent.id, "[fail_on_signal]", Vec::new(), false)
        .await
        .map_err(err)?;
    wait_session_ev(&mut rx, &parent.id, |ev| {
        matches!(ev, Event::TurnStarted { .. })
    })
    .await?;

    let (child_id, _) = h
        .spawn_mock_child(&parent.id, "提问子", "[ask_question]")
        .await?;
    let q = wait_question_request(&mut rx, &child_id, Some(true)).await?;
    wait_child_has_question(&h.coord, &parent.id, &child_id, &q.id).await?;

    release.notify_one();
    wait_session_ev(&mut rx, &parent.id, |ev| {
        matches!(ev, Event::TurnFinished { ok: false, .. })
    })
    .await?;
    wait_session_ev(
        &mut rx,
        &child_id,
        |ev| matches!(ev, Event::RequestEscalated { request_id } if request_id == &q.id),
    )
    .await?;
    wait_child_no_questions(&h.coord, &parent.id, &child_id, "等待父失败后清理提问").await?;
    assert_eq!(
        h.manager.get_session(&parent.id).await.map_err(err)?.status,
        SessionStatus::Error
    );
    assert_eq!(
        count_system_turns(&h.manager, &parent.id).await?,
        0,
        "父会话失败时绝不得被错误唤醒"
    );
    Ok(())
}

#[tokio::test]
async fn idle_parent_with_deferred_question_immediately_escalates_child_question_and_keeps_receipts()
-> Result<(), String> {
    let (h, _release) = make_scripted_harness(Duration::from_secs(30)).await?;
    h.grant_mock_fast().await?;
    let mut rx = h.manager.subscribe();
    let parent = h
        .create_parent("挂起提问空闲父", PermissionMode::Auto)
        .await?;

    // 父会话产生 deferred 提问后正常结束回合：status 为 Idle，但挂有待人工处理的 pending_questions。
    h.manager
        .send_message(&parent.id, "[deferred_question]", Vec::new(), false)
        .await
        .map_err(err)?;
    let _parent_q = wait_question_request(&mut rx, &parent.id, None).await?;
    wait_turn_done(&mut rx, &parent.id, false).await?;
    assert_eq!(
        h.manager.get_session(&parent.id).await.map_err(err)?.status,
        SessionStatus::Idle
    );

    // 1. 已完成的子协作轮次回执不得在父挂有 deferred 提问时被消费吞掉。
    let (done_child, done_turn) = h
        .spawn_mock_child(&parent.id, "完工子", "quick-done")
        .await?;
    wait_session_ev(
        &mut rx,
        &done_child,
        |ev| matches!(ev, Event::TurnFinished { turn_id, ok: true, .. } if turn_id == &done_turn),
    )
    .await?;
    let unhandled = h
        .manager
        .list_collab_turns(&parent.id, Some(&done_child), true)
        .await
        .map_err(err)?;
    assert_eq!(
        unhandled.len(),
        1,
        "父挂起人工待决项时协作回执必须保留未消费"
    );

    // 2. 子会话发起隐藏提问：无需等待 30s 超时，必须立即升级转人工，且不唤醒父会话。
    let (q_child, q_turn) = h
        .spawn_mock_child(&parent.id, "提问子", "[ask_question]")
        .await?;
    let child_q = wait_question_request(&mut rx, &q_child, Some(true)).await?;
    wait_session_ev(
        &mut rx,
        &q_child,
        |ev| matches!(ev, Event::RequestEscalated { request_id } if request_id == &child_q.id),
    )
    .await?;
    assert_eq!(count_system_turns(&h.manager, &parent.id).await?, 0);
    h.manager
        .respond_question(&q_child, &child_q.id, "人工直接接手")
        .await
        .map_err(err)?;
    wait_session_ev(
        &mut rx,
        &q_child,
        |ev| matches!(ev, Event::TurnFinished { turn_id, ok: true, .. } if turn_id == &q_turn),
    )
    .await?;
    Ok(())
}

#[tokio::test]
async fn busy_parent_exceeding_escalation_timeout_auto_escalates_child_question()
-> Result<(), String> {
    let h = make_harness(Duration::from_millis(80)).await?;
    h.grant_mock_fast().await?;
    let mut rx = h.manager.subscribe();
    let parent = h
        .create_parent("长期等待审批父", PermissionMode::Auto)
        .await?;

    // 父会话长期停留在 WaitingApproval（Busy），超过 escalation_timeout 后子提问必须按时自动升级给人。
    with_gated_parent(&h.manager, &mut rx, &parent.id, "稍后放行父", async |rx| {
        let (child_id, child_turn) = h
            .spawn_mock_child(&parent.id, "超时升级子", "[ask_question]")
            .await?;
        let q = wait_question_request(rx, &child_id, Some(true)).await?;
        wait_session_ev(
            rx,
            &child_id,
            |ev| matches!(ev, Event::RequestEscalated { request_id } if request_id == &q.id),
        )
        .await?;
        assert!(
            h.coord
                .call_tool(
                    &parent.id,
                    "mesh_team_decide_request",
                    &json!({
                        "child_id": child_id,
                        "request_id": q.id,
                        "action": "answer",
                        "answer": "超时后父无权抢答"
                    }),
                )
                .await
                .is_err()
        );
        h.manager
            .respond_question(&child_id, &q.id, "人工接手拍板")
            .await
            .map_err(err)?;
        wait_session_ev(
            rx,
            &child_id,
            |ev| matches!(ev, Event::TurnFinished { turn_id, ok: true, .. } if turn_id == &child_turn),
        )
        .await?;
        let _ = h
            .coord
            .call_tool(
                &parent.id,
                "mesh_team_read_child",
                &json!({ "child_id": child_id, "turn_id": child_turn }),
            )
            .await?;
        Ok(())
    })
    .await?;

    assert_eq!(
        count_parent_system_turns(&h.manager, &mut rx, &parent.id, "after-busy-timeout").await?,
        0,
        "已按时升级并由人工解决的子提问在父空闲后不得触发陈旧唤醒"
    );
    Ok(())
}
