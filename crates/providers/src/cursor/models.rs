//! Cursor 模型清单解析：将平铺变体聚合为「模型族 + 推理强度 + 快速档 + 思考模式」。

use mesh_protocol::ModelInfo;

use crate::acp::AcpModel;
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

/// 单遍解析 `agent models` 输出，聚合成模型族并同步保留原始模型清单（已统一剥离列表符号）。
pub(crate) fn parse_models_output(raw: &str) -> (Vec<ModelInfo>, Vec<AcpModel>) {
    struct FamilyAcc {
        info: ModelInfo,
        has_thinking: bool,
        has_non_thinking: bool,
    }
    let mut families: Vec<FamilyAcc> = Vec::new();
    let mut raw_models: Vec<AcpModel> = Vec::new();
    for line in strip_noise(raw).lines() {
        let Some((id, label)) = split_model_line(line) else {
            continue;
        };
        raw_models.push(AcpModel {
            id: id.clone(),
            name: label.clone(),
        });
        let (family, effort, is_fast, is_thinking) = split_variant(&id);
        if let Some(existing) = families.iter_mut().find(|item| item.info.id == family) {
            if let Some(eff) = effort
                && !existing.info.efforts.iter().any(|e| e == &eff)
            {
                existing.info.efforts.push(eff);
            }
            if is_fast {
                existing.info.supports_fast = true;
            }
            if is_thinking {
                existing.has_thinking = true;
            } else {
                existing.has_non_thinking = true;
            }
            continue;
        }
        let clean_label = clean_family_label(&family, &label);
        let efforts = effort.into_iter().collect();
        families.push(FamilyAcc {
            info: ModelInfo {
                id: family,
                label: clean_label,
                efforts,
                default_effort: None,
                supports_fast: is_fast,
                supports_thinking: false,
                default_thinking: false,
                supports_image: true,
                context_tiers: Vec::new(),
                default_context_tier: None,
            },
            has_thinking: is_thinking,
            has_non_thinking: !is_thinking,
        });
    }
    let mut out: Vec<ModelInfo> = families
        .into_iter()
        .map(|mut acc| {
            acc.info
                .efforts
                .sort_by_key(|e| EFFORTS_ORDER.iter().position(|x| x == e).unwrap_or(99));
            acc.info.default_effort = pick_default_effort(&acc.info.efforts);
            let toggleable = acc.has_thinking && acc.has_non_thinking;
            acc.info.supports_thinking = toggleable;
            acc.info.default_thinking = toggleable;
            acc.info
        })
        .collect();
    out.sort_by_key(|model| model_priority(&model.id));
    (out, raw_models)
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

fn split_variant(id: &str) -> (String, Option<String>, bool, bool) {
    let mut base = id.trim();
    let mut fast = false;
    let mut thinking = false;
    if let Some(stripped) = base.strip_suffix("-fast")
        && !stripped.is_empty()
    {
        base = stripped;
        fast = true;
    }
    if let Some(stripped) = base.strip_suffix("-thinking")
        && !stripped.is_empty()
    {
        base = stripped;
        thinking = true;
    }
    let mut effort = None;
    for eff in EFFORT_SUFFIXES {
        let suffix = format!("-{eff}");
        if let Some(stripped) = base.strip_suffix(&suffix)
            && !stripped.is_empty()
        {
            base = stripped;
            effort = Some((*eff).to_string());
            break;
        }
    }
    if let Some(stripped) = base.strip_suffix("-thinking")
        && !stripped.is_empty()
    {
        base = stripped;
        thinking = true;
    }
    (base.to_string(), effort, fast, thinking)
}

fn clean_family_label(family: &str, raw_label: &str) -> String {
    let mut trimmed = raw_label.replace('\u{200b}', "");
    // 先按词边界移除多词限定短语，再按空白分词过滤单词后缀，防止误伤 `"MiniMax"` 等模型名。
    for phrase in ["No Thinking", "Extra High"] {
        trimmed = trimmed.replace(phrase, " ");
    }
    let words: Vec<&str> = trimmed
        .split_whitespace()
        .filter(|word| {
            !matches!(
                word.to_ascii_lowercase().as_str(),
                "thinking"
                    | "(fast)"
                    | "minimal"
                    | "medium"
                    | "xhigh"
                    | "none"
                    | "high"
                    | "fast"
                    | "low"
                    | "max"
            )
        })
        .collect();
    let cleaned = words.join(" ");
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
        let (models, raw_models) = parse_models_output(raw);
        assert_eq!(raw_models.len(), 4);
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
        let (models, _) = parse_models_output(raw);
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
        assert!(!opus.supports_thinking);
    }

    #[test]
    fn groups_thinking_variants_regardless_of_suffix_order() {
        let raw = "claude-opus-5-high - Claude Opus 5 1M\n\
                   claude-opus-5-thinking-high - Claude Opus 5 1M Thinking\n\
                   claude-opus-5-thinking-max-fast - Claude Opus 5 1M Max Thinking Fast\n\
                   claude-4.6-opus-high - Claude Opus 4.6 1M\n\
                   claude-4.6-opus-high-thinking - Claude Opus 4.6 1M Thinking\n\
                   claude-4.6-opus-max-thinking - Claude Opus 4.6 1M Max Thinking\n\
                   claude-haiku-5-5-low - Claude Haiku 5.5 Low No Thinking\n\
                   claude-haiku-5-5-thinking-low - Claude Haiku 5.5 Low\n";
        let (models, _) = parse_models_output(raw);
        assert_eq!(models.len(), 3);

        let opus5 = models.iter().find(|m| m.id == "claude-opus-5").unwrap();
        assert_eq!(opus5.label, "Claude Opus 5 1M");
        assert_eq!(opus5.efforts, vec!["high", "max"]);
        assert!(opus5.supports_fast);
        assert!(opus5.supports_thinking);
        assert!(opus5.default_thinking);

        let opus46 = models.iter().find(|m| m.id == "claude-4.6-opus").unwrap();
        assert_eq!(opus46.label, "Claude Opus 4.6 1M");
        assert_eq!(opus46.efforts, vec!["high", "max"]);
        assert!(opus46.supports_thinking);

        let haiku = models.iter().find(|m| m.id == "claude-haiku-5-5").unwrap();
        assert_eq!(haiku.label, "Claude Haiku 5.5");
        assert!(haiku.supports_thinking);
    }
}
