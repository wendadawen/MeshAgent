use serde_json::json;

use super::*;
use crate::test_support::duplex_rpc;

#[tokio::test]
async fn deduplicates_repeated_tool_call_notifications_for_same_id() {
    let (rpc, _inbound_rx, _peer) = duplex_rpc(1024);
    let (tx, mut rx) = mpsc::unbounded_channel();
    let mut prompt = ActivePrompt::new(rpc, "s1".into(), tx);
    let call = json!({
        "sessionId": "s1",
        "update": {
            "sessionUpdate": "tool_call",
            "toolCallId": "call-1",
            "kind": "execute",
            "title": "cargo test"
        }
    });
    prompt.update(&call).await;
    prompt.update(&call).await;
    let first = rx.try_recv().ok();
    let second = rx.try_recv().ok();
    assert!(matches!(
        first,
        Some(DriverEvent::ToolStarted { call_id, .. }) if call_id == "call-1"
    ));
    assert!(second.is_none());
}

#[tokio::test]
async fn duplicate_terminal_update_cannot_resurrect_tool() {
    let (rpc, _inbound, _peer) = duplex_rpc(1024);
    let (tx, mut rx) = mpsc::unbounded_channel();
    let mut prompt = ActivePrompt::new(rpc, "s1".into(), tx);
    let done = json!({"update":{"sessionUpdate":"tool_call_update", "toolCallId":"x", "status":"completed"}});
    prompt.update(&done).await;
    assert!(matches!(rx.try_recv(), Ok(DriverEvent::ToolStarted { .. })));
    assert!(matches!(
        rx.try_recv(),
        Ok(DriverEvent::ToolFinished { .. })
    ));
    prompt.update(&done).await;
    assert!(rx.try_recv().is_err());
    prompt.finish();
}

#[tokio::test]
async fn aggregates_incremental_tool_call_diff_locations_title_and_chunks() {
    let (rpc, _inbound, _peer) = duplex_rpc(1024);
    let (tx, mut rx) = mpsc::unbounded_channel();
    let mut prompt = ActivePrompt::new(rpc, "s1".into(), tx);

    prompt
        .update(&json!({
            "sessionId": "s1",
            "update": {
                "sessionUpdate": "tool_call",
                "toolCallId": "edit-1",
                "kind": "edit",
                "locations": [{ "path": "src/lib.rs" }],
                "content": [{
                    "type": "diff",
                    "path": "src/lib.rs",
                    "oldText": "let a = 1;\n",
                    "newText": "let a = 2;\n"
                }]
            }
        }))
        .await;
    prompt
        .update(&json!({
            "sessionId": "s1",
            "update": {
                "sessionUpdate": "tool_call_update",
                "toolCallId": "edit-1",
                "status": "in_progress",
                "title": "Edit src/lib.rs"
            }
        }))
        .await;
    prompt
        .update(&json!({
            "sessionId": "s1",
            "update": {
                "sessionUpdate": "tool_call_update",
                "toolCallId": "edit-1",
                "status": "completed",
                "rawOutput": { "exitCode": 0 }
            }
        }))
        .await;

    assert!(matches!(
        rx.try_recv(),
        Ok(DriverEvent::ToolStarted { call_id, input_summary, .. })
            if call_id == "edit-1" && input_summary == "src/lib.rs"
    ));
    assert!(matches!(
        rx.try_recv(),
        Ok(DriverEvent::ToolFinished { call_id, ok: true, output_summary, input_summary })
            if call_id == "edit-1"
                && input_summary.as_deref() == Some("Edit src/lib.rs")
                && output_summary.contains("-let a = 1;\n+let a = 2;")
    ));

    // 流式 tool_call_content_chunk 同样在终态聚合保留。
    prompt
        .update(&json!({
            "sessionId": "s1",
            "update": {
                "sessionUpdate": "tool_call",
                "toolCallId": "cmd-1",
                "kind": "execute",
                "title": "cargo check"
            }
        }))
        .await;
    prompt
        .update(&json!({
            "sessionId": "s1",
            "update": {
                "sessionUpdate": "tool_call_content_chunk",
                "toolCallId": "cmd-1",
                "content": { "type": "text", "text": "Checking mesh-providers\n" }
            }
        }))
        .await;
    prompt
        .update(&json!({
            "sessionId": "s1",
            "update": {
                "sessionUpdate": "tool_call_content_chunk",
                "toolCallId": "cmd-1",
                "content": { "type": "text", "text": "Finished dev" }
            }
        }))
        .await;
    prompt
        .update(&json!({
            "sessionId": "s1",
            "update": {
                "sessionUpdate": "tool_call_update",
                "toolCallId": "cmd-1",
                "status": "completed"
            }
        }))
        .await;
    let _ = rx.try_recv();
    assert!(matches!(
        rx.try_recv(),
        Ok(DriverEvent::ToolFinished { call_id, ok: true, output_summary, .. })
            if call_id == "cmd-1" && output_summary == "Checking mesh-providers\nFinished dev"
    ));
}

#[test]
fn tool_call_acc_preserves_text_over_nontext_caps_chunks_and_replaces_chunk_diff_by_path() {
    let mut acc = ToolCallAcc::default();
    // 1) 非文本内容不得覆写已有文本内容。
    acc.absorb_update(&json!({
        "content": [{ "type": "text", "text": "重要命令输出" }]
    }));
    acc.absorb_update(&json!({
        "content": [{ "type": "terminal", "terminalId": "term-1" }]
    }));
    let merged = acc.build_merged_update(&json!({}));
    let items = merged["content"].as_array().expect("content array");
    assert_eq!(items.len(), 1);
    assert_eq!(items[0]["text"], "重要命令输出");

    // 2) chunk diff 与 update diff 均经 upsert_diff 统一去重：按 path 替换，path: None 按值去重。
    acc.absorb_chunk(&json!({
        "content": { "type": "diff", "path": "src/a.rs", "oldText": "a\n", "newText": "b\n" }
    }));
    acc.absorb_chunk(&json!({
        "content": { "type": "diff", "path": "src/a.rs", "oldText": "a\n", "newText": "c\n" }
    }));
    let anon_diff = json!({ "type": "diff", "oldText": "x\n", "newText": "y\n" });
    acc.absorb_update(&json!({ "content": [anon_diff.clone()] }));
    acc.absorb_update(&json!({ "content": [anon_diff.clone()] }));
    acc.absorb_chunk(&json!({ "content": anon_diff }));
    assert_eq!(acc.diff_blocks.len(), 2);
    assert_eq!(acc.diff_blocks[0]["newText"], "c\n");

    // 3) text_chunks 严格受 TOOL_PAYLOAD_GUARD_CHARS 护栏约束。
    let mut bounded = ToolCallAcc::default();
    let chunk = "a".repeat(20_000);
    for _ in 0..5 {
        bounded.absorb_chunk(&json!({ "content": { "type": "text", "text": chunk } }));
    }
    assert_eq!(bounded.text_chunk_chars, TOOL_PAYLOAD_GUARD_CHARS);
    assert!(bounded.text_chunks_truncated);
    assert_eq!(
        bounded.text_chunks.chars().count(),
        TOOL_PAYLOAD_GUARD_CHARS + 1
    );
    assert!(bounded.text_chunks.ends_with('…'));
}
