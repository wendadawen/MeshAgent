//! 参数化 ACP 模型选择。先选择模型族，再按回执中的可用值逐项设置；不能以 RPC 成功代替档位确认。
use super::conn::{DesiredModel, LiveConn};
use crate::traits::ProviderError;
use serde_json::{Value, json};
use std::time::Duration;

pub(super) fn available(session: &Value) -> bool {
    option_by(session, &["model"], &["model"]).is_some_and(|m| {
        m["options"].as_array().is_some_and(|items| {
            !items.is_empty()
                && items
                    .iter()
                    .all(|o| o["value"].as_str().is_some_and(|s| !s.contains('[')))
        })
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
                "sessionId":live.session_id,"configId":key,"value":value,
            }),
            Some(Duration::from_secs(15)),
        )
        .await?;
    confirmed(&reply, key, value)?;
    Ok(reply)
}

/// 有些 CLI 用 thinking 代表布尔开关，有些只提供 reasoning_effort 或 category=thought_level；不要为不存在的开关构造新值。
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
                names[0]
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
        .filter_map(|v| v["value"].as_str())
        .find(|v| v.eq_ignore_ascii_case(value));
    let Some(selected) = selected else {
        return Err(ProviderError::InvalidInput(format!(
            "当前模型不支持 {key}={value}，未发起推理"
        )));
    };
    Ok(Some((key, selected)))
}

#[cfg(test)]
fn selection<'a>(
    reply: &'a Value,
    names: &[&str],
    value: &str,
    optional: bool,
) -> Result<Option<(&'a str, &'a str)>, ProviderError> {
    selection_by(reply, names, &[], value, optional)
}

pub(super) async fn apply(
    live: &LiveConn,
    model: &str,
    desired: &DesiredModel,
) -> Result<(), ProviderError> {
    let mut reply = set(live, "model", model).await?;
    let mut expected = Vec::new();
    for (names, categories, value, optional) in [
        (
            &["context"][..],
            &[][..],
            desired.context_tier.as_deref(),
            false,
        ),
        (
            &["reasoning_effort", "effort", "reasoning", "thought_level"][..],
            &["thought_level"][..],
            desired.effort.as_deref(),
            // 兼容旧版 agy 等未暴露 thought_level 配置项的服务端。
            true,
        ),
        (
            &["thinking"][..],
            &[][..],
            Some(if desired.thinking { "true" } else { "false" }),
            !desired.thinking,
        ),
        (
            &["fast"][..],
            &[][..],
            Some(if desired.fast { "true" } else { "false" }),
            !desired.fast,
        ),
    ] {
        let Some(value) = value.filter(|v| !v.is_empty()) else {
            continue;
        };
        let Some((key, choice)) = selection_by(&reply, names, categories, value, optional)? else {
            continue;
        };
        let pair = (key.to_owned(), choice.to_owned());
        if confirmed(&reply, key, choice).is_err() {
            reply = set(live, key, choice).await?;
        }
        expected.push(pair);
    }
    // 选项可能互相影响，最终回执必须仍满足所有先前的选择。
    confirmed(&reply, "model", model)?;
    for (id, value) in expected {
        confirmed(&reply, &id, &value)?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    fn response(model: &str) -> Value {
        json!({ "configOptions":[
            {"id":"model","options":[{"value":model}],"currentValue":model},
            {"id":"reasoning_effort","currentValue":"high","options":[{"value":"low"},{"value":"high"}]},
            {"id":"fast","currentValue":"true","options":[{"value":"true"},{"value":"false"}]}
        ]})
    }
    #[test]
    fn parameters_are_not_preselected_variants() {
        assert!(!available(&response(
            "gemini-4-neon[reasoning_effort=high,fast=true]"
        )));
        assert!(!available(&json!({})));
        let reply = response("gemini-4-neon");
        assert!(available(&reply));
        assert_eq!(
            selection(&reply, &["reasoning_effort"], "low", false).ok(),
            Some(Some(("reasoning_effort", "low")))
        );
        assert!(confirmed(&reply, "reasoning_effort", "low").is_err());
        assert!(confirmed(&reply, "fast", "false").is_err());
        assert!(selection(&reply, &["reasoning_effort"], "medium", false).is_err());
        assert!(selection(&reply, &["thinking"], "true", false).is_err());
        assert_eq!(
            selection(&reply, &["thinking"], "false", true).ok(),
            Some(None)
        );
    }
}
