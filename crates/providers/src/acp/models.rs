//! ACP 模型清单解析与映射：支持扁平后缀变体、括号参数重写与服务端白名单精确回退。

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
        let is_model = opt.get("category").and_then(Value::as_str) == Some("model")
            || opt.get("id").and_then(Value::as_str) == Some("model");
        if is_model {
            models.extend(collect_model_entries(
                opt.get("options").and_then(Value::as_array),
                &["value"],
            ));
        }
    }
    models
}

/// 将「模型族 + 推理强度 + 快速档 + 思考模式 + 上下文窗口档位」映射到 ACP `availableModels` 中的真实 `modelId`。
pub(crate) fn default_resolve_model(
    requested: &str,
    effort: Option<&str>,
    fast: bool,
    thinking: bool,
    context_tier: Option<&str>,
    available: &[AcpModel],
) -> Option<String> {
    let effort_lower = normalize_effort(effort);
    let tier_lower = normalize_effort(context_tier);
    let found = find_matching_available(
        requested,
        effort_lower.as_deref(),
        fast,
        thinking,
        tier_lower.as_deref(),
        available,
    )?;
    Some(rewrite_bracket_params(
        &found.id,
        effort_lower.as_deref(),
        fast,
        thinking,
        tier_lower.as_deref(),
    ))
}

/// 返回 ACP 服务端原样声明的匹配模型 ID（不重写括号参数，供服务端白名单校验时回退）。
pub(crate) fn find_exact_available_model(
    requested: &str,
    effort: Option<&str>,
    fast: bool,
    thinking: bool,
    context_tier: Option<&str>,
    available: &[AcpModel],
) -> Option<String> {
    let effort_lower = normalize_effort(effort);
    let tier_lower = normalize_effort(context_tier);
    find_matching_available(
        requested,
        effort_lower.as_deref(),
        fast,
        thinking,
        tier_lower.as_deref(),
        available,
    )
    .map(|m| m.id.clone())
}

/// 从参数化模型 ID 中提取 `context=...` 上下文窗口档位（如 `"256k"` / `"300k"` / `"1m"`）。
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

fn normalize_effort(effort: Option<&str>) -> Option<String> {
    effort
        .map(str::trim)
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
                (m.id.eq_ignore_ascii_case(cand) || m.name.eq_ignore_ascii_case(cand))
                    && extract_context_tier(&m.id).as_deref() == Some(tier)
            })
        {
            return Some(found);
        }
        if let Some(found) = available
            .iter()
            .find(|m| m.id.eq_ignore_ascii_case(cand) || m.name.eq_ignore_ascii_case(cand))
        {
            return Some(found);
        }
    }
    let base = strip_effort_suffix(&req_lower);
    let alias = base.strip_prefix("cursor-");
    let stem_matches = |m: &AcpModel| {
        let stem = model_stem(&m.id);
        stem == req_lower
            || stem == base
            || alias.is_some_and(|a| stem == a || m.name.eq_ignore_ascii_case(a))
            || m.name.eq_ignore_ascii_case(&base)
            || (req_lower == "auto" && stem.starts_with("auto"))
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
    available.iter().find(|m| {
        let stem = model_stem(&m.id);
        stem == base || stem.starts_with(&boundary_prefix)
    })
}

/// 按用户指定的 `effort`/`fast`/`thinking`/`context_tier` 重写参数化模型 ID 中的 `[k=v,...]` 片段。
fn rewrite_bracket_params(
    template: &str,
    effort: Option<&str>,
    fast: bool,
    thinking: bool,
    context_tier: Option<&str>,
) -> String {
    let Some(open) = template.find('[') else {
        return template.to_owned();
    };
    let Some(close_rel) = template[open + 1..].find(']') else {
        return template.to_owned();
    };
    let close = open + 1 + close_rel;
    let inner = &template[open + 1..close];
    let mut parts: Vec<String> = Vec::new();
    let mut has_effort = false;
    let mut has_fast = false;
    let mut has_thinking = false;
    for raw in inner.split(',') {
        let item = raw.trim();
        if item.is_empty() {
            continue;
        }
        if let Some((k, _)) = item.split_once('=') {
            let key = k.trim();
            if key == "reasoning_effort" || key == "effort" || key == "reasoning" {
                has_effort = true;
                if let Some(eff) = effort {
                    parts.push(format!("{key}={eff}"));
                } else {
                    parts.push(item.to_owned());
                }
                continue;
            }
            if key == "fast" {
                has_fast = true;
                parts.push(format!("fast={fast}"));
                continue;
            }
            if key == "thinking" {
                has_thinking = true;
                parts.push(format!("thinking={thinking}"));
                continue;
            }
            if key == "context" {
                if let Some(tier) = context_tier {
                    parts.push(format!("context={tier}"));
                } else {
                    parts.push(item.to_owned());
                }
                continue;
            }
        }
        parts.push(item.to_owned());
    }
    if !has_effort && let Some(eff) = effort {
        parts.push(format!("reasoning_effort={eff}"));
    }
    if !has_fast && fast {
        parts.push("fast=true".into());
    }
    if !has_thinking && thinking {
        parts.push("thinking=true".into());
    }
    format!(
        "{}[{}]{}",
        &template[..open],
        parts.join(","),
        &template[close + 1..]
    )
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
            let name = item
                .get("name")
                .and_then(Value::as_str)
                .filter(|name| !name.is_empty())
                .unwrap_or(id);
            Some(AcpModel {
                id: id.to_string(),
                name: name.to_string(),
            })
        })
        .collect()
}

fn model_stem(model_id: &str) -> String {
    model_id
        .split('[')
        .next()
        .unwrap_or(model_id)
        .trim()
        .to_ascii_lowercase()
}

fn strip_effort_suffix(name: &str) -> String {
    for suffix in [
        "-extra-high",
        "-minimal",
        "-medium",
        "-xhigh",
        "-none",
        "-high",
        "-low",
        "-fast",
        "-max",
        "-thinking",
    ] {
        if let Some(base) = name.strip_suffix(suffix)
            && !base.is_empty()
        {
            return base.to_string();
        }
    }
    name.to_string()
}
