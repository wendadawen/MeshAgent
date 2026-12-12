//! `Event::CollabTurnUpdated` 实时增量、顺序一致、状态脱敏、断线补齐与隔离边界测试。

use std::collections::{BTreeMap, HashMap};

use mesh_protocol::{
    CollabTurn, CollabTurnStatus, Event, EventEnvelope, PermissionMode, ProviderKind, TurnKind,
};
use uuid::Uuid;

use super::{
    TestResult, create_child, create_parent_and_child, set_delegated, setup, wait_event,
    wait_turn_finished,
};
use crate::sessions::SessionError;
use crate::sessions::handoff_render::render_full_transcript;
use crate::storage::Store;

/// 收集实时广播直到满足条件，同时校验广播序号严格递增。
async fn collect_until(
    rx: &mut tokio::sync::broadcast::Receiver<EventEnvelope>,
    mut pred: impl FnMut(&EventEnvelope) -> bool,
) -> TestResult<Vec<EventEnvelope>> {
    let mut out = Vec::new();
    let mut prev_seq = 0u64;
    tokio::time::timeout(std::time::Duration::from_secs(3), async {
        loop {
            let env = rx.recv().await?;
            assert!(env.seq > prev_seq, "广播序号必须严格递增");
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

fn collab_events<'a>(events: &'a [EventEnvelope], parent_id: &str) -> Vec<&'a CollabTurn> {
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
async fn live_events_and_list_snapshots_strip_payloads_while_turn_read_keeps_error() -> TestResult {
    let h = setup().await?;
    set_delegated(
        &h.store,
        BTreeMap::from([(ProviderKind::Mock, vec!["mock-a".into()])]),
    )
    .await?;
    let (parent_id, child_id) = create_parent_and_child(&h, "实时子").await?;
    let mut rx = h.manager.subscribe();
    let base_seq = h.store.latest_seq().await?;

    // 1. 开始与成功终态紧随子事件同锁按序落盘广播。
    let t_done = Uuid::new_v4();
    let t_done_str = t_done.to_string();
    h.manager
        .dispatch_collab_turn(&parent_id, &child_id, t_done, "SECRET_BODY_ALPHA")
        .await?;
    let batch = collect_until(&mut rx, |e| {
        matches!(
            &e.event,
            Event::CollabTurnUpdated { turn }
                if turn.turn_id == t_done_str && turn.status == CollabTurnStatus::Done
        )
    })
    .await?;
    let started = batch
        .iter()
        .find(|e| matches!(&e.event, Event::TurnStarted { turn_id, .. } if turn_id == &t_done_str))
        .ok_or("缺少 TurnStarted")?;
    let running = batch
        .iter()
        .find(|e| {
            matches!(
                &e.event,
                Event::CollabTurnUpdated { turn }
                    if turn.turn_id == t_done_str && turn.status == CollabTurnStatus::Running
            )
        })
        .ok_or("缺少 Running 事件")?;
    let finished = batch
        .iter()
        .find(|e| matches!(&e.event, Event::TurnFinished { turn_id, .. } if turn_id == &t_done_str))
        .ok_or("缺少 TurnFinished")?;
    let done = batch.last().ok_or("缺少 Done 事件")?;
    assert_eq!(running.seq, started.seq + 1);
    assert_eq!(done.seq, finished.seq + 1);

    // 2. 人工直聊不发 CollabTurnUpdated；失败轮实时事件与列表快照不带原始错误，按轮读取仍可看详情。
    let seq_before_direct = h.store.latest_seq().await?;
    h.manager
        .send_message(&child_id, "HUMAN_PRIVATE_SECRET", Vec::new(), false)
        .await?;
    wait_turn_finished(&mut rx, &child_id, None).await?;
    assert!(
        collab_events(
            &h.store.list_events_since(seq_before_direct, 100).await?,
            &parent_id
        )
        .is_empty()
    );

    let t_fail = Uuid::new_v4();
    let t_fail_str = t_fail.to_string();
    h.manager
        .dispatch_collab_turn(&parent_id, &child_id, t_fail, "[FAIL]")
        .await?;
    wait_event(&mut rx, |e| {
        matches!(
            &e.event,
            Event::CollabTurnUpdated { turn }
                if turn.turn_id == t_fail_str && turn.status == CollabTurnStatus::Error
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

    // 3. 精确处理回执：去重、忽略 Running/未知 ID、幂等重调不重复推送。
    let seq_before_mark = h.store.latest_seq().await?;
    assert_eq!(
        h.manager
            .mark_collab_turns_handled(
                &parent_id,
                &[
                    t_done_str.clone(),
                    t_done_str.clone(),
                    t_run.to_string(),
                    "missing".into()
                ],
            )
            .await?,
        1
    );
    wait_event(&mut rx, |e| {
        matches!(
            &e.event,
            Event::CollabTurnUpdated { turn } if turn.turn_id == t_done_str && turn.handled_at.is_some()
        )
    })
    .await?;
    assert_eq!(
        h.manager
            .mark_collab_turns_handled(&parent_id, std::slice::from_ref(&t_done_str))
            .await?,
        0
    );
    let mark_evs = h.store.list_events_since(seq_before_mark, 100).await?;
    assert_eq!(collab_events(&mark_evs, &parent_id).len(), 1);

    // 4. 实时事件与列表快照均不含 summary 或原始 error 字符串；授权按轮读取与事件回放保留错误详情。
    for turn in collab_events(&h.store.list_events_since(base_seq, 200).await?, &parent_id) {
        assert_eq!((turn.summary.as_ref(), turn.error.as_ref()), (None, None));
        let raw = serde_json::to_string(turn)?;
        assert!(!raw.contains("SECRET_BODY_ALPHA"));
        assert!(!raw.contains("子任务执行失败"));
    }
    let listed_turns = h
        .manager
        .list_collab_turns(&parent_id, Some(&child_id), false)
        .await?;
    let listed_children = h.manager.list_collab_children(&parent_id).await?;
    for turn in listed_turns.iter().chain(listed_children[0].turns.iter()) {
        assert_eq!((turn.summary.as_ref(), turn.error.as_ref()), (None, None));
    }
    let fail_read = h
        .manager
        .read_collab_turn(&parent_id, &child_id, Some(&t_fail_str), None)
        .await?;
    assert_eq!(fail_read.error.as_deref(), Some("子任务执行失败"));
    let fail_evs = h
        .manager
        .list_collab_turn_events(&parent_id, &child_id, &t_fail_str, None, 50)
        .await?;
    assert!(fail_evs.iter().any(|e| matches!(
        &e.event,
        Event::TurnFinished { turn_id, error: Some(err), .. }
            if turn_id == &t_fail_str && err.detail == "子任务执行失败"
    )));
    Ok(())
}

#[tokio::test]
async fn catchup_restores_snapshot_keeps_legacy_and_blocks_post_detach_leak() -> TestResult {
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

    // 1. 断线期间完成 Done + Error 两轮并保留 1 轮运行中，合并续跑只触发 1 次。
    for (tid, text, want) in [
        (Uuid::new_v4(), "part-one", CollabTurnStatus::Done),
        (Uuid::new_v4(), "[FAIL]", CollabTurnStatus::Error),
    ] {
        h.manager
            .dispatch_collab_turn(&parent_id, &c1, tid, text)
            .await?;
        wait_event(&mut rx, |e| {
            matches!(&e.event, Event::CollabTurnUpdated { turn } if turn.turn_id == tid.to_string() && turn.status == want)
        })
        .await?;
    }
    let t_hold = Uuid::new_v4();
    h.manager
        .dispatch_collab_turn(&parent_id, &c2, t_hold, "[HOLD]")
        .await?;
    wait_event(&mut rx, |e| {
        e.session_id.as_deref() == Some(c2.as_str())
            && matches!(&e.event, Event::TextDelta { text } if text.contains("before-detach"))
    })
    .await?;

    assert_eq!(
        h.manager
            .try_collab_continue(&parent_id, |items| format!("merged-{}", items.len()))
            .await?
            .len(),
        2
    );
    wait_turn_finished(&mut rx, &parent_id, None).await?;
    assert!(
        h.manager
            .try_collab_continue(&parent_id, |_| "no-second-wake".into())
            .await?
            .is_empty()
    );

    // 2. 断线补齐折叠后与权威快照 list_collab_children 完全一致。
    let catchup = h.store.list_events_since(since_seq, 500).await?;
    let folded: HashMap<String, CollabTurn> = collab_events(&catchup, &parent_id)
        .into_iter()
        .map(|t| (t.turn_id.clone(), t.clone()))
        .collect();
    let snapshot: HashMap<String, CollabTurn> = h
        .manager
        .list_collab_children(&parent_id)
        .await?
        .into_iter()
        .flat_map(|c| c.turns)
        .map(|t| (t.turn_id.clone(), t))
        .collect();
    assert_eq!(folded, snapshot);

    // 3. 脱离走现有 SessionUpdated，不重复推 CollabTurnUpdated，脱离后新内容零泄露。
    let seq_before_detach = h.store.latest_seq().await?;
    assert_eq!(h.manager.detach_session(&c2).await?.parent_id, None);
    h.manager.interrupt_session(&c2).await?;
    wait_turn_finished(&mut rx, &c2, Some(&t_hold.to_string())).await?;
    h.manager
        .send_message(&c2, "POST_DETACH_SECRET", Vec::new(), false)
        .await?;
    wait_turn_finished(&mut rx, &c2, None).await?;

    let post_detach = h.store.list_events_since(seq_before_detach, 200).await?;
    assert!(post_detach.iter().any(|e| {
        matches!(&e.event, Event::SessionUpdated { session } if session.id == c2 && session.parent_id.is_none())
    }));
    assert!(collab_events(&post_detach, &parent_id).is_empty());
    let snap_after = h
        .manager
        .read_collab_turn(&parent_id, &c2, None, None)
        .await?;
    assert!(snap_after.detached && !snap_after.text.contains("POST_DETACH_SECRET"));

    // 4. 旧版已归档记录可从快照只读还原，读取不写新事件。
    let legacy_id =
        create_child(&h, &parent_id, "旧归档子", "mock-a", PermissionMode::Auto).await?;
    let mut legacy = h.manager.get_session(&legacy_id).await?;
    legacy.archived = true;
    h.store.save_session(&legacy).await?;
    let seq_before_read = h.store.latest_seq().await?;
    let children = h.manager.list_collab_children(&parent_id).await?;
    assert!(
        children
            .iter()
            .any(|c| c.child_id == legacy_id && c.archived && !c.detached)
    );
    assert!(
        h.store
            .list_events_since(seq_before_read, 50)
            .await?
            .is_empty()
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
        matches!(&e.event, Event::CollabTurnUpdated { turn } if turn.turn_id == tid_str && turn.status == CollabTurnStatus::Done)
    })
    .await?;

    assert_eq!(
        h.manager
            .try_collab_continue(&parent_id, |_| "merge-once".into())
            .await?
            .len(),
        1
    );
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
            .try_collab_continue(&parent_id, |_| "no-rewake".into())
            .await?
            .is_empty()
    );

    let detail = h
        .manager
        .get_session_detail(&parent_id, None, Some(200))
        .await?;
    assert_eq!(collab_events(&detail.events, &parent_id).len(), 3);
    let user_msgs: Vec<&str> = detail
        .events
        .iter()
        .filter_map(|e| match &e.event {
            Event::UserMessage { text, .. } => Some(text.as_str()),
            _ => None,
        })
        .collect();
    assert_eq!(user_msgs, vec!["hello-parent"]);

    let transcript = render_full_transcript(&detail.events);
    assert!(transcript.contains("hello-parent"));
    assert!(!transcript.contains(&tid_str) && !transcript.contains(&child_id));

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

fn startless_turn(
    turn_id: &str,
    parent_id: &str,
    child_id: &str,
    round: u32,
    status: CollabTurnStatus,
    end_seq: Option<u64>,
    error: Option<&str>,
) -> CollabTurn {
    let terminal = status != CollabTurnStatus::Running;
    CollabTurn {
        turn_id: turn_id.into(),
        parent_id: parent_id.into(),
        child_id: child_id.into(),
        round,
        status,
        start_seq: None,
        end_seq,
        summary: None,
        error: error.map(str::to_owned),
        handled_at: terminal.then_some(100),
        created_at: 50,
        finished_at: terminal.then_some(100),
    }
}

async fn send_direct(
    manager: &crate::sessions::SessionManager,
    rx: &mut tokio::sync::broadcast::Receiver<EventEnvelope>,
    session_id: &str,
    text: &str,
) -> TestResult<u64> {
    manager
        .send_message(session_id, text, Vec::new(), false)
        .await?;
    Ok(wait_turn_finished(rx, session_id, None).await?.seq)
}

#[tokio::test]
async fn legacy_snapshot_blocks_agent_read_allows_human_replay_and_keeps_unstarted_running()
-> TestResult {
    let h = setup().await?;
    let models = BTreeMap::from([(ProviderKind::Mock, vec!["mock-a".into()])]);
    set_delegated(&h.store, models).await?;
    let (parent_id, c_hist) = create_parent_and_child(&h, "旧历史子").await?;
    let mut rx = h.manager.subscribe();

    // 1. start_seq=None 的旧历史快照（含人工直聊与错误）：Agent 不可读正文或错误，真人按截止序号回看且不越界。
    send_direct(&h.manager, &mut rx, &c_hist, "LEGACY_DIRECT_SECRET").await?;
    let cutoff_hist = send_direct(&h.manager, &mut rx, &c_hist, "[FAIL]").await?;
    let legacy_tid = format!("legacy-history:{c_hist}");
    h.store
        .upsert_collab_turn(&startless_turn(
            &legacy_tid,
            &parent_id,
            &c_hist,
            1,
            CollabTurnStatus::Error,
            Some(cutoff_hist),
            Some("LEGACY_STORED_ERR"),
        ))
        .await?;
    send_direct(&h.manager, &mut rx, &c_hist, "AFTER_CUTOFF_SECRET").await?;
    for tid in [Some(legacy_tid.as_str()), None] {
        assert!(matches!(
            h.manager
                .read_collab_turn(&parent_id, &c_hist, tid, None)
                .await,
            Err(SessionError::InvalidInput(_))
        ));
    }
    let replay = h
        .manager
        .list_collab_turn_events(&parent_id, &c_hist, &legacy_tid, None, 100)
        .await?;
    let replay_json = serde_json::to_string(&replay)?;
    assert!(!replay.is_empty() && replay.iter().all(|e| e.seq <= cutoff_hist));
    assert!(replay_json.contains("LEGACY_DIRECT_SECRET"));
    assert!(!replay_json.contains("AFTER_CUTOFF_SECRET"));
    assert!(
        h.manager
            .list_collab_turn_events(&parent_id, &c_hist, &legacy_tid, Some(cutoff_hist), 50)
            .await?
            .is_empty()
    );

    // 2. 同一子会话后续发起真实派工（含 start_seq）：正常轮次不受影响，旧快照仍拒绝 Agent 读取。
    let t_real = Uuid::new_v4();
    h.manager
        .dispatch_collab_turn(&parent_id, &c_hist, t_real, "REAL_DISPATCH_BODY")
        .await?;
    wait_turn_finished(&mut rx, &c_hist, Some(&t_real.to_string())).await?;
    let latest_read = h
        .manager
        .read_collab_turn(&parent_id, &c_hist, None, None)
        .await?;
    assert_eq!(latest_read.turn.turn_id, t_real.to_string());
    assert_eq!(latest_read.text, "out:REAL_DISPATCH_BODY");
    assert!(matches!(
        h.manager
            .read_collab_turn(&parent_id, &c_hist, Some(&legacy_tid), None)
            .await,
        Err(SessionError::InvalidInput(_))
    ));
    let after_real = h
        .manager
        .list_collab_turn_events(&parent_id, &c_hist, &legacy_tid, None, 100)
        .await?;
    assert!(after_real.iter().all(|e| e.seq <= cutoff_hist));
    assert!(!serde_json::to_string(&after_real)?.contains("REAL_DISPATCH_BODY"));

    // 3. 无真实轮次的旧子脱离快照：Agent 拒读，真人仅回看脱离前，不漏脱离后内容。
    let c_det = create_child(&h, &parent_id, "旧脱离子", "mock-a", PermissionMode::Auto).await?;
    let cutoff_det = send_direct(&h.manager, &mut rx, &c_det, "LEGACY_BEFORE_DETACH").await?;
    h.manager.detach_session(&c_det).await?;
    send_direct(&h.manager, &mut rx, &c_det, "POST_DETACH_LEGACY_SECRET").await?;
    assert!(matches!(
        h.manager
            .read_collab_turn(&parent_id, &c_det, None, None)
            .await,
        Err(SessionError::InvalidInput(_))
    ));
    let det_tid = format!("legacy-detach:{c_det}");
    let det_replay = h
        .manager
        .list_collab_turn_events(&parent_id, &c_det, &det_tid, None, 100)
        .await?;
    let det_json = serde_json::to_string(&det_replay)?;
    assert!(det_json.contains("LEGACY_BEFORE_DETACH"));
    assert!(!det_json.contains("POST_DETACH_LEGACY_SECRET"));
    assert!(det_replay.iter().all(|e| e.seq <= cutoff_det));

    // 4. 空起点空终点与 0 截止旧快照：Agent 拒读，真人回看为空，绝不泄漏后来追加内容。
    let c_empty = create_child(&h, &parent_id, "空旧子", "mock-a", PermissionMode::Auto).await?;
    for (tid, round, end_seq) in [
        ("legacy-empty-none", 1, None),
        ("legacy-empty-zero", 2, Some(0)),
    ] {
        let row = startless_turn(
            tid,
            &parent_id,
            &c_empty,
            round,
            CollabTurnStatus::Done,
            end_seq,
            None,
        );
        h.store.upsert_collab_turn(&row).await?;
    }
    send_direct(&h.manager, &mut rx, &c_empty, "LATER_AFTER_EMPTY_SECRET").await?;
    for tid in ["legacy-empty-none", "legacy-empty-zero"] {
        assert!(matches!(
            h.manager
                .read_collab_turn(&parent_id, &c_empty, Some(tid), None)
                .await,
            Err(SessionError::InvalidInput(_))
        ));
        assert!(
            h.manager
                .list_collab_turn_events(&parent_id, &c_empty, tid, None, 50)
                .await?
                .is_empty()
        );
    }

    // 5. 未启动的真实派工状态（Running + start_seq=None + end_seq=None）：保留状态且不泄漏先前直聊。
    let c_wait = create_child(&h, &parent_id, "未启动子", "mock-a", PermissionMode::Auto).await?;
    send_direct(&h.manager, &mut rx, &c_wait, "PRE_DISPATCH_DIRECT").await?;
    let unstarted = startless_turn(
        "unstarted-real-turn",
        &parent_id,
        &c_wait,
        1,
        CollabTurnStatus::Running,
        None,
        None,
    );
    h.store.upsert_collab_turn(&unstarted).await?;
    let waiting = h
        .manager
        .read_collab_turn(&parent_id, &c_wait, Some("unstarted-real-turn"), None)
        .await?;
    assert_eq!(waiting.turn.status, CollabTurnStatus::Running);
    assert!(waiting.text.is_empty() && !waiting.truncated && waiting.error.is_none());
    assert!(!waiting.detached);
    assert!(
        h.manager
            .list_collab_turn_events(&parent_id, &c_wait, "unstarted-real-turn", None, 50)
            .await?
            .is_empty()
    );
    Ok(())
}
