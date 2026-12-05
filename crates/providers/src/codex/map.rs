//! Codex `app-server` 协议消息到标准 `DriverEvent` 的纯映射函数（零 I/O，可单测）。

use mesh_protocol::{ApprovalDecision, ModelInfo, PermissionMode};
use serde_json::{Value, json};

use crate::process::truncate_chars;
use crate::traits::DriverEvent;

/// Codex 反向审批请求类型（v2 与兼容 v1 响应格式不同）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ApprovalStyle {
    /// `item/commandExecution/requestApproval`、`item/fileChange/requestApproval`
    ItemV2,
    /// `execCommandApproval`、`applyPatchApproval`
    LegacyV1,
}

/// 解析后的 Codex 反向审批请求。
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ParsedCodexApproval {
    pub style: ApprovalStyle,
    pub tool_name: String,
    pub summary: String,
    pub detail: Option<String>,
}

/// 将权限档位映射为 Codex `approvalPolicy` 字段。
pub(crate) fn approval_policy(mode: PermissionMode) -> &'static str {
    match mode {
        PermissionMode::Auto => "never",
        PermissionMode::Ask => "on-request",
    }
}

/// 解析 `model/list` 返回结果。
pub(crate) fn parse_model_list(result: &Value) -> Vec<ModelInfo> {
    let Some(items) = result.get("data").and_then(Value::as_array) else {
        return Vec::new();
    };
    let mut models = Vec::new();
    for item in items {
        if item.get("hidden").and_then(Value::as_bool) == Some(true) {
            continue;
        }
        let Some(id) = item
            .get("id")
            .or_else(|| item.get("model"))
            .and_then(Value::as_str)
            .filter(|id| !id.is_empty())
        else {
            continue;
        };
        let label = item
            .get("displayName")
            .and_then(Value::as_str)
            .filter(|label| !label.is_empty())
            .unwrap_or(id);
        if !models.iter().any(|m: &ModelInfo| m.id == id) {
            models.push(ModelInfo {
                id: id.to_string(),
                label: label.to_string(),
            });
        }
    }
    models
}

/// 将 Codex 服务端通知映射为标准 `DriverEvent`。
pub(crate) fn map_notification(method: &str, params: &Value) -> Vec<DriverEvent> {
    match method {
        "item/agentMessage/delta" => non_empty_str(params, "delta")
            .map(|text| vec![DriverEvent::TextDelta { text }])
            .unwrap_or_default(),
        "item/reasoning/summaryTextDelta" | "item/reasoning/textDelta" => {
            non_empty_str(params, "delta")
                .map(|text| vec![DriverEvent::ThinkingDelta { text }])
                .unwrap_or_default()
        }
        "item/started" => map_tool_started(params),
        "item/completed" => map_tool_completed(params),
        "thread/tokenUsage/updated" => map_token_usage(params).into_iter().collect(),
        _ => Vec::new(),
    }
}

/// 从 `turn/completed` 通知中提取本轮完成结果 `(ok, error)`。
pub(crate) fn parse_turn_completed(params: &Value) -> (bool, Option<String>) {
    let turn = params.get("turn").unwrap_or(params);
    let status = turn
        .get("status")
        .and_then(Value::as_str)
        .unwrap_or("completed");
    match status {
        "completed" => (true, None),
        "interrupted" | "cancelled" => (false, Some("已打断".into())),
        _ => {
            let err = turn
                .get("error")
                .and_then(|e| {
                    e.get("message")
                        .and_then(Value::as_str)
                        .or_else(|| e.as_str())
                })
                .filter(|msg| !msg.is_empty())
                .unwrap_or("Codex 轮次执行失败");
            (false, Some(err.to_string()))
        }
    }
}

/// 解析 Codex 反向审批请求。
pub(crate) fn parse_approval_request(method: &str, params: &Value) -> Option<ParsedCodexApproval> {
    match method {
        "item/commandExecution/requestApproval" => {
            let cmd = params
                .get("command")
                .and_then(Value::as_str)
                .or_else(|| params.get("parsedCmd").and_then(Value::as_str))
                .unwrap_or("执行命令");
            let detail = params
                .get("reason")
                .and_then(Value::as_str)
                .map(|s| truncate_chars(s, 300));
            Some(ParsedCodexApproval {
                style: ApprovalStyle::ItemV2,
                tool_name: "shell".into(),
                summary: truncate_chars(cmd, 160),
                detail,
            })
        }
        "item/fileChange/requestApproval" => {
            let detail = params
                .get("reason")
                .and_then(Value::as_str)
                .map(|s| truncate_chars(s, 300));
            let summary = params
                .get("grantRoot")
                .and_then(Value::as_str)
                .map(|root| format!("修改文件 ({root})"))
                .unwrap_or_else(|| "修改项目文件".into());
            Some(ParsedCodexApproval {
                style: ApprovalStyle::ItemV2,
                tool_name: "edit".into(),
                summary: truncate_chars(&summary, 160),
                detail,
            })
        }
        "execCommandApproval" => Some(ParsedCodexApproval {
            style: ApprovalStyle::LegacyV1,
            tool_name: "shell".into(),
            summary: truncate_chars(
                params
                    .get("reason")
                    .and_then(Value::as_str)
                    .unwrap_or("执行终端命令"),
                160,
            ),
            detail: None,
        }),
        "applyPatchApproval" => Some(ParsedCodexApproval {
            style: ApprovalStyle::LegacyV1,
            tool_name: "edit".into(),
            summary: truncate_chars(
                params
                    .get("reason")
                    .and_then(Value::as_str)
                    .unwrap_or("应用文件补丁"),
                160,
            ),
            detail: None,
        }),
        _ => None,
    }
}

/// 生成 Codex 审批回复对象。
pub(crate) fn approval_reply(style: ApprovalStyle, decision: ApprovalDecision) -> Value {
    match (style, decision) {
        (ApprovalStyle::ItemV2, ApprovalDecision::Allow) => json!({ "decision": "accept" }),
        (ApprovalStyle::ItemV2, ApprovalDecision::Deny) => json!({ "decision": "decline" }),
        (ApprovalStyle::LegacyV1, ApprovalDecision::Allow) => json!({ "decision": "approved" }),
        (ApprovalStyle::LegacyV1, ApprovalDecision::Deny) => json!({ "decision": "denied" }),
    }
}

pub(crate) fn approval_cancel_reply(style: ApprovalStyle) -> Value {
    match style {
        ApprovalStyle::ItemV2 => json!({ "decision": "cancel" }),
        ApprovalStyle::LegacyV1 => json!({ "decision": "abort" }),
    }
}

fn map_tool_started(params: &Value) -> Vec<DriverEvent> {
    let Some(item) = params.get("item") else {
        return Vec::new();
    };
    let kind = item.get("type").and_then(Value::as_str).unwrap_or("");
    let call_id = item
        .get("id")
        .and_then(Value::as_str)
        .unwrap_or("item")
        .to_string();
    let (name, summary) = match kind {
        "commandExecution" => (
            "shell",
            item.get("command")
                .and_then(Value::as_str)
                .unwrap_or("执行命令")
                .to_string(),
        ),
        "fileChange" => ("edit", "修改文件".to_string()),
        "mcpToolCall" => {
            let tool = item
                .get("tool")
                .and_then(Value::as_str)
                .unwrap_or("mcp");
            let server = item.get("server").and_then(Value::as_str).unwrap_or("");
            let label = if server.is_empty() {
                tool.to_string()
            } else {
                format!("{server}:{tool}")
            };
            ("mcp", label)
        }
        "webSearch" => (
            "search",
            item.get("query")
                .and_then(Value::as_str)
                .unwrap_or("搜索")
                .to_string(),
        ),
        _ => return Vec::new(),
    };
    vec![DriverEvent::ToolStarted {
        call_id,
        name: name.into(),
        input_summary: truncate_chars(&summary, 160),
    }]
}

fn map_tool_completed(params: &Value) -> Vec<DriverEvent> {
    let Some(item) = params.get("item") else {
        return Vec::new();
    };
    let kind = item.get("type").and_then(Value::as_str).unwrap_or("");
    if !matches!(
        kind,
        "commandExecution" | "fileChange" | "mcpToolCall" | "webSearch"
    ) {
        return Vec::new();
    }
    let call_id = item
        .get("id")
        .and_then(Value::as_str)
        .unwrap_or("item")
        .to_string();
    let status = item
        .get("status")
        .and_then(Value::as_str)
        .unwrap_or("completed");
    let ok = !matches!(status, "failed" | "declined" | "error" | "cancelled")
        && item.get("exitCode").and_then(Value::as_i64).unwrap_or(0) == 0;
    let output = item
        .get("aggregatedOutput")
        .or_else(|| item.get("output"))
        .or_else(|| item.get("error").and_then(|e| e.get("message")))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(|s| truncate_chars(s, 160))
        .unwrap_or_else(|| if ok { "完成".into() } else { "失败".into() });
    vec![DriverEvent::ToolFinished {
        call_id,
        ok,
        output_summary: output,
    }]
}

fn map_token_usage(params: &Value) -> Option<DriverEvent> {
    let usage = params.get("tokenUsage")?;
    let total = usage.get("total").unwrap_or(usage);
    let used = total
        .get("totalTokens")
        .and_then(Value::as_u64)
        .or_else(|| total.get("inputTokens").and_then(Value::as_u64))?;
    let limit = usage
        .get("modelContextWindow")
        .and_then(Value::as_u64)
        .or_else(|| total.get("modelContextWindow").and_then(Value::as_u64));
    Some(DriverEvent::ContextUpdated { used, limit })
}

fn non_empty_str(obj: &Value, key: &str) -> Option<String> {
    obj.get(key)
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn maps_codex_deltas_tools_usage_and_completion() {
        let delta = map_notification("item/agentMessage/delta", &json!({ "delta": "你好" }));
        assert!(matches!(delta.as_slice(), [DriverEvent::TextDelta { text }] if text == "你好"));

        let think = map_notification(
            "item/reasoning/summaryTextDelta",
            &json!({ "delta": "分析中" }),
        );
        assert!(matches!(think.as_slice(), [DriverEvent::ThinkingDelta { text }] if text == "分析中"));

        let tool = map_notification(
            "item/started",
            &json!({ "item": { "type": "commandExecution", "id": "cmd-1", "command": "cargo test" } }),
        );
        assert!(matches!(
            tool.as_slice(),
            [DriverEvent::ToolStarted { call_id, name, input_summary }]
                if call_id == "cmd-1" && name == "shell" && input_summary == "cargo test"
        ));

        let done = map_notification(
            "item/completed",
            &json!({ "item": { "type": "commandExecution", "id": "cmd-1", "status": "completed", "exitCode": 0, "aggregatedOutput": "ok\n" } }),
        );
        assert!(matches!(
            done.as_slice(),
            [DriverEvent::ToolFinished { call_id, ok: true, output_summary }]
                if call_id == "cmd-1" && output_summary == "ok"
        ));

        let usage = map_notification(
            "thread/tokenUsage/updated",
            &json!({ "tokenUsage": { "total": { "totalTokens": 1200 }, "modelContextWindow": 200000 } }),
        );
        assert!(matches!(
            usage.as_slice(),
            [DriverEvent::ContextUpdated { used: 1200, limit: Some(200000) }]
        ));

        assert_eq!(
            parse_turn_completed(&json!({ "turn": { "status": "completed" } })),
            (true, None)
        );
    }
}
