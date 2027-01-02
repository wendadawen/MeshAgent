//! 协议反序列化公共校验与默认值辅助函数（零外部依赖）。

use serde::{Deserialize, Deserializer, de};

/// JavaScript `Number.MAX_SAFE_INTEGER`（`2^53 - 1`）。
///
/// 当前线协议仍以 JSON 整数向前端导出 `number`；超过该上限的序号或节点 ID 在 JS 侧会静默舍入，
/// 因此反序列化边界显式拒绝超界值，避免 `foldEvents` 丢事件或节点 ID 错位。
pub const MAX_SAFE_JS_INT: u64 = (1u64 << 53) - 1;

/// 反序列化须在 JS `number` 精确表示范围内的 `u64`（`0..=MAX_SAFE_JS_INT`）。
pub(crate) fn deserialize_safe_u64<'de, D>(deserializer: D) -> Result<u64, D::Error>
where
    D: Deserializer<'de>,
{
    let value = u64::deserialize(deserializer)?;
    if value > MAX_SAFE_JS_INT {
        return Err(de::Error::custom(format!(
            "整数超出 JS 安全范围 0..={MAX_SAFE_JS_INT}: {value}"
        )));
    }
    Ok(value)
}

/// 反序列化可选的 JS 安全整数 `Option<u64>`（`null` 映射为 `None`）。
pub(crate) fn deserialize_opt_safe_u64<'de, D>(deserializer: D) -> Result<Option<u64>, D::Error>
where
    D: Deserializer<'de>,
{
    let Some(value) = Option::<u64>::deserialize(deserializer)? else {
        return Ok(None);
    };
    if value > MAX_SAFE_JS_INT {
        return Err(de::Error::custom(format!(
            "整数超出 JS 安全范围 0..={MAX_SAFE_JS_INT}: {value}"
        )));
    }
    Ok(Some(value))
}

/// 反序列化可选百分比（`0..=100`）；越界值直接报错，拒绝 `101..=255`。
pub(crate) fn deserialize_optional_percent<'de, D>(deserializer: D) -> Result<Option<u8>, D::Error>
where
    D: Deserializer<'de>,
{
    let value = Option::<u8>::deserialize(deserializer)?;
    if let Some(pct) = value
        && pct > 100
    {
        return Err(de::Error::custom(format!(
            "百分比超出有效范围 0..=100: {pct}"
        )));
    }
    Ok(value)
}

/// 反序列化字段时将显式 JSON `null` 视为 `T::default()`，配合 `#[serde(default)]` 同时兼容字段缺失与 `null`。
pub(crate) fn null_as_default<'de, D, T>(deserializer: D) -> Result<T, D::Error>
where
    D: Deserializer<'de>,
    T: Default + Deserialize<'de>,
{
    Ok(Option::<T>::deserialize(deserializer)?.unwrap_or_default())
}

/// 配合 `#[serde(default = "default_true")]` 使用：字段缺失或显式 JSON `null` 均回退为 `true`。
pub(crate) fn null_as_true<'de, D>(deserializer: D) -> Result<bool, D::Error>
where
    D: Deserializer<'de>,
{
    Ok(Option::<bool>::deserialize(deserializer)?.unwrap_or(true))
}

/// `HubSettings.max_running_children` 缺失时的默认值。
pub(crate) fn default_max_running_children() -> u32 {
    crate::DEFAULT_MAX_RUNNING_CHILDREN
}

/// 配合 `default_max_running_children` 使用：字段缺失或显式 JSON `null` 均回退为默认上限（32）。
pub(crate) fn null_as_default_max_running_children<'de, D>(deserializer: D) -> Result<u32, D::Error>
where
    D: Deserializer<'de>,
{
    Ok(Option::<u32>::deserialize(deserializer)?.unwrap_or(crate::DEFAULT_MAX_RUNNING_CHILDREN))
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;
    use crate::{Command, EventEnvelope, QuotaBucket};

    #[test]
    fn quota_bucket_rejects_percent_above_100() {
        for bad in [101u64, 150, 255] {
            let err = serde_json::from_value::<QuotaBucket>(json!({
                "label": "周额度",
                "remaining_percent": bad,
                "resets_at": null
            }));
            assert!(err.is_err(), "remaining_percent={bad} 应被拒绝");
        }
        for ok in [json!(0), json!(50), json!(100), json!(null)] {
            let bucket = serde_json::from_value::<QuotaBucket>(json!({
                "label": "周额度",
                "remaining_percent": ok,
                "resets_at": null
            }))
            .expect("合法百分比应通过");
            assert!(bucket.remaining_percent.is_none_or(|p| p <= 100));
        }
    }

    #[test]
    fn safe_u64_fields_reject_js_precision_loss_values() {
        use crate::{Event, FileChunk};

        let unsafe_seq = MAX_SAFE_JS_INT + 2; // 9007199254740993
        let bad_env = json!({
            "seq": unsafe_seq,
            "ts": 100,
            "session_id": "s1",
            "event": { "type": "bg_tasks_changed" }
        });
        assert!(serde_json::from_value::<EventEnvelope>(bad_env).is_err());

        let bad_history = json!({
            "type": "get_session_history",
            "session_id": "s1",
            "before_seq": MAX_SAFE_JS_INT + 1
        });
        assert!(serde_json::from_value::<Command>(bad_history).is_err());

        let bad_chunk_cmd = json!({
            "type": "workspace_read_file_chunk",
            "session_id": "s1",
            "path": "a.bin",
            "offset": MAX_SAFE_JS_INT + 1,
            "revision": null
        });
        assert!(serde_json::from_value::<Command>(bad_chunk_cmd).is_err());
        assert!(
            serde_json::from_value::<Command>(json!({
                "type": "workspace_read_file_chunk",
                "session_id": "s1",
                "path": "a.bin",
                "offset": MAX_SAFE_JS_INT,
                "revision": null
            }))
            .is_ok()
        );

        let bad_file_chunk_size = json!({
            "file_name": "a.bin",
            "mime_type": "application/octet-stream",
            "size": MAX_SAFE_JS_INT + 1,
            "revision": "r1",
            "offset": 0,
            "data_base64": ""
        });
        assert!(serde_json::from_value::<FileChunk>(bad_file_chunk_size).is_err());
        let bad_file_chunk_offset = json!({
            "file_name": "a.bin",
            "mime_type": "application/octet-stream",
            "size": 100,
            "revision": "r1",
            "offset": MAX_SAFE_JS_INT + 1,
            "data_base64": ""
        });
        assert!(serde_json::from_value::<FileChunk>(bad_file_chunk_offset).is_err());
        assert!(
            serde_json::from_value::<FileChunk>(json!({
                "file_name": "a.bin",
                "mime_type": "application/octet-stream",
                "size": MAX_SAFE_JS_INT,
                "revision": "r1",
                "offset": MAX_SAFE_JS_INT,
                "data_base64": ""
            }))
            .is_ok()
        );

        let bad_rollback = json!({
            "type": "stream_rollback",
            "channel": "text",
            "chars": MAX_SAFE_JS_INT + 1
        });
        assert!(serde_json::from_value::<Event>(bad_rollback).is_err());
        assert!(
            serde_json::from_value::<Event>(json!({
                "type": "stream_rollback",
                "channel": "text",
                "chars": MAX_SAFE_JS_INT
            }))
            .is_ok()
        );

        let ok_env = json!({
            "seq": MAX_SAFE_JS_INT,
            "ts": 100,
            "session_id": "s1",
            "event": { "type": "bg_tasks_changed" }
        });
        assert!(serde_json::from_value::<EventEnvelope>(ok_env).is_ok());
    }

    #[test]
    fn defaulted_non_option_fields_accept_explicit_json_null() -> Result<(), serde_json::Error> {
        use crate::{CollabChild, Event, HubSettings, ModelInfo, Reply, Session};

        let session: Session = serde_json::from_value(json!({
            "id": "s1",
            "title": "Demo",
            "provider": "mock",
            "model": "mock-1",
            "effort": null,
            "fast": null,
            "thinking": null,
            "context_tier": null,
            "agent_models": null,
            "cwd": null,
            "permission": "auto",
            "status": "idle",
            "external_id": null,
            "parent_id": null,
            "archived": false,
            "unread": null,
            "pinned_at": null,
            "context_used": null,
            "context_limit": null,
            "process_alive": null,
            "created_at": 1,
            "updated_at": 2
        }))?;
        assert!(session.agent_models.is_empty());
        assert!(!session.fast && !session.thinking && !session.unread && !session.process_alive);
        assert_eq!(session.context_limit, 0);

        let event: Event = serde_json::from_value(json!({
            "type": "user_message",
            "text": "hello",
            "images": null
        }))?;
        assert_eq!(
            event,
            Event::UserMessage {
                text: "hello".into(),
                images: Vec::new(),
                send_key: None,
            }
        );

        let child: CollabChild = serde_json::from_value(json!({
            "child_id": "c1",
            "title": "子任务",
            "provider": "mock",
            "model": "m1",
            "status": "idle",
            "archived": null,
            "turns": null
        }))?;
        assert!(!child.archived);
        assert!(child.turns.is_empty());

        let model: ModelInfo = serde_json::from_value(json!({
            "id": "m1",
            "label": "M1",
            "efforts": null,
            "supports_fast": null,
            "supports_thinking": null,
            "default_thinking": null,
            "supports_image": null,
            "context_tiers": null
        }))?;
        assert!(model.supports_image);
        assert!(model.efforts.is_empty() && model.context_tiers.is_empty());

        let settings: HubSettings = serde_json::from_value(json!({
            "name": "Hub",
            "idle_minutes": 10,
            "delegated_models": null,
            "relay_url": null,
            "auto_compact": null,
            "browser_mcp_enabled": null,
            "model_prefs": null
        }))?;
        assert!(settings.browser_mcp_enabled);
        assert!(settings.delegated_models.is_empty() && settings.auto_compact.is_empty());

        let reply: Reply = serde_json::from_value(json!({
            "type": "workspace_git_diff",
            "diff": "",
            "truncated": false,
            "source": null,
            "has_unstaged": null,
            "has_staged": null
        }))?;
        assert!(matches!(reply, Reply::WorkspaceGitDiff { .. }));

        let cmd: Command = serde_json::from_value(json!({
            "type": "set_focus",
            "session_id": null,
            "active": true,
            "desktop": null,
            "stream": null
        }))?;
        assert!(matches!(cmd, Command::SetFocus { desktop: false, .. }));
        Ok(())
    }
}
