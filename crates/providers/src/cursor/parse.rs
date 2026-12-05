//! Cursor CLI 文本解析：模型列表、chatId、shell 引号与轮次参数。

use mesh_protocol::{ModelInfo, PermissionMode};

pub(crate) fn shell_quote(text: &str) -> String {
    let mut out = String::from("'");
    for ch in text.chars() {
        if ch == '\'' {
            out.push_str("'\\''");
        } else {
            out.push(ch);
        }
    }
    out.push('\'');
    out
}

pub(crate) fn build_turn_args(
    chat_id: &str,
    model: &str,
    cwd: &str,
    permission: PermissionMode,
    text: &str,
) -> Vec<String> {
    let mut args = vec![
        "-p".to_string(),
        "--output-format=stream-json".to_string(),
        "--stream-partial-output".to_string(),
        format!("--resume={chat_id}"),
        format!("--model={model}"),
        format!("--workspace={cwd}"),
    ];
    match permission {
        PermissionMode::Auto => args.push("--force".to_string()),
        PermissionMode::Ask => {
            args.push("--trust".to_string());
            args.push("--sandbox=enabled".to_string());
        }
    }
    args.push("--".to_string());
    args.push(text.to_string());
    args
}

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
    prioritize_models(&mut models);
    models
}

/// 将高频常用模型排到前面，其余保持 CLI 原顺序，便于桌面与移动端快速选择。
fn prioritize_models(models: &mut [ModelInfo]) {
    models.sort_by_key(|model| model_priority(&model.id));
}

fn model_priority(id: &str) -> usize {
    const FEATURED: &[&str] = &[
        "grok-4.7-medium",
        "grok-4.7-medium-fast",
        "grok-4.7-high",
        "grok-4.7-high-fast",
        "grok-4.7-low",
        "auto",
        "composer-2.5",
        "composer-2.5-fast",
        "claude-opus-5-thinking-high",
        "claude-sonnet-5-thinking-high",
        "gpt-5.6-sol-high",
        "gpt-6.2-sol-high",
        "gemini-4-neon-high",
    ];
    FEATURED
        .iter()
        .position(|candidate| *candidate == id)
        .unwrap_or(FEATURED.len())
}

pub(crate) fn pick_default_model(models: &[ModelInfo]) -> Option<String> {
    if let Some(model) = models.iter().find(|model| model.id == "grok-4.7-medium") {
        return Some(model.id.clone());
    }
    if let Some(model) = models.iter().find(|model| model.id.starts_with("grok-4.7")) {
        return Some(model.id.clone());
    }
    models.first().map(|model| model.id.clone())
}

pub(crate) fn parse_chat_id(raw: &str) -> Option<String> {
    let cleaned = strip_noise(raw);
    let last = cleaned.lines().map(str::trim).rfind(|line| !line.is_empty())?;
    if let Some(id) = find_uuid(last) {
        return Some(id);
    }
    Some(last.to_string())
}

/// 去掉 ANSI 转义、BOM 与零宽字符，避免模型名被不可见字符污染。
pub(crate) fn strip_noise(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let mut chars = input.chars().peekable();
    while let Some(ch) = chars.next() {
        if ch == '\u{1b}' {
            skip_escape(&mut chars);
            continue;
        }
        if is_zero_width(ch) {
            continue;
        }
        out.push(ch);
    }
    out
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

fn find_uuid(line: &str) -> Option<String> {
    for token in
        line.split(|ch: char| ch.is_whitespace() || matches!(ch, '"' | '\'' | ',' | ':' | '`'))
    {
        let token = token.trim_matches(|ch: char| matches!(ch, '.' | ')' | '(' | '[' | ']'));
        if is_uuid(token) {
            return Some(token.to_string());
        }
    }
    None
}

fn is_uuid(token: &str) -> bool {
    let parts: Vec<&str> = token.split('-').collect();
    if parts.len() != 5 {
        return false;
    }
    let widths = [8, 4, 4, 4, 12];
    parts
        .iter()
        .zip(widths)
        .all(|(part, width)| part.len() == width && part.chars().all(|ch| ch.is_ascii_hexdigit()))
}

fn skip_escape(chars: &mut std::iter::Peekable<std::str::Chars<'_>>) {
    match chars.next() {
        Some('[') => {
            for ch in chars.by_ref() {
                if ('\u{40}'..='\u{7e}').contains(&ch) {
                    break;
                }
            }
        }
        Some(']') => {
            while let Some(ch) = chars.next() {
                if ch == '\u{7}' {
                    break;
                }
                if ch == '\u{1b}' && chars.peek() == Some(&'\\') {
                    chars.next();
                    break;
                }
            }
        }
        Some(_) | None => {}
    }
}

fn is_zero_width(ch: char) -> bool {
    matches!(
        ch,
        '\u{200b}' | '\u{200c}' | '\u{200d}' | '\u{feff}' | '\u{2060}'
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn strips_ansi_and_zero_width_then_picks_grok_medium() {
        let raw = "\u{feff}\u{1b}[1;32mAvailable models\u{1b}[0m\n\u{200b}grok-4.7-high - High\ncomposer-2.5 - Composer\ngrok-\u{200b}4.7-\u{1b}[0mmedium - Grok 4.7 Medium\n";
        let models = parse_models_output(raw);
        assert_eq!(models.len(), 3);
        assert_eq!(models[0].id, "grok-4.7-medium");
        assert_eq!(models[0].label, "Grok 4.7 Medium");
        assert_eq!(models[1].id, "grok-4.7-high");
        assert_eq!(models[2].id, "composer-2.5");
        assert_eq!(
            pick_default_model(&models).as_deref(),
            Some("grok-4.7-medium")
        );
    }

    #[test]
    fn default_model_falls_back_to_grok_family_then_first() {
        let grok = parse_models_output("gpt-5 - GPT\ngrok-4.7-low - Grok Low\n");
        assert_eq!(pick_default_model(&grok).as_deref(), Some("grok-4.7-low"));
        let other = parse_models_output("* composer-2.5 - Composer\n");
        assert_eq!(pick_default_model(&other).as_deref(), Some("composer-2.5"));
        assert!(pick_default_model(&[]).is_none());
    }

    #[test]
    fn shell_quote_escapes_single_quote() {
        assert_eq!(shell_quote("plain"), "'plain'");
        assert_eq!(shell_quote("a'b"), r"'a'\''b'");
    }

    #[test]
    fn parse_chat_id_prefers_uuid_on_last_line() {
        let raw = "creating\nChat: 123e4567-e89b-12d3-a456-426614174000\n";
        assert_eq!(
            parse_chat_id(raw).as_deref(),
            Some("123e4567-e89b-12d3-a456-426614174000")
        );
        assert_eq!(
            parse_chat_id("\u{1b}[32mchat-42\u{1b}[0m\n").as_deref(),
            Some("chat-42")
        );
    }

    #[test]
    fn turn_args_map_permission() {
        let auto = build_turn_args(
            "chat-1",
            "grok-4.7-medium",
            "/tmp/ws",
            PermissionMode::Auto,
            "你好",
        );
        assert_eq!(auto[0], "-p");
        assert!(auto.iter().any(|arg| arg == "--output-format=stream-json"));
        assert!(auto.iter().any(|arg| arg == "--stream-partial-output"));
        assert!(auto.iter().any(|arg| arg == "--resume=chat-1"));
        assert!(auto.iter().any(|arg| arg == "--model=grok-4.7-medium"));
        assert!(auto.iter().any(|arg| arg == "--workspace=/tmp/ws"));
        assert!(auto.iter().any(|arg| arg == "--force"));
        assert!(!auto.iter().any(|arg| arg == "--trust"));
        assert_eq!(auto[auto.len() - 2], "--");
        assert_eq!(auto[auto.len() - 1], "你好");

        let ask = build_turn_args(
            "chat-1",
            "grok-4.7-medium",
            "/tmp/ws",
            PermissionMode::Ask,
            "跑一下",
        );
        assert!(ask.iter().any(|arg| arg == "--trust"));
        assert!(ask.iter().any(|arg| arg == "--sandbox=enabled"));
        assert!(!ask.iter().any(|arg| arg == "--force"));
    }
}
