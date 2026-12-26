use serde_json::json;

use super::*;

#[test]
fn will_retry_rolls_back_only_uncommitted_drafts_preserving_committed_text() {
    let mut stream = CodexTurnStream::default();
    let _ = stream.on_item_started(&json!({ "item": { "type": "agentMessage", "id": "m1" } }));
    let _ = stream.on_delta(
        StreamChannel::Text,
        &json!({ "itemId": "m1" }),
        "先查进度。".into(),
    );
    assert_eq!(
        stream.on_item_completed(&json!({ "item": { "type": "agentMessage", "id": "m1" } })),
        TextCompletion::Streamed {
            prefix: Some("先查进度。".into()),
            tail_chars: Some(5),
            streamed_bytes: "先查进度。".len(),
            tail_anchor: None,
        }
    );

    let _ = stream.on_item_started(&json!({ "item": { "type": "agentMessage", "id": "m2" } }));
    let _ = stream.on_delta(
        StreamChannel::Text,
        &json!({ "itemId": "m2" }),
        "草稿⭐🚀".into(),
    );
    let rollbacks = stream.on_error(&json!({ "willRetry": true, "error": { "message": "eof" } }));
    assert!(matches!(
        rollbacks.as_slice(),
        [DriverEvent::StreamRollback {
            channel: StreamChannel::Text,
            chars: 4
        }]
    ));

    assert_eq!(
        stream.on_item_completed(&json!({ "item": { "type": "agentMessage", "id": "m3" } })),
        TextCompletion::Fresh
    );
    assert_eq!(
        stream.on_item_completed(&json!({ "item": { "type": "agentMessage", "id": "m3" } })),
        TextCompletion::Skip
    );
}

#[test]
fn will_retry_rolls_back_in_strict_lifo_order_for_both_write_orders() {
    // 1. 先思考后正文 -> LIFO 先回滚正文再回滚思考。
    let mut stream = CodexTurnStream::default();
    let _ = stream.on_delta(
        StreamChannel::Thinking,
        &json!({ "itemId": "r1" }),
        "思考中".into(),
    );
    let _ = stream.on_delta(
        StreamChannel::Text,
        &json!({ "itemId": "m1" }),
        "正文半截".into(),
    );
    assert!(stream.on_error(&json!({ "willRetry": false })).is_empty());
    let rollbacks = stream.on_error(&json!({ "willRetry": true }));
    assert!(matches!(
        rollbacks.as_slice(),
        [
            DriverEvent::StreamRollback {
                channel: StreamChannel::Text,
                chars: 4
            },
            DriverEvent::StreamRollback {
                channel: StreamChannel::Thinking,
                chars: 3
            }
        ]
    ));

    // 2. 先正文后思考 -> LIFO 必须先回滚栈顶思考再回滚正文，匹配前端 rollbackParts 尾部边界。
    let mut rev = CodexTurnStream::default();
    let _ = rev.on_delta(
        StreamChannel::Text,
        &json!({ "itemId": "m1" }),
        "先播报".into(),
    );
    let _ = rev.on_delta(
        StreamChannel::Thinking,
        &json!({ "itemId": "r1" }),
        "后思考🚀".into(),
    );
    let rev_rollbacks = rev.on_error(&json!({ "willRetry": true }));
    assert!(matches!(
        rev_rollbacks.as_slice(),
        [
            DriverEvent::StreamRollback {
                channel: StreamChannel::Thinking,
                chars: 4
            },
            DriverEvent::StreamRollback {
                channel: StreamChannel::Text,
                chars: 3
            }
        ]
    ));
}

#[test]
fn non_top_channel_supersede_seals_without_cross_boundary_rollback() {
    let mut stream = CodexTurnStream::default();
    // Text(m1) -> Thinking(r1)：此时 Text 已不在栈顶。
    let _ = stream.on_delta(
        StreamChannel::Text,
        &json!({ "itemId": "m1" }),
        "旧播报".into(),
    );
    let _ = stream.on_delta(
        StreamChannel::Thinking,
        &json!({ "itemId": "r1" }),
        "深度思考".into(),
    );
    // 新 itemId m2 替代 m1 时，m1 被 Thinking 压在栈下，必须原地封口且禁止发射跨界 StreamRollback(Text)。
    let events = stream.on_delta(
        StreamChannel::Text,
        &json!({ "itemId": "m2" }),
        "正式回复".into(),
    );
    assert!(
        matches!(events.as_slice(), [DriverEvent::TextDelta { text }] if text == "正式回复"),
        "非栈顶替代不得发出跨界回滚: {events:?}"
    );
    // 迟到的 m1 完成帧仍作为已封口前缀处理，仅补缺失后缀、不发跨界回滚。
    let m1_done = json!({ "item": { "type": "agentMessage", "id": "m1", "text": "改写旧播报" } });
    assert!(stream.completion_events(&m1_done).is_empty());

    // 随后发生重试时，按 LIFO 依次回滚栈顶 m2 与 r1，不再触碰已封口的 m1。
    let retry = stream.on_error(&json!({ "willRetry": true }));
    assert!(matches!(
        retry.as_slice(),
        [
            DriverEvent::StreamRollback {
                channel: StreamChannel::Text,
                chars: 4
            },
            DriverEvent::StreamRollback {
                channel: StreamChannel::Thinking,
                chars: 4
            }
        ]
    ));
}

#[test]
fn superseded_uncompleted_item_and_duplicate_tool_start_are_handled() {
    let mut stream = CodexTurnStream::default();
    let _ = stream.on_delta(
        StreamChannel::Text,
        &json!({ "itemId": "m1" }),
        "旧草稿".into(),
    );
    let events = stream.on_delta(
        StreamChannel::Text,
        &json!({ "itemId": "m2" }),
        "新正文".into(),
    );
    assert!(matches!(
        events.as_slice(),
        [
            DriverEvent::StreamRollback {
                channel: StreamChannel::Text,
                chars: 3
            },
            DriverEvent::TextDelta { text }
        ] if text == "新正文"
    ));

    let (_, first) =
        stream.on_item_started(&json!({ "item": { "type": "commandExecution", "id": "c1" } }));
    let (_, second) =
        stream.on_item_started(&json!({ "item": { "type": "commandExecution", "id": "c1" } }));
    assert!(first);
    assert!(!second);
    assert!(stream.on_error(&json!({ "willRetry": true })).is_empty());
}

#[test]
fn late_rolled_back_frames_never_touch_replacement_drafts() {
    for (channel, kind) in [
        (StreamChannel::Text, "agentMessage"),
        (StreamChannel::Thinking, "reasoning"),
    ] {
        let mut stream = CodexTurnStream::default();
        stream.on_delta(channel, &json!({"itemId":"a"}), "旧".into());
        stream.on_error(&json!({"willRetry":true}));
        stream.on_delta(channel, &json!({"itemId":"b"}), "新🚀".into());
        let stale = json!({"item":{"type":kind,"id":"a","text":"旧答案"}});
        let (changes, allow) = stream.on_item_started(&stale);
        assert!(changes.is_empty() && !allow);
        assert!(
            stream
                .on_delta(channel, &json!({"itemId":"a"}), "迟到".into())
                .is_empty()
        );
        assert!(stream.completion_events(&stale).is_empty());
        let rollbacks = stream.on_error(&json!({"willRetry":true}));
        assert!(
            matches!(rollbacks.as_slice(), [DriverEvent::StreamRollback{channel:c, chars:2}] if *c == channel)
        );
        stream.reset();
        assert_eq!(
            stream
                .on_delta(channel, &json!({"itemId":"a"}), "新轮".into())
                .len(),
            1
        );
    }
}

#[test]
fn completion_repairs_only_missing_suffix_or_replaces_mismatched_tail() {
    let mut stream = CodexTurnStream::default();
    let params = json!({"itemId":"m"});
    stream.on_delta(StreamChannel::Text, &params, "开".into());
    stream.on_delta(StreamChannel::Text, &params, "始🚀".into());
    let done = json!({"item":{"type":"agentMessage", "id":"m", "content":[{"text":"开始🚀结束"}]}});
    assert!(
        matches!(stream.completion_events(&done).as_slice(), [DriverEvent::TextDelta{text}] if text == "结束")
    );
    assert!(stream.completion_events(&done).is_empty());
    stream.on_delta(StreamChannel::Text, &json!({"itemId":"n"}), "原稿🚀".into());
    let done = json!({"item":{"type":"agentMessage", "id":"n", "text":"改稿"}});
    assert!(
        matches!(stream.completion_events(&done).as_slice(), [DriverEvent::StreamRollback{channel:StreamChannel::Text,chars:3},DriverEvent::TextDelta{text}] if text == "改稿")
    );
    assert!(stream.on_error(&json!({"willRetry":true})).is_empty());
}

#[test]
fn mismatched_completed_item_after_tool_never_withdraws_new_text() {
    let mut stream = CodexTurnStream::default();
    stream.on_delta(StreamChannel::Text, &json!({"itemId":"old"}), "原稿".into());
    stream.on_item_started(&json!({"item":{"type":"commandExecution","id":"tool"}}));
    stream.on_delta(StreamChannel::Text, &json!({"itemId":"new"}), "新".into());
    let done = json!({"item":{"type":"agentMessage", "id":"old", "text":"另一版"}});
    assert!(stream.completion_events(&done).is_empty());
    assert!(matches!(
        stream.on_error(&json!({"willRetry":true})).as_slice(),
        [DriverEvent::StreamRollback { chars: 1, .. }]
    ));
}

#[test]
fn oversized_prefix_drops_copy_but_keeps_rollback_count() {
    let mut stream = CodexTurnStream::default();
    let size = MAX_PREFIX_BYTES + 1;
    stream.on_delta(
        StreamChannel::Text,
        &json!({"itemId":"x"}),
        "x".repeat(size),
    );
    assert!(
        stream
            .active_text
            .as_ref()
            .is_some_and(|draft| draft.prefix.is_none())
    );
    let done = json!({"item":{"type":"agentMessage", "id":"x", "text":"完整正文"}});
    assert!(
        matches!(stream.completion_events(&done).as_slice(), [DriverEvent::StreamRollback{chars,..},DriverEvent::TextDelta{text}] if *chars == size && text == "完整正文")
    );
}

#[test]
fn dispatches_text_and_reasoning_delta_notifications() {
    let mut stream = CodexTurnStream::default();
    let text = stream
        .handle_stream_notification("item/agentMessage/delta", &json!({ "delta": "你好" }))
        .expect("正文增量");
    assert!(matches!(text.as_slice(), [DriverEvent::TextDelta { text }] if text == "你好"));

    for method in [
        "item/reasoning/summaryTextDelta",
        "item/reasoning/textDelta",
    ] {
        let thinking = stream
            .handle_stream_notification(method, &json!({ "delta": "思路" }))
            .expect("思考增量");
        assert!(
            matches!(thinking.as_slice(), [DriverEvent::ThinkingDelta { text }] if text == "思路")
        );
    }

    assert!(
        stream
            .handle_stream_notification("item/agentMessage/delta", &json!({ "delta": "" }))
            .expect("空增量")
            .is_empty()
    );
    assert!(
        stream
            .handle_stream_notification("thread/tokenUsage/updated", &json!({}))
            .is_none()
    );
}

#[test]
fn on_error_rolls_back_in_strict_lifo_order_and_non_top_supersede_seals_without_cross_rollback() {
    // 1) Thinking -> Text -> Thinking 交错写入后发生可重试 on_error：必须严格按 LIFO 倒序回滚。
    let mut stream = CodexTurnStream::default();
    stream.on_delta(
        StreamChannel::Thinking,
        &json!({"itemId": "r1"}),
        "思A".into(),
    );
    stream.on_delta(StreamChannel::Text, &json!({"itemId": "m1"}), "正B".into());
    stream.on_delta(
        StreamChannel::Thinking,
        &json!({"itemId": "r1"}),
        "思C".into(),
    );

    let events = stream.on_error(&json!({ "willRetry": true }));
    assert_eq!(events.len(), 3);
    assert!(matches!(
        &events[0],
        DriverEvent::StreamRollback {
            channel: StreamChannel::Thinking,
            chars: 2
        }
    ));
    assert!(matches!(
        &events[1],
        DriverEvent::StreamRollback {
            channel: StreamChannel::Text,
            chars: 2
        }
    ));
    assert!(matches!(
        &events[2],
        DriverEvent::StreamRollback {
            channel: StreamChannel::Thinking,
            chars: 2
        }
    ));

    // 2) Text 写入后又写入了 Thinking，此时 Text 已不在栈顶；新 Text itemId 替代时仅封口，严禁发射跨界回滚。
    stream.on_delta(
        StreamChannel::Text,
        &json!({"itemId": "m-old"}),
        "旧草稿".into(),
    );
    stream.on_delta(
        StreamChannel::Thinking,
        &json!({"itemId": "r-top"}),
        "顶层思考".into(),
    );
    let superseded = stream.on_delta(
        StreamChannel::Text,
        &json!({"itemId": "m-new"}),
        "新正文".into(),
    );
    assert!(
        matches!(superseded.as_slice(), [DriverEvent::TextDelta { text }] if text == "新正文"),
        "非栈顶通道被新 itemId 替代时不得发射违背尾部边界的 StreamRollback: {superseded:?}"
    );
}

#[test]
fn seal_up_through_preserves_inflight_interleaved_thinking_and_text_channels() {
    // 1) Thinking(r1) -> Text(m1) -> Thinking(r1)，当 m1 完成封口时 r1 仍在栈顶切片中：
    //    绝不能提前把 r1 写入 closed_thinking_ids，后续 r1 增量必须继续发射，重试仅回滚未封口顶段。
    let mut stream = CodexTurnStream::default();
    let _ = stream.on_delta(
        StreamChannel::Thinking,
        &json!({"itemId": "r1"}),
        "思A".into(),
    );
    let _ = stream.on_delta(StreamChannel::Text, &json!({"itemId": "m1"}), "正B".into());
    let _ = stream.on_delta(
        StreamChannel::Thinking,
        &json!({"itemId": "r1"}),
        "思C".into(),
    );

    assert!(
        stream
            .completion_events(
                &json!({ "item": { "type": "agentMessage", "id": "m1", "text": "正B" } })
            )
            .is_empty()
    );
    let more_thinking = stream.on_delta(
        StreamChannel::Thinking,
        &json!({"itemId": "r1"}),
        "思D".into(),
    );
    assert!(
        matches!(more_thinking.as_slice(), [DriverEvent::ThinkingDelta { text }] if text == "思D"),
        "仍在途的 thinking 不得被 seal_up_through 提前关闭丢字: {more_thinking:?}"
    );
    // 随后被新 r2 替代时，仅回滚未封口的 "思C思D"（4 字），不得跨 m1 回滚已封口的 "思A"。
    let superseded = stream.on_delta(
        StreamChannel::Thinking,
        &json!({"itemId": "r2"}),
        "新".into(),
    );
    assert!(
        matches!(
            superseded.as_slice(),
            [
                DriverEvent::StreamRollback { channel: StreamChannel::Thinking, chars: 4 },
                DriverEvent::ThinkingDelta { text }
            ] if text == "新"
        ),
        "替代回滚字数必须严格等于未封口顶段: {superseded:?}"
    );

    // 2) Thinking(r1) -> Text(m1) 后 m1 完成（栈清空）：r1 已封口防跨界回滚，但未完成前仍可继续接收增量。
    let mut s2 = CodexTurnStream::default();
    let _ = s2.on_delta(
        StreamChannel::Thinking,
        &json!({"itemId": "r1"}),
        "思1".into(),
    );
    let _ = s2.on_delta(StreamChannel::Text, &json!({"itemId": "m1"}), "正1".into());
    let _ = s2.completion_events(
        &json!({ "item": { "type": "agentMessage", "id": "m1", "text": "正1" } }),
    );
    let continued = s2.on_delta(
        StreamChannel::Thinking,
        &json!({"itemId": "r1"}),
        "思2".into(),
    );
    assert!(
        matches!(continued.as_slice(), [DriverEvent::ThinkingDelta { text }] if text == "思2"),
        "被封口但未完成的 thinking 仍应接收后续增量: {continued:?}"
    );
    let rb = s2.on_error(&json!({ "willRetry": true }));
    assert!(matches!(
        rb.as_slice(),
        [DriverEvent::StreamRollback {
            channel: StreamChannel::Thinking,
            chars: 2
        }]
    ));

    // 3) Text(m1) -> Thinking(r1) -> Text(m1) 后 r1 完成：m1 仍在栈顶但前段已封口，不匹配完成帧不得跨界回滚。
    let mut s3 = CodexTurnStream::default();
    let _ = s3.on_delta(StreamChannel::Text, &json!({"itemId": "m1"}), "正A".into());
    let _ = s3.on_delta(
        StreamChannel::Thinking,
        &json!({"itemId": "r1"}),
        "思B".into(),
    );
    let _ = s3.on_delta(StreamChannel::Text, &json!({"itemId": "m1"}), "正C".into());
    let _ = s3.completion_events(&json!({ "item": { "type": "reasoning", "id": "r1" } }));
    let mismatch = s3.completion_events(
        &json!({ "item": { "type": "agentMessage", "id": "m1", "text": "完全改写" } }),
    );
    assert!(
        mismatch.is_empty(),
        "前段已封口的交错正文遇到不匹配完成帧不得发射跨界回滚: {mismatch:?}"
    );
}

#[test]
fn continued_text_after_seal_inherits_prefix_without_duplicate_or_cross_rollback() {
    // 1) on_delta 续流已封口正文：必须继承 sealed_text 前缀并置 partially_sealed，防完成帧重复输出整段。
    let mut stream = CodexTurnStream::default();
    let _ = stream.on_delta(StreamChannel::Text, &json!({"itemId": "m1"}), "前段".into());
    // 工具启动将 m1 封口进 sealed_text。
    let _ = stream.on_item_started(&json!({"item": {"type": "commandExecution", "id": "c1"}}));
    let _ = stream.on_delta(StreamChannel::Text, &json!({"itemId": "m1"}), "后段".into());
    assert!(
        stream
            .completion_events(
                &json!({"item": {"type": "agentMessage", "id": "m1", "text": "前段后段"}})
            )
            .is_empty(),
        "封口后续流完成帧命中完整前缀不得重复输出正文"
    );

    // 2) begin_draft (item/started) 续流已封口正文：缺失尾段仅补尾，不匹配完成帧禁止跨界回滚。
    let mut s2 = CodexTurnStream::default();
    let _ = s2.on_delta(
        StreamChannel::Text,
        &json!({"itemId": "m2"}),
        "第一段".into(),
    );
    let _ = s2.on_delta(
        StreamChannel::Thinking,
        &json!({"itemId": "r1"}),
        "思考".into(),
    );
    let _ = s2.completion_events(&json!({"item": {"type": "reasoning", "id": "r1"}}));
    let _ = s2.on_item_started(&json!({"item": {"type": "agentMessage", "id": "m2"}}));
    let _ = s2.on_delta(
        StreamChannel::Text,
        &json!({"itemId": "m2"}),
        "第二段".into(),
    );
    let tail = s2.completion_events(
        &json!({"item": {"type": "agentMessage", "id": "m2", "text": "第一段第二段尾"}}),
    );
    assert!(
        matches!(tail.as_slice(), [DriverEvent::TextDelta { text }] if text == "尾"),
        "仅应补发缺失尾字: {tail:?}"
    );

    let mut s3 = CodexTurnStream::default();
    let _ = s3.on_delta(StreamChannel::Text, &json!({"itemId": "m3"}), "旧段".into());
    let _ = s3.on_item_started(&json!({"item": {"type": "commandExecution", "id": "c2"}}));
    let _ = s3.on_delta(StreamChannel::Text, &json!({"itemId": "m3"}), "续段".into());
    assert!(
        s3.completion_events(
            &json!({"item": {"type": "agentMessage", "id": "m3", "text": "完全改写"}})
        )
        .is_empty(),
        "部分已封口正文遇到不匹配完成帧不得跨界回滚"
    );

    // 3) 空增量二次封口（item/started 继承后尚未收到新 delta 即再次遇工具封口）不得丢弃已封口前缀。
    let mut s4 = CodexTurnStream::default();
    let _ = s4.on_delta(StreamChannel::Text, &json!({"itemId": "m4"}), "前段".into());
    let _ = s4.on_item_started(&json!({"item": {"type": "commandExecution", "id": "t1"}}));
    let _ = s4.on_item_started(&json!({"item": {"type": "agentMessage", "id": "m4"}}));
    let _ = s4.on_item_started(&json!({"item": {"type": "commandExecution", "id": "t2"}}));
    assert!(
        s4.completion_events(
            &json!({"item": {"type": "agentMessage", "id": "m4", "text": "前段"}})
        )
        .is_empty(),
        "空增量二次封口必须保留已封口前缀防重复输出"
    );

    // 4) 匿名 (`None`) 正文绝不得跨工具边界继承前一段匿名正文前缀。
    let mut s5 = CodexTurnStream::default();
    let _ = s5.on_delta(StreamChannel::Text, &json!({}), "匿名甲".into());
    let _ = s5.on_item_started(&json!({"item": {"type": "commandExecution", "id": "t3"}}));
    let _ = s5.on_delta(StreamChannel::Text, &json!({}), "匿名乙".into());
    assert!(
        s5.completion_events(&json!({"item": {"type": "agentMessage", "text": "匿名乙"}}))
            .is_empty(),
        "匿名新消息不得继承上一段已封口匿名正文前缀"
    );
}
