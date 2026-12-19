//! ACP 模型清单解析与映射：支持 `family + effort` 变体精确与族前缀匹配。

use crate::json_util::str_field;
use serde_json::Value;

/// ACP `session/new` / `session/load` 返回的可选模型条目。
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct AcpModel {
    pub id: String,
    pub name: String,
}

/// 从 `session/new` 或 `session/load` 的返回结果中提取可用模型清单。
pub(crate) fn parse_available_models(result: &Value) -> Vec<AcpModel> {
    let mut models = collect_model_entries(
        result
            .get("models")
            .and_then(|v| v.get("availableModels"))
            .and_then(Value::as_array),
        &["modelId", "id"],
    );
    if !models.is_empty() {
        return models;
    }
    let Some(options) = result.get("configOptions").and_then(Value::as_array) else {
        return models;
    };
    for opt in options {
        let is_model =
            str_field(opt, "category") == Some("model") || str_field(opt, "id") == Some("model");
        if is_model {
            models.extend(collect_model_entries(
                opt.get("options").and_then(Value::as_array),
                &["value"],
            ));
        }
    }
    models
}

/// 从 `session/new` 或 `session/load` 返回结果中提取服务端初始默认模型 ID（若服务端有声明）。
pub(crate) fn parse_default_model(result: &Value) -> Option<String> {
    if let Some(id) = result
        .pointer("/models/currentModelId")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        return Some(id.to_owned());
    }
    let options = result.get("configOptions").and_then(Value::as_array)?;
    for opt in options {
        let is_model =
            str_field(opt, "category") == Some("model") || str_field(opt, "id") == Some("model");
        if is_model
            && let Some(cur) = opt
                .get("currentValue")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
        {
            return Some(cur.to_owned());
        }
    }
    None
}

/// 将「模型族 + 推理强度」映射到 ACP 服务端声明的真实 `modelId`。
pub(crate) fn default_resolve_model(
    requested: &str,
    effort: Option<&str>,
    available: &[AcpModel],
) -> Option<String> {
    let effort_lower = normalize_token(effort);
    find_matching_available(requested, effort_lower.as_deref(), available)
        .map(|found| found.id.clone())
}

fn normalize_token(raw: Option<&str>) -> Option<String> {
    raw.map(str::trim)
        .filter(|e| !e.is_empty())
        .map(str::to_ascii_lowercase)
}

fn find_matching_available<'a>(
    requested: &str,
    effort_lower: Option<&str>,
    available: &'a [AcpModel],
) -> Option<&'a AcpModel> {
    let req = requested.trim();
    if req.is_empty() || available.is_empty() {
        return None;
    }
    let req_lower = req.to_ascii_lowercase();
    let mut candidates = Vec::new();
    if let Some(eff) = effort_lower {
        candidates.push(format!("{req_lower}-{eff}"));
    }
    candidates.push(req_lower.clone());
    for cand in &candidates {
        if let Some(found) = available
            .iter()
            .find(|m| m.id.eq_ignore_ascii_case(cand) || m.name.eq_ignore_ascii_case(cand))
        {
            return Some(found);
        }
    }
    let base = split_effort(&req_lower).0;
    if let Some(found) = available.iter().find(|m| {
        m.id.eq_ignore_ascii_case(&req_lower)
            || m.id.eq_ignore_ascii_case(base)
            || m.name.eq_ignore_ascii_case(base)
    }) {
        return Some(found);
    }
    let boundary_prefix = format!("{base}-");
    available.iter().find(|m| {
        let lower = m.id.to_ascii_lowercase();
        lower == base || lower.starts_with(&boundary_prefix)
    })
}

fn collect_model_entries(items: Option<&Vec<Value>>, id_keys: &[&str]) -> Vec<AcpModel> {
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
    // 逆序优先识别 extra-high，避免误拆为 high。
    for &effort in EFFORTS.iter().rev() {
        if let Some(base) = id.strip_suffix(effort).and_then(|v| v.strip_suffix('-'))
            && !base.is_empty()
        {
            return (base, Some(effort));
        }
    }
    (id, None)
}
