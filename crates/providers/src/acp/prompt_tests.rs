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

#[tokio::test]
async fn active_prompt_and_acc_enforce_512_item_caps_and_o1_location_dedup() {
    let mut acc = ToolCallAcc::default();
    let locs: Vec<Value> = (0..(MAX_TRACKED_ITEMS + 20))
        .map(|i| json!({ "path": format!("src/f{i}.rs") }))
        .chain([json!({ "path": "src/f0.rs" })])
        .collect();
    acc.absorb_update(&json!({ "locations": locs }));
    assert_eq!(acc.locations.len(), MAX_TRACKED_ITEMS);
    assert_eq!(acc.location_keys.len(), MAX_TRACKED_ITEMS);

    for i in 0..(MAX_TRACKED_ITEMS + 20) {
        acc.upsert_diff(json!({
            "type": "diff",
            "path": format!("src/d{i}.rs"),
            "oldText": "a",
            "newText": "b"
        }));
    }
    assert_eq!(acc.diff_blocks.len(), MAX_TRACKED_ITEMS);

    let (rpc, _inbound, _peer) = duplex_rpc(1024);
    let (tx, _rx) = mpsc::unbounded_channel();
    let mut prompt = ActivePrompt::new(rpc, "s-cap".into(), tx);
    for i in 0..(MAX_TRACKED_ITEMS + 20) {
        prompt
            .update(&json!({
                "sessionId": "s-cap",
                "update": {
                    "sessionUpdate": "tool_call",
                    "toolCallId": format!("call-{i}"),
                    "kind": "read",
                    "title": "read"
                }
            }))
            .await;
    }
    assert_eq!(prompt.tools.len(), MAX_TRACKED_ITEMS);
}

#[tokio::test]
async fn anon_admission_fifo_completed_eviction_and_byte_budget_preserve_existing() {
    // 1) 工具槽位满 512 后到达匿名 tool_call 不得向 anon_started 压入幽灵 ID。
    let (rpc, _inbound, _peer) = duplex_rpc(1024);
    let (tx, _rx) = mpsc::unbounded_channel();
    let mut prompt = ActivePrompt::new(rpc, "s-anon".into(), tx);
    for i in 0..MAX_TRACKED_ITEMS {
        prompt
            .update(&json!({
                "sessionId": "s-anon",
                "update": {
                    "sessionUpdate": "tool_call",
                    "toolCallId": format!("id-{i}"),
                    "kind": "read",
                    "title": "read"
                }
            }))
            .await;
    }
    prompt
        .update(&json!({
            "sessionId": "s-anon",
            "update": { "sessionUpdate": "tool_call", "kind": "read", "title": "anon-overflow" }
        }))
        .await;
    assert!(prompt.anon_started.is_empty());

    // 2) completed_tools 定长 FIFO 淘汰：第 513+ 个工具完成仍被记录，重放不会复活。
    let mut completed = BoundedCompletedSet::default();
    for i in 0..(MAX_TRACKED_ITEMS + 2) {
        assert!(completed.insert(format!("done-{i}")));
    }
    assert!(!completed.contains("done-0"));
    assert!(completed.contains(&format!("done-{}", MAX_TRACKED_ITEMS + 1)));
    assert!(!completed.insert(format!("done-{}", MAX_TRACKED_ITEMS + 1)));

    // 3) upsert_diff 替换超预算时保留旧条目，且 location_keys / rawInput 均计入总字节预算。
    let mut acc = ToolCallAcc::default();
    acc.upsert_diff(json!({ "type": "diff", "path": "a.rs", "newText": "keep" }));
    let huge = "x".repeat(MAX_TOOL_ACC_BYTES + 16);
    acc.upsert_diff(json!({ "type": "diff", "path": "a.rs", "newText": huge }));
    assert_eq!(acc.diff_blocks.len(), 1);
    assert_eq!(acc.diff_blocks[0]["newText"], "keep");

    let mut loc_acc = ToolCallAcc::default();
    loc_acc.absorb_update(&json!({
        "locations": [{ "path": "src/main.rs" }],
        "rawInput": { "blob": "y".repeat(MAX_TOOL_ACC_BYTES + 16) }
    }));
    assert_eq!(loc_acc.locations.len(), 1);
    assert!(loc_acc.raw_input.is_none());
    assert!(loc_acc.acc_bytes >= r#"{"path":"src/main.rs"}"#.len());
}

#[tokio::test]
async fn merge_budget_matches_object_overhead_and_terminal_update_clears_anon_collision() {
    let mut acc = ToolCallAcc::default();
    acc.absorb_update(&json!({ "_meta": { "a": 1 } }));
    assert_eq!(acc.acc_bytes, estimate_json_bytes(&json!({ "a": 1 })));
    acc.absorb_update(&json!({ "_meta": { "b": 2, "c": 3 } }));
    assert_eq!(
        acc.acc_bytes,
        estimate_json_bytes(&json!({ "a": 1, "b": 2, "c": 3 }))
    );
    // 随后替换 _meta 为 null-等效小对象时，acc_bytes 不得因漏计 +4 而下溢吞掉其他字段余额。
    acc.absorb_update(&json!({
        "locations": [{ "path": "keep.rs" }],
        "rawInput": { "x": 1 }
    }));
    let expected = estimate_json_bytes(&json!({ "a": 1, "b": 2, "c": 3 }))
        + estimate_json_bytes(&json!({ "path": "keep.rs" }))
        + r#"{"path":"keep.rs"}"#.len()
        + estimate_json_bytes(&json!({ "x": 1 }));
    assert_eq!(acc.acc_bytes, expected);

    // 显式 toolCallId 撞名 acp-tool-1 在 tool_call_update 终态完成时必须同步清出 anon_started。
    let (rpc, _inbound, _peer) = duplex_rpc(1024);
    let (tx, _rx) = mpsc::unbounded_channel();
    let mut prompt = ActivePrompt::new(rpc, "s-collide".into(), tx);
    prompt
        .update(&json!({
            "sessionId": "s-collide",
            "update": { "sessionUpdate": "tool_call", "kind": "read", "title": "anon" }
        }))
        .await;
    assert_eq!(prompt.anon_started.len(), 1);
    prompt
        .update(&json!({
            "sessionId": "s-collide",
            "update": {
                "sessionUpdate": "tool_call_update",
                "toolCallId": "acp-tool-1",
                "status": "completed"
            }
        }))
        .await;
    assert!(prompt.anon_started.is_empty());

    // _meta 替换、同键覆盖与超预算单键拒收，且总账本始终精确对齐。
    let mut meta_acc = ToolCallAcc::default();
    meta_acc.absorb_update(&json!({ "_meta": { "k": "v1" } }));
    meta_acc.absorb_update(&json!({ "_meta": { "k": "v22" } }));
    assert_eq!(
        meta_acc.acc_bytes,
        estimate_json_bytes(&json!({ "k": "v22" }))
    );
    meta_acc.absorb_update(&json!({
        "_meta": { "huge": "z".repeat(MAX_TOOL_ACC_BYTES + 16), "ok": 1 }
    }));
    let expected_meta = json!({ "k": "v22", "ok": 1 });
    assert_eq!(meta_acc.meta, Some(expected_meta.clone()));
    assert_eq!(meta_acc.acc_bytes, estimate_json_bytes(&expected_meta));
    meta_acc.absorb_update(&json!({ "_meta": "scalar" }));
    assert_eq!(meta_acc.meta, Some(json!("scalar")));
    assert_eq!(meta_acc.acc_bytes, estimate_json_bytes(&json!("scalar")));

    // 进行中与已终态显式 acp-tool-1 均须被匿名 ID 跳过，防止撞名合并或吞掉 ToolFinished。
    let (rpc2, _in2, _peer2) = duplex_rpc(1024);
    let (tx2, mut rx2) = mpsc::unbounded_channel();
    let mut p2 = ActivePrompt::new(rpc2, "s-skip".into(), tx2);
    p2.update(&json!({
        "sessionId": "s-skip",
        "update": { "sessionUpdate": "tool_call", "toolCallId": "acp-tool-1", "kind": "read", "title": "exp" }
    })).await;
    p2.update(&json!({
        "sessionId": "s-skip",
        "update": { "sessionUpdate": "tool_call", "kind": "read", "title": "anon" }
    }))
    .await;
    assert_eq!(
        p2.anon_started.front().map(String::as_str),
        Some("acp-tool-2")
    );
    assert_eq!(p2.tools.len(), 2);

    p2.update(&json!({
        "sessionId": "s-skip",
        "update": { "sessionUpdate": "tool_call_update", "toolCallId": "acp-tool-3", "status": "completed" }
    })).await;
    p2.update(&json!({
        "sessionId": "s-skip",
        "update": { "sessionUpdate": "tool_call", "kind": "read", "title": "anon2" }
    }))
    .await;
    assert!(p2.anon_started.iter().any(|id| id == "acp-tool-4"));
    assert!(!p2.anon_started.iter().any(|id| id == "acp-tool-3"));
    let mut started_ids = Vec::new();
    while let Ok(ev) = rx2.try_recv() {
        if let DriverEvent::ToolStarted { call_id, .. } = ev {
            started_ids.push(call_id);
        }
    }
    assert!(started_ids.contains(&"acp-tool-4".to_owned()));
}

#[tokio::test]
async fn pending_ask_skips_text_when_structured_and_caps_fallback_text_at_guard() {
    let (rpc, _in, _peer) = duplex_rpc(1024);
    let (tx, _rx) = mpsc::unbounded_channel();
    let mut prompt = ActivePrompt::new(rpc, "s-ask".into(), tx);

    // 1) 已带结构化 rawInput.questions 的提问工具，流式正文绝不追加进 ask.text。
    prompt
        .update(&json!({
            "sessionId": "s-ask",
            "update": {
                "sessionUpdate": "tool_call",
                "toolCallId": "ask-structured",
                "name": "AskUserQuestion",
                "rawInput": { "questions": [{ "question": "选哪个？", "options": ["A", "B"] }] }
            }
        }))
        .await;
    // 2) 无 rawInput.questions 的提问工具，ask.text 累计严格受 TOOL_PAYLOAD_GUARD_CHARS 上限封顶。
    prompt
        .update(&json!({
            "sessionId": "s-ask",
            "update": {
                "sessionUpdate": "tool_call",
                "toolCallId": "ask-fallback",
                "name": "AskQuestion"
            }
        }))
        .await;

    let big_chunk = "文".repeat(TOOL_PAYLOAD_GUARD_CHARS + 512);
    prompt
        .update(&json!({
            "sessionId": "s-ask",
            "update": {
                "sessionUpdate": "agent_message_chunk",
                "content": { "type": "text", "text": big_chunk }
            }
        }))
        .await;

    let structured = prompt
        .pending_asks
        .get("ask-structured")
        .expect("structured");
    assert!(structured.raw_questions.is_some());
    assert!(structured.text.is_empty(), "结构化提问不应累积回退文本");

    let fallback = prompt.pending_asks.get("ask-fallback").expect("fallback");
    assert!(fallback.raw_questions.is_none());
    assert_eq!(fallback.text.chars().count(), TOOL_PAYLOAD_GUARD_CHARS);
    assert_eq!(fallback.text_chars, TOOL_PAYLOAD_GUARD_CHARS);

    // 非终态更新直接通过 ToolCallAcc O(1) 方法识别提问与问题列表。
    let acc = prompt.tools.get("ask-structured").expect("acc");
    assert!(acc.is_ask_question());
    assert_eq!(acc.raw_questions().map(<[Value]>::len), Some(1));
}

#[tokio::test]
async fn preview_permission_diff_survives_success_without_final_patch() {
    use crate::test_support::recv_event;
    use crate::traits::{DriverSession, TurnInput};
    let (session, _, mut rx, mut peer, _) =
        crate::acp::upgrade_tests::setup_pair(mesh_protocol::PermissionMode::Auto, false).await;
    session
        .send_turn(TurnInput::text("edit"))
        .await
        .expect("send");
    let _main = peer.recv().await;
    let update =
        |u: Value| json!({"method":"session/update","params":{"sessionId":"sid-1","update":u}});
    peer.send(&update(
        json!({"sessionUpdate":"tool_call","toolCallId":"e","kind":"edit"}),
    ))
    .await;
    assert!(matches!(
        recv_event(&mut rx).await,
        DriverEvent::ToolStarted { .. }
    ));
    peer.send(&json!({"id":12,"method":"session/request_permission","params":{"sessionId":"sid-1","toolCall":{"kind":"edit","toolCallId":"e","content":[{"type":"text","text":"说明"},{"type":"diff","path":"src.rs","oldText":"a\n","newText":"b\n"}]},"options":[{"kind":"allow_once","optionId":"yes"}]}})).await;
    assert_eq!(peer.recv().await["result"]["outcome"]["optionId"], "yes");
    peer.send(&update(
        json!({"sessionUpdate":"tool_call_update","toolCallId":"e","status":"completed"}),
    ))
    .await;
    let DriverEvent::ToolFinished {
        ok, output_summary, ..
    } = recv_event(&mut rx).await
    else {
        panic!("tool")
    };
    assert!(
        ok && output_summary.contains("-a\n+b") && output_summary.contains("审批预览"),
        "{output_summary}"
    );
}
