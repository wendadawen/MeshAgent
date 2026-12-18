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
fn retired_controls_cannot_be_dispatched_by_a_link() {
    for action in [
        "session_usage_ranking",
        "clear_session",
        "sleep_idle_sessions",
        "terminal_list",
        "terminal_create",
        "terminal_write",
        "terminal_resize",
        "terminal_close",
        "terminal_snapshot",
        "workspace_set_file_shared",
        "set_session_roster",
        "grant_history",
        "detach_session",
        "web_download_list",
        "web_download_read",
        "web_download_remove",
    ] {
        let frame = json!({"type":action,"session_id":"test","approval_id":"ap-1","source_session_id":"src-1","download_id":"dl-1","offset":0,"terminal_id":"example","cols":80,"rows":24,"data_base64":"dGVzdA==","path":"/tmp/example.txt","shared":true,"roster":{"rows":[],"silent_wake_minutes":5}});
        assert!(
            serde_json::from_value::<Command>(frame).is_err(),
            "仍能调用 {action}"
        );
    }
    for action in ["wake_session", "sleep_session", "compact_session"] {
        assert!(
            serde_json::from_value::<Command>(json!({"type": action, "session_id":"test"})).is_ok()
        );
    }
}

#[test]
fn pairing_has_no_level_and_rejects_retired_role_commands() {
    let plain = json!({"type": "create_pairing_code"});
    let cmd: Command = serde_json::from_value(plain.clone()).unwrap();
    assert_eq!(serde_json::to_value(cmd).unwrap(), plain);
    for level in ["write", "admin"] {
        let msg = json!({"type": "update_link_level", "link_id": "a", "level": level});
        assert!(serde_json::from_value::<Command>(msg).is_err());
    }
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
