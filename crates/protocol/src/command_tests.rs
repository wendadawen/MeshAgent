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
fn unit_commands_reject_extra_fields() -> Result<(), serde_json::Error> {
    for tag in [
        "stop_hub",
        "get_hub_settings",
        "create_pairing_code",
        "list_links",
        "list_pending",
        "list_external_mcps",
        "list_processes",
        "web_browser_status",
    ] {
        let plain = json!({"type": tag});
        let cmd: Command = serde_json::from_value(plain.clone())?;
        assert_eq!(serde_json::to_value(cmd)?, plain);
        assert!(
            serde_json::from_value::<Command>(json!({"type": tag, "extra": 1})).is_err(),
            "{tag} 应拒绝未知字段"
        );
    }
    Ok(())
}

#[test]
fn optional_none_fields_are_omitted_on_serialize() -> Result<(), serde_json::Error> {
    let cmd = Command::UpdateHubSettings {
        name: Some("Hub".into()),
        idle_minutes: None,
        delegated_models: None,
        relay_url: None,
        auto_compact: None,
        browser_mcp_enabled: None,
        hidden_models: None,
        pinned_models: None,
    };
    let val = serde_json::to_value(&cmd)?;
    assert_eq!(val, json!({"type": "update_hub_settings", "name": "Hub"}));
    assert_eq!(serde_json::from_value::<Command>(val)?, cmd);

    let sel = ModelSelection::default();
    let sel_val = serde_json::to_value(&sel)?;
    assert!(sel_val.get("context_tier").is_none());
    Ok(())
}

#[test]
fn web_overlay_commands_roundtrip() -> Result<(), serde_json::Error> {
    let cases = [
        Command::WebBrowserClose {
            session_id: "s-1".into(),
        },
        Command::WebCdpCloseTab {
            port: 9222,
            target_id: "t-1".into(),
            session_id: "s-1".into(),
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
    Ok(())
}

#[test]
fn debug_redacts_secrets_while_preserving_wire_serialization() -> Result<(), serde_json::Error> {
    use crate::{ClientFrame, PROTOCOL_VERSION, ServerFrame};

    let hello = ClientFrame::Hello {
        protocol_version: PROTOCOL_VERSION,
        token: Some("super-secret-link-token".into()),
        since_seq: Some(42),
    };
    let hello_dbg = format!("{hello:?}");
    assert!(hello_dbg.contains("[REDACTED]"));
    assert!(!hello_dbg.contains("super-secret-link-token"));
    let hello_json = serde_json::to_value(&hello)?;
    assert_eq!(hello_json["token"], "super-secret-link-token");
    assert_eq!(serde_json::from_value::<ClientFrame>(hello_json)?, hello);

    let hello_none = ClientFrame::Hello {
        protocol_version: PROTOCOL_VERSION,
        token: None,
        since_seq: None,
    };
    assert!(format!("{hello_none:?}").contains("token: None"));

    let redeem = Command::RedeemPairingCode {
        code: "ma1-secret-pair-code".into(),
        link_name: "MyPhone".into(),
    };
    let redeem_dbg = format!("{redeem:?}");
    assert!(redeem_dbg.contains("[REDACTED]"));
    assert!(redeem_dbg.contains("MyPhone"));
    assert!(!redeem_dbg.contains("ma1-secret-pair-code"));
    let req_frame = ClientFrame::Request {
        id: 7,
        command: redeem.clone(),
    };
    assert!(!format!("{req_frame:?}").contains("ma1-secret-pair-code"));
    let redeem_json = serde_json::to_value(&redeem)?;
    assert_eq!(redeem_json["code"], "ma1-secret-pair-code");
    assert_eq!(serde_json::from_value::<Command>(redeem_json)?, redeem);

    let paired = Reply::Paired {
        token: "issued-secret-token".into(),
    };
    assert!(format!("{paired:?}").contains("[REDACTED]"));
    assert!(!format!("{paired:?}").contains("issued-secret-token"));
    let resp_frame = ServerFrame::Response {
        id: 7,
        result: RpcResult::Ok(Box::new(paired.clone())),
    };
    assert!(!format!("{resp_frame:?}").contains("issued-secret-token"));
    let paired_json = serde_json::to_value(&paired)?;
    assert_eq!(paired_json["token"], "issued-secret-token");
    assert_eq!(serde_json::from_value::<Reply>(paired_json)?, paired);

    let pairing_code = Reply::PairingCode {
        code: "one-time-pair-secret".into(),
        expires_at: 1_700_000_000,
    };
    let pairing_dbg = format!("{pairing_code:?}");
    assert!(pairing_dbg.contains("[REDACTED]"));
    assert!(pairing_dbg.contains("1700000000"));
    assert!(!pairing_dbg.contains("one-time-pair-secret"));
    let pairing_json = serde_json::to_value(&pairing_code)?;
    assert_eq!(pairing_json["code"], "one-time-pair-secret");
    assert_eq!(serde_json::from_value::<Reply>(pairing_json)?, pairing_code);

    // ExternalMcpServer 保留键名与普通字段，脱敏所有 env 值；覆盖 SaveExternalMcp 与 Reply::ExternalMcps。
    let mcp = ExternalMcpServer {
        name: "github".into(),
        command: "npx".into(),
        args: vec!["-y".into(), "@mcp/github".into()],
        env: vec![
            ("GITHUB_TOKEN".into(), "ghp_super_secret_999".into()),
            ("API_SECRET".into(), "sk-top-secret-42".into()),
        ],
    };
    let mcp_dbg = format!("{mcp:?}");
    assert!(mcp_dbg.contains("github") && mcp_dbg.contains("npx"));
    assert!(mcp_dbg.contains("GITHUB_TOKEN") && mcp_dbg.contains("API_SECRET"));
    assert!(mcp_dbg.contains("[REDACTED]"));
    assert!(!mcp_dbg.contains("ghp_super_secret_999") && !mcp_dbg.contains("sk-top-secret-42"));
    let save_mcp = Command::SaveExternalMcp {
        server: mcp.clone(),
    };
    let save_dbg = format!("{save_mcp:?}");
    assert!(save_dbg.contains("GITHUB_TOKEN") && !save_dbg.contains("ghp_super_secret_999"));
    let reply_mcps = Reply::ExternalMcps {
        servers: vec![mcp.clone()],
    };
    let reply_mcps_dbg = format!("{reply_mcps:?}");
    assert!(reply_mcps_dbg.contains("API_SECRET") && !reply_mcps_dbg.contains("sk-top-secret-42"));
    let mcp_json = serde_json::to_value(&mcp)?;
    assert_eq!(mcp_json["env"][0][1], "ghp_super_secret_999");
    assert_eq!(serde_json::from_value::<ExternalMcpServer>(mcp_json)?, mcp);

    // HubSettings 与 Command::UpdateHubSettings 脱敏 relay_url 中的 userinfo、查询串与片段。
    let settings = crate::HubSettings {
        name: "HomeHub".into(),
        idle_minutes: 30,
        delegated_models: BTreeMap::new(),
        relay_url: Some("wss://user:pass@relay.example.com/ws?token=secret#frag".into()),
        auto_compact: BTreeMap::new(),
        browser_mcp_enabled: true,
        model_prefs: Default::default(),
    };
    let settings_dbg = format!("{settings:?}");
    assert!(settings_dbg.contains("wss://[REDACTED]@relay.example.com/ws?[REDACTED]#[REDACTED]"));
    assert!(
        !settings_dbg.contains("user:pass")
            && !settings_dbg.contains("token=secret")
            && !settings_dbg.contains("#frag")
    );
    let settings_json = serde_json::to_value(&settings)?;
    assert_eq!(
        settings_json["relay_url"],
        "wss://user:pass@relay.example.com/ws?token=secret#frag"
    );
    assert_eq!(
        serde_json::from_value::<crate::HubSettings>(settings_json)?,
        settings
    );

    for (raw_url, expected_redacted, leaked) in [
        (
            "wss://relay.example.com?token=secret",
            "wss://relay.example.com?[REDACTED]",
            "token=secret",
        ),
        (
            "user:pass@relay.example.com/?token=secret#frag",
            "[REDACTED]@relay.example.com/?[REDACTED]#[REDACTED]",
            "pass",
        ),
    ] {
        let update = Command::UpdateHubSettings {
            name: None,
            idle_minutes: None,
            delegated_models: None,
            relay_url: Some(raw_url.into()),
            auto_compact: None,
            browser_mcp_enabled: None,
            hidden_models: None,
            pinned_models: None,
        };
        let update_dbg = format!("{update:?}");
        assert!(
            update_dbg.contains(expected_redacted),
            "actual: {update_dbg}"
        );
        assert!(!update_dbg.contains(leaked) && !update_dbg.contains("secret"));
        let val = serde_json::to_value(&update)?;
        assert_eq!(val["relay_url"], raw_url);
        assert_eq!(serde_json::from_value::<Command>(val)?, update);
    }

    Ok(())
}

#[test]
fn redact_url_closes_all_debug_bypasses_and_keeps_path_handles() {
    use crate::redact::redact_url_for_debug;

    for (raw, expected, forbidden) in [
        // 1. 协议相对 URL（含前导空白与反斜杠）
        (
            "//admin:secret@relay.example.com/ws?token=abc#frag",
            "//[REDACTED]@relay.example.com/ws?[REDACTED]#[REDACTED]",
            &["admin", "secret", "abc", "frag"][..],
        ),
        (
            "  //admin:secret@relay.example.com/ws",
            "  //[REDACTED]@relay.example.com/ws",
            &["admin", "secret"][..],
        ),
        (
            "\\\\admin:secret@relay.example.com\\ws",
            "\\\\[REDACTED]@relay.example.com\\ws",
            &["admin", "secret"][..],
        ),
        // 2. 无协议但路径含 `://`
        (
            "user:pass@relay.example.com/redirect/https://other.example.com",
            "[REDACTED]@relay.example.com/redirect/https://other.example.com",
            &["user", "pass"][..],
        ),
        (
            "foo/https://admin:secret@evil.example.com/ws",
            "foo/https://[REDACTED]@evil.example.com/ws",
            &["admin", "secret"][..],
        ),
        (
            "https://example.com/a:b@c/https://admin:secret@evil.example.com/x",
            "https://example.com/[REDACTED]@c/https://[REDACTED]@evil.example.com/x",
            &["a:b", "admin", "secret"][..],
        ),
        // 3. 密码/userinfo 含未编码 `/` 或 `\`（含末尾 `/`、纯数字密码、多重 `@`）
        (
            "wss://user:p/ass@relay.example.com/ws?k=v",
            "wss://[REDACTED]@relay.example.com/ws?[REDACTED]",
            &["user", "p/ass", "k=v"][..],
        ),
        (
            "wss://user:pass/@relay.example.com/ws",
            "wss://[REDACTED]@relay.example.com/ws",
            &["user", "pass"][..],
        ),
        (
            "wss://u:p\\ss@relay.example.com/ws",
            "wss://[REDACTED]@relay.example.com/ws",
            &["u:p", "ss@"][..],
        ),
        (
            "wss://user:1234/5678@relay.example.com/ws",
            "wss://[REDACTED]@relay.example.com/ws",
            &["user", "1234", "5678"][..],
        ),
        (
            "wss://user@foo:bar/baz@relay.example.com/ws",
            "wss://[REDACTED]@relay.example.com/ws",
            &["user", "foo", "bar", "baz"][..],
        ),
        // 4. 三斜杠与多斜杠
        (
            "wss:///user:pass@relay.example.com/ws",
            "wss:///[REDACTED]@relay.example.com/ws",
            &["user", "pass"][..],
        ),
        (
            "///user:pass@relay.example.com/ws",
            "///[REDACTED]@relay.example.com/ws",
            &["user", "pass"][..],
        ),
        // 5. userinfo 含 `://`
        (
            "wss://user:ht://pass@relay.example.com/ws",
            "wss://[REDACTED]@relay.example.com/ws",
            &["user", "ht://", "pass"][..],
        ),
        (
            "user:http://pass@relay.example.com/ws",
            "[REDACTED]@relay.example.com/ws",
            &["user", "http://", "pass"][..],
        ),
        // 正常 URL、大写 scheme、IPv6 与路径 `@handle` 保持可读
        (
            "WSS://user:pass@[::1]:8443/ws?token=t",
            "WSS://[REDACTED]@[::1]:8443/ws?[REDACTED]",
            &["user", "pass", "token=t"][..],
        ),
        (
            "https://example.com/@alice/profile",
            "https://example.com/@alice/profile",
            &[][..],
        ),
        (
            "http://localhost:3000/@vite/client",
            "http://localhost:3000/@vite/client",
            &[][..],
        ),
        (
            "https://unpkg.com/pkg@1.2.3/index.js",
            "https://unpkg.com/pkg@1.2.3/index.js",
            &[][..],
        ),
        (
            "https://example.com:8443/users/alice@example.com",
            "https://example.com:8443/users/alice@example.com",
            &[][..],
        ),
        ("wss://[::1]:8443/ws", "wss://[::1]:8443/ws", &[][..]),
    ] {
        let actual = redact_url_for_debug(raw);
        assert_eq!(actual, expected, "raw: {raw}");
        for secret in forbidden {
            assert!(
                !actual.contains(secret),
                "脱敏结果残留敏感片段 {secret:?}: raw={raw}, actual={actual}"
            );
        }
    }
}

#[test]
fn web_cdp_commands_redact_urls_in_debug_while_preserving_wire() -> Result<(), serde_json::Error> {
    use crate::WebCdpNavAction;

    let raw_oauth = "https://alice:hunter2@app.example.com/cb?code=oauth_123&api_key=ak_456#access_token=tok_789";
    let raw_ws = "wss://dev:pw/withslash@127.0.0.1:9222/devtools/page/1?token=ws_secret#frag";
    let secrets = [
        "alice",
        "hunter2",
        "oauth_123",
        "ak_456",
        "tok_789",
        "dev:pw",
        "withslash",
        "ws_secret",
        "frag",
    ];

    let new_tab = Command::WebCdpNewTab {
        port: 9222,
        url: Some(raw_oauth.into()),
        session_id: "s-1".into(),
    };
    let attach = Command::WebCdpAttach {
        session_id: "s-1".into(),
        tab_id: "t-1".into(),
        ws_url: raw_ws.into(),
        max_width: 1280,
        max_height: 720,
        device_scale_factor: Some(2),
        mobile: Some(false),
    };
    let nav_goto = Command::WebCdpNavigate {
        tab_id: "t-1".into(),
        action: WebCdpNavAction::Goto {
            url: raw_oauth.into(),
        },
    };
    let nav_reload = Command::WebCdpNavigate {
        tab_id: "t-1".into(),
        action: WebCdpNavAction::Reload,
    };

    let new_tab_dbg = format!("{new_tab:?}");
    assert!(new_tab_dbg.contains("https://[REDACTED]@app.example.com/cb?[REDACTED]#[REDACTED]"));
    let attach_dbg = format!("{attach:?}");
    assert!(
        attach_dbg
            .contains("wss://[REDACTED]@127.0.0.1:9222/devtools/page/1?[REDACTED]#[REDACTED]")
    );
    let nav_dbg = format!("{nav_goto:?}");
    assert!(nav_dbg.contains("https://[REDACTED]@app.example.com/cb?[REDACTED]#[REDACTED]"));
    let direct_action_dbg = format!(
        "{:?}",
        WebCdpNavAction::Goto {
            url: raw_oauth.into()
        }
    );
    assert!(
        direct_action_dbg.contains("https://[REDACTED]@app.example.com/cb?[REDACTED]#[REDACTED]")
    );
    assert!(format!("{nav_reload:?}").contains("Reload"));
    assert_eq!(format!("{:?}", WebCdpNavAction::Back), "Back");
    assert_eq!(format!("{:?}", WebCdpNavAction::Forward), "Forward");

    for dbg in [&new_tab_dbg, &attach_dbg, &nav_dbg, &direct_action_dbg] {
        for s in secrets {
            assert!(!dbg.contains(s), "Debug 输出泄露 {s:?}: {dbg}");
        }
    }

    // 线协议 JSON 往返不受 Debug 脱敏影响。
    for cmd in [new_tab, attach, nav_goto, nav_reload] {
        let val = serde_json::to_value(&cmd)?;
        assert_eq!(serde_json::from_value::<Command>(val)?, cmd);
    }
    Ok(())
}

#[test]
fn session_detail_always_serializes_empty_collab_array() -> Result<(), serde_json::Error> {
    use crate::{PermissionMode, Session, SessionStatus};

    let session = Session {
        id: "s-parent".into(),
        title: "父会话".into(),
        provider: ProviderKind::Mock,
        model: "mock-1".into(),
        effort: None,
        fast: false,
        thinking: false,
        context_tier: None,
        agent_models: BTreeMap::new(),
        cwd: None,
        permission: PermissionMode::Auto,
        status: SessionStatus::Idle,
        external_id: None,
        parent_id: None,
        archived: false,
        unread: false,
        pinned_at: None,
        context_used: None,
        context_limit: 0,
        auto_compact_threshold: None,
        process_alive: false,
        pending_summary: None,
        created_at: 100,
        updated_at: 100,
    };
    let reply = Reply::SessionDetail {
        session: Box::new(session),
        events: Vec::new(),
        has_more: false,
        queue: Vec::new(),
        queue_held: false,
        pending_approvals: Vec::new(),
        pending_questions: Vec::new(),
        stats: None,
        collab: Vec::new(),
    };
    let mut value = serde_json::to_value(&reply)?;
    assert_eq!(value.get("collab"), Some(&json!([])));
    assert_eq!(serde_json::from_value::<Reply>(value.clone())?, reply);

    // 兼容旧端省略 collab 字段时反序列化仍默认为空数组。
    if let Some(obj) = value.as_object_mut() {
        obj.remove("collab");
    }
    assert_eq!(serde_json::from_value::<Reply>(value)?, reply);
    Ok(())
}
