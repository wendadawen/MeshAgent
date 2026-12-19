//! 参数化 ACP 模型选择（标准 `configOptions`）：先选择模型，再按回执中的可用推理档位确认生效。
use super::conn::{DesiredModel, LiveConn};
use crate::traits::ProviderError;
use serde_json::{Value, json};
use std::time::Duration;

pub(super) fn available(session: &Value) -> bool {
    option_by(session, &["model"], &["model"]).is_some_and(|m| {
        m["options"].as_array().is_some_and(|items| {
            !items.is_empty() && items.iter().all(|o| o["value"].as_str().is_some())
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
    model: &str,
    desired: &DesiredModel,
) -> Result<(), ProviderError> {
    let mut reply = set(live, "model", model).await?;
    let mut expected = None;
    if let Some(value) = desired.effort.as_deref().filter(|v| !v.is_empty())
        && let Some((key, choice)) = selection_by(
            &reply,
            &["reasoning_effort", "effort", "reasoning", "thought_level"],
            &["thought_level"],
            value,
            // 兼容旧版 agy 等未暴露 thought_level 配置项的服务端。
            true,
        )?
    {
        let pair = (key.to_owned(), choice.to_owned());
        if confirmed(&reply, key, choice).is_err() {
            reply = set(live, key, choice).await?;
        }
        expected = Some(pair);
    }
    confirmed(&reply, "model", model)?;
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
        assert!(!available(&json!({})));
        let reply = response("gemini-4-neon");
        assert!(available(&reply));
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
