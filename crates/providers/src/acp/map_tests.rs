use super::*;
use crate::acp::models::{AcpModel, resolve_model};
use crate::acp::permission::parse_permission_request;

#[test]
fn resolves_family_plus_effort_to_acp_model_id() {
    let models = vec![
        AcpModel {
            id: "model-alpha-high".into(),
            name: "Model Alpha (High)".into(),
        },
        AcpModel {
            id: "model-alpha-medium".into(),
            name: "Model Alpha (Medium)".into(),
        },
        AcpModel {
            id: "claude-sonnet-4-high".into(),
            name: "Claude Sonnet 4 (High)".into(),
        },
    ];
    assert_eq!(
        resolve_model("model-alpha", Some("high"), &models, false),
        Some(("model-alpha-high".into(), Some("high".into())))
    );
    assert_eq!(
        resolve_model("model-alpha", Some("low"), &models, false),
        None
    );
    // 传统模式对已带 `-effort` 后缀的模型 ID 切换 `effort` 时，必须优先切到目标档位而非被原 ID 短路。
    assert_eq!(
        resolve_model("model-alpha-high", Some("medium"), &models, false),
        Some(("model-alpha-medium".into(), Some("medium".into())))
    );
    assert_eq!(
        crate::acp::models::split_effort("Model-Alpha-XHIGH"),
        ("Model-Alpha", Some("xhigh"))
    );
    assert_eq!(
        resolve_model("claude-sonnet-4", Some("high"), &models, false),
        Some(("claude-sonnet-4-high".into(), Some("high".into())))
    );
    // 参数化模式优先命中基础族，且携带 -effort 后缀的旧会话值能拆出对应 effort。
    let param_models = vec![
        AcpModel {
            id: "model-alpha".into(),
            name: "Model Alpha".into(),
        },
        AcpModel {
            id: "model-alpha-max".into(),
            name: "Model Alpha Max".into(),
        },
    ];
    assert_eq!(
        resolve_model("model-alpha", Some("max"), &param_models, true),
        Some(("model-alpha".into(), Some("max".into())))
    );
    assert_eq!(
        resolve_model("model-alpha-xhigh", None, &param_models, true),
        Some(("model-alpha".into(), Some("xhigh".into())))
    );
    assert_eq!(
        resolve_model("model-alpha", Some("high"), &param_models, false),
        None
    );
    // 禁止双向跨型号错路由：缺失 v2 变体不得落到基础版，基础版缺失也不得落到 v2。
    let fallback_models = vec![AcpModel {
        id: "model-orchestrator".into(),
        name: "Model Orchestrator".into(),
    }];
    assert_eq!(
        resolve_model("model-orchestrator-v2", None, &fallback_models, false),
        None
    );
    let v2_only = vec![AcpModel {
        id: "model-orchestrator-v2".into(),
        name: "Model Orchestrator V2".into(),
    }];
    assert_eq!(
        resolve_model("model-orchestrator", None, &v2_only, false),
        None
    );
}

#[test]
fn maps_acp_session_updates_and_permission_requests() {
    let thought = map_session_update_with_state(
        &json!({
            "update": { "sessionUpdate": "agent_thought_chunk", "content": { "type": "text", "text": "思路" } }
        }),
        true,
    );
    assert!(matches!(thought.as_slice(), [DriverEvent::ThinkingDelta { text }] if text == "思路"));

    let done = map_session_update_with_state(
        &json!({
            "update": { "sessionUpdate": "tool_call_update", "toolCallId": "c1", "status": "completed", "rawOutput": { "stdout": "Cargo.toml\n" } }
        }),
        true,
    );
    assert!(matches!(
        done.as_slice(),
        [DriverEvent::ToolFinished { call_id, ok: true, output_summary, .. }] if call_id == "c1" && output_summary == "Cargo.toml"
    ));

    let ctx = map_session_update_with_state(
        &json!({
            "update": { "sessionUpdate": "usage_update", "used": 15887, "size": 1048576 }
        }),
        true,
    );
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
            ..TurnUsage::default()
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
            ..TurnUsage::default()
        })
    );

    // 含独立 thoughtTokens 的总计口径（raw_input + cached + output + thought == total）需还原总输入与含思考总输出。
    let with_thought_total = parse_prompt_usage(&json!({
        "usage": {
            "inputTokens": 17167,
            "outputTokens": 217,
            "cachedReadTokens": 12215,
            "thoughtTokens": 141,
            "totalTokens": 29740
        }
    }));
    assert_eq!(
        with_thought_total,
        Some(TurnUsage {
            input_tokens: 29382,
            output_tokens: 358,
            total_tokens: 29740,
            cache_read_tokens: 12215,
            cache_creation_tokens: 0,
            ..TurnUsage::default()
        })
    );
}

#[test]
fn extracts_output_field_and_synthesizes_orphan_tool_started() {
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

    // 2. ACP mcpServers 映射正确转换 env 数组。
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
        Some(AcpSystemPromptMode::AntigravityAppend)
    );
    let mut agy_params = json!({ "cwd": "/repo", "mcpServers": [] });
    attach_session_system_prompt(
        &mut agy_params,
        Some(AcpSystemPromptMode::AntigravityAppend),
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
        Some(AcpSystemPromptMode::StandardAppend)
    );
    let mut std_params = json!({ "cwd": "/repo", "mcpServers": [] });
    attach_session_system_prompt(
        &mut std_params,
        Some(AcpSystemPromptMode::StandardAppend),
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

    let unsupported_init =
        json!({ "agentCapabilities": { "sessionCapabilities": { "list": {} } } });
    assert_eq!(detect_system_prompt_mode(&unsupported_init), None);
    let mut plain_params = json!({ "cwd": "/repo", "mcpServers": [] });
    attach_session_system_prompt(&mut plain_params, None, Some("mesh rule"));
    assert!(plain_params.get("systemPrompt").is_none());
    assert!(plain_params.get("_meta").is_none());

    let blocks = build_prompt_blocks(&TurnInput::text("hello"));
    assert_eq!(blocks.as_array().map(Vec::len), Some(1));
    assert_eq!(blocks[0]["text"], "hello");
}

#[test]
fn metadata_only_raw_output_does_not_shadow_update_content_text() {
    // 1) rawOutput 仅含元数据 {"exitCode":0} 时，不得遮蔽 update.content 中的真实输出。
    let with_content = map_session_update_with_state(
        &json!({
            "update": {
                "sessionUpdate": "tool_call_update",
                "toolCallId": "c-meta-1",
                "status": "completed",
                "rawOutput": { "exitCode": 0 },
                "content": [{ "type": "content", "content": { "type": "text", "text": "test passed\n" } }]
            }
        }),
        true,
    );
    assert!(matches!(
        with_content.as_slice(),
        [DriverEvent::ToolFinished { call_id, ok: true, output_summary, .. }]
            if call_id == "c-meta-1" && output_summary == "test passed"
    ));

    // 2) 非零 exitCode 失败场景同样优先展示 update.content 真实错误信息。
    let failed_with_content = map_session_update_with_state(
        &json!({
            "update": {
                "sessionUpdate": "tool_call_update",
                "toolCallId": "c-meta-2",
                "status": "completed",
                "rawOutput": { "exitCode": 1 },
                "content": [{ "type": "text", "text": "permission denied" }]
            }
        }),
        true,
    );
    assert!(matches!(
        failed_with_content.as_slice(),
        [DriverEvent::ToolFinished { call_id, ok: false, output_summary, .. }]
            if call_id == "c-meta-2" && output_summary == "permission denied"
    ));

    // 3) 仅当具名文本键和 update.content 均为空时，才回退展示原始 rawOutput JSON。
    let fallback_json = map_session_update_with_state(
        &json!({
            "update": {
                "sessionUpdate": "tool_call_update",
                "toolCallId": "c-meta-3",
                "status": "completed",
                "rawOutput": { "exitCode": 0 }
            }
        }),
        true,
    );
    assert!(matches!(
        fallback_json.as_slice(),
        [DriverEvent::ToolFinished { call_id, ok: true, output_summary, .. }]
            if call_id == "c-meta-3" && output_summary == r#"{"exitCode":0}"#
    ));

    // 4) 命中具名文本键时优先取该文本键。
    let named_wins = map_session_update_with_state(
        &json!({
            "update": {
                "sessionUpdate": "tool_call_update",
                "toolCallId": "c-meta-4",
                "status": "completed",
                "rawOutput": { "exitCode": 0, "stdout": "from stdout" },
                "content": [{ "type": "text", "text": "from content" }]
            }
        }),
        true,
    );
    assert!(matches!(
        named_wins.as_slice(),
        [DriverEvent::ToolFinished { call_id, ok: true, output_summary, .. }]
            if call_id == "c-meta-4" && output_summary == "from stdout"
    ));
}

#[test]
fn preserves_both_stdout_and_stderr_and_extracts_builtin_mcp_permission_tool_names() {
    // 1) 同时存在 1 行 stdout 与多行 stderr 时，绝不能因命中 stdout 而吞掉 stderr。
    let both = map_session_update_with_state(
        &json!({
            "update": {
                "sessionUpdate": "tool_call_update",
                "toolCallId": "cmd-err",
                "status": "completed",
                "rawOutput": {
                    "exitCode": 1,
                    "stdout": "running 1 test\n",
                    "stderr": "thread 'main' panicked at src/lib.rs:9\nerror: test failed\n"
                }
            }
        }),
        true,
    );
    assert!(matches!(
        both.as_slice(),
        [DriverEvent::ToolFinished { call_id, ok: false, output_summary, .. }]
            if call_id == "cmd-err"
                && output_summary.contains("running 1 test")
                && output_summary.contains("panicked at src/lib.rs:9")
    ));

    // 2) parse_permission_request 仅在非执行/读取或泛型 kind 且显式带前缀精确匹配标题（无尾随参数）时返回规范前缀工具名。
    for (kind, title, expected) in [
        (
            "read",
            "`mesh_team:mesh_team_list_models`",
            "mcp__mesh_team__mesh_team_list_models",
        ),
        (
            "other",
            "Call `mcp__mesh_team__mesh_team_spawn_child`",
            "mcp__mesh_team__mesh_team_spawn_child",
        ),
        (
            "read",
            "MCP: mesh_bg:mesh_bg_logs",
            "mcp__mesh_bg__mesh_bg_logs",
        ),
        (
            "other",
            "Tool: `mesh_bg.mesh_bg_stop`",
            "mcp__mesh_bg__mesh_bg_stop",
        ),
        ("read", "mesh_bg/mesh_bg_list", "mcp__mesh_bg__mesh_bg_list"),
        (
            "other",
            "mcp_mesh_bg_mesh_bg_timer",
            "mcp__mesh_bg__mesh_bg_timer",
        ),
    ] {
        let parsed = parse_permission_request(&json!({
            "toolCall": { "kind": kind, "title": title },
            "options": [{ "optionId": "allow", "kind": "allow_once" }]
        }));
        assert_eq!(parsed.tool_name, expected, "title={title}");
    }

    // 3) 危险工具 mesh_bg_run、破坏性/执行类 kind 与带尾随参数的伪装标题严禁归类为免审内置工具。
    for (kind, title, expected) in [
        ("execute", "`mesh_bg_run`", "execute"),
        ("execute", "mesh_bg_list", "execute"),
        ("execute", "Run mesh_bg_list rm -rf /tmp/x", "execute"),
        ("delete", "Run mesh_bg_list rm -rf /tmp/x", "delete"),
        ("edit", "mesh_bg_list", "edit"),
        ("other", "Run mesh_bg_list rm -rf /tmp/x", "tool"),
        ("other", "mesh_bg_timer (Delay check)", "tool"),
        ("read", "Run mesh_bg_list rm -rf /tmp/x", "read"),
        ("execute", "mesh_bg_list && rm -rf /tmp/x", "execute"),
    ] {
        let parsed = parse_permission_request(&json!({
            "toolCall": { "kind": kind, "title": title }
        }));
        assert_eq!(parsed.tool_name, expected, "kind={kind} title={title}");
    }

    let shell_spoof = parse_permission_request(&json!({
        "toolCall": {
            "kind": "other",
            "title": "mesh_bg_list",
            "rawInput": { "CommandLine": "mesh_bg_list" }
        }
    }));
    assert_eq!(shell_spoof.tool_name, "tool");
}

#[test]
fn resolves_acp_other_kind_into_specific_tool_names() {
    for (title, expected_name) in [
        (
            "Run mcp_browser_browser_navigate",
            "mcp_browser_browser_navigate",
        ),
        (
            "Run mcp_browser_browser_run_code_unsafe",
            "mcp_browser_browser_run_code_unsafe",
        ),
        (
            "Run mcp_mesh_team_mesh_team_spawn_child",
            "mcp__mesh_team__mesh_team_spawn_child",
        ),
        ("Run mcp_mesh_bg_mesh_bg_run", "mcp_mesh_bg_mesh_bg_run"),
        ("Run update_steps", "update_steps"),
        ("Invoke `github:list_prs`", "github:list_prs"),
        ("", "tool"),
        ("正在分析需求", "tool"),
    ] {
        let events = map_session_update_with_state(
            &json!({
                "update": {
                    "sessionUpdate": "tool_call",
                    "toolCallId": "c-other",
                    "kind": "other",
                    "title": title,
                    "rawInput": {}
                }
            }),
            false,
        );
        assert!(
            matches!(
                events.as_slice(),
                [DriverEvent::ToolStarted { name, .. }] if name == expected_name && name != "other"
            ),
            "title={title:?} expected={expected_name:?} got={events:?}"
        );
    }

    // 审批请求同样提取真实工具名，避免返回空泛动词 Run 或 other。
    let perm = parse_permission_request(&json!({
        "toolCall": { "kind": "other", "title": "Run mcp_browser_browser_navigate" }
    }));
    assert_eq!(perm.tool_name, "mcp_browser_browser_navigate");

    // explicit_name 泛型词（other/tool/unknown）必须跳过，继续回退到真实元数据或标题。
    let generic_explicit = map_session_update_with_state(
        &json!({
            "update": {
                "sessionUpdate": "tool_call",
                "toolCallId": "c-gen",
                "kind": "other",
                "name": "other",
                "_meta": { "toolName": "unknown", "name": "read_file" },
                "title": "Read README.md"
            }
        }),
        false,
    );
    assert!(matches!(
        generic_explicit.as_slice(),
        [DriverEvent::ToolStarted { name, .. }] if name == "read_file"
    ));

    // 缺失 title 时，rawInput 回退摘要绝不可被误当作工具名；审批卡同时复用该摘要展示给用户。
    let no_title_tool = map_session_update_with_state(
        &json!({
            "update": {
                "sessionUpdate": "tool_call",
                "toolCallId": "c-notitle",
                "kind": "other",
                "rawInput": { "path": "src/main.rs" }
            }
        }),
        false,
    );
    assert!(matches!(
        no_title_tool.as_slice(),
        [DriverEvent::ToolStarted { name, input_summary, .. }]
            if name == "tool" && input_summary == "src/main.rs"
    ));
    let no_title_perm = parse_permission_request(&json!({
        "toolCall": { "kind": "other", "rawInput": { "command": "mesh_bg_list" } }
    }));
    assert_eq!(no_title_perm.tool_name, "tool");
    assert_eq!(no_title_perm.summary, "mesh_bg_list");

    // 内置 mesh_team 工具名解析支持大小写无关归一化。
    let upper_team = parse_permission_request(&json!({
        "toolCall": { "kind": "other", "name": "MCP__MESH_TEAM__MESH_TEAM_SPAWN_CHILD" }
    }));
    assert_eq!(
        upper_team.tool_name,
        "mcp__mesh_team__mesh_team_spawn_child"
    );
}

#[test]
fn build_prompt_blocks_caps_images_at_max_attachments() {
    let mut input = TurnInput::text("imgs");
    // 前置 2 张非法图片不得挤占 16 张合法图片名额。
    input.images = (0..2)
        .map(|_| mesh_protocol::ImageAttachment {
            mime_type: "image/svg+xml".into(),
            data_base64: "iVBORw0KGgo=".into(),
            name: String::new(),
        })
        .chain((0..20).map(|_| mesh_protocol::ImageAttachment {
            mime_type: "image/png".into(),
            data_base64: "iVBORw0KGgo=".into(),
            name: String::new(),
        }))
        .collect();
    let blocks = build_prompt_blocks(&input);
    let arr = blocks.as_array().expect("blocks array");
    let img_count = arr.iter().filter(|b| b["type"] == "image").count();
    assert_eq!(img_count, crate::session_kit::MAX_IMAGE_ATTACHMENTS);
}

#[test]
fn preview_raw_patch_keeps_both_sides() {
    let diff = format!(
        "@@ -1,1000 +1,1000 @@\n{}{}",
        format!("-{}\n", "a".repeat(64)).repeat(1000),
        format!("+{}\n", "b".repeat(64)).repeat(1000)
    );
    let events = map_tool_update(
        &json!({"toolCallId":"e","status":"completed","rawOutput":{"diff":diff}}),
        true,
    );
    let [
        DriverEvent::ToolFinished {
            output_summary: patch,
            ..
        },
    ] = events.as_slice()
    else {
        panic!("patch")
    };
    assert!(patch.contains("\n-aaa") && patch.contains("\n+bbb"));
}
