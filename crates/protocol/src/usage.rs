//! 单轮与单次推理 token 用量契约（仅保留令牌与原生可判定步观测，不含费用）。

use serde::{Deserialize, Serialize};
#[cfg(test)]
use ts_rs::TS;

/// 单轮最多附带的逐次推理观测步数上限，防止超长工具循环撑大事件载荷。
pub const MAX_TURN_INFERENCES: usize = 64;

/// 单次完整闭合模型推理的观测用量（仅在驱动存在原生起止边界且计数完整时记录）。
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(TS))]
pub struct TurnInference {
    /// 该次推理实际使用的模型标识（原生未上报时为空）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub model: Option<String>,
    /// 本次推理输入 token 总数（含缓存读取与缓存写入，口径与整轮一致）。
    #[serde(default)]
    #[cfg_attr(test, ts(type = "number"))]
    pub input_tokens: u64,
    /// 本次推理输出 token 数。
    #[serde(default)]
    #[cfg_attr(test, ts(type = "number"))]
    pub output_tokens: u64,
    /// 命中提示词缓存的输入 token 数（`input_tokens` 的子集）。
    #[serde(default)]
    #[cfg_attr(test, ts(type = "number"))]
    pub cache_read_tokens: u64,
    /// 新写入提示词缓存的输入 token 数（`input_tokens` 的子集）。
    #[serde(default)]
    #[cfg_attr(test, ts(type = "number"))]
    pub cache_creation_tokens: u64,
    /// 驱动单调时钟观测到的流式响应区间耗时（毫秒，如 `message_start` 到 `message_stop`）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(type = "number", optional))]
    pub stream_ms: Option<u64>,
}

/// 单轮推理 token 用量统计（用于回答页脚、会话详情与本地用量汇总）。
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(TS))]
pub struct TurnUsage {
    #[serde(default)]
    #[cfg_attr(test, ts(type = "number"))]
    pub input_tokens: u64,
    #[serde(default)]
    #[cfg_attr(test, ts(type = "number"))]
    pub output_tokens: u64,
    #[serde(default)]
    #[cfg_attr(test, ts(type = "number"))]
    pub total_tokens: u64,
    /// 命中提示词缓存的输入 token 数（`input_tokens` 的子集，历史记录默认 0）。
    #[serde(default)]
    #[cfg_attr(test, ts(type = "number"))]
    pub cache_read_tokens: u64,
    /// 新写入提示词缓存的输入 token 数（主要为 Claude 上报，`input_tokens` 的子集，默认 0）。
    #[serde(default)]
    #[cfg_attr(test, ts(type = "number"))]
    pub cache_creation_tokens: u64,
    /// 驱动基于原生起止边界观测到的逐次推理明细（最多前 64 步；无原生边界或空则省略）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub inferences: Option<Vec<TurnInference>>,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn legacy_usage_json_with_costs_deserializes_and_omits_costs_on_serialize()
    -> Result<(), serde_json::Error> {
        let legacy_full: TurnUsage = serde_json::from_str(
            r#"{
                "input_tokens": 1200,
                "output_tokens": 300,
                "total_tokens": 1500,
                "cache_read_tokens": 800,
                "cache_creation_tokens": 100,
                "cost_usd_micros": 635420,
                "cost_counter_usd_micros": 708872
            }"#,
        )?;
        assert_eq!(
            legacy_full,
            TurnUsage {
                input_tokens: 1200,
                output_tokens: 300,
                total_tokens: 1500,
                cache_read_tokens: 800,
                cache_creation_tokens: 100,
                inferences: None,
            }
        );

        let encoded = serde_json::to_string(&legacy_full)?;
        assert!(!encoded.contains("cost_usd_micros"));
        assert!(!encoded.contains("cost_counter_usd_micros"));
        assert!(!encoded.contains("inferences"));

        // 旧库迁移记录中仅有费用字段的历史 JSON 仍应兼容反序列化。
        let legacy_cost_only: TurnUsage = serde_json::from_str(r#"{"cost_usd_micros":635420}"#)?;
        assert_eq!(legacy_cost_only, TurnUsage::default());
        Ok(())
    }

    #[test]
    fn turn_usage_with_inferences_roundtrips_and_omits_optional_fields()
    -> Result<(), serde_json::Error> {
        let usage = TurnUsage {
            input_tokens: 1500,
            output_tokens: 120,
            total_tokens: 1620,
            cache_read_tokens: 900,
            cache_creation_tokens: 100,
            inferences: Some(vec![
                TurnInference {
                    model: Some("claude-sonnet".into()),
                    input_tokens: 1000,
                    output_tokens: 80,
                    cache_read_tokens: 600,
                    cache_creation_tokens: 100,
                    stream_ms: Some(640),
                },
                TurnInference {
                    model: None,
                    input_tokens: 500,
                    output_tokens: 40,
                    cache_read_tokens: 300,
                    cache_creation_tokens: 0,
                    stream_ms: None,
                },
            ]),
        };
        let raw = serde_json::to_string(&usage)?;
        assert!(!raw.contains("cost_usd_micros"));
        assert_eq!(serde_json::from_str::<TurnUsage>(&raw)?, usage);

        let second = serde_json::to_string(&usage.inferences.as_ref().map(|v| &v[1]))?;
        assert!(!second.contains("model"));
        assert!(!second.contains("stream_ms"));
        Ok(())
    }
}
