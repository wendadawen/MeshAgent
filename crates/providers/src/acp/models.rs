//! ACP 模型清单解析与映射：支持 `family + effort` 变体精确与族前缀匹配。

use crate::json_util::str_field;
use serde_json::Value;

/// ACP `session/new` / `session/load` 返回的可选模型条目。
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct AcpModel {
    pub id: String,
    pub name: String,
}

/// 从 `session/new` 或 `session/load` 返回结果中提取传统 `models.availableModels` 清单。
pub(super) fn parse_legacy_models(result: &Value) -> Vec<AcpModel> {
    collect_model_entries(
        result
            .get("models")
            .and_then(|v| v.get("availableModels"))
            .and_then(Value::as_array),
        &["modelId", "id"],
    )
}

/// 从 `session/new` 或 `session/load` 返回结果中提取传统 `models.currentModelId`（若服务端有声明）。
pub(super) fn parse_legacy_default_model(result: &Value) -> Option<String> {
    result
        .pointer("/models/currentModelId")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
}

/// 将「模型族 + 推理强度」解析为 ACP 服务端可接受的模型 ID 及应同步的推理强度。
///
/// - 参数化模式（`configOptions`）：模型与推理强度分项下发，优先精确匹配模型族，再回退组合变体；
///   若请求本身自带 `-effort` 后缀且调用方未显式传 `effort`，回退到基础族时自动保留该推理强度。
/// - 传统模式（`session/set_model`）：单字段同时承载模型与强度，优先匹配 `{model}-{effort}` 组合变体。
pub(crate) fn resolve_model(
    requested: &str,
    effort: Option<&str>,
    available: &[AcpModel],
    parameterized: bool,
) -> Option<(String, Option<String>)> {
    let req = requested.trim();
    if req.is_empty() || available.is_empty() {
        return None;
    }
    let req_lower = req.to_ascii_lowercase();
    let explicit_effort = effort
        .map(str::trim)
        .filter(|e| !e.is_empty())
        .map(str::to_owned);
    let effort_lower = explicit_effort.as_deref().map(str::to_ascii_lowercase);
    let combined = effort_lower
        .as_deref()
        .map(|eff| format!("{req_lower}-{eff}"));
    let (base, suffix_effort) = split_effort(&req_lower);
    let base_combined = (base != req_lower)
        .then(|| effort_lower.as_deref().map(|eff| format!("{base}-{eff}")))
        .flatten();

    // 传统模式若请求本身已带 `-effort` 后缀且显式传入新 `effort`，先试 `{base}-{effort}` 再回退原 ID，避免被短路。
    let exact_candidates: [Option<&str>; 3] = if parameterized {
        [Some(req_lower.as_str()), combined.as_deref(), None]
    } else {
        [
            combined.as_deref(),
            base_combined.as_deref(),
            Some(req_lower.as_str()),
        ]
    };
    for cand in exact_candidates.into_iter().flatten() {
        if let Some(found) = find_exact(available, cand) {
            return Some((found.id.clone(), explicit_effort));
        }
    }

    let has_explicit_effort = explicit_effort.is_some();
    let effective_effort = explicit_effort.or_else(|| suffix_effort.map(str::to_owned));
    let base_candidates: [Option<&str>; 2] = if parameterized {
        [Some(base), base_combined.as_deref()]
    } else {
        [Some(base), None]
    };
    for cand in base_candidates.into_iter().flatten() {
        if let Some(found) = find_exact(available, cand) {
            return Some((found.id.clone(), effective_effort));
        }
    }

    // 传统模式下若调用方显式指定了不受支持的 effort，严禁静默回退到其他强度变体，与参数化模式保持一致。
    if !parameterized && has_explicit_effort {
        return None;
    }

    available
        .iter()
        .find(|m| split_effort(&m.id).0.eq_ignore_ascii_case(base))
        .map(|found| (found.id.clone(), effective_effort))
}

fn find_exact<'a>(available: &'a [AcpModel], needle: &str) -> Option<&'a AcpModel> {
    available
        .iter()
        .find(|m| m.id.eq_ignore_ascii_case(needle) || m.name.eq_ignore_ascii_case(needle))
}

pub(super) fn collect_model_entries(items: Option<&Vec<Value>>, id_keys: &[&str]) -> Vec<AcpModel> {
    items
        .into_iter()
        .flatten()
        .filter_map(|item| {
            let id = id_keys
                .iter()
                .find_map(|key| item.get(*key).and_then(Value::as_str))
                .filter(|id| !id.is_empty())?;
            let name = str_field(item, "name")
                .filter(|name| !name.is_empty())
                .unwrap_or(id);
            Some(AcpModel {
                id: id.to_string(),
                name: name.to_string(),
            })
        })
        .collect()
}

const EFFORTS: &[&str] = &[
    "none",
    "minimal",
    "low",
    "medium",
    "high",
    "extra-high",
    "xhigh",
    "max",
];

pub(crate) fn sort_efforts(efforts: &mut [String]) {
    efforts.sort_by_key(|e| EFFORTS.iter().position(|x| x == e).unwrap_or(EFFORTS.len()));
}

pub(crate) fn split_effort(id: &str) -> (&str, Option<&'static str>) {
    let bytes = id.as_bytes();
    // 逆序优先识别 extra-high，避免误拆为 high；内部按 ASCII 大小写不敏感匹配。
    for &effort in EFFORTS.iter().rev() {
        let eff_len = effort.len();
        if bytes.len() > eff_len + 1
            && bytes[bytes.len() - eff_len - 1] == b'-'
            && bytes[bytes.len() - eff_len..].eq_ignore_ascii_case(effort.as_bytes())
        {
            return (&id[..bytes.len() - eff_len - 1], Some(effort));
        }
    }
    (id, None)
}
