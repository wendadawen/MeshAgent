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
            tail_chars: Some(5)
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
