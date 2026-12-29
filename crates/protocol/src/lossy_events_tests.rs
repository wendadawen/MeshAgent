//! `lossy_events` 回归测试：覆盖未知未来事件零分配跳过、未知枚举变体兼容与损坏字段严格拒绝。

use serde_json::json;

use super::is_serde_unknown_variant_err;
use crate::{Event, EventEnvelope, Reply};

#[test]
fn session_detail_skips_unknown_future_events_and_variants() -> Result<(), serde_json::Error> {
    let payload = json!({
        "type": "session_detail",
        "session": {
            "id": "s1",
            "title": "Demo",
            "provider": "mock",
            "model": "mock-1",
            "permission": "auto",
            "status": "idle",
            "external_id": null,
            "parent_id": null,
            "archived": false,
            "context_used": null,
            "created_at": 1,
            "updated_at": 2
        },
        "events": [
            {
                "seq": 1,
                "ts": 100,
                "session_id": "s1",
                "event": { "type": "text_delta", "text": "before" }
            },
            {
                "seq": 2,
                "ts": 101,
                "session_id": "s1",
                "event": { "type": "brand_new_future_event", "payload": { "x": [1, 2, 3] } }
            },
            {
                "seq": 3,
                "ts": 102,
                "session_id": "s1",
                "event": { "type": "hub_invalidated", "scope": "future_scope" }
            },
            {
                "seq": 4,
                "ts": 103,
                "session_id": "s1",
                "event": { "type": "text_delta", "text": "after" }
            }
        ],
        "queue": [],
        "pending_approvals": []
    });

    let reply: Reply = serde_json::from_value(payload)?;
    let Reply::SessionDetail { events, .. } = reply else {
        panic!("预期 SessionDetail");
    };
    assert_eq!(events.len(), 2);
    assert_eq!(
        events[0],
        EventEnvelope {
            seq: 1,
            ts: 100,
            session_id: Some("s1".into()),
            event: Event::TextDelta {
                text: "before".into()
            }
        }
    );
    assert_eq!(events[1].seq, 4);
    Ok(())
}

#[test]
fn history_page_and_collab_turn_events_skip_unknown_event() -> Result<(), serde_json::Error> {
    let page: Reply = serde_json::from_value(json!({
        "type": "session_history_page",
        "has_more": true,
        "events": [
            { "seq": 10, "ts": 1, "session_id": "s1", "event": { "type": "future_evt" } },
            { "seq": 11, "ts": 2, "session_id": "s1", "event": { "type": "bg_tasks_changed" } }
        ]
    }))?;
    let Reply::SessionHistoryPage { events, has_more } = page else {
        panic!("预期 SessionHistoryPage");
    };
    assert!(has_more);
    assert_eq!(events.len(), 1);
    assert_eq!(events[0].seq, 11);

    // 验证 "type" 作为首键的真实线上 JSON 顺序同样支持零分配跳过。
    let raw_type_first = r#"{
        "type": "session_history_page",
        "has_more": false,
        "events": [
            {"seq": 12, "ts": 1, "session_id": "s1", "event": {"type": "future_evt", "blob": [1,2,3]}},
            {"seq": 13, "ts": 2, "session_id": "s1", "event": {"type": "text_delta", "text": "ok"}}
        ]
    }"#;
    let parsed: Reply = serde_json::from_str(raw_type_first)?;
    let Reply::SessionHistoryPage { events, .. } = parsed else {
        panic!("预期 SessionHistoryPage");
    };
    assert_eq!(events.len(), 1);
    assert_eq!(events[0].seq, 13);

    let collab: Reply = serde_json::from_value(json!({
        "type": "collab_turn_events",
        "events": [
            { "seq": 20, "ts": 1, "session_id": "c1", "event": { "type": "future_evt_2" } }
        ]
    }))?;
    let Reply::CollabTurnEvents { events, has_more } = collab else {
        panic!("预期 CollabTurnEvents");
    };
    assert!(!has_more);
    assert!(events.is_empty());
    Ok(())
}

#[test]
fn lossy_events_still_reject_corrupt_envelope_and_bad_known_event() {
    let bad_seq = json!({
        "type": "session_history_page",
        "has_more": false,
        "events": [
            { "seq": "oops", "ts": 1, "session_id": "s1", "event": { "type": "future_evt" } }
        ]
    });
    assert!(serde_json::from_value::<Reply>(bad_seq).is_err());

    let missing_session_id = r#"{
        "type": "session_history_page",
        "has_more": false,
        "events": [
            {"seq": 1, "ts": 1, "event": {"type": "future_evt"}}
        ]
    }"#;
    assert!(serde_json::from_str::<Reply>(missing_session_id).is_err());

    let bad_known_event = json!({
        "type": "session_history_page",
        "has_more": false,
        "events": [
            { "seq": 1, "ts": 1, "session_id": "s1", "event": { "type": "text_delta", "text": 123 } }
        ]
    });
    assert!(serde_json::from_value::<Reply>(bad_known_event).is_err());

    let bad_enum_type = json!({
        "type": "session_history_page",
        "has_more": false,
        "events": [
            { "seq": 1, "ts": 1, "session_id": "s1", "event": { "type": "hub_invalidated", "scope": 42 } }
        ]
    });
    assert!(serde_json::from_value::<Reply>(bad_enum_type).is_err());

    let non_string_type = json!({
        "type": "session_history_page",
        "has_more": false,
        "events": [
            { "seq": 1, "ts": 1, "session_id": "s1", "event": { "type": 999 } }
        ]
    });
    assert!(serde_json::from_value::<Reply>(non_string_type).is_err());

    // 首键为未知 type 时仍须检查后续字段，拒绝重复 "type" 键绕过。
    let dup_type_unknown_first = r#"{
        "type": "session_history_page",
        "has_more": false,
        "events": [
            {"seq": 1, "ts": 1, "session_id": "s1", "event": {"type": "future_evt", "x": 1, "type": "text_delta"}}
        ]
    }"#;
    assert!(serde_json::from_str::<Reply>(dup_type_unknown_first).is_err());
}

#[test]
fn unknown_variant_matcher_is_strict() {
    assert!(is_serde_unknown_variant_err(
        "unknown variant `future_scope`, expected one of `links`, `settings`"
    ));
    assert!(is_serde_unknown_variant_err(
        "unknown variant `x`, there are no variants"
    ));
    assert!(!is_serde_unknown_variant_err(
        "invalid field containing text unknown variant"
    ));
    assert!(!is_serde_unknown_variant_err(
        "unknown variant `unterminated"
    ));
    assert!(!is_serde_unknown_variant_err(
        "unknown variant `x`, custom message"
    ));
}
