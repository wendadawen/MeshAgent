//! Cursor 模型清单解析：将平铺变体聚合为「模型族 + 推理强度 + 快速档」。

use mesh_protocol::ModelInfo;

use crate::process::strip_noise;

const EFFORTS: &[&str] = &["low", "medium", "high", "xhigh", "max"];

/// 解析 `agent models` 输出，聚合成模型族并把主力模型排在前面。
pub(crate) fn parse_models_output(raw: &str) -> Vec<ModelInfo> {
    let mut families: Vec<ModelInfo> = Vec::new();
    for line in strip_noise(raw).lines() {
        let Some((id, label)) = split_model_line(line) else {
            continue;
        };
        let (family, effort, is_fast) = split_variant(&id);
        if let Some(existing) = families.iter_mut().find(|item| item.id == family) {
            if let Some(eff) = effort
                && !existing.efforts.iter().any(|e| e == &eff)
            {
                existing.efforts.push(eff);
            }
            if is_fast {
                existing.supports_fast = true;
            }
            continue;
        }
        let clean_label = clean_family_label(&family, &label);
        let efforts = effort.into_iter().collect();
        families.push(ModelInfo {
            context_limit: infer_context_limit(&family),
            id: family,
            label: clean_label,
            efforts,
            default_effort: None,
            supports_fast: is_fast,
            supports_image: true,
        });
    }
    for model in &mut families {
        model
            .efforts
            .sort_by_key(|e| EFFORTS.iter().position(|x| x == e).unwrap_or(99));
        model.default_effort = pick_default_effort(&model.efforts);
    }
    families.sort_by_key(|model| model_priority(&model.id));
    families
}

/// 挑选默认模型族（优先 `grok-4.7`，再退回首项）。
pub(crate) fn pick_default_model(models: &[ModelInfo]) -> Option<String> {
    if let Some(model) = models.iter().find(|model| model.id == "grok-4.7") {
        return Some(model.id.clone());
    }
    if let Some(model) = models.iter().find(|model| model.id.starts_with("grok-4.7")) {
        return Some(model.id.clone());
    }
    models.first().map(|model| model.id.clone())
}

fn split_variant(id: &str) -> (String, Option<String>, bool) {
    let mut base = id.trim();
    let mut fast = false;
    if let Some(stripped) = base.strip_suffix("-fast")
        && !stripped.is_empty()
    {
        base = stripped;
        fast = true;
    }
    for eff in EFFORTS {
        let suffix = format!("-{eff}");
        if let Some(stripped) = base.strip_suffix(&suffix)
            && !stripped.is_empty()
        {
            return (stripped.to_string(), Some((*eff).to_string()), fast);
        }
    }
    (base.to_string(), None, fast)
}

fn clean_family_label(family: &str, raw_label: &str) -> String {
    let trimmed = raw_label
        .replace("(Fast)", "")
        .replace("Fast", "")
        .replace("Medium", "")
        .replace("High", "")
        .replace("Low", "")
        .replace("XHigh", "");
    let cleaned = trimmed.split_whitespace().collect::<Vec<_>>().join(" ");
    if cleaned.is_empty() {
        family.to_string()
    } else {
        cleaned
    }
}

fn pick_default_effort(efforts: &[String]) -> Option<String> {
    if efforts.iter().any(|e| e == "medium") {
        return Some("medium".into());
    }
    if efforts.iter().any(|e| e == "high") {
        return Some("high".into());
    }
    efforts.first().cloned()
}

fn infer_context_limit(family: &str) -> Option<u64> {
    let lower = family.to_ascii_lowercase();
    if lower.starts_with("grok-4.7") || lower.starts_with("grok-4.6") {
        Some(256_000)
    } else if lower.starts_with("gemini-") {
        Some(300_000)
    } else if lower.starts_with("gpt-6") || lower.starts_with("gpt-5") {
        Some(272_000)
    } else if lower.starts_with("claude-") {
        Some(200_000)
    } else {
        None
    }
}

fn model_priority(id: &str) -> (u8, usize) {
    let featured = [
        "grok-4.7",
        "auto",
        "composer-2.5",
        "gemini-4-neon",
        "gpt-6.2-sol",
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
    fn groups_cursor_variants_into_family_with_efforts_and_fast() {
        let raw = "\u{feff}\u{1b}[1;32mAvailable models\u{1b}[0m\n\
                   grok-4.7-high - Grok 4.7 High\n\
                   grok-4.7-medium-fast - Grok 4.7 Medium Fast\n\
                   composer-2.5 - Composer 2.5\n\
                   grok-4.7-low - Grok 4.7 Low\n";
        let models = parse_models_output(raw);
        assert_eq!(models.len(), 2);
        assert_eq!(models[0].id, "grok-4.7");
        assert_eq!(models[0].efforts, vec!["low", "medium", "high"]);
        assert_eq!(models[0].default_effort.as_deref(), Some("medium"));
        assert!(models[0].supports_fast);
        assert_eq!(models[0].context_limit, Some(256_000));
        assert_eq!(pick_default_model(&models).as_deref(), Some("grok-4.7"));
    }
}
