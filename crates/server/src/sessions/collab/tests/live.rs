//! `Event::CollabTurnUpdated` 实时增量、顺序一致、脱敏、断线补齐、快照还原与边界隔离测试。

use std::collections::{BTreeMap, HashMap};

use mesh_protocol::{
    CollabTurn, CollabTurnStatus, Event, EventEnvelope, PermissionMode, ProviderKind, Session,
    SessionStatus, TurnKind,
};
use uuid::Uuid;

use super::{
    TestResult, create_child, create_parent_and_child, set_delegated, setup, wait_event,
    wait_turn_finished,
};
use crate::sessions::handoff_render::render_full_transcript;
use crate::storage::Store;

/// 收集实时广播直到满足条件，同时校验已收事件的序号严格递增（验证 `publish_lock` 顺序一致性）。
async fn collect_until(
    rx: &mut tokio::sync::broadcast::Receiver<EventEnvelope>,
    mut pred: impl FnMut(&EventEnvelope) -> bool,
) -> TestResult<Vec<EventEnvelope>> {
    let mut out = Vec::new();
    let mut prev_seq = 0u64;
    tokio::time::timeout(std::time::Duration::from_secs(3), async {
        loop {
            let env = rx.recv().await?;
            assert!(
                env.seq > prev_seq,
                "广播序号必须严格递增: prev={prev_seq}, cur={}",
                env.seq
            );
            prev_seq = env.seq;
            let matched = pred(&env);
            out.push(env);
            if matched {
                return Ok::<_, Box<dyn std::error::Error>>(out);
            }
        }
    })
    .await?
}

fn collab_events_for<'a>(events: &'a [EventEnvelope], parent_id: &str) -> Vec<&'a CollabTurn> {
    events
        .iter()
        .filter_map(|env| match &env.event {
            Event::CollabTurnUpdated { turn } => {
                assert_eq!(env.session_id.as_deref(), Some(parent_id));
                Some(turn)
            }
            _ => None,
        })
        .collect()
}

#[tokio::test]
async fn collab_live_emits_ordered_sanitized_events_for_start_terminal_and_exact_handled()
-> TestResult {
    let h = setup().await?;
    set_delegated(
        &h.store,
        BTreeMap::from([(ProviderKind::Mock, vec!["mock-a".into()])]),
    )
    .await?;
    let (parent_id, child_id) = create_parent_and_child(&h, "实时子").await?;
    let mut rx = h.manager.subscribe();
    let base_seq = h.store.latest_seq().await?;

    // 1. 派发成功轮：TurnStarted(child, S) 后紧跟 CollabTurnUpdated(parent, S+1, Running)，
    //    TurnFinished(child, E) 后紧跟 CollabTurnUpdated(parent, E+1, Done)，且绝不含敏感正文。
    let t_done = Uuid::new_v4();
    let t_done_str = t_done.to_string();
    h.manager
        .dispatch_collab_turn(&parent_id, &child_id, t_done, "SECRET_BODY_ALPHA")
        .await?;
    let batch1 = collect_until(&mut rx, |e| {
        e.session_id.as_deref() == Some(parent_id.as_str())
            && matches!(
                &e.event,
                Event::CollabTurnUpdated { turn }
                    if turn.turn_id == t_done_str && turn.status == CollabTurnStatus::Done
            )
    })
    .await?;

    let started = batch1
        .iter()
        .find(|e| matches!(&e.event, Event::TurnStarted { turn_id, .. } if turn_id == &t_done_str))
        .ok_or("缺少子会话 TurnStarted")?;
    let collab_running = batch1
        .iter()
        .find(|e| {
            matches!(
                &e.event,
                Event::CollabTurnUpdated { turn }
                    if turn.turn_id == t_done_str && turn.status == CollabTurnStatus::Running
            )
        })
        .ok_or("缺少 Running 协作事件")?;
    assert_eq!(
        collab_running.session_id.as_deref(),
        Some(parent_id.as_str())
    );
    assert_eq!(collab_running.seq, started.seq + 1);

    let finished = batch1
        .iter()
        .find(|e| matches!(&e.event, Event::TurnFinished { turn_id, .. } if turn_id == &t_done_str))
        .ok_or("缺少子会话 TurnFinished")?;
    let collab_done = batch1.last().ok_or("缺少 Done 协作事件")?;
    assert_eq!(collab_done.session_id.as_deref(), Some(parent_id.as_str()));
    assert_eq!(collab_done.seq, finished.seq + 1);
    if let Event::CollabTurnUpdated { turn } = &collab_done.event {
        assert_eq!(turn.start_seq, Some(started.seq));
        assert_eq!(turn.end_seq, Some(finished.seq));
        assert_eq!(turn.summary, None);
        assert_eq!(turn.error, None);
        assert_eq!(turn.handled_at, None);
    }

    // 2. 人工直聊子会话：绝不产生 CollabTurnUpdated。
    let seq_before_direct = h.store.latest_seq().await?;
    h.manager
        .send_message(&child_id, "HUMAN_PRIVATE_SECRET", Vec::new(), false)
        .await?;
    wait_turn_finished(&mut rx, &child_id, None).await?;
    let direct_events = h.store.list_events_since(seq_before_direct, 100).await?;
    assert!(collab_events_for(&direct_events, &parent_id).is_empty());

    // 3. 失败轮与运行中轮次：验证 Error 终态与精确处理回执（不重复推送，不消费 Running）。
    let t_fail = Uuid::new_v4();
    h.manager
        .dispatch_collab_turn(&parent_id, &child_id, t_fail, "[FAIL]")
        .await?;
    wait_event(&mut rx, |e| {
        matches!(
            &e.event,
            Event::CollabTurnUpdated { turn }
                if turn.turn_id == t_fail.to_string() && turn.status == CollabTurnStatus::Error
        )
    })
    .await?;

    let t_run = Uuid::new_v4();
    h.manager
        .dispatch_collab_turn(&parent_id, &child_id, t_run, "[HOLD]")
        .await?;
    wait_event(&mut rx, |e| {
        matches!(
            &e.event,
            Event::CollabTurnUpdated { turn }
                if turn.turn_id == t_run.to_string() && turn.status == CollabTurnStatus::Running
        )
    })
    .await?;

    let seq_before_mark = h.store.latest_seq().await?;
    let marked = h
        .manager
        .mark_collab_turns_handled(
            &parent_id,
            &[
                t_done_str.clone(),
                t_done_str.clone(),
                t_run.to_string(),
                "unknown-turn".into(),
            ],
        )
        .await?;
    assert_eq!(marked, 1);
    wait_event(&mut rx, |e| {
        matches!(
            &e.event,
            Event::CollabTurnUpdated { turn }
                if turn.turn_id == t_done_str && turn.handled_at.is_some()
        )
    })
    .await?;

    // 重复调用同一 turn_id（即使紧邻同毫秒）：返回 0 且绝不重复广播。
    assert_eq!(
        h.manager
            .mark_collab_turns_handled(&parent_id, std::slice::from_ref(&t_done_str))
            .await?,
        0
    );
    let mark_events = h.store.list_events_since(seq_before_mark, 100).await?;
    let mark_collab = collab_events_for(&mark_events, &parent_id);
    assert_eq!(mark_collab.len(), 1);
    assert_eq!(mark_collab[0].turn_id, t_done_str);
    assert!(mark_collab[0].handled_at.is_some());

    // 4. 校验全量持久化事件不含任何正文/敏感内容，且 publish_collab_turn 自动剥离脏 summary 与非 Error 错误。
    let all_persisted = h.store.list_events_since(base_seq, 200).await?;
    for env in &all_persisted {
        if let Event::CollabTurnUpdated { turn } = &env.event {
            assert_eq!(env.session_id.as_deref(), Some(parent_id.as_str()));
            assert_eq!(turn.summary, None);
            let raw = serde_json::to_string(turn)?;
            assert!(!raw.contains("SECRET_BODY_ALPHA"));
            assert!(!raw.contains("HUMAN_PRIVATE_SECRET"));
        }
    }

    let sanitized_env = h
        .manager
        .publish_collab_turn(CollabTurn {
            turn_id: "manual-check".into(),
            parent_id: parent_id.clone(),
            child_id: child_id.clone(),
            round: 9,
            status: CollabTurnStatus::Done,
            start_seq: Some(1),
            end_seq: Some(2),
            summary: Some("SHOULD_BE_STRIPPED".into()),
            error: Some("NON_ERROR_SHOULD_BE_STRIPPED".into()),
            handled_at: None,
            created_at: 100,
            finished_at: Some(200),
        })
        .await?;
    assert_eq!(
        sanitized_env.session_id.as_deref(),
        Some(parent_id.as_str())
    );
    match sanitized_env.event {
        Event::CollabTurnUpdated { turn } => {
            assert_eq!(turn.summary, None);
            assert_eq!(turn.error, None);
        }
        other => return Err(format!("预期 CollabTurnUpdated，实际 {other:?}").into()),
    }
    Ok(())
}

#[tokio::test]
async fn collab_live_catchup_restores_snapshot_keeps_legacy_and_blocks_post_detach_leak()
-> TestResult {
    let h = setup().await?;
    set_delegated(
        &h.store,
        BTreeMap::from([(ProviderKind::Mock, vec!["mock-a".into()])]),
    )
    .await?;
    let (parent_id, c1) = create_parent_and_child(&h, "补齐子1").await?;
    let c2 = create_child(&h, &parent_id, "补齐子2", "mock-a", PermissionMode::Auto).await?;
    let mut rx = h.manager.subscribe();
    let since_seq = h.store.latest_seq().await?;

    // 1. 断线期间：c1 完成 Done + Error 两轮，c2 保持 Running；合并续跑只触发 1 次并消费 2 轮。
    let t1 = Uuid::new_v4();
    h.manager
        .dispatch_collab_turn(&parent_id, &c1, t1, "part-one")
        .await?;
    wait_event(&mut rx, |e| {
        matches!(
            &e.event,
            Event::CollabTurnUpdated { turn }
                if turn.turn_id == t1.to_string() && turn.status == CollabTurnStatus::Done
        )
    })
    .await?;

    let t2 = Uuid::new_v4();
    h.manager
        .dispatch_collab_turn(&parent_id, &c1, t2, "[FAIL]")
        .await?;
    wait_event(&mut rx, |e| {
        matches!(
            &e.event,
            Event::CollabTurnUpdated { turn }
                if turn.turn_id == t2.to_string() && turn.status == CollabTurnStatus::Error
        )
    })
    .await?;

    let t_hold = Uuid::new_v4();
    h.manager
        .dispatch_collab_turn(&parent_id, &c2, t_hold, "[HOLD]")
        .await?;
    wait_event(&mut rx, |e| {
        e.session_id.as_deref() == Some(c2.as_str())
            && matches!(&e.event, Event::TextDelta { text } if text.contains("before-detach"))
    })
    .await?;

    let consumed = h
        .manager
        .try_collab_continue(&parent_id, |items| format!("merged-{}", items.len()))
        .await?;
    assert_eq!(consumed.len(), 2);
    wait_turn_finished(&mut rx, &parent_id, None).await?;
    assert!(
        h.manager
            .try_collab_continue(&parent_id, |_| "no-second-wake".into())
            .await?
            .is_empty()
    );

    // 2. 重连通过 EventsSince 补齐增量并折叠，与权威快照 list_collab_children 完全一致。
    let catchup = h.store.list_events_since(since_seq, 500).await?;
    let mut folded: HashMap<String, CollabTurn> = HashMap::new();
    for turn in collab_events_for(&catchup, &parent_id) {
        folded.insert(turn.turn_id.clone(), turn.clone());
    }
    let snapshot = h.manager.list_collab_children(&parent_id).await?;
    let snapshot_turns: HashMap<String, CollabTurn> = snapshot
        .iter()
        .flat_map(|c| c.turns.iter().cloned())
        .map(|t| (t.turn_id.clone(), t))
        .collect();
    assert_eq!(folded, snapshot_turns);

    // 3. 脱离走现有 SessionUpdated，不重复推送 CollabTurnUpdated；脱离后新内容绝不泄露给旧父。
    let seq_before_detach = h.store.latest_seq().await?;
    let detached = h.manager.detach_session(&c2).await?;
    assert_eq!(detached.parent_id, None);
    h.manager.interrupt_session(&c2).await?;
    wait_turn_finished(&mut rx, &c2, Some(&t_hold.to_string())).await?;
    h.manager
        .send_message(&c2, "POST_DETACH_SECRET", Vec::new(), false)
        .await?;
    wait_turn_finished(&mut rx, &c2, None).await?;

    let post_detach = h.store.list_events_since(seq_before_detach, 200).await?;
    assert!(
        post_detach.iter().any(|e| {
            matches!(
                &e.event,
                Event::SessionUpdated { session }
                    if session.id == c2 && session.parent_id.is_none()
            )
        }),
        "脱离应由现有 SessionUpdated 通知"
    );
    assert!(
        collab_events_for(&post_detach, &parent_id).is_empty(),
        "脱离及脱离后子会话新活动不得向旧父发送 CollabTurnUpdated"
    );
    let snap_after_detach = h
        .manager
        .read_collab_turn(&parent_id, &c2, None, None)
        .await?;
    assert!(snap_after_detach.detached);
    assert!(!snap_after_detach.text.contains("POST_DETACH_SECRET"));

    // 4. 旧版已归档记录可从权威快照只读还原，且读取不发 CollabTurnUpdated、不消费状态。
    let legacy_id = "legacy-archived-child";
    h.store
        .save_session(&Session {
            id: legacy_id.into(),
            title: "旧归档子".into(),
            provider: ProviderKind::Mock,
            model: "mock-a".into(),
            effort: None,
            fast: false,
            thinking: false,
            context_tier: None,
            agent_profiles: None,
            handoff_after_seq: None,
            cwd: Some(h.work_dir.to_string_lossy().into_owned()),
            permission: PermissionMode::Auto,
            status: SessionStatus::Idle,
            process_alive: false,
            external_id: None,
            parent_id: Some(parent_id.clone()),
            worktree_branch: None,
            worktree_base_branch: None,
            roster_row_id: None,
            roster: Default::default(),
            archived: true,
            unread: false,
            pinned_at: None,
            context_used: None,
            context_limit: 0,
            created_at: 10,
            updated_at: 20,
        })
        .await?;
    let seq_before_read = h.store.latest_seq().await?;
    let children = h.manager.list_collab_children(&parent_id).await?;
    let legacy = children
        .iter()
        .find(|c| c.child_id == legacy_id)
        .ok_or("缺少旧版已归档记录")?;
    assert!(legacy.archived);
    assert!(!legacy.detached);
    assert!(
        h.store
            .list_events_since(seq_before_read, 50)
            .await?
            .is_empty(),
        "只读查询不得写入新事件"
    );
    Ok(())
}

#[tokio::test]
async fn collab_turn_updated_never_enters_chat_handoff_history_or_rewake() -> TestResult {
    let h = setup().await?;
    set_delegated(
        &h.store,
        BTreeMap::from([(ProviderKind::Mock, vec!["mock-a".into()])]),
    )
    .await?;
    let (parent_id, child_id) = create_parent_and_child(&h, "隔离验证子").await?;
    let mut rx = h.manager.subscribe();

    h.manager
        .send_message(&parent_id, "hello-parent", Vec::new(), false)
        .await?;
    wait_turn_finished(&mut rx, &parent_id, None).await?;

    let tid = Uuid::new_v4();
    let tid_str = tid.to_string();
    h.manager
        .dispatch_collab_turn(&parent_id, &child_id, tid, "child-work")
        .await?;
    wait_event(&mut rx, |e| {
        matches!(
            &e.event,
            Event::CollabTurnUpdated { turn }
                if turn.turn_id == tid_str && turn.status == CollabTurnStatus::Done
        )
    })
    .await?;

    // 合并续跑一次：确认父会话持久事件中含开始/终态/已处理 3 条 CollabTurnUpdated。
    let consumed = h
        .manager
        .try_collab_continue(&parent_id, |_| "merge-once".into())
        .await?;
    assert_eq!(consumed.len(), 1);
    wait_event(&mut rx, |e| {
        e.session_id.as_deref() == Some(parent_id.as_str())
            && matches!(
                e.event,
                Event::TurnStarted {
                    kind: TurnKind::System,
                    ..
                }
            )
    })
    .await?;
    wait_turn_finished(&mut rx, &parent_id, None).await?;
    assert!(
        h.manager
            .try_collab_continue(&parent_id, |_| "must-not-rewake".into())
            .await?
            .is_empty()
    );

    let detail = h
        .manager
        .get_session_detail(&parent_id, None, Some(200))
        .await?;
    assert_eq!(collab_events_for(&detail.events, &parent_id).len(), 3);

    // 1. 不进入聊天 UserMessage（仅 1 条真实用户输入）。
    let user_msgs: Vec<&str> = detail
        .events
        .iter()
        .filter_map(|e| match &e.event {
            Event::UserMessage { text, .. } => Some(text.as_str()),
            _ => None,
        })
        .collect();
    assert_eq!(user_msgs, vec!["hello-parent"]);

    // 2. 不进入交接正文。
    let transcript = render_full_transcript(&detail.events);
    assert!(transcript.contains("hello-parent"));
    assert!(!transcript.contains(&tid_str));
    assert!(!transcript.contains(&child_id));
    assert!(!transcript.contains("collab_turn_updated"));

    // 3. 不进入历史查阅切片。
    let latest = h.store.latest_seq().await?;
    let dialogue = h
        .store
        .snapshot_dialogue(&parent_id, latest, latest + 1, 200)
        .await?;
    assert!(
        dialogue
            .iter()
            .all(|e| !matches!(e.event, Event::CollabTurnUpdated { .. }))
    );
    Ok(())
}
