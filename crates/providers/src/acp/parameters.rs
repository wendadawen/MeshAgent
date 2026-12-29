//! 参数化 ACP 模型选择（标准 `configOptions`）：先选择模型，再按回执中的可用推理档位确认生效。
use super::conn::{DesiredModel, LiveConn};
use super::models::{AcpModel, collect_model_entries};
use crate::traits::ProviderError;
use serde_json::{Value, json};
use std::time::Duration;

const MODEL_OPTION_IDS: &[&str] = &["model"];
const MODEL_OPTION_CATEGORIES: &[&str] = &["model"];
const EFFORT_OPTION_IDS: &[&str] = &["reasoning_effort", "effort", "reasoning", "thought_level"];
const EFFORT_OPTION_CATEGORIES: &[&str] = &["thought_level"];

/// 从 `session/new` / `session/resume` / `session/load` 提取出的标准参数化模型配置（单一真源）。
pub(super) struct ParameterizedConfig {
    pub model_config_id: String,
    pub models: Vec<AcpModel>,
    pub default_model: Option<DesiredModel>,
}

/// 展开扁平或分组格式的 `options` 数组（兼容 `{ group, options: [{ value }] }`）。
fn flatten_option_items(opt: &Value) -> Option<Vec<Value>> {
    let raw = opt.get("options")?.as_array()?;
    let mut out = Vec::new();
    for entry in raw {
        if let Some(sub) = entry.get("options").and_then(Value::as_array) {
            out.extend(sub.iter().cloned());
        } else {
            out.push(entry.clone());
        }
    }
    Some(out)
}

pub(super) fn inspect(session: &Value) -> Option<ParameterizedConfig> {
    let model_opt = option_by(session, MODEL_OPTION_IDS, MODEL_OPTION_CATEGORIES)?;
    let model_config_id = model_opt
        .get("id")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())?
        .to_owned();
    let items = flatten_option_items(model_opt)?;
    if items.is_empty()
        || !items.iter().all(|o| {
            o.get("value")
                .and_then(Value::as_str)
                .is_some_and(|s| !s.is_empty())
        })
    {
        return None;
    }
    let models = collect_model_entries(Some(&items), &["value"]);
    let default_effort = option_by(session, EFFORT_OPTION_IDS, EFFORT_OPTION_CATEGORIES)
        .and_then(|opt| opt.get("currentValue"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned);
    let default_model = model_opt
        .get("currentValue")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(|model| DesiredModel {
            model: model.to_owned(),
            effort: default_effort,
        });
    Some(ParameterizedConfig {
        model_config_id,
        models,
        default_model,
    })
}

fn option<'a>(reply: &'a Value, names: &[&str]) -> Option<&'a Value> {
    option_by(reply, names, &[])
}

fn option_by<'a>(reply: &'a Value, ids: &[&str], categories: &[&str]) -> Option<&'a Value> {
    reply.get("configOptions")?.as_array()?.iter().find(|c| {
        c["id"].as_str().is_some_and(|k| ids.contains(&k))
            || (!categories.is_empty()
                && c["category"]
                    .as_str()
                    .is_some_and(|cat| categories.contains(&cat)))
    })
}

fn confirmed(reply: &Value, key: &str, value: &str) -> Result<(), ProviderError> {
    if option(reply, &[key]).and_then(|o| o["currentValue"].as_str()) != Some(value) {
        return Err(ProviderError::Process(format!(
            "ACP 未确认 {key}={value}，未发起推理"
        )));
    }
    Ok(())
}

async fn set(live: &LiveConn, key: &str, value: &str) -> Result<Value, ProviderError> {
    let reply = live
        .rpc
        .call(
            "session/set_config_option",
            json!({
                "sessionId": live.session_id,
                "configId": key,
                "value": value,
            }),
            Some(Duration::from_secs(15)),
        )
        .await?;
    confirmed(&reply, key, value)?;
    Ok(reply)
}

fn selection_by<'a>(
    reply: &'a Value,
    names: &[&str],
    categories: &[&str],
    value: &str,
    optional: bool,
) -> Result<Option<(&'a str, &'a str)>, ProviderError> {
    let Some(item) = option_by(reply, names, categories) else {
        return if optional {
            Ok(None)
        } else {
            Err(ProviderError::InvalidInput(format!(
                "当前模型没有 {} 选项，未发起推理",
                names.first().copied().unwrap_or("model")
            )))
        };
    };
    let key = item["id"]
        .as_str()
        .ok_or_else(|| ProviderError::Process("ACP 选项缺少编号".into()))?;
    let selected = item["options"]
        .as_array()
        .into_iter()
        .flatten()
        .flat_map(|v| {
            v.get("options")
                .and_then(Value::as_array)
                .map_or_else(|| std::slice::from_ref(v), Vec::as_slice)
        })
        .filter_map(|v| v["value"].as_str())
        .find(|v| v.eq_ignore_ascii_case(value));
    let Some(selected) = selected else {
        return Err(ProviderError::InvalidInput(format!(
            "当前模型不支持 {key}={value}，未发起推理"
        )));
    };
    Ok(Some((key, selected)))
}

pub(super) async fn apply(
    live: &LiveConn,
    model_config_id: &str,
    model: &str,
    effort: Option<&str>,
) -> Result<(), ProviderError> {
    let mut reply = set(live, model_config_id, model).await?;
    let mut expected = None;
    let explicit = effort.map(str::trim).filter(|v| !v.is_empty());
    // 仅当目标模型与默认模型一致时才用默认 effort 兜底重置；切换到不同模型且未指定 effort 时尊重服务端默认值。
    let fallback = live
        .default_model
        .as_ref()
        .filter(|d| d.model.eq_ignore_ascii_case(model))
        .and_then(|d| d.effort.as_deref())
        .map(str::trim)
        .filter(|v| !v.is_empty());
    if let Some((value, is_explicit)) = explicit
        .map(|v| (v, true))
        .or_else(|| fallback.map(|v| (v, false)))
    {
        let chosen = match selection_by(
            &reply,
            EFFORT_OPTION_IDS,
            EFFORT_OPTION_CATEGORIES,
            value,
            // 显式传入 effort 时必须存在 reasoning_effort/thought_level 选项，禁止静默吞掉。
            !is_explicit,
        ) {
            Ok(found) => found,
            Err(err) if is_explicit => return Err(err),
            Err(_) => None,
        };
        if let Some((key, choice)) = chosen {
            let pair = (key.to_owned(), choice.to_owned());
            if confirmed(&reply, key, choice).is_err() {
                reply = set(live, key, choice).await?;
            }
            expected = Some(pair);
        } else if is_explicit {
            return Err(ProviderError::InvalidInput(format!(
                "当前模型没有 reasoning_effort 选项，不支持 effort={value}，未发起推理"
            )));
        }
    }
    confirmed(&reply, model_config_id, model)?;
    if let Some((id, value)) = expected {
        confirmed(&reply, &id, &value)?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn response(model: &str) -> Value {
        json!({ "configOptions": [
            { "id": "model", "options": [{ "value": model }], "currentValue": model },
            { "id": "thought_level", "category": "thought_level", "currentValue": "high", "options": [{ "value": "low" }, { "value": "high" }] }
        ]})
    }

    #[test]
    fn validates_config_options_and_thought_level() {
        assert!(inspect(&json!({})).is_none());
        let reply = response("model-alpha");
        let cfg = inspect(&reply).expect("应提取参数化模型配置");
        assert_eq!(cfg.model_config_id, "model");
        assert_eq!(cfg.models.len(), 1);
        assert_eq!(cfg.models[0].id, "model-alpha");
        assert_eq!(
            cfg.default_model,
            Some(DesiredModel {
                model: "model-alpha".into(),
                effort: Some("high".into()),
            })
        );
        assert_eq!(
            selection_by(
                &reply,
                &["reasoning_effort"],
                &["thought_level"],
                "low",
                true
            )
            .ok(),
            Some(Some(("thought_level", "low")))
        );
        assert!(confirmed(&reply, "thought_level", "low").is_err());
        assert!(confirmed(&reply, "thought_level", "high").is_ok());
        assert!(selection_by(&reply, &["thought_level"], &[], "medium", false).is_err());
    }
}
