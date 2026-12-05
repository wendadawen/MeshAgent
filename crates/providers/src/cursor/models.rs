//! Cursor 模型清单解析与默认模型挑选。

use mesh_protocol::ModelInfo;

use crate::process::strip_noise;

/// 解析 `agent models` 输出并将主力模型排在前面。
pub(crate) fn parse_models_output(raw: &str) -> Vec<ModelInfo> {
    let mut models: Vec<ModelInfo> = Vec::new();
    for line in strip_noise(raw).lines() {
        let Some((id, label)) = split_model_line(line) else {
            continue;
        };
        if models.iter().any(|model| model.id == id) {
            continue;
        }
        models.push(ModelInfo { id, label });
    }
    models.sort_by_key(|model| model_priority(&model.id));
    models
}

/// 挑选默认模型（优先 Grok 4.7 Medium，再退回 Grok 4.7 系列与首项）。
pub(crate) fn pick_default_model(models: &[ModelInfo]) -> Option<String> {
    if let Some(model) = models.iter().find(|model| model.id == "grok-4.7-medium") {
        return Some(model.id.clone());
    }
    if let Some(model) = models.iter().find(|model| model.id.starts_with("grok-4.7")) {
        return Some(model.id.clone());
    }
    models.first().map(|model| model.id.clone())
}

fn model_priority(id: &str) -> (u8, usize) {
    let featured = [
        "grok-4.7-medium",
        "grok-4.7-high",
        "grok-4.7-low",
        "grok-4.7-medium-fast",
        "grok-4.7-high-fast",
        "auto",
        "composer-2.5",
        "composer-2.5-fast",
    ];
    match featured.iter().position(|item| *item == id) {
        Some(idx) => (0, idx),
        None if id.starts_with("grok-4.7") => (1, 0),
        None => (2, 0),
    }
}

fn split_model_line(line: &str) -> Option<(String, String)> {
    let line = line.trim();
    let line = line
        .strip_prefix('*')
        .or_else(|| line.strip_prefix('•'))
        .unwrap_or(line)
        .trim();
    let line = line.strip_prefix("- ").unwrap_or(line).trim();
    let (id, label) = line.split_once(" - ")?;
    let id = id.trim();
    if id.is_empty() || id.chars().any(char::is_whitespace) {
        return None;
    }
    let label = label.trim();
    let label = if label.is_empty() {
        id.to_string()
    } else {
        label.to_string()
    };
    Some((id.to_string(), label))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn strips_noise_and_picks_grok_medium_first() {
        let raw = "\u{feff}\u{1b}[1;32mAvailable models\u{1b}[0m\n\u{200b}grok-4.7-high - High\ncomposer-2.5 - Composer\ngrok-\u{200b}4.7-\u{1b}[0mmedium - Grok 4.7 Medium\n";
        let models = parse_models_output(raw);
        assert_eq!(models.len(), 3);
        assert_eq!(models[0].id, "grok-4.7-medium");
        assert_eq!(models[1].id, "grok-4.7-high");
        assert_eq!(models[2].id, "composer-2.5");
        assert_eq!(
            pick_default_model(&models).as_deref(),
            Some("grok-4.7-medium")
        );
    }

    #[test]
    fn falls_back_to_grok_family_then_first() {
        let grok = parse_models_output("gpt-5 - GPT\ngrok-4.7-low - Grok Low\n");
        assert_eq!(pick_default_model(&grok).as_deref(), Some("grok-4.7-low"));
        let other = parse_models_output("* composer-2.5 - Composer\n");
        assert_eq!(pick_default_model(&other).as_deref(), Some("composer-2.5"));
        assert!(pick_default_model(&[]).is_none());
    }
}
