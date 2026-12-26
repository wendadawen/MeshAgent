use super::test_support::{TempDir, append_text, sample_session, sample_turn};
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
    let mut t = sample_turn(id, parent_id, child_id, round, status);
    t.summary = Some("不应落盘的摘要".into());
    t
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
    assert!(
        store
            .mark_collab_turns_handled("p1", &["t1".into()], 150)
            .await?
            .is_empty()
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
    let marked = store
        .mark_collab_turns_handled("p1", &["t1".into()], 300)
        .await?;
    assert_eq!(marked.len(), 1);
    assert_eq!(marked[0].handled_at, Some(300));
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
    assert!(
        store
            .mark_collab_turns_handled("p1", &[], 500)
            .await?
            .is_empty()
    );
    let first_mark = store
        .mark_collab_turns_handled("p1", &["t1".into(), "t1".into(), "t4".into()], 500)
        .await?;
    assert_eq!(first_mark.len(), 1);
    assert_eq!(first_mark[0].turn_id, "t1");
    assert_eq!(first_mark[0].handled_at, Some(500));
    assert_eq!(
        store.list_collab_turns("p2", None, true).await?[0].handled_at,
        None
    );

    // 再次确认 t1 不覆盖原 handled_at=500，只新增确认 t2。
    let second_mark = store
        .mark_collab_turns_handled("p1", &["t1".into(), "t2".into()], 800)
        .await?;
    assert_eq!(second_mark.len(), 1);
    assert_eq!(second_mark[0].turn_id, "t2");
    assert_eq!(second_mark[0].handled_at, Some(800));
    let c1_turns = store.list_collab_turns("p1", Some("c1"), false).await?;
    assert_eq!(
        (c1_turns[0].handled_at, c1_turns[1].handled_at),
        (Some(500), Some(800))
    );
    assert_eq!(
        store
            .get_collab_turn("p1", "c1", Some("t1"))
            .await?
            .map(|t| t.turn_id),
        Some("t1".into())
    );
    assert_eq!(
        store
            .get_collab_turn("p1", "c1", None)
            .await?
            .map(|t| t.turn_id),
        Some("t2".into())
    );
    assert_eq!(store.next_collab_round("p1", "c1", "t1").await?, None);
    assert_eq!(store.next_collab_round("p1", "c1", "t-new").await?, Some(3));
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
    let dir = TempDir::new("collab-restart")?;
    let store = SqliteStore::open(dir.path()).await?;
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
        .save_session_events(
            &parent,
            vec![Event::TextDelta {
                text: "keep".into(),
            }],
        )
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

    let mut pre_handled = turn("t-prehandled", "p1", "c1", 5, Running);
    pre_handled.handled_at = Some(111);
    store.upsert_collab_turn(&pre_handled).await?;
    drop(store);

    // 模拟 Hub 重启：即使 sessions 全是 Idle，也必须闭合遗留 Running 轮次，
    // 重启中断同步标为已处理（已带 handled_at 的不覆写），重复调用幂等，保留已有未处理终态和暂停标记。
    let reopened = SqliteStore::open(dir.path()).await?;
    assert!(reopened.reset_busy_sessions(900).await?.is_empty());
    assert!(reopened.reset_busy_sessions(950).await?.is_empty());
    assert!(reopened.is_auto_continue_paused("p1").await?);
    let _post_empty = append_text(&reopened, "c-empty", "after-restart").await?;

    let turns = reopened.list_collab_turns("p1", None, false).await?;
    let find = |id: &str| {
        turns
            .iter()
            .find(|t| t.turn_id == id)
            .cloned()
            .ok_or_else(|| StoreError::Query(format!("missing turn {id}")))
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
        (Interrupted, Some(c1_direct), Some(900), Some(900))
    );

    let t_pre = find("t-prehandled")?;
    assert_eq!((t_pre.status, t_pre.handled_at), (Interrupted, Some(111)));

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
            (Interrupted, None, Some(0), Some(900), Some(900)),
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
    Ok(())
}

#[tokio::test]
async fn collab_enforces_unique_round_done_error_replay_ownership_and_corrupt_row_skip()
-> Result<(), StoreError> {
    let store = SqliteStore::open_in_memory().await?;
    seed(
        &store,
        &[
            ("p1", None, false),
            ("p2", None, false),
            ("c1", Some("p1"), false),
        ],
    )
    .await?;

    // V50-290: Done 状态不能携带 error。
    let mut bad_done = turn("t-bad-done", "p1", "c1", 1, Done);
    bad_done.error = Some("should-fail".into());
    assert!(matches!(
        store.upsert_collab_turn(&bad_done).await,
        Err(StoreError::Codec(_))
    ));

    // V50-290: 唯一索引拦截同父子重复轮号。
    let mut r1 = turn("t-r1", "p1", "c1", 1, Running);
    r1.error = Some("transient".into());
    store.upsert_collab_turn(&r1).await?;
    let dup_round = turn("t-r1-dup", "p1", "c1", 1, Running);
    assert_conflict(store.upsert_collab_turn(&dup_round).await);

    // V50-295: Running -> Running 更新不抹除既有 error。
    let mut r1_upd = turn("t-r1", "p1", "c1", 1, Running);
    r1_upd.start_seq = Some(5);
    r1_upd.error = None;
    let kept = store.upsert_collab_turn(&r1_upd).await?;
    assert_eq!(kept.error.as_deref(), Some("transient"));

    // V50-963: 归档或换父后更新既有 Running 轮次必须被拒绝。
    let mut archived_parent = session("p1", None, true);
    archived_parent.archived = true;
    store.save_session(&archived_parent).await?;
    let mut finish_after_archive = turn("t-r1", "p1", "c1", 1, Done);
    finish_after_archive.finished_at = Some(200);
    assert_conflict(store.upsert_collab_turn(&finish_after_archive).await);

    // 恢复未归档后推进到 Done，并验证终态重放回填缺失的 finished_at / handled_at。
    store.save_session(&session("p1", None, false)).await?;
    let done_no_ts = turn("t-r1", "p1", "c1", 1, Done);
    store.upsert_collab_turn(&done_no_ts).await?;
    let mut replay = turn("t-r1", "p1", "c1", 1, Done);
    replay.finished_at = Some(250);
    replay.handled_at = Some(300);
    let backfilled = store.upsert_collab_turn(&replay).await?;
    assert_eq!(
        (backfilled.finished_at, backfilled.handled_at),
        (Some(250), Some(300))
    );

    // V50-058: list_collab_turns 逐行跳过损坏状态行。
    sqlx::query(
        "INSERT INTO collab_turns (turn_id, parent_id, child_id, round, status, created_at) \
         VALUES ('t-corrupt', 'p1', 'c1', 99, 'bogus_status', 999)",
    )
    .execute(&store.pool)
    .await
    .map_err(query_err)?;
    let listed = store.list_collab_turns("p1", Some("c1"), false).await?;
    assert_eq!(listed.len(), 1);
    assert_eq!(listed[0].turn_id, "t-r1");

    // V50-299: u32::MAX 轮号溢出必须返回 Conflict 而非饱和重复。
    sqlx::query(
        "INSERT INTO collab_turns (turn_id, parent_id, child_id, round, status, created_at) \
         VALUES ('t-max', 'p1', 'c1', ?, 'done', 1000)",
    )
    .bind(i64::from(u32::MAX))
    .execute(&store.pool)
    .await
    .map_err(query_err)?;
    assert_conflict(store.next_collab_round("p1", "c1", "t-overflow").await);
    Ok(())
}
