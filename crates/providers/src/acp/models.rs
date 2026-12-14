//! ACP 模型清单解析与映射：支持扁平后缀变体与参数化模型族匹配。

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

/// 将「模型族 + 推理强度 + 快速档 + 思考模式 + 上下文窗口档位」映射到 ACP 服务端声明的真实 `modelId`。
pub(crate) fn default_resolve_model(
    requested: &str,
    effort: Option<&str>,
    fast: bool,
    thinking: bool,
    context_tier: Option<&str>,
    available: &[AcpModel],
) -> Option<String> {
    let effort_lower = normalize_token(effort);
    let tier_lower = normalize_token(context_tier);
    find_matching_available(
        requested,
        effort_lower.as_deref(),
        fast,
        thinking,
        tier_lower.as_deref(),
        available,
    )
    .map(|found| found.id.clone())
}

/// 从探测返回的括号参数化模型 ID 中提取 `context=...` 上下文窗口档位（如 `"256k"` / `"300k"` / `"1m"`）。
pub(crate) fn extract_context_tier(model_id: &str) -> Option<String> {
    let open = model_id.find('[')?;
    let close_rel = model_id[open + 1..].find(']')?;
    let inner = &model_id[open + 1..open + 1 + close_rel];
    for raw in inner.split(',') {
        let Some((k, v)) = raw.split_once('=') else {
            continue;
        };
        if k.trim().eq_ignore_ascii_case("context") {
            let val = v.trim().to_ascii_lowercase();
            if !val.is_empty() {
                return Some(val);
            }
        }
    }
    None
}

/// 提取模型 ID 去除 `[...]` 后的规范化主干名（小写）。
pub(crate) fn model_stem(model_id: &str) -> String {
    model_id
        .split('[')
        .next()
        .unwrap_or(model_id)
        .trim()
        .to_ascii_lowercase()
}

fn normalize_token(raw: Option<&str>) -> Option<String> {
    raw.map(str::trim)
        .filter(|e| !e.is_empty())
        .map(str::to_ascii_lowercase)
}

fn find_matching_available<'a>(
    requested: &str,
    effort_lower: Option<&str>,
    fast: bool,
    thinking: bool,
    tier_lower: Option<&str>,
    available: &'a [AcpModel],
) -> Option<&'a AcpModel> {
    let req = requested.trim();
    if req.is_empty() || available.is_empty() {
        return None;
    }
    let req_lower = req.to_ascii_lowercase();
    let mut candidates = Vec::new();
    if thinking {
        if let Some(eff) = effort_lower {
            if fast {
                candidates.push(format!("{req_lower}-thinking-{eff}-fast"));
                candidates.push(format!("{req_lower}-{eff}-thinking-fast"));
            }
            candidates.push(format!("{req_lower}-thinking-{eff}"));
            candidates.push(format!("{req_lower}-{eff}-thinking"));
        }
        if fast {
            candidates.push(format!("{req_lower}-thinking-fast"));
        }
        candidates.push(format!("{req_lower}-thinking"));
    }
    if let Some(eff) = effort_lower {
        if fast {
            candidates.push(format!("{req_lower}-{eff}-fast"));
        }
        candidates.push(format!("{req_lower}-{eff}"));
    }
    if fast {
        candidates.push(format!("{req_lower}-fast"));
    }
    candidates.push(req_lower.clone());
    for cand in &candidates {
        if let Some(tier) = tier_lower
            && let Some(found) = available.iter().find(|m| {
                (model_stem(&m.id).eq_ignore_ascii_case(cand) || m.name.eq_ignore_ascii_case(cand))
                    && extract_context_tier(&m.id).as_deref() == Some(tier)
            })
        {
            return Some(found);
        }
        if let Some(found) = available.iter().find(|m| {
            model_stem(&m.id).eq_ignore_ascii_case(cand) || m.name.eq_ignore_ascii_case(cand)
        }) {
            return Some(found);
        }
    }
    let base = strip_effort_suffix(&req_lower);
    let alias = base.strip_prefix("cursor-");
    let stem_matches = |m: &AcpModel| {
        let stem = model_stem(&m.id);
        stem == req_lower
            || matches_model_stem(base, &stem)
            || alias.is_some_and(|a| m.name.eq_ignore_ascii_case(a))
            || m.name.eq_ignore_ascii_case(base)
    };
    if let Some(tier) = tier_lower
        && let Some(found) = available
            .iter()
            .find(|m| stem_matches(m) && extract_context_tier(&m.id).as_deref() == Some(tier))
    {
        return Some(found);
    }
    if let Some(found) = available.iter().find(|m| stem_matches(m)) {
        return Some(found);
    }
    let boundary_prefix = format!("{base}-");
    if let Some(tier) = tier_lower
        && let Some(found) = available.iter().find(|m| {
            let stem = model_stem(&m.id);
            (stem == base || stem.starts_with(&boundary_prefix))
                && extract_context_tier(&m.id).as_deref() == Some(tier)
        })
    {
        return Some(found);
    }
    available.iter().find(|m| {
        let stem = model_stem(&m.id);
        stem == base || stem.starts_with(&boundary_prefix)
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

pub(crate) fn matches_model_stem(id: &str, stem: &str) -> bool {
    id == stem
        || id.strip_prefix("cursor-") == Some(stem)
        || (id == "auto" && stem.starts_with("auto"))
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

fn strip_effort_suffix(name: &str) -> &str {
    name.strip_suffix("-fast")
        .or_else(|| name.strip_suffix("-thinking"))
        .filter(|base| !base.is_empty())
        .unwrap_or_else(|| split_effort(name).0)
}
