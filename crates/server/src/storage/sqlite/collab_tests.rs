use super::tests::sample_session;
use super::*;
use mesh_protocol::{
    CollabTurn,
    CollabTurnStatus::{self, Done, Interrupted, Running},
    Event,
};

fn session(id: &str, parent_id: Option<&str>, archived: bool) -> Session {
    let mut s = sample_session(
        id,
        &format!("会话-{id}"),
        &format!("/work/{id}"),
        20,
        archived,
    );
    s.external_id = Some(format!("ext-{id}"));
    s.parent_id = parent_id.map(str::to_owned);
    s.created_at = 10;
    s
}

fn turn(
    id: &str,
    parent_id: &str,
    child_id: &str,
    round: u32,
    status: CollabTurnStatus,
) -> CollabTurn {
    CollabTurn {
        turn_id: id.to_owned(),
        parent_id: parent_id.to_owned(),
        child_id: child_id.to_owned(),
        round,
        status,
        start_seq: None,
        end_seq: None,
        summary: Some("不应落盘的摘要".into()),
        error: None,
        handled_at: None,
        created_at: 100 + i64::from(round),
        finished_at: None,
    }
}

async fn seed(store: &SqliteStore, rows: &[(&str, Option<&str>, bool)]) -> Result<(), StoreError> {
    for &(id, parent, archived) in rows {
        store.save_session(&session(id, parent, archived)).await?;
    }
    Ok(())
}

fn seqs(events: &[EventEnvelope]) -> Vec<u64> {
    events.iter().map(|e| e.seq).collect()
}

fn assert_conflict<T>(res: Result<T, StoreError>) {
    assert!(matches!(res, Err(StoreError::Conflict(_))));
}

async fn range_seqs(
    store: &SqliteStore,
    cid: &str,
    start: Option<u64>,
    end: Option<u64>,
    limit: u32,
) -> Result<Vec<u64>, StoreError> {
    Ok(seqs(
        &store
            .list_session_events_range(cid, start, end, limit)
            .await?,
    ))
}

async fn append_text(store: &SqliteStore, session_id: &str, text: &str) -> Result<u64, StoreError> {
    let ev = Event::TextDelta { text: text.into() };
    Ok(store.append_event(Some(session_id), ev).await?.seq)
}

#[tokio::test]
async fn upsert_guards_identity_terminal_state_and_idempotency() -> Result<(), StoreError> {
    let store = SqliteStore::open_in_memory().await?;
    seed(
        &store,
        &[
            ("p1", None, false),
            ("p2", None, false),
            ("p-arch", None, true),
            ("c1", Some("p1"), false),
            ("c-arch", Some("p1"), true),
            ("c-under-arch", Some("p-arch"), false),
            ("c-grand", Some("c1"), false),
        ],
    )
    .await?;

    // 首次 INSERT 归属与归档反向校验：缺会话、错父、归档父/子、非顶层父均拒绝。
    for bad in [
        turn("bad-miss", "p1", "missing", 1, CollabTurnStatus::Running),
        turn("bad-parent", "p2", "c1", 1, CollabTurnStatus::Running),
        turn(
            "bad-arch-p",
            "p-arch",
            "c-under-arch",
            1,
            CollabTurnStatus::Running,
        ),
        turn("bad-arch-c", "p1", "c-arch", 1, CollabTurnStatus::Running),
        turn("bad-nested", "c1", "c-grand", 1, CollabTurnStatus::Running),
    ] {
        assert_conflict(store.upsert_collab_turn(&bad).await);
    }

    let mut t1 = turn("t1", "p1", "c1", 1, CollabTurnStatus::Running);
    let inserted = store.upsert_collab_turn(&t1).await?;
    assert_eq!(inserted.summary, None, "collab_turns 不应持久化原文/摘要");

    // 显式处理回执不得消费 Running 轮次。
    assert_eq!(
        store
            .mark_collab_turns_handled("p1", &["t1".into()], 150)
            .await?,
        0
    );

    // 推进 Running：补齐 start_seq，保留原始 created_at。
    t1.start_seq = Some(10);
    t1.created_at = 999;
    let started = store.upsert_collab_turn(&t1).await?;
    assert_eq!(started.start_seq, Some(10));
    assert_eq!(started.created_at, 101);
    assert_eq!(started.handled_at, None);

    // 身份篡改（父/子/轮号任一变化）必须拒绝。
    let mut wrong_parent = t1.clone();
    wrong_parent.parent_id = "p2".into();
    let mut wrong_child = t1.clone();
    wrong_child.child_id = "c2".into();
    let mut wrong_round = t1.clone();
    wrong_round.round = 2;
    for bad in [&wrong_parent, &wrong_child, &wrong_round] {
        assert_conflict(store.upsert_collab_turn(bad).await);
    }

    // 无效区间拒绝。
    let mut bad_range = t1.clone();
    bad_range.status = CollabTurnStatus::Done;
    bad_range.end_seq = Some(5);
    assert!(matches!(
        store.upsert_collab_turn(&bad_range).await,
        Err(StoreError::Codec(_))
    ));

    // 正常推进到 Done（不传 start_seq 时自动保留既有 start_seq）。
    let mut done = turn("t1", "p1", "c1", 1, CollabTurnStatus::Done);
    done.end_seq = Some(25);
    done.finished_at = Some(200);
    let finished = store.upsert_collab_turn(&done).await?;
    assert_eq!(finished.status, CollabTurnStatus::Done);
    assert_eq!(finished.start_seq, Some(10));
    assert_eq!(finished.end_seq, Some(25));
    assert_eq!(finished.finished_at, Some(200));

    // 确认处理时间后，重复写入相同终态幂等且绝不清空或覆盖 handled_at。
    assert_eq!(
        store
            .mark_collab_turns_handled("p1", &["t1".into()], 300)
            .await?,
        1
    );
    let mut replay = done.clone();
    replay.handled_at = Some(999);
    let replayed = store.upsert_collab_turn(&replay).await?;
    assert_eq!(replayed.handled_at, Some(300));

    // 终态不可回退为 Running，也不可改写为其他终态或扩大 end_seq。
    let mut to_err = done.clone();
    to_err.status = CollabTurnStatus::Error;
    to_err.error = Some("boom".into());
    let mut wider = done.clone();
    wider.end_seq = Some(30);
    for bad in [&t1, &to_err, &wider] {
        assert_conflict(store.upsert_collab_turn(bad).await);
    }

    // 校验空标识拒绝。
    let empty_id = turn(" ", "p1", "c1", 1, CollabTurnStatus::Running);
    assert!(matches!(
        store.upsert_collab_turn(&empty_id).await,
        Err(StoreError::Codec(_))
    ));
    Ok(())
}

#[tokio::test]
async fn list_and_mark_handled_enforce_parent_isolation_and_idempotency() -> Result<(), StoreError>
{
    let store = SqliteStore::open_in_memory().await?;
    seed(
        &store,
        &[
            ("p1", None, false),
            ("p2", None, false),
            ("c1", Some("p1"), false),
            ("c2", Some("p1"), false),
            ("c9", Some("p2"), false),
        ],
    )
    .await?;
    for (id, p, c, round, status, created_at, err) in [
        ("t1", "p1", "c1", 1, CollabTurnStatus::Done, 100, None),
        (
            "t2",
            "p1",
            "c1",
            2,
            CollabTurnStatus::Error,
            110,
            Some("failed"),
        ),
        ("t3", "p1", "c2", 1, CollabTurnStatus::Done, 105, None),
        ("t4", "p2", "c9", 1, CollabTurnStatus::Done, 102, None),
    ] {
        let mut item = turn(id, p, c, round, status);
        item.created_at = created_at;
        item.error = err.map(str::to_owned);
        store.upsert_collab_turn(&item).await?;
    }

    let p1_all = store.list_collab_turns("p1", None, false).await?;
    assert_eq!(
        p1_all
            .iter()
            .map(|t| t.turn_id.as_str())
            .collect::<Vec<_>>(),
        vec!["t1", "t3", "t2"]
    );
    assert_eq!(
        store
            .list_collab_turns("p1", Some("c1"), false)
            .await?
            .len(),
        2
    );
    assert!(
        store
            .list_collab_turns("p1", Some("c9"), false)
            .await?
            .is_empty()
    );

    // 空列表无操作；跨父确认与重复 ID 仅确认 p1 自己的 t1，不触碰 p2。
    assert_eq!(store.mark_collab_turns_handled("p1", &[], 500).await?, 0);
    assert_eq!(
        store
            .mark_collab_turns_handled("p1", &["t1".into(), "t1".into(), "t4".into()], 500)
            .await?,
        1
    );
    assert_eq!(
        store.list_collab_turns("p2", None, true).await?[0].handled_at,
        None
    );

    // 再次确认 t1 不覆盖原 handled_at=500，只新增确认 t2。
    assert_eq!(
        store
            .mark_collab_turns_handled("p1", &["t1".into(), "t2".into()], 800)
            .await?,
        1
    );
    let c1_turns = store.list_collab_turns("p1", Some("c1"), false).await?;
    assert_eq!(
        (c1_turns[0].handled_at, c1_turns[1].handled_at),
        (Some(500), Some(800))
    );
    let unhandled = store.list_collab_turns("p1", None, true).await?;
    assert_eq!(unhandled.len(), 1);
    assert_eq!(unhandled[0].turn_id, "t3");
    Ok(())
}

#[tokio::test]
async fn list_session_events_range_supports_bounds_and_pagination() -> Result<(), StoreError> {
    let store = SqliteStore::open_in_memory().await?;
    let s1 = append_text(&store, "c1", "e1").await?;
    let _other = append_text(&store, "c2", "other").await?;
    let s2 = append_text(&store, "c1", "e2").await?;
    let s3 = append_text(&store, "c1", "e3").await?;
    let s4 = append_text(&store, "c1", "e4").await?;
    let s5 = append_text(&store, "c1", "e5").await?;

    let page1 = store
        .list_session_events_range("c1", Some(s2), Some(s4), 2)
        .await?;
    assert_eq!(seqs(&page1), vec![s2, s3]);
    let page2 = store
        .list_session_events_range("c1", page1.last().map(|e| e.seq + 1), Some(s4), 2)
        .await?;
    assert_eq!(seqs(&page2), vec![s4]);

    assert_eq!(
        range_seqs(&store, "c1", None, Some(s2), 10).await?,
        vec![s1, s2]
    );
    assert_eq!(
        range_seqs(&store, "c1", Some(s4), None, 10).await?,
        vec![s4, s5]
    );
    assert_eq!(range_seqs(&store, "c1", None, None, 10).await?.len(), 5);
    assert!(
        range_seqs(&store, "c1", Some(s4), Some(s2), 10)
            .await?
            .is_empty()
    );
    assert!(
        range_seqs(&store, "c1", Some(s1), Some(s5), 0)
            .await?
            .is_empty()
    );
    Ok(())
}

#[tokio::test]
async fn auto_continue_paused_and_restart_preserve_unhandled_terminal_turns()
-> Result<(), StoreError> {
    let dir = std::env::temp_dir().join(format!("mesh-collab-restart-{}", uuid::Uuid::new_v4()));
    let store = SqliteStore::open(&dir).await?;
    let mut parent = session("p1", None, false);
    store.save_session(&parent).await?;
    seed(
        &store,
        &[("c1", Some("p1"), false), ("c-empty", Some("p1"), false)],
    )
    .await?;

    assert!(!store.is_auto_continue_paused("missing").await?);
    assert!(!store.set_auto_continue_paused("missing", true).await?);
    assert!(!store.is_auto_continue_paused("p1").await?);
    assert!(store.set_auto_continue_paused("p1", true).await?);
    assert!(store.is_auto_continue_paused("p1").await?);

    // 常规 save_session / save_session_events 不能抹掉 auto_continue_paused。
    parent.title = "更新标题".into();
    store.save_session(&parent).await?;
    store
        .save_session_events(&parent, vec![Event::SessionCleared])
        .await?;
    assert!(store.is_auto_continue_paused("p1").await?);

    let c1_s1 = append_text(&store, "c1", "done-output").await?;
    let c1_s2 = append_text(&store, "c1", "running-output").await?;
    let c1_direct = append_text(&store, "c1", "direct-chat-before-unstarted").await?;

    let mut done_unhandled = turn("t-done", "p1", "c1", 1, Done);
    done_unhandled.start_seq = Some(c1_s1);
    done_unhandled.end_seq = Some(c1_s1);
    done_unhandled.finished_at = Some(150);
    store.upsert_collab_turn(&done_unhandled).await?;

    let mut running = turn("t-run", "p1", "c1", 2, Running);
    running.start_seq = Some(c1_s2);
    store.upsert_collab_turn(&running).await?;

    let mut running_no_ev = turn("t-run-noev", "p1", "c-empty", 1, Running);
    running_no_ev.start_seq = Some(99);
    store.upsert_collab_turn(&running_no_ev).await?;

    // 新建未起步轮次（含已有前序/直聊事件与零事件子会话）重启闭合必须固定 end_seq = 0；
    // 已有明确 end_seq 的运行中轮次保持原截止。
    for (tid, cid, round) in [
        ("t-unstarted", "c1", 3),
        ("t-unstarted-empty", "c-empty", 2),
    ] {
        store
            .upsert_collab_turn(&turn(tid, "p1", cid, round, Running))
            .await?;
    }
    let mut running_fixed_end = turn("t-fixed-end", "p1", "c1", 4, Running);
    running_fixed_end.start_seq = Some(c1_s1);
    running_fixed_end.end_seq = Some(c1_s2);
    store.upsert_collab_turn(&running_fixed_end).await?;
    drop(store);

    // 模拟 Hub 重启：即使 sessions 全是 Idle，也必须闭合遗留 Running 轮次，
    // 且保持重启中断与已处理独立、保留未处理终态和 auto_continue_paused。
    let reopened = SqliteStore::open(&dir).await?;
    assert!(reopened.reset_busy_sessions(900).await?.is_empty());
    assert!(reopened.is_auto_continue_paused("p1").await?);
    let _post_empty = append_text(&reopened, "c-empty", "after-restart").await?;

    let turns = reopened.list_collab_turns("p1", None, false).await?;
    let find = |id: &str| {
        turns
            .iter()
            .find(|t| t.turn_id == id)
            .cloned()
            .ok_or_else(|| StoreError::NotFound(id.into()))
    };
    let t_done = find("t-done")?;
    assert_eq!((t_done.status, t_done.handled_at), (Done, None));

    let t_run = find("t-run")?;
    assert_eq!(
        (
            t_run.status,
            t_run.end_seq,
            t_run.finished_at,
            t_run.handled_at
        ),
        (Interrupted, Some(c1_direct), Some(900), None)
    );

    let t_noev = find("t-run-noev")?;
    assert_eq!((t_noev.status, t_noev.end_seq), (Interrupted, Some(99)));

    for (tid, cid) in [("t-unstarted", "c1"), ("t-unstarted-empty", "c-empty")] {
        let t = find(tid)?;
        assert_eq!(
            (
                t.status,
                t.start_seq,
                t.end_seq,
                t.finished_at,
                t.handled_at
            ),
            (Interrupted, None, Some(0), Some(900), None),
            "{tid} 重启后必须固定 end_seq=0"
        );
        assert!(
            range_seqs(&reopened, cid, t.start_seq, t.end_seq, 50)
                .await?
                .is_empty(),
            "{tid} 不得吸入前序、直聊或重启后事件"
        );
    }

    let t_fixed = find("t-fixed-end")?;
    assert_eq!(
        (t_fixed.status, t_fixed.start_seq, t_fixed.end_seq),
        (Interrupted, Some(c1_s1), Some(c1_s2))
    );

    assert!(reopened.set_auto_continue_paused("p1", false).await?);
    assert!(!reopened.is_auto_continue_paused("p1").await?);

    drop(reopened);
    let _ = tokio::fs::remove_dir_all(&dir).await;
    Ok(())
}

#[tokio::test]
async fn detach_collab_child_is_atomic_truncates_scope_without_fabricating_snapshots()
-> Result<(), StoreError> {
    let store = SqliteStore::open_in_memory().await?;
    seed(
        &store,
        &[
            ("p1", None, false),
            ("c1", Some("p1"), false),
            ("c-arch", Some("p1"), true),
            ("c-unstarted", Some("p1"), false),
            ("c-empty", Some("p1"), false),
        ],
    )
    .await?;

    let e1 = append_text(&store, "c1", "r1").await?;
    let e2 = append_text(&store, "c1", "r2-before-detach").await?;

    let mut r1 = turn("t-r1", "p1", "c1", 1, Done);
    r1.start_seq = Some(e1);
    r1.end_seq = Some(e1);
    r1.handled_at = Some(123);
    r1.finished_at = Some(120);
    store.upsert_collab_turn(&r1).await?;

    let mut r2 = turn("t-r2", "p1", "c1", 2, Running);
    r2.start_seq = Some(e2);
    store.upsert_collab_turn(&r2).await?;

    // 错误路径必须整体回滚：错父、已归档、cutoff_seq < start_seq。
    assert_conflict(store.detach_collab_child("p2", "c1", e2, 500).await);
    assert_conflict(store.detach_collab_child("p1", "c-arch", e2, 500).await);
    assert!(matches!(
        store.detach_collab_child("p1", "c1", e2 - 1, 500).await,
        Err(StoreError::Codec(_))
    ));
    assert_eq!(
        store.get_session("c1").await?.and_then(|s| s.parent_id),
        Some("p1".into())
    );
    assert_eq!(
        store.list_collab_turns("p1", Some("c1"), true).await?.len(),
        1
    );

    // 正常脱离：原子截断 Running、标记未处理轮次、保留旧 handled_at、清 parent_id。
    let detached = store.detach_collab_child("p1", "c1", e2, 600).await?;
    assert_eq!(detached.parent_id, None);
    assert_eq!(detached.cwd.as_deref(), Some("/work/c1"));
    assert_eq!(detached.external_id.as_deref(), Some("ext-c1"));
    assert_eq!(store.list_child_sessions("p1", false).await?.len(), 2);

    // 脱离后子会话继续产生新事件，旧快照区间不得泄露新内容，且迟到完成事件不得覆盖终态。
    let e_after = append_text(&store, "c1", "independent-after-detach").await?;
    assert!(e_after > e2);
    let turns = store.list_collab_turns("p1", Some("c1"), false).await?;
    assert_eq!(
        (turns.len(), turns[0].handled_at, turns[0].end_seq),
        (2, Some(123), Some(e1))
    );
    assert_eq!(
        (turns[1].status, turns[1].end_seq, turns[1].handled_at),
        (Interrupted, Some(e2), Some(600))
    );
    assert!(
        store
            .list_collab_turns("p1", Some("c1"), true)
            .await?
            .is_empty()
    );
    assert_eq!(
        range_seqs(&store, "c1", turns[1].start_seq, turns[1].end_seq, 50).await?,
        vec![e2]
    );

    let mut late_finish = r2.clone();
    late_finish.status = Done;
    late_finish.end_seq = Some(e_after);
    assert_conflict(store.upsert_collab_turn(&late_finish).await);
    assert_conflict(
        store
            .upsert_collab_turn(&turn("t-after-detach", "p1", "c1", 3, Running))
            .await,
    );
    assert_conflict(store.detach_collab_child("p1", "c1", e_after, 700).await);

    // 未起步轮次脱离：前序事件与直聊存在且 cutoff > 0，运行中/终态未起步轮次均固定 end_seq=0；
    // 已有明确 end_seq 的运行中轮次保持原截止不变。
    let prev_ev = append_text(&store, "c-unstarted", "prior-round").await?;
    let direct_ev = append_text(&store, "c-unstarted", "direct-before-detach").await?;
    let mut fixed_run = turn("t-det-fixed", "p1", "c-unstarted", 1, Running);
    fixed_run.start_seq = Some(prev_ev);
    fixed_run.end_seq = Some(prev_ev);
    store.upsert_collab_turn(&fixed_run).await?;
    for (tid, round, status) in [
        ("t-det-unstarted", 2, Running),
        ("t-det-done-open", 3, Done),
    ] {
        store
            .upsert_collab_turn(&turn(tid, "p1", "c-unstarted", round, status))
            .await?;
    }
    store
        .detach_collab_child("p1", "c-unstarted", direct_ev, 720)
        .await?;
    let _post = append_text(&store, "c-unstarted", "after-detach").await?;
    let unstarted = store
        .list_collab_turns("p1", Some("c-unstarted"), false)
        .await?;
    assert_eq!(
        (
            unstarted[0].status,
            unstarted[0].end_seq,
            unstarted[0].handled_at
        ),
        (Interrupted, Some(prev_ev), Some(720))
    );
    for (idx, expected) in [(1, Interrupted), (2, Done)] {
        let t = &unstarted[idx];
        assert_eq!(
            (t.status, t.start_seq, t.end_seq, t.handled_at),
            (expected, None, Some(0), Some(720))
        );
        assert!(
            range_seqs(&store, "c-unstarted", t.start_seq, t.end_seq, 50)
                .await?
                .is_empty()
        );
    }

    // 无真实轮次的子会话脱离：仅清空 parent_id，绝不伪造历史快照行。
    let empty_ev = append_text(&store, "c-empty", "direct-only").await?;
    let detached_empty = store
        .detach_collab_child("p1", "c-empty", empty_ev, 750)
        .await?;
    assert_eq!(detached_empty.parent_id, None);
    let _later = append_text(&store, "c-empty", "after-empty-detach").await?;
    assert!(
        store
            .list_collab_turns("p1", Some("c-empty"), false)
            .await?
            .is_empty()
    );
    Ok(())
}
