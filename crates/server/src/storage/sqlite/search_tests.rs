use super::*;
use crate::storage::SqliteStore;
use crate::storage::sqlite::test_support::sample_session;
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
            },
        )
        .await?;
    store
        .append_event(
            Some("s2"),
            Event::UserMessage {
                text: "历史归档关键词 ARCHIVED_TOKEN".into(),
                images: Vec::new(),
            },
        )
        .await?;
    store
        .append_event(
            Some("c1"),
            Event::UserMessage {
                text: "子会话专属词 CHILD_ONLY_TOKEN".into(),
                images: Vec::new(),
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
