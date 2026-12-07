//! 各厂商自动压缩策略的单一校验与规范化真源。

use mesh_protocol::{AutoCompactSpec, ProviderKind};

const MIN_AUTO_COMPACT_TOKENS: u64 = 1_000;
const MIN_CLAUDE_AUTO_COMPACT_TOKENS: u64 = 100_000;
const MAX_AUTO_COMPACT_TOKENS: u64 = 100_000_000;

/// 返回各厂商的自动压缩能力规格（驱动探测、服务端校验与前端界面共享同一事实源）。
pub fn auto_compact_spec(provider: ProviderKind) -> AutoCompactSpec {
    match provider {
        ProviderKind::Cursor => AutoCompactSpec::CloudManaged,
        ProviderKind::Agy => AutoCompactSpec::FixedDefault {
            default_label: "~512K".into(),
        },
        ProviderKind::Claude => AutoCompactSpec::Configurable {
            supports_off: true,
            supports_percent: true,
            min_tokens: MIN_CLAUDE_AUTO_COMPACT_TOKENS,
            presets: vec!["off".into(), "85%".into(), "95%".into()],
        },
        ProviderKind::Codex => AutoCompactSpec::Configurable {
            supports_off: true,
            supports_percent: false,
            min_tokens: MIN_AUTO_COMPACT_TOKENS,
            presets: vec!["off".into(), "900000".into()],
        },
        ProviderKind::Mock => AutoCompactSpec::Configurable {
            supports_off: true,
            supports_percent: true,
            min_tokens: MIN_AUTO_COMPACT_TOKENS,
            presets: Vec::new(),
        },
    }
}

/// 校验并规范化单厂商自动压缩策略：
/// - 空字符串返回 `Ok(None)`（恢复该厂商 CLI 默认值）；
/// - 百分比规范化为 `"85%"`；
/// - `K`/`M` 或整数 token 上限规范化为纯整数字符串（如 `"900000"`），供所有驱动直接透传。
pub fn normalize_auto_compact(provider: ProviderKind, raw: &str) -> Result<Option<String>, String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Ok(None);
    }
    match provider {
        ProviderKind::Cursor => Err("Cursor 由云端管理上下文，不支持自定义自动压缩阈值".into()),
        ProviderKind::Agy => Err(
            "Antigravity ACP 模式暂不支持自定义自动压缩阈值（上游 CLI 仅在交互式终端生效）".into(),
        ),
        ProviderKind::Mock => Ok(Some(trimmed.to_owned())),
        ProviderKind::Claude => {
            if trimmed.eq_ignore_ascii_case("off") {
                return Ok(Some("off".into()));
            }
            if let Some(pct) = parse_percent(trimmed) {
                return Ok(Some(format!("{pct}%")));
            }
            if let Some(tokens) = parse_token_count(trimmed, MIN_CLAUDE_AUTO_COMPACT_TOKENS) {
                return Ok(Some(tokens.to_string()));
            }
            Err(
                "Claude 自动压缩仅支持 off、百分比（1%–100%）或 ≥ 100K 的 token 上限（如 800K）"
                    .into(),
            )
        }
        ProviderKind::Codex => {
            if trimmed.eq_ignore_ascii_case("off") {
                return Ok(Some("off".into()));
            }
            if trimmed.ends_with('%') {
                return Err(
                    "Codex 自动压缩仅支持 off 或具体 token 上限（如 900K），不支持百分比".into(),
                );
            }
            if let Some(tokens) = parse_token_count(trimmed, MIN_AUTO_COMPACT_TOKENS) {
                return Ok(Some(tokens.to_string()));
            }
            Err("Codex 自动压缩仅支持 off 或 token 上限（如 900K、900000）".into())
        }
    }
}

fn parse_percent(raw: &str) -> Option<u32> {
    let body = raw.strip_suffix('%')?.trim();
    let pct: u32 = body.parse().ok()?;
    (1..=100).contains(&pct).then_some(pct)
}

fn parse_token_count(raw: &str, min_tokens: u64) -> Option<u64> {
    let compact = raw.replace([',', '_'], "");
    let tokens = if let Some(prefix) = compact.strip_suffix(['k', 'K']) {
        scale_tokens(prefix, 1_000.0, min_tokens)?
    } else if let Some(prefix) = compact.strip_suffix(['m', 'M']) {
        scale_tokens(prefix, 1_000_000.0, min_tokens)?
    } else {
        compact.parse::<u64>().ok()?
    };
    (min_tokens..=MAX_AUTO_COMPACT_TOKENS)
        .contains(&tokens)
        .then_some(tokens)
}

fn scale_tokens(prefix: &str, unit: f64, min_tokens: u64) -> Option<u64> {
    let val: f64 = prefix.trim().parse().ok()?;
    if !val.is_finite() || val <= 0.0 {
        return None;
    }
    let scaled = (val * unit).round();
    if scaled < min_tokens as f64 || scaled > MAX_AUTO_COMPACT_TOKENS as f64 {
        return None;
    }
    Some(scaled as u64)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn normalizes_and_validates_per_provider() {
        assert_eq!(normalize_auto_compact(ProviderKind::Agy, "  "), Ok(None));
        assert!(normalize_auto_compact(ProviderKind::Agy, "80%").is_err());
        assert!(normalize_auto_compact(ProviderKind::Agy, "900K").is_err());

        assert_eq!(
            normalize_auto_compact(ProviderKind::Claude, "OFF"),
            Ok(Some("off".into()))
        );
        assert_eq!(
            normalize_auto_compact(ProviderKind::Claude, "85%"),
            Ok(Some("85%".into()))
        );
        assert_eq!(
            normalize_auto_compact(ProviderKind::Claude, "800k"),
            Ok(Some("800000".into()))
        );
        assert!(normalize_auto_compact(ProviderKind::Claude, "50k").is_err());
        assert!(normalize_auto_compact(ProviderKind::Claude, "0%").is_err());
        assert!(normalize_auto_compact(ProviderKind::Claude, "101%").is_err());

        assert_eq!(
            normalize_auto_compact(ProviderKind::Codex, "off"),
            Ok(Some("off".into()))
        );
        assert_eq!(
            normalize_auto_compact(ProviderKind::Codex, "900K"),
            Ok(Some("900000".into()))
        );
        assert!(normalize_auto_compact(ProviderKind::Codex, "80%").is_err());

        assert!(normalize_auto_compact(ProviderKind::Cursor, "90%").is_err());
    }
}
