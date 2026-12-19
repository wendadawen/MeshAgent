use super::*;
use serde_json::json;

#[test]
fn lightweight_queries_have_no_history_or_telemetry() -> Result<(), serde_json::Error> {
    for (value, expected) in [
        (Command::ListPending, json!({"type":"list_pending"})),
        (
            Command::GetCollabSnapshot {
                parent_id: "p".into(),
            },
            json!({"type":"get_collab_snapshot","parent_id":"p"}),
        ),
    ] {
        assert_eq!(serde_json::to_value(&value)?, expected);
        assert_eq!(serde_json::from_value::<Command>(expected)?, value);
    }
    for reply in [
        Reply::Pending {
            approvals: vec![],
            questions: vec![],
        },
        Reply::CollabSnapshot { collab: vec![] },
    ] {
        let json = serde_json::to_value(&reply)?;
        assert!(json.get("events").is_none() && json.get("stats").is_none());
        assert_eq!(serde_json::from_value::<Reply>(json)?, reply);
    }
    Ok(())
}

#[test]
fn quota_keeps_official_balance_without_local_usage_or_cost() {
    let bucket = crate::QuotaBucket {
        id: None,
        scope: None,
        window_duration_mins: None,
        label: "本账期".into(),
        remaining_percent: None,
        resets_at: Some(1234),
        detail: Some("余额 $4.84".into()),
    };
    let data = serde_json::to_value(bucket).unwrap();
    assert_eq!(
        data,
        json!({
            "label": "本账期", "remaining_percent": null,
            "resets_at": 1234, "detail": "余额 $4.84"
        })
    );
}

#[test]
fn create_pairing_code_rejects_extra_fields() -> Result<(), serde_json::Error> {
    let plain = json!({"type": "create_pairing_code"});
    let cmd: Command = serde_json::from_value(plain.clone())?;
    assert_eq!(serde_json::to_value(cmd)?, plain);
    assert!(
        serde_json::from_value::<Command>(json!({"type": "create_pairing_code", "extra": 1}))
            .is_err()
    );
    Ok(())
}

#[test]
fn web_control_and_overlay_commands_roundtrip() -> Result<(), serde_json::Error> {
    let cases = [
        Command::WebControlGet {
            session_id: "s-1".into(),
        },
        Command::WebControlSet {
            session_id: "s-1".into(),
            holder: WebControlHolder::Human,
        },
        Command::WebCdpFrameAck {
            tab_id: "t-1".into(),
            frame_id: 7,
        },
        Command::WebCdpHandleDialog {
            tab_id: "t-1".into(),
            accept: true,
            prompt_text: Some("ok".into()),
        },
        Command::WebCdpSelectOption {
            tab_id: "t-1".into(),
            selector_id: "sel-1".into(),
            indices: vec![0, 2],
        },
        Command::WebCdpSetFileInput {
            tab_id: "t-1".into(),
            session_id: "s-1".into(),
            backend_node_id: 42,
            paths: vec!["docs/a.png".into()],
        },
    ];
    for cmd in cases {
        let val = serde_json::to_value(&cmd)?;
        assert_eq!(serde_json::from_value::<Command>(val)?, cmd);
    }
    let reply = Reply::WebControl(WebControlState {
        session_id: "s-1".into(),
        holder: WebControlHolder::Human,
        updated_at: 123456,
        reason: Some("用户已接管".into()),
    });
    let rval = serde_json::to_value(&reply)?;
    assert_eq!(serde_json::from_value::<Reply>(rval)?, reply);
    Ok(())
}
