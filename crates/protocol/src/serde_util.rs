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
        let unsafe_seq = MAX_SAFE_JS_INT + 2; // 9007199254740993
        let bad_env = json!({
            "seq": unsafe_seq,
            "ts": 100,
            "session_id": "s1",
            "event": { "type": "bg_tasks_changed" }
        });
        assert!(serde_json::from_value::<EventEnvelope>(bad_env).is_err());

        let bad_cmd = json!({
            "type": "web_cdp_set_file_input",
            "tab_id": "t1",
            "session_id": "s1",
            "backend_node_id": unsafe_seq,
            "paths": ["a.txt"]
        });
        assert!(serde_json::from_value::<Command>(bad_cmd).is_err());

        let bad_history = json!({
            "type": "get_session_history",
            "session_id": "s1",
            "before_seq": MAX_SAFE_JS_INT + 1
        });
        assert!(serde_json::from_value::<Command>(bad_history).is_err());

        let ok_env = json!({
            "seq": MAX_SAFE_JS_INT,
            "ts": 100,
            "session_id": "s1",
            "event": { "type": "bg_tasks_changed" }
        });
        assert!(serde_json::from_value::<EventEnvelope>(ok_env).is_ok());
    }
}
