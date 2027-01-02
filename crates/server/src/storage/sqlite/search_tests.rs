use super::*;
use crate::storage::SqliteStore;
use crate::storage::sqlite::test_support::{TempDir, sample_session, turn_finished_event};
use mesh_protocol::TurnKind;

#[test]
fn builds_safe_mixed_cjk_and_ascii_fts_queries() {
    assert_eq!(
        build_fts_query("模型切换 MeshAgent"),
        Some("\"模 型 切 换\" AND \"MeshAgent\"*".to_owned())
    );
    assert_eq!(
        build_fts_query("foo-bar:baz\"quote"),
        Some("\"foo\"* AND \"bar\"* AND \"baz\"* AND \"quote\"*".to_owned())
    );
    assert_eq!(build_fts_query("   !!!  "), None);
    assert_eq!(
        build_fts_query("cafe\u{0301}s"),
        Some("\"cafe\u{0301}s\"*".to_owned())
    );
    assert_eq!(tokenize_for_fts("cafe\u{0301}s"), "cafe\u{0301}s");
    assert_eq!(build_fts_query("\u{0301}"), None);
}

#[tokio::test]
async fn searches_cjk_and_assistant_turns_while_skipping_tools_and_children()
-> Result<(), StoreError> {
    let store = SqliteStore::open_in_memory().await?;
    let s1 = sample_session("s1", "配色升级讨论", "/repo/mesh", 100, false);
    let s2 = sample_session("s2", "归档会话", "/repo/old", 90, true);
    let mut child = sample_session("c1", "子会话秘密", "/repo/mesh", 110, false);
    child.parent_id = Some("s1".into());
    store.save_session(&s1).await?;
    store.save_session(&s2).await?;
    store.save_session(&child).await?;

    store
        .append_event(
            Some("s1"),
            Event::UserMessage {
                text: "帮我优化切换模型的速度".into(),
                images: Vec::new(),
                send_key: None,
            },
        )
        .await?;
    store
        .append_event(
            Some("s1"),
            Event::TurnStarted {
                turn_id: "t1".into(),
                kind: TurnKind::Chat,
            },
        )
        .await?;
    store
        .append_event(
            Some("s1"),
            Event::ToolFinished {
                call_id: "tc1".into(),
                ok: true,
                output_summary: "TOOL_SECRET_OUTPUT_XYZ".into(),
                input_summary: None,
            },
        )
        .await?;
    store
        .append_event(
            Some("s1"),
            Event::TextDelta {
                text: "已经把冷启动".into(),
            },
        )
        .await?;
    store
        .append_event(
            Some("s1"),
            Event::TextDelta {
                text: "耗时降到零毫秒".into(),
            },
        )
        .await?;
    store
        .append_event(
            Some("s1"),
            Event::TurnFinished {
                turn_id: "t1".into(),
                ok: true,
                interrupted: false,
                error: None,
                duration_ms: 10,
                wait_ms: 0,
                model: None,
                provider: None,
                usage: None,
                suppress_notify: false,
                git_base_sha: None,
                git_head_sha: None,
                unseen_steers: Vec::new(),
            },
        )
        .await?;
    store
        .append_event(
            Some("s2"),
            Event::UserMessage {
                text: "历史归档关键词 ARCHIVED_TOKEN".into(),
                images: Vec::new(),
                send_key: None,
            },
        )
        .await?;
    store
        .append_event(
            Some("c1"),
            Event::UserMessage {
                text: "子会话专属词 CHILD_ONLY_TOKEN".into(),
                images: Vec::new(),
                send_key: None,
            },
        )
        .await?;

    // 跨 chunk 拼接的中文助手正文必须可命中。
    let hits = store.search_sessions("冷启动耗时", false, Some(10)).await?;
    assert_eq!(hits.len(), 1);
    assert_eq!(hits[0].session_id, "s1");
    assert!(hits[0].snippet.contains("冷启动耗时"));

    // 工具输出与子会话不进入索引。
    assert!(
        store
            .search_sessions("TOOL_SECRET_OUTPUT_XYZ", true, Some(10))
            .await?
            .is_empty()
    );
    assert!(
        store
            .search_sessions("CHILD_ONLY_TOKEN", true, Some(10))
            .await?
            .is_empty()
    );

    // 归档过滤严格生效。
    assert!(
        store
            .search_sessions("ARCHIVED_TOKEN", false, Some(10))
            .await?
            .is_empty()
    );
    assert_eq!(
        store
            .search_sessions("ARCHIVED_TOKEN", true, Some(10))
            .await?
            .len(),
        1
    );

    // 验证 StreamRollback 撤回的草稿不会被索引，且超长查询不会触发 SQLite 表达式深度报错。
    store
        .append_event(
            Some("s1"),
            Event::TurnStarted {
                turn_id: "t2".into(),
                kind: TurnKind::Chat,
            },
        )
        .await?;
    store
        .append_event(
            Some("s1"),
            Event::TextDelta {
                text: "保留前缀 撤回草稿TOKEN".into(),
            },
        )
        .await?;
    store
        .append_event(
            Some("s1"),
            Event::StreamRollback {
                channel: mesh_protocol::StreamChannel::Text,
                chars: 9,
            },
        )
        .await?;
    store
        .append_event(
            Some("s1"),
            Event::TextDelta {
                text: "最终正文TOKEN".into(),
            },
        )
        .await?;
    store
        .append_event(
            Some("s1"),
            Event::TurnFinished {
                turn_id: "t2".into(),
                ok: true,
                interrupted: false,
                error: None,
                duration_ms: 5,
                wait_ms: 0,
                model: None,
                provider: None,
                usage: None,
                suppress_notify: false,
                git_base_sha: None,
                git_head_sha: None,
                unseen_steers: Vec::new(),
            },
        )
        .await?;
    assert!(
        store
            .search_sessions("撤回草稿TOKEN", false, Some(10))
            .await?
            .is_empty()
    );
    assert_eq!(
        store
            .search_sessions("最终正文TOKEN", false, Some(10))
            .await?
            .len(),
        1
    );
    let long_query = (0..120)
        .map(|i| format!("w{i}"))
        .collect::<Vec<_>>()
        .join(" ");
    let _ = store.search_sessions(&long_query, true, Some(5)).await?;
    store.wait_search_backfill().await;
    Ok(())
}

#[test]
fn extract_snippet_handles_unicode_lowercase_expansion_without_panic() {
    // 'İ' (U+0130) 转小写会膨胀为两个字符（'i' + U+0307），旧实现会因下标越界 panic。
    let raw = format!("{} TARGET_WORD {}", "İ".repeat(220), "尾部内容".repeat(20));
    let snippet = extract_snippet(&raw, "target_word");
    assert!(snippet.contains("TARGET_WORD"));

    let tail_raw = format!("{} ENDTOKEN", "İ".repeat(260));
    let tail_snippet = extract_snippet(&tail_raw, "endtoken");
    assert!(tail_snippet.contains("ENDTOKEN"));

    // 带前导标点/引号的查询应提取首个有效词元定位摘要，希腊终尾西格玛大小写规则与原文一致。
    let quoted_raw = format!("{} \"alpha\" trailing {}", "填充词 ".repeat(40), "结束");
    assert!(extract_snippet(&quoted_raw, "!!! \"ALPHA\"").contains("alpha"));
    let greek_raw = format!("{} ΟΔΥΣΣΕΥΣ {}", "前缀 ".repeat(40), "后缀");
    assert!(extract_snippet(&greek_raw, "ΟΔΥΣΣΕΥΣ").contains("ΟΔΥΣΣΕΥΣ"));
}

#[test]
fn long_turn_rolls_back_unicode_across_old_cutoff() {
    let mut text = TurnText::default();
    text.push(&"长".repeat(15996));
    text.push("你好世界🚀");
    text.push("超出部分");
    text.rollback(StreamChannel::Thinking, 3);
    assert!(text.0.ends_with("你好世界🚀超出部分"));
    text.rollback(StreamChannel::Text, 3);
    assert!(text.0.ends_with("你好世界🚀超"));
    text.rollback(StreamChannel::Text, 4);
    assert!(text.0.ends_with("你好"));
    text.push("AB!?");
    assert!(text.0.ends_with("你好AB!?"));
    text.rollback(StreamChannel::Text, u64::MAX);
    assert!(text.into_string().is_empty());
}

#[tokio::test]
async fn sql_dedup_prevents_heavy_session_from_shadowing_others_and_clears_empty_meta()
-> Result<(), StoreError> {
    let store = SqliteStore::open_in_memory().await?;
    let mut s1 = sample_session("heavy", "高频会话", "", 100, false);
    s1.cwd = None;
    let mut s2 = sample_session("other", "普通会话", "", 200, false);
    s2.cwd = None;
    store.save_session(&s1).await?;
    store.save_session(&s2).await?;

    // 在 heavy 会话写入 210 条命中（超过旧 LIMIT 200），other 仅写入 1 条命中。
    for i in 0..210 {
        store
            .append_event(
                Some("heavy"),
                Event::UserMessage {
                    text: format!("SHARED_RECALL_TOKEN SHARED_RECALL_TOKEN #{i}"),
                    images: Vec::new(),
                    send_key: None,
                },
            )
            .await?;
    }
    store
        .append_event(
            Some("other"),
            Event::UserMessage {
                text: "SHARED_RECALL_TOKEN single hit".into(),
                images: Vec::new(),
                send_key: None,
            },
        )
        .await?;

    let hits = store
        .search_sessions("SHARED_RECALL_TOKEN", false, Some(2))
        .await?;
    let ids: Vec<&str> = hits.iter().map(|h| h.session_id.as_str()).collect();
    assert_eq!(ids.len(), 2);
    assert!(ids.contains(&"heavy") && ids.contains(&"other"));

    // 清空标题和目录后，旧标题索引必须被删除，不再返回幽灵命中。
    assert_eq!(
        store
            .search_sessions("普通会话", false, Some(5))
            .await?
            .len(),
        1
    );
    s2.title.clear();
    s2.cwd = None;
    store.save_session(&s2).await?;
    assert!(
        store
            .search_sessions("普通会话", false, Some(5))
            .await?
            .is_empty()
    );
    Ok(())
}

#[tokio::test]
async fn cross_chunk_backfill_recovers_turn_split_across_cursor_restart() -> Result<(), StoreError>
{
    let dir = TempDir::new("search-backfill-resume")?;
    let store = SqliteStore::open(dir.path()).await?;
    store
        .save_session(&sample_session("s1", "跨分片回填", "/work", 10, false))
        .await?;
    store
        .append_event(
            Some("s1"),
            Event::TurnStarted {
                turn_id: "t1".into(),
                kind: TurnKind::Chat,
            },
        )
        .await?;
    let mid = store
        .append_event(
            Some("s1"),
            Event::TextDelta {
                text: "CROSS_CHUNK_PART_ONE ".into(),
            },
        )
        .await?;
    store
        .append_event(
            Some("s1"),
            Event::TextDelta {
                text: "CROSS_CHUNK_PART_TWO".into(),
            },
        )
        .await?;
    store
        .append_event(Some("s1"), turn_finished_event("t1", None))
        .await?;
    // 先彻底停止旧实例的后台索引与回填工作器，再模拟在回合中途（mid.seq 处）保存游标后重启，
    // 杜绝旧工作器在删表后竞态写回 BACKFILL_DONE_KEY 导致新实例跳过回填。
    store.shutdown_search().await;

    sqlx::query("DELETE FROM session_search_fts")
        .execute(&store.pool)
        .await
        .map_err(query_err)?;
    sqlx::query("DELETE FROM session_search_docs")
        .execute(&store.pool)
        .await
        .map_err(query_err)?;
    sqlx::query("DELETE FROM meta WHERE key = ?1")
        .bind(BACKFILL_DONE_KEY)
        .execute(&store.pool)
        .await
        .map_err(query_err)?;
    store
        .set_meta(BACKFILL_CURSOR_KEY, &mid.seq.to_string())
        .await?;
    drop(store);

    let reopened = SqliteStore::open(dir.path()).await?;
    reopened.wait_search_backfill().await;
    let hits = reopened
        .search_sessions("CROSS_CHUNK_PART_ONE CROSS_CHUNK_PART_TWO", false, Some(5))
        .await?;
    assert_eq!(hits.len(), 1);
    assert_eq!(hits[0].session_id, "s1");

    // 断点续传（cursor > 0）后，顶层会话标题 meta 也必须被幂等补建，不因跳过 cursor==0 丢失。
    let title_hits = reopened
        .search_sessions("跨分片回填", false, Some(5))
        .await?;
    assert_eq!(title_hits.len(), 1);
    assert_eq!(title_hits[0].session_id, "s1");
    reopened.shutdown_search().await;
    Ok(())
}

#[tokio::test]
async fn combining_diacritics_match_across_nfc_and_nfd() -> Result<(), StoreError> {
    let store = SqliteStore::open_in_memory().await?;
    store
        .save_session(&sample_session(
            "s-nfd",
            "Cafe\u{0301}s Notes",
            "/tmp",
            10,
            false,
        ))
        .await?;
    let hits = store.search_sessions("cafés", false, Some(5)).await?;
    assert_eq!(hits.len(), 1);
    assert_eq!(hits[0].session_id, "s-nfd");

    let nfd_hits = store
        .search_sessions("cafe\u{0301}s", false, Some(5))
        .await?;
    assert_eq!(nfd_hits.len(), 1);
    assert_eq!(nfd_hits[0].session_id, "s-nfd");
    Ok(())
}

#[tokio::test]
async fn search_worker_bounds_flush_aborts_stuck_shutdown_and_resets_backfill_on_overflow()
-> Result<(), StoreError> {
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::time::Duration;

    use super::super::search_worker::SearchIndexer;

    // 1. 满队列 + 卡死工作器：flush 限时返回，shutdown 超时强制 abort 释放任务。
    let (tx, mut rx) = tokio::sync::mpsc::channel(1);
    let dropped = Arc::new(AtomicBool::new(false));
    let dropped_flag = Arc::clone(&dropped);
    let stuck_handle = tokio::spawn(async move {
        struct DropGuard(Arc<AtomicBool>);
        impl Drop for DropGuard {
            fn drop(&mut self) {
                self.0.store(true, Ordering::Release);
            }
        }
        let _guard = DropGuard(dropped_flag);
        // 故意持有 rx 不消费，模拟写库阻塞卡死。
        let _keep_rx = &mut rx;
        std::future::pending::<()>().await;
    });
    let indexer = SearchIndexer::from_test_parts(tx, stuck_handle);
    indexer.enqueue_event(
        Some("s1"),
        1,
        &Event::UserMessage {
            text: "fill-slot".into(),
            images: Vec::new(),
            send_key: None,
        },
    );
    // 队列已满，flush 不得卡死在 tx.send().await。
    tokio::time::timeout(
        Duration::from_secs(1),
        indexer.flush_with_timeout(false, Duration::from_millis(40)),
    )
    .await
    .map_err(|_| StoreError::Query("满队列 flush 超时未返回".into()))?;
    // shutdown 超时必须 abort 卡死工作器。
    tokio::time::timeout(
        Duration::from_secs(1),
        indexer.shutdown_with_timeout(Duration::from_millis(40)),
    )
    .await
    .map_err(|_| StoreError::Query("shutdown 未按时中止卡死工作器".into()))?;
    assert!(
        dropped.load(Ordering::Acquire),
        "超时后必须 abort 工作器任务"
    );

    // 2. 满队列丢弃实时事件时必须清除回填完成标记，以便下次重启补建。
    let store = SqliteStore::open_in_memory().await?;
    store.wait_search_backfill().await;
    assert_eq!(
        store.get_meta(BACKFILL_DONE_KEY).await?.as_deref(),
        Some("1")
    );
    let tiny = SearchIndexer::spawn_with_cap(store.pool.clone(), 1);
    for seq in 1..=64u64 {
        tiny.enqueue_event(
            Some("s-overflow"),
            seq,
            &Event::UserMessage {
                text: format!("overflow-{seq}"),
                images: Vec::new(),
                send_key: None,
            },
        );
    }
    tiny.flush(false).await;
    tiny.shutdown().await;
    assert_eq!(
        store.get_meta(BACKFILL_DONE_KEY).await?,
        None,
        "队列溢出丢弃后必须重置回填完成标记"
    );
    Ok(())
}

#[tokio::test]
async fn fts_handles_ext_b_nfd_japanese_voicing_and_zero_limit()
-> Result<(), Box<dyn std::error::Error>> {
    // BUG-075: CJK Ext-B character and macOS NFD Japanese dakuten / handakuten + middle dot.
    assert_eq!(tokenize_for_fts("𠀀"), "𠀀");
    assert_eq!(tokenize_for_fts("か\u{3099}き\u{3099}"), "が ぎ");
    assert_eq!(
        tokenize_for_fts("テスト・コート\u{3099}"),
        "テ ス ト ・ コ ー ド"
    );
    assert_eq!(
        build_fts_query("か\u{3099}は\u{309A}"),
        Some("\"が ぱ\"".to_owned())
    );

    // BUG-362: search_sessions(limit=Some(0)) must return empty instead of silently widening to 1.
    let store = SqliteStore::open_in_memory().await?;
    store
        .save_session(&sample_session("s1", "hello world", "", 1, false))
        .await?;
    let mut tx = store.pool.begin_with("BEGIN IMMEDIATE").await?;
    upsert_doc_tx(&mut tx, "s1", "meta", "hello world").await?;
    tx.commit().await?;
    assert!(
        store
            .search_sessions("hello", true, Some(0))
            .await?
            .is_empty()
    );
    assert_eq!(
        store.search_sessions("hello", true, Some(1)).await?.len(),
        1
    );
    Ok(())
}

#[tokio::test]
async fn search_resumes_committed_work_and_finds_long_tail() -> Result<(), StoreError> {
    let dir = TempDir::new("fts-restart")?;
    let s = SqliteStore::open(dir.path()).await?;
    let mut session = sample_session("s", "原名", "", 10, false);
    s.save_session(&session).await?;
    s.wait_search_backfill().await;
    s.shutdown_search().await;
    session.title = "读回新标题".into();
    let long = format!("startword {} endword", "x ".repeat(9000));
    s.save_session_events(
        &session,
        vec![
            Event::UserMessage {
                text: long.clone(),
                images: vec![],
                send_key: None,
            },
            Event::TurnStarted {
                turn_id: "t".into(),
                kind: TurnKind::Chat,
            },
            Event::TextDelta {
                text: format!("{long} replytail"),
            },
            turn_finished_event("t", None),
        ],
    )
    .await?;
    s.close().await;
    let s = SqliteStore::open(dir.path()).await?;
    s.wait_search_backfill().await;
    for q in ["startword", "读回新标题", "startword endword", "replytail"] {
        assert_eq!(s.search_sessions(q, false, None).await?.len(), 1, "{q}");
    }
    s.close().await;
    Ok(())
}
