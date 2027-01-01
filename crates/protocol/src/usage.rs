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
    #[serde(deserialize_with = "crate::serde_util::deserialize_safe_u64")]
    #[cfg_attr(test, ts(type = "number"))]
    pub input_tokens: u64,
    /// 本次推理输出 token 数。
    #[serde(deserialize_with = "crate::serde_util::deserialize_safe_u64")]
    #[cfg_attr(test, ts(type = "number"))]
    pub output_tokens: u64,
    /// 命中提示词缓存的输入 token 数（`input_tokens` 的子集）。
    #[serde(deserialize_with = "crate::serde_util::deserialize_safe_u64")]
    #[cfg_attr(test, ts(type = "number"))]
    pub cache_read_tokens: u64,
    /// 新写入提示词缓存的输入 token 数（`input_tokens` 的子集）。
    #[serde(deserialize_with = "crate::serde_util::deserialize_safe_u64")]
    #[cfg_attr(test, ts(type = "number"))]
    pub cache_creation_tokens: u64,
    /// 驱动单调时钟观测到的流式响应区间耗时（毫秒，如 `message_start` 到 `message_stop`）。
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "crate::serde_util::deserialize_opt_safe_u64"
    )]
    #[cfg_attr(test, ts(type = "number", optional))]
    pub stream_ms: Option<u64>,
}

/// 主会话全部已闭合推理的统计，明细截断时用于计算整轮速度。
/// 任一有输出的步骤缺失时长时，省略 `stream_ms`。
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(TS))]
pub struct InferenceTotals {
    pub steps: u32,
    #[serde(deserialize_with = "crate::serde_util::deserialize_safe_u64")]
    #[cfg_attr(test, ts(type = "number"))]
    pub output_tokens: u64,
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "crate::serde_util::deserialize_opt_safe_u64"
    )]
    #[cfg_attr(test, ts(type = "number", optional))]
    pub stream_ms: Option<u64>,
}

/// 单轮推理 token 用量统计（用于回答页脚、会话详情与本地用量汇总）。
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(TS))]
pub struct TurnUsage {
    #[serde(deserialize_with = "crate::serde_util::deserialize_safe_u64")]
    #[cfg_attr(test, ts(type = "number"))]
    pub input_tokens: u64,
    #[serde(deserialize_with = "crate::serde_util::deserialize_safe_u64")]
    #[cfg_attr(test, ts(type = "number"))]
    pub output_tokens: u64,
    #[serde(deserialize_with = "crate::serde_util::deserialize_safe_u64")]
    #[cfg_attr(test, ts(type = "number"))]
    pub total_tokens: u64,
    /// 命中提示词缓存的输入 token 数（`input_tokens` 的子集）。
    #[serde(deserialize_with = "crate::serde_util::deserialize_safe_u64")]
    #[cfg_attr(test, ts(type = "number"))]
    pub cache_read_tokens: u64,
    /// 新写入提示词缓存的输入 token 数（主要为 Claude 上报，`input_tokens` 的子集）。
    #[serde(deserialize_with = "crate::serde_util::deserialize_safe_u64")]
    #[cfg_attr(test, ts(type = "number"))]
    pub cache_creation_tokens: u64,
    /// 驱动基于原生起止边界观测到的逐次推理明细（最多前 64 步；无原生边界或空则省略）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub inferences: Option<Vec<TurnInference>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub inference_totals: Option<InferenceTotals>,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn turn_usage_with_inferences_roundtrips_and_omits_optional_fields()
    -> Result<(), serde_json::Error> {
        let usage = TurnUsage {
            input_tokens: 1500,
            output_tokens: 120,
            total_tokens: 1620,
            cache_read_tokens: 900,
            cache_creation_tokens: 100,
            inference_totals: None,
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

    #[test]
    fn exported_u64_fields_reject_values_above_max_safe_js_int() {
        use serde_json::json;

        use crate::{
            ContextSample, Event, FileContent, FileEntry, HubStorageCleanupResult, HubStorageStats,
            MAX_SAFE_JS_INT, QuotaBucket, Reply, Session, SessionProcessEntry, SessionProcessInfo,
            SessionStats,
        };

        let over = MAX_SAFE_JS_INT + 1;
        let ok = MAX_SAFE_JS_INT;

        // workspace.rs
        let fe = |size: u64| json!({"name":"a","path":"a","is_dir":false,"size":size});
        assert!(serde_json::from_value::<FileEntry>(fe(over)).is_err());
        assert!(serde_json::from_value::<FileEntry>(fe(ok)).is_ok());
        let fc = |size: u64| json!({"path":"a","content":"","truncated":false,"binary":false,"size":size});
        assert!(serde_json::from_value::<FileContent>(fc(over)).is_err());
        assert!(serde_json::from_value::<FileContent>(fc(ok)).is_ok());
        let pe = |mem: u64| json!({"pid":1,"ppid":0,"command":"x","cpu_percent_tenths":0,"memory_bytes":mem,"elapsed":"1s","is_root":true});
        assert!(serde_json::from_value::<SessionProcessEntry>(pe(over)).is_err());
        assert!(serde_json::from_value::<SessionProcessEntry>(pe(ok)).is_ok());

        // event.rs
        for (used, limit) in [(over, 0), (0, over)] {
            assert!(
                serde_json::from_value::<Event>(
                    json!({"type":"context_updated","used":used,"limit":limit})
                )
                .is_err()
            );
        }
        assert!(
            serde_json::from_value::<Event>(json!({"type":"context_updated","used":ok,"limit":ok}))
                .is_ok()
        );
        for (d, w) in [(json!(over), json!(0)), (json!(0), json!(over))] {
            assert!(serde_json::from_value::<Event>(json!({"type":"turn_finished","turn_id":"t","ok":true,"error":null,"duration_ms":d,"wait_ms":w})).is_err());
        }
        let tf_null: Event = serde_json::from_value(json!({"type":"turn_finished","turn_id":"t","ok":true,"error":null,"duration_ms":null,"wait_ms":null})).expect("null ok");
        assert!(matches!(
            tf_null,
            Event::TurnFinished {
                duration_ms: 0,
                wait_ms: 0,
                ..
            }
        ));

        // reply.rs
        assert!(serde_json::from_value::<Reply>(json!({"type":"server_log","path":"a","content":"","truncated":false,"size_bytes":over})).is_err());
        assert!(serde_json::from_value::<Reply>(json!({"type":"server_log","path":"a","content":"","truncated":false,"size_bytes":ok})).is_ok());

        // usage.rs
        for field in [
            "input_tokens",
            "output_tokens",
            "cache_read_tokens",
            "cache_creation_tokens",
            "stream_ms",
        ] {
            let mut v = json!({"input_tokens":0,"output_tokens":0,"cache_read_tokens":0,"cache_creation_tokens":0,"stream_ms":0});
            v[field] = json!(over);
            assert!(
                serde_json::from_value::<TurnInference>(v).is_err(),
                "{field}"
            );
        }
        for field in [
            "input_tokens",
            "output_tokens",
            "total_tokens",
            "cache_read_tokens",
            "cache_creation_tokens",
        ] {
            let mut v = json!({"input_tokens":0,"output_tokens":0,"total_tokens":0,"cache_read_tokens":0,"cache_creation_tokens":0});
            v[field] = json!(over);
            assert!(serde_json::from_value::<TurnUsage>(v).is_err(), "{field}");
        }

        // model.rs
        for field in ["context_used", "context_limit", "auto_compact_threshold"] {
            let mut s = json!({"id":"s","title":"t","provider":"mock","model":"m","permission":"auto","status":"idle","external_id":null,"parent_id":null,"archived":false,"context_used":null,"context_limit":0,"created_at":1,"updated_at":2});
            s[field] = json!(over);
            assert!(serde_json::from_value::<Session>(s).is_err(), "{field}");
        }
        assert!(serde_json::from_value::<SessionProcessInfo>(json!({"session_id":"s","session_title":"t","provider":"mock","model":"m","status":"idle","pid":null,"memory_bytes":over,"last_active_at":1,"started_at":1})).is_err());
        for field in ["used", "limit"] {
            let mut cs = json!({"seq":1,"ts":1,"used":0,"limit":0});
            cs[field] = json!(over);
            assert!(
                serde_json::from_value::<ContextSample>(cs).is_err(),
                "{field}"
            );
        }
        assert!(serde_json::from_value::<SessionStats>(json!({"as_of_seq":1,"turn_count":1,"total_usage":{"input_tokens":0,"output_tokens":0,"total_tokens":0,"cache_read_tokens":0,"cache_creation_tokens":0},"has_usage":false,"context_history":[],"context_peak":over})).is_err());
        assert!(serde_json::from_value::<QuotaBucket>(json!({"window_duration_mins":over,"label":"w","remaining_percent":null,"resets_at":null})).is_err());
        for field in [
            "db_bytes",
            "browser_cache_bytes",
            "browser_output_bytes",
            "logs_bytes",
            "other_bytes",
            "total_bytes",
        ] {
            let mut st = json!({"db_bytes":0,"browser_cache_bytes":0,"browser_output_bytes":0,"logs_bytes":0,"other_bytes":0,"total_bytes":0});
            st[field] = json!(over);
            assert!(
                serde_json::from_value::<HubStorageStats>(st).is_err(),
                "{field}"
            );
        }
        for field in ["reclaimed_bytes", "purged_zombie_sessions"] {
            let mut cl = json!({"reclaimed_bytes":0,"purged_zombie_sessions":0,"storage":{"db_bytes":0,"browser_cache_bytes":0,"browser_output_bytes":0,"logs_bytes":0,"other_bytes":0,"total_bytes":0}});
            cl[field] = json!(over);
            assert!(
                serde_json::from_value::<HubStorageCleanupResult>(cl).is_err(),
                "{field}"
            );
        }
    }
}
