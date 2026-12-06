//! Cursor 模型清单解析：将平铺变体聚合为「模型族 + 推理强度 + 快速档」。

use mesh_protocol::ModelInfo;

use crate::process::strip_noise;

const EFFORTS_ORDER: &[&str] = &[
    "none",
    "minimal",
    "low",
    "medium",
    "high",
    "extra-high",
    "xhigh",
    "max",
];
/// 按长度从长到短匹配后缀，避免 `-extra-high` 被误截成 `-high`。
const EFFORT_SUFFIXES: &[&str] = &[
    "extra-high",
    "minimal",
    "medium",
    "xhigh",
    "none",
    "high",
    "low",
    "max",
];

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
            .sort_by_key(|e| EFFORTS_ORDER.iter().position(|x| x == e).unwrap_or(99));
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
    for eff in EFFORT_SUFFIXES {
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
    let mut trimmed = raw_label.replace('\u{200b}', "");
    for token in [
        "(Fast)",
        "Extra High",
        "Minimal",
        "Medium",
        "XHigh",
        "None",
        "High",
        "Fast",
        "Low",
        "Max",
    ] {
        trimmed = trimmed.replace(token, "");
    }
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
        assert_eq!(pick_default_model(&models).as_deref(), Some("grok-4.7"));
    }

    #[test]
    fn groups_none_minimal_extra_high_and_opus_variants() {
        let raw = "gpt-5.5-none - GPT-5.5 1M None\n\
                   gpt-5.5-extra-high-fast - GPT-5.5 1M Extra High Fast\n\
                   gpt-5.5-medium - GPT-5.5 1M Medium\n\
                   muse-spark-1.3-minimal - Muse Spark 1.3 1M Minimal\n\
                   claude-opus-5-5-xhigh-fast - Claude Opus 5.5 1M Extra High Fast\u{200b}\n\
                   claude-opus-5-5-max - Claude Opus 5.5 1M Max\n";
        let models = parse_models_output(raw);
        assert_eq!(models.len(), 3);

        let gpt = models.iter().find(|m| m.id == "gpt-5.5").unwrap();
        assert_eq!(gpt.label, "GPT-5.5 1M");
        assert_eq!(gpt.efforts, vec!["none", "medium", "extra-high"]);
        assert!(gpt.supports_fast);

        let muse = models.iter().find(|m| m.id == "muse-spark-1.3").unwrap();
        assert_eq!(muse.label, "Muse Spark 1.3 1M");
        assert_eq!(muse.efforts, vec!["minimal"]);

        let opus = models.iter().find(|m| m.id == "claude-opus-5-5").unwrap();
        assert_eq!(opus.label, "Claude Opus 5.5 1M");
        assert_eq!(opus.efforts, vec!["xhigh", "max"]);
        assert!(opus.supports_fast);
    }
}
