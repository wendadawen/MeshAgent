//! 协作回执一致性回归：撤权保成果、子提问受限唤醒/暂停直交人/禁旧队列与伪 UserMessage、超长分批回执。

use std::collections::{BTreeMap, HashSet};
use std::time::Duration;

use mesh_protocol::{
    CollabTurn, CollabTurnStatus, DecisionActor, Event, PermissionMode, ProviderKind, TurnKind,
};
use serde_json::json;
use uuid::Uuid;

use super::{
    count_parent_system_turns, create_parent, make_harness, set_delegated_models, spawn_mock_child,
    wait_session_ev,
};
use crate::sessions::{CreateChildParams, PendingCollabTurn};
use crate::storage::Store;
use crate::team::events::format_collab_continue_batch;

async fn unhandled_len(
    sessions: &crate::sessions::SessionManager,
    parent_id: &str,
    child_id: Option<&str>,
) -> Result<usize, String> {
    Ok(sessions
        .list_collab_turns(parent_id, child_id, true)
        .await
        .map_err(|e| e.to_string())?
        .len())
}

async fn count_user_messages(
    sessions: &crate::sessions::SessionManager,
    session_id: &str,
) -> Result<usize, String> {
    let detail = sessions
        .get_session_detail(session_id, None, Some(400))
        .await
        .map_err(|e| e.to_string())?;
    Ok(detail
        .events
        .iter()
        .filter(|e| matches!(e.event, Event::UserMessage { .. }))
        .count())
}

#[tokio::test]
async fn revoking_delegation_preserves_unhandled_turns_until_reauthorized() -> Result<(), String> {
    let (store, sessions, coord, work_dir, base) = make_harness(Duration::from_secs(5)).await?;
    set_delegated_models(
        &store,
        &sessions,
        &coord,
        BTreeMap::from([(ProviderKind::Mock, vec!["mock-fast".into()])]),
    )
    .await?;
    let mut rx = sessions.subscribe();
    let parent = create_parent(
        &sessions,
        &work_dir,
        "撤权保成果父",
        PermissionMode::Auto,
        None,
    )
    .await?;

    // 派出处于待提问阻塞的子任务，再撤销全部授权（MCP 切为 history-only）。
    let (child_id, turn_id) =
        spawn_mock_child(&coord, &parent.id, "撤权子", "[ask_question]").await?;
    let q_ev = wait_session_ev(
        &mut rx,
        &child_id,
        |ev| matches!(ev, Event::QuestionRequested { request } if request.awaiting_parent),
    )
    .await?;
    let q_id = match q_ev.event {
        Event::QuestionRequested { request } => request.id,
        _ => return Err("预期 QuestionRequested".into()),
    };
    // 等父会话完成提问唤醒回合，确保后续统计基线干净。
    wait_session_ev(&mut rx, &parent.id, |ev| {
        matches!(ev, Event::TurnFinished { ok: true, .. })
    })
    .await?;
    let sys_before =
        count_parent_system_turns(&sessions, &mut rx, &parent.id, "before-revoke-barrier").await?;

    // 撤销全部授权：待处理提问应立即转人工；人工回答后子轮次完成，不得唤醒父也不得标记 handled。
    set_delegated_models(&store, &sessions, &coord, BTreeMap::new()).await?;
    wait_session_ev(&mut rx, &child_id, |ev| {
        matches!(ev, Event::RequestEscalated { request_id, is_question: true } if request_id == &q_id)
    })
    .await?;
    sessions
        .respond_question(&child_id, &q_id, "人工回答继续")
        .await
        .map_err(|e| e.to_string())?;
    wait_session_ev(
        &mut rx,
        &child_id,
        |ev| matches!(ev, Event::TurnFinished { turn_id: tid, ok: true, .. } if tid == &turn_id),
    )
    .await?;

    let sys_after_revoke =
        count_parent_system_turns(&sessions, &mut rx, &parent.id, "after-revoke-barrier").await?;
    assert_eq!(
        sys_after_revoke, sys_before,
        "撤销全部授权后子完成绝不可唤醒 history-only 父会话"
    );
    let unhandled = sessions
        .list_collab_turns(&parent.id, Some(&child_id), true)
        .await
        .map_err(|e| e.to_string())?;
    assert_eq!(
        unhandled.len(),
        1,
        "撤权后子成果必须保持未处理，绝不可被吞掉"
    );
    assert_eq!(unhandled[0].turn_id, turn_id);

    // 恢复授权本身不得盲唤醒全局空闲会话，保留成果仅由本会话新指令/完成事件推进。
    let user_before = count_user_messages(&sessions, &parent.id).await?;
    set_delegated_models(
        &store,
        &sessions,
        &coord,
        BTreeMap::from([(ProviderKind::Mock, vec!["mock-fast".into()])]),
    )
    .await?;
    assert_eq!(
        unhandled_len(&sessions, &parent.id, Some(&child_id)).await?,
        1
    );

    let (queued, _) = sessions
        .send_message(&parent.id, "resume-after-regrant", Vec::new(), false)
        .await
        .map_err(|e| e.to_string())?;
    assert!(!queued, "仅修改全局设置不得后台盲唤醒占住空闲父会话");
    wait_session_ev(&mut rx, &parent.id, |ev| {
        matches!(ev, Event::TurnFinished { ok: true, .. })
    })
    .await?;
    wait_session_ev(&mut rx, &parent.id, |ev| {
        matches!(
            ev,
            Event::TurnStarted {
                kind: TurnKind::System,
                ..
            }
        )
    })
    .await?;
    wait_session_ev(&mut rx, &parent.id, |ev| {
        matches!(ev, Event::TurnFinished { ok: true, .. })
    })
    .await?;
    assert_eq!(
        unhandled_len(&sessions, &parent.id, Some(&child_id)).await?,
        0
    );
    assert_eq!(
        count_user_messages(&sessions, &parent.id).await?,
        user_before + 1
    );

    coord.shutdown();
    let _ = std::fs::remove_dir_all(base);
    Ok(())
}

#[tokio::test]
async fn child_question_never_writes_user_message_or_old_queue_and_escalates_when_paused()
-> Result<(), String> {
    let (store, sessions, coord, work_dir, base) = make_harness(Duration::from_millis(250)).await?;
    set_delegated_models(
        &store,
        &sessions,
        &coord,
        BTreeMap::from([(ProviderKind::Mock, vec!["mock-fast".into()])]),
    )
    .await?;
    let mut rx = sessions.subscribe();
    let parent = create_parent(
        &sessions,
        &work_dir,
        "提问边界父",
        PermissionMode::Auto,
        None,
    )
    .await?;

    // 1. 父会话忙且有真人排队时子提问：不写 UserMessage、不塞 system_queue；运行中父仍可直接代答。
    sessions
        .send_message(&parent.id, "[ask_question]", Vec::new(), false)
        .await
        .map_err(|e| e.to_string())?;
    let gate_ev = wait_session_ev(&mut rx, &parent.id, |ev| {
        matches!(ev, Event::QuestionRequested { .. })
    })
    .await?;
    let gate_id = match gate_ev.event {
        Event::QuestionRequested { request } => request.id,
        _ => return Err("预期父门控提问".into()),
    };
    let (queued, _) = sessions
        .send_message(&parent.id, "human-priority-msg", Vec::new(), false)
        .await
        .map_err(|e| e.to_string())?;
    assert!(queued);

    let (busy_child, busy_turn) =
        spawn_mock_child(&coord, &parent.id, "忙态提问子", "[ask_question]").await?;
    let bq_ev = wait_session_ev(
        &mut rx,
        &busy_child,
        |ev| matches!(ev, Event::QuestionRequested { request } if request.awaiting_parent),
    )
    .await?;
    let bq_id = match bq_ev.event {
        Event::QuestionRequested { request } => request.id,
        _ => return Err("预期忙态子提问".into()),
    };
    coord
        .call_tool(
            &parent.id,
            "mesh_team_decide_request",
            &json!({
                "child_id": busy_child,
                "request_id": bq_id,
                "action": "answer",
                "answer": "父忙中主动代答"
            }),
        )
        .await?;
    wait_session_ev(&mut rx, &busy_child, |ev| {
        matches!(
            ev,
            Event::QuestionResolved {
                resolved_by: DecisionActor::ParentSession,
                ..
            }
        )
    })
    .await?;
    wait_session_ev(
        &mut rx,
        &busy_child,
        |ev| matches!(ev, Event::TurnFinished { turn_id, ok: true, .. } if turn_id == &busy_turn),
    )
    .await?;
    let _ = coord
        .call_tool(
            &parent.id,
            "mesh_team_read_child",
            &json!({ "child_id": busy_child, "turn_id": busy_turn }),
        )
        .await?;

    // 放行父门控：真人排队必须先执行，且绝不残留任何已结束提问的唤醒或伪 UserMessage。
    sessions
        .respond_question(&parent.id, &gate_id, "放行父门控")
        .await
        .map_err(|e| e.to_string())?;
    wait_session_ev(&mut rx, &parent.id, |ev| {
        matches!(ev, Event::TurnFinished { ok: true, .. })
    })
    .await?;
    wait_session_ev(
        &mut rx,
        &parent.id,
        |ev| matches!(ev, Event::UserMessage { text, .. } if text == "human-priority-msg"),
    )
    .await?;
    wait_session_ev(&mut rx, &parent.id, |ev| {
        matches!(ev, Event::TurnFinished { ok: true, .. })
    })
    .await?;
    assert_eq!(
        count_parent_system_turns(&sessions, &mut rx, &parent.id, "after-busy-q").await?,
        0,
        "已回答的子提问不得残留系统唤醒"
    );
    assert_eq!(
        count_user_messages(&sessions, &parent.id).await?,
        3,
        "子提问绝不可冒充 UserMessage（仅 3 条真实用户输入）"
    );

    // 2. 请求已结束时调用受限原语返回 Ok(false)，不唤醒也不写 UserMessage。
    assert!(
        !sessions
            .try_collab_wake_for_question(&parent.id, &busy_child, &bq_id, "ended-question")
            .await
            .map_err(|e| e.to_string())?
    );

    // 3. 父会话停止（暂停自动继续）后新到子提问：直接上报给人，不唤醒父也不写 UserMessage。
    sessions
        .send_message(&parent.id, "[ask_question]", Vec::new(), false)
        .await
        .map_err(|e| e.to_string())?;
    wait_session_ev(&mut rx, &parent.id, |ev| {
        matches!(ev, Event::QuestionRequested { .. })
    })
    .await?;
    sessions
        .interrupt_session(&parent.id)
        .await
        .map_err(|e| e.to_string())?;
    wait_session_ev(&mut rx, &parent.id, |ev| {
        matches!(
            ev,
            Event::TurnFinished {
                interrupted: true,
                ..
            }
        )
    })
    .await?;
    assert!(
        store
            .is_auto_continue_paused(&parent.id)
            .await
            .map_err(|e| e.to_string())?
    );

    let user_before_pause_q = count_user_messages(&sessions, &parent.id).await?;
    let (paused_child, paused_turn) =
        spawn_mock_child(&coord, &parent.id, "暂停期提问子", "[ask_question]").await?;
    let pq_ev = wait_session_ev(
        &mut rx,
        &paused_child,
        |ev| matches!(ev, Event::QuestionRequested { request } if request.awaiting_parent),
    )
    .await?;
    let pq_id = match pq_ev.event {
        Event::QuestionRequested { request } => request.id,
        _ => return Err("预期暂停期子提问".into()),
    };
    wait_session_ev(&mut rx, &paused_child, |ev| {
        matches!(ev, Event::RequestEscalated { request_id, is_question: true } if request_id == &pq_id)
    })
    .await?;
    sessions
        .respond_question(&paused_child, &pq_id, "人工直接接手")
        .await
        .map_err(|e| e.to_string())?;
    wait_session_ev(
        &mut rx,
        &paused_child,
        |ev| matches!(ev, Event::TurnFinished { turn_id, ok: true, .. } if turn_id == &paused_turn),
    )
    .await?;
    assert_eq!(
        count_user_messages(&sessions, &parent.id).await?,
        user_before_pause_q,
        "暂停态子提问不得写入 UserMessage"
    );
    let sys_turns_while_paused = sessions
        .get_session_detail(&parent.id, None, Some(400))
        .await
        .map_err(|e| e.to_string())?
        .events
        .iter()
        .filter(|e| {
            matches!(
                e.event,
                Event::TurnStarted {
                    kind: TurnKind::System,
                    ..
                }
            )
        })
        .count();
    assert_eq!(sys_turns_while_paused, 0, "暂停态子提问不得唤醒父会话");

    // 4. 父空闲且未暂停时子提问：受限系统唤醒（无 UserMessage），父未答时按超时上报且不循环重唤醒。
    sessions
        .send_message(&parent.id, "resume-parent", Vec::new(), false)
        .await
        .map_err(|e| e.to_string())?;
    wait_session_ev(&mut rx, &parent.id, |ev| {
        matches!(ev, Event::TurnFinished { ok: true, .. })
    })
    .await?;
    // 消费暂停期间完成的那 1 轮，便于单独观察提问唤醒。
    let _ = coord
        .call_tool(
            &parent.id,
            "mesh_team_read_child",
            &json!({ "child_id": paused_child, "turn_id": paused_turn }),
        )
        .await?;
    let user_before_idle_q = count_user_messages(&sessions, &parent.id).await?;
    let (idle_child, idle_turn) =
        spawn_mock_child(&coord, &parent.id, "空闲提问子", "[ask_question]").await?;
    let iq_ev = wait_session_ev(
        &mut rx,
        &idle_child,
        |ev| matches!(ev, Event::QuestionRequested { request } if request.awaiting_parent),
    )
    .await?;
    let iq_id = match iq_ev.event {
        Event::QuestionRequested { request } => request.id,
        _ => return Err("预期空闲子提问".into()),
    };
    wait_session_ev(&mut rx, &parent.id, |ev| {
        matches!(
            ev,
            Event::TurnStarted {
                kind: TurnKind::System,
                ..
            }
        )
    })
    .await?;
    wait_session_ev(&mut rx, &parent.id, |ev| {
        matches!(ev, Event::TurnFinished { ok: true, .. })
    })
    .await?;
    wait_session_ev(&mut rx, &idle_child, |ev| {
        matches!(ev, Event::RequestEscalated { request_id, is_question: true } if request_id == &iq_id)
    })
    .await?;
    sessions
        .respond_question(&idle_child, &iq_id, "超时人工回答")
        .await
        .map_err(|e| e.to_string())?;
    wait_session_ev(
        &mut rx,
        &idle_child,
        |ev| matches!(ev, Event::TurnFinished { turn_id, ok: true, .. } if turn_id == &idle_turn),
    )
    .await?;
    assert_eq!(
        count_user_messages(&sessions, &parent.id).await?,
        user_before_idle_q,
        "空闲提问唤醒绝不可写入 UserMessage"
    );

    coord.shutdown();
    let _ = std::fs::remove_dir_all(base);
    Ok(())
}

#[tokio::test]
async fn overlong_merge_batches_only_mark_delivered_turns_handled() -> Result<(), String> {
    // 1. 纯格式化分批校验：60 项 × 10 轮（UUID 级长度 > 15_500）严格分批，仅已呈现轮次入回执且全量无遗漏。
    let mut remaining = Vec::with_capacity(600);
    for c in 0..60 {
        let cid = format!("child-{c:02}-{}", Uuid::new_v4());
        for r in 1..=10 {
            remaining.push(PendingCollabTurn {
                child_title: format!("子任务{c}"),
                turn: CollabTurn {
                    turn_id: Uuid::new_v4().to_string(),
                    parent_id: "p1".into(),
                    child_id: cid.clone(),
                    round: r,
                    status: if r == 10 {
                        CollabTurnStatus::Error
                    } else {
                        CollabTurnStatus::Done
                    },
                    start_seq: Some(1),
                    end_seq: Some(2),
                    summary: None,
                    error: None,
                    handled_at: None,
                    created_at: 1,
                    finished_at: Some(2),
                },
            });
        }
    }
    let mut batches = 0usize;
    let mut delivered_all = HashSet::new();
    while !remaining.is_empty() {
        batches += 1;
        assert!(batches <= 8, "分批投递必须在有限步内收敛");
        let (prompt, delivered) = format_collab_continue_batch(&remaining);
        assert!(!delivered.is_empty());
        assert!(prompt.chars().count() <= 15_500);
        if batches == 1 {
            assert!(
                delivered.len() < 600,
                "超长集合首批不得将全部未呈现轮次一次标处理"
            );
            assert!(prompt.contains("其余"));
        }
        let batch_set: HashSet<String> = delivered.iter().cloned().collect();
        for id in &delivered {
            assert!(
                prompt.contains(id),
                "回执 turn_id={id} 必须在提示词中真实可见"
            );
            assert!(delivered_all.insert(id.clone()), "禁止重复交付同一 turn_id");
        }
        remaining.retain(|item| !batch_set.contains(&item.turn.turn_id));
    }
    assert_eq!(delivered_all.len(), 600);
    assert!(batches >= 2);

    // 2. 端到端会话层 + 事件循环：450 轮超长未处理成果分批消费，首批后未呈现轮次仍保持未处理，随后自动收敛到 0。
    let (store, sessions, coord, work_dir, base) = make_harness(Duration::from_secs(5)).await?;
    set_delegated_models(
        &store,
        &sessions,
        &coord,
        BTreeMap::from([(ProviderKind::Mock, vec!["mock-fast".into()])]),
    )
    .await?;
    let mut rx = sessions.subscribe();
    let parent = create_parent(
        &sessions,
        &work_dir,
        "超长分批父",
        PermissionMode::Auto,
        None,
    )
    .await?;
    let mut child_ids = Vec::with_capacity(45);
    for idx in 0..45 {
        let cid = format!("batch-child-{idx:02}-{}", Uuid::new_v4());
        sessions
            .create_child_session(CreateChildParams {
                id: cid.clone(),
                parent_id: parent.id.clone(),
                roster_row_id: String::new(),
                title: format!("批量子{idx}"),
                provider: ProviderKind::Mock,
                model: "mock-fast".into(),
                effort: None,
                fast: false,
                thinking: false,
                context_tier: None,
                cwd: Some(work_dir.to_string_lossy().into_owned()),
                worktree_branch: None,
                worktree_base_branch: None,
                permission: PermissionMode::Auto,
            })
            .await
            .map_err(|e| e.to_string())?;
        for r in 1..=10 {
            let turn = CollabTurn {
                turn_id: Uuid::new_v4().to_string(),
                parent_id: parent.id.clone(),
                child_id: cid.clone(),
                round: r,
                status: CollabTurnStatus::Done,
                start_seq: Some(1),
                end_seq: Some(2),
                summary: None,
                error: None,
                handled_at: None,
                created_at: 1,
                finished_at: Some(2),
            };
            store
                .upsert_collab_turn(&turn)
                .await
                .map_err(|e| e.to_string())?;
        }
        child_ids.push(cid);
    }
    assert_eq!(unhandled_len(&sessions, &parent.id, None).await?, 450);

    // 触发首批：仅消费首批可见轮次，未呈现轮次保持未处理；父完成后事件循环自动续投剩余批次直至归零。
    let first_batch = sessions
        .try_collab_continue_batch(&parent.id, format_collab_continue_batch)
        .await
        .map_err(|e| e.to_string())?;
    assert!(!first_batch.is_empty() && first_batch.len() < 450);
    assert_eq!(
        unhandled_len(&sessions, &parent.id, None).await?,
        450 - first_batch.len()
    );

    // 等待全部批次自动收尾（严格有限步）。
    for _ in 0..4 {
        wait_session_ev(&mut rx, &parent.id, |ev| {
            matches!(ev, Event::TurnFinished { ok: true, .. })
        })
        .await?;
        if unhandled_len(&sessions, &parent.id, None).await? == 0 {
            break;
        }
    }
    assert_eq!(unhandled_len(&sessions, &parent.id, None).await?, 0);
    assert_eq!(count_user_messages(&sessions, &parent.id).await?, 0);

    coord.shutdown();
    let _ = std::fs::remove_dir_all(base);
    Ok(())
}
