use super::*;

#[test]
fn resolves_family_plus_effort_to_acp_model_id() {
    let models = vec![
        AcpModel {
            id: "gemini-4-neon-high".into(),
            name: "Gemini 4 Neon (High)".into(),
        },
        AcpModel {
            id: "grok-4.7[context=256k,reasoning_effort=high,fast=true]".into(),
            name: "grok-4.7".into(),
        },
    ];
    assert_eq!(
        default_resolve_model("gemini-4-neon", Some("high"), false, false, None, &models)
            .as_deref(),
        Some("gemini-4-neon-high")
    );
    assert_eq!(
        default_resolve_model("grok-4.7", Some("medium"), false, false, None, &models).as_deref(),
        Some("grok-4.7[context=256k,reasoning_effort=medium,fast=false]")
    );
    assert_eq!(
        default_resolve_model("grok-4.7", Some("high"), true, false, Some("500k"), &models)
            .as_deref(),
        Some("grok-4.7[context=500k,reasoning_effort=high,fast=true]")
    );
    assert_eq!(
        find_exact_available_model("grok-4.7", Some("medium"), false, false, None, &models)
            .as_deref(),
        Some("grok-4.7[context=256k,reasoning_effort=high,fast=true]")
    );
    let multi_ctx = vec![
        AcpModel {
            id: "grok-4.7[context=256k,reasoning_effort=high,fast=true]".into(),
            name: "grok-4.7".into(),
        },
        AcpModel {
            id: "grok-4.7[context=500k,reasoning_effort=high,fast=true]".into(),
            name: "grok-4.7".into(),
        },
    ];
    assert_eq!(
        find_exact_available_model(
            "grok-4.7",
            Some("high"),
            true,
            false,
            Some("500k"),
            &multi_ctx
        )
        .as_deref(),
        Some("grok-4.7[context=500k,reasoning_effort=high,fast=true]")
    );
    let cursor_models = vec![
        AcpModel {
            id: "grok-4.6[effort=high,fast=true]".into(),
            name: "grok-4.6".into(),
        },
        AcpModel {
            id: "gpt-6.2-sol[context=272k,reasoning=high,fast=false]".into(),
            name: "gpt-6.2-sol".into(),
        },
    ];
    assert_eq!(
        find_exact_available_model(
            "cursor-grok-4.6",
            Some("medium"),
            false,
            false,
            None,
            &cursor_models
        )
        .as_deref(),
        Some("grok-4.6[effort=high,fast=true]")
    );
    assert_eq!(
        default_resolve_model(
            "gpt-6.2-sol",
            Some("medium"),
            false,
            false,
            None,
            &cursor_models
        )
        .as_deref(),
        Some("gpt-6.2-sol[context=272k,reasoning=medium,fast=false]")
    );
    // 禁止反向包含跨型号错路由：缺失 neon 变体不得静默落到不含 neon 的模型
    let carbon = vec![AcpModel {
        id: "gemini-pro-orchestrator".into(),
        name: "Gemini Pro Orchestrator".into(),
    }];
    assert_eq!(
        default_resolve_model(
            "gemini-pro-orchestrator-neon",
            None,
            false,
            false,
            None,
            &carbon
        ),
        None
    );
    let thinking_models = vec![
        AcpModel {
            id: "claude-opus-5-high".into(),
            name: "Claude Opus 5 1M".into(),
        },
        AcpModel {
            id: "claude-opus-5-thinking-high-fast".into(),
            name: "Claude Opus 5 1M Thinking Fast".into(),
        },
        AcpModel {
            id: "claude-4.6-opus-max-thinking".into(),
            name: "Claude Opus 4.6 1M Max Thinking".into(),
        },
    ];
    assert_eq!(
        default_resolve_model(
            "claude-opus-5",
            Some("high"),
            true,
            true,
            None,
            &thinking_models
        )
        .as_deref(),
        Some("claude-opus-5-thinking-high-fast")
    );
    assert_eq!(
        default_resolve_model(
            "claude-opus-5",
            Some("high"),
            false,
            false,
            None,
            &thinking_models
        )
        .as_deref(),
        Some("claude-opus-5-high")
    );
    assert_eq!(
        default_resolve_model(
            "claude-4.6-opus",
            Some("max"),
            false,
            true,
            None,
            &thinking_models
        )
        .as_deref(),
        Some("claude-4.6-opus-max-thinking")
    );
}

#[test]
fn maps_acp_session_updates_and_permission_requests() {
    let thought = map_session_update(&json!({
        "update": { "sessionUpdate": "agent_thought_chunk", "content": { "type": "text", "text": "思路" } }
    }));
    assert!(matches!(thought.as_slice(), [DriverEvent::ThinkingDelta { text }] if text == "思路"));

    let hook = map_session_update(&json!({
        "update": { "sessionUpdate": "tool_call", "toolCallId": "h1", "kind": "hookAdditionalContexts", "title": "" }
    }));
    assert!(hook.is_empty());

    let done = map_session_update(&json!({
        "update": { "sessionUpdate": "tool_call_update", "toolCallId": "c1", "status": "completed", "rawOutput": { "stdout": "Cargo.toml\n" } }
    }));
    assert!(matches!(
        done.as_slice(),
        [DriverEvent::ToolFinished { call_id, ok: true, output_summary, .. }] if call_id == "c1" && output_summary == "Cargo.toml"
    ));

    let ctx = map_session_update(&json!({
        "update": { "sessionUpdate": "usage_update", "used": 15887, "size": 1048576 }
    }));
    assert!(matches!(
        ctx.as_slice(),
        [DriverEvent::ContextUpdated {
            used: 15887,
            limit: Some(1048576)
        }]
    ));

    let usage = parse_prompt_usage(
        &json!({ "usage": { "inputTokens": 100, "cacheReadTokens": 80, "outputTokens": 25, "totalTokens": 125 } }),
    );
    assert_eq!(
        usage,
        Some(TurnUsage {
            input_tokens: 100,
            output_tokens: 25,
            total_tokens: 125,
            cache_read_tokens: 80,
            cache_creation_tokens: 0,
            inferences: None,
        })
    );

    // Agy ACP 返回 cachedReadTokens / cachedWriteTokens 且 inputTokens 仅计未命中缓存输入，需还原总输入口径。
    let agy_usage = parse_prompt_usage(&json!({
        "usage": {
            "inputTokens": 17167,
            "outputTokens": 217,
            "cachedReadTokens": 12215,
            "cachedWriteTokens": 0,
            "thoughtTokens": 141,
            "totalTokens": 29599
        }
    }));
    assert_eq!(
        agy_usage,
        Some(TurnUsage {
            input_tokens: 29382,
            output_tokens: 217,
            total_tokens: 29599,
            cache_read_tokens: 12215,
            cache_creation_tokens: 0,
            inferences: None,
        })
    );
}

#[test]
fn extracts_output_field_and_synthesizes_orphan_tool_started_while_filtering_hooks() {
    // 1. rawOutput 含 `{"exit_code":-1,"output":"..."}` 必须抽出 output 正文，不能裸露原始 JSON。
    let orphan = map_session_update_with_state(
        &json!({
            "update": {
                "sessionUpdate": "tool_call_update",
                "toolCallId": "c-orphan",
                "kind": "execute",
                "title": "cargo test",
                "status": "failed",
                "rawOutput": { "exit_code": -1, "output": "The tool's output was truncated." }
            }
        }),
        false,
    );
    assert_eq!(orphan.len(), 2);
    assert!(matches!(
        &orphan[0],
        DriverEvent::ToolStarted { call_id, name, input_summary }
            if call_id == "c-orphan" && name == "execute" && input_summary == "cargo test"
    ));
    assert!(matches!(
        &orphan[1],
        DriverEvent::ToolFinished { call_id, ok: false, output_summary, .. }
            if call_id == "c-orphan" && output_summary == "The tool's output was truncated."
    ));

    // 2. tool_call_update 中的 hook 必须被忽略，不产生空白孤儿卡片。
    let hook = map_session_update_with_state(
        &json!({
            "update": {
                "sessionUpdate": "tool_call_update",
                "toolCallId": "h1",
                "kind": "hookAdditionalContexts",
                "status": "completed",
                "rawOutput": { "output": "ignored" }
            }
        }),
        false,
    );
    assert!(hook.is_empty());

    // 3. ACP mcpServers 映射正确转换 env 数组。
    let mapped = map_mcp_servers(&[mesh_protocol::ExternalMcpServer {
        name: "browser".into(),
        command: "npx".into(),
        args: vec!["-y".into(), "@playwright/mcp".into()],
        env: vec![("HEADLESS".into(), "1".into())],
    }]);
    assert_eq!(mapped[0]["name"], "browser");
    assert_eq!(mapped[0]["env"][0]["name"], "HEADLESS");
    assert_eq!(mapped[0]["env"][0]["value"], "1");
}

#[test]
fn detects_and_attaches_acp_system_prompt_modes() {
    let agy_init = json!({
        "agentCapabilities": {
            "_meta": { "antigravity": { "systemPrompt": { "append": true } } }
        }
    });
    assert_eq!(
        detect_system_prompt_mode(&agy_init),
        AcpSystemPromptMode::AntigravityAppend
    );
    let mut agy_params = json!({ "cwd": "/repo", "mcpServers": [] });
    attach_session_system_prompt(
        &mut agy_params,
        AcpSystemPromptMode::AntigravityAppend,
        Some("mesh rule"),
    );
    assert_eq!(
        agy_params.pointer("/_meta/antigravity/systemPrompt/append"),
        Some(&json!("mesh rule"))
    );

    let std_init = json!({
        "agentCapabilities": { "sessionCapabilities": { "systemPrompt": {} } }
    });
    assert_eq!(
        detect_system_prompt_mode(&std_init),
        AcpSystemPromptMode::StandardAppend
    );
    let mut std_params = json!({ "cwd": "/repo", "mcpServers": [] });
    attach_session_system_prompt(
        &mut std_params,
        AcpSystemPromptMode::StandardAppend,
        Some("mesh rule"),
    );
    assert_eq!(
        std_params.pointer("/systemPrompt/mode"),
        Some(&json!("append"))
    );
    assert_eq!(
        std_params.pointer("/systemPrompt/content/0/text"),
        Some(&json!("mesh rule"))
    );

    let cursor_init = json!({ "agentCapabilities": { "sessionCapabilities": { "list": {} } } });
    assert_eq!(
        detect_system_prompt_mode(&cursor_init),
        AcpSystemPromptMode::PromptFallback
    );
    let mut cur_params = json!({ "cwd": "/repo", "mcpServers": [] });
    attach_session_system_prompt(
        &mut cur_params,
        AcpSystemPromptMode::PromptFallback,
        Some("mesh rule"),
    );
    assert!(cur_params.get("systemPrompt").is_none());
    assert!(cur_params.get("_meta").is_none());

    let blocks = build_prompt_blocks_with_runtime(&TurnInput::text("hello"), Some("mesh rule"));
    assert_eq!(blocks[0]["text"], "hello");
    assert_eq!(
        blocks[1]["text"],
        "<meshagent_runtime>\nmesh rule\n</meshagent_runtime>"
    );
}
