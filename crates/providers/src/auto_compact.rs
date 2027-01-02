//! 各厂商自动压缩策略的单一校验与规范化真源。

use mesh_protocol::{AutoCompactSpec, ProviderKind};

const MIN_AUTO_COMPACT_TOKENS: u64 = 1_000;
const MIN_CLAUDE_AUTO_COMPACT_TOKENS: u64 = 100_000;
pub(crate) const MAX_AUTO_COMPACT_TOKENS: u64 = 100_000_000;
const AGY_DEFAULT_AUTO_COMPACT_TOKENS: u64 = 512_000;

/// 返回各厂商的自动压缩能力规格（驱动探测、服务端校验与前端界面共享同一事实源）。
pub fn auto_compact_spec(provider: ProviderKind) -> AutoCompactSpec {
    match provider {
        ProviderKind::Agy => AutoCompactSpec::FixedDefault {
            default_label: "~512K".into(),
        },
        ProviderKind::Claude => AutoCompactSpec::Configurable {
            supports_off: true,
            supports_percent: true,
            presets: vec!["off".into(), "85%".into(), "95%".into()],
        },
        ProviderKind::Codex => AutoCompactSpec::Configurable {
            supports_off: true,
            supports_percent: true,
            presets: vec!["off".into(), "85%".into(), "95%".into()],
        },
        ProviderKind::Mock => AutoCompactSpec::Configurable {
            supports_off: true,
            supports_percent: true,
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
        ProviderKind::Agy => Err(
            "Antigravity ACP 模式暂不支持自定义自动压缩阈值（上游 CLI 仅在交互式终端生效）".into(),
        ),
        ProviderKind::Mock => normalize_configurable(
            trimmed,
            100,
            MIN_AUTO_COMPACT_TOKENS,
            "Mock 自动压缩仅支持 off、百分比（1%–100%）或 ≥ 1K 的 token 上限（如 900K）",
        ),
        ProviderKind::Claude => normalize_configurable(
            trimmed,
            100,
            MIN_CLAUDE_AUTO_COMPACT_TOKENS,
            "Claude 自动压缩仅支持 off、百分比（1%–100%）或 ≥ 100K 的 token 上限（如 800K）",
        ),
        ProviderKind::Codex => normalize_configurable(
            trimmed,
            99,
            MIN_AUTO_COMPACT_TOKENS,
            "Codex 自动压缩仅支持 off、百分比（1%–99%）或 ≥ 1K 的 token 上限（如 900K）",
        ),
    }
}

fn normalize_configurable(
    trimmed: &str,
    max_percent: u32,
    min_tokens: u64,
    err_msg: &str,
) -> Result<Option<String>, String> {
    if trimmed.eq_ignore_ascii_case("off") {
        return Ok(Some("off".into()));
    }
    if let Some(pct) = parse_percent(trimmed).filter(|&p| p <= max_percent) {
        return Ok(Some(format!("{pct}%")));
    }
    if !trimmed.ends_with('%')
        && let Some(tokens) = parse_token_count(trimmed, min_tokens)
    {
        return Ok(Some(tokens.to_string()));
    }
    Err(err_msg.into())
}

/// 将厂商级自动压缩策略按当前会话已确认的上下文窗口解析为 `SessionLaunchSpec.auto_compact`。
///
/// - Claude 原生支持百分比、`"off"` 与绝对 token，直接透传；
/// - Codex：`"off"` 与合法绝对 token 保留透传；整数百分比仅在窗口可靠（`context_limit >= 1K`）
///   时换算为 token 阈值，窗口未知时返回 `None`（使用原生默认，不写入猜测阈值）；
/// - Agy 不支持自定义覆盖，始终返回 `None`。
pub fn resolve_launch_auto_compact(
    provider: ProviderKind,
    policy: Option<&str>,
    context_limit: u64,
) -> Option<String> {
    let trimmed = policy.map(str::trim).filter(|s| !s.is_empty())?;
    match provider {
        ProviderKind::Agy => None,
        ProviderKind::Claude => normalize_auto_compact(ProviderKind::Claude, trimmed)
            .ok()
            .flatten(),
        ProviderKind::Mock => normalize_auto_compact(ProviderKind::Mock, trimmed)
            .ok()
            .flatten(),
        ProviderKind::Codex => {
            if trimmed.eq_ignore_ascii_case("off") {
                return Some("off".into());
            }
            if context_limit == 0 {
                return parse_token_count(trimmed, MIN_AUTO_COMPACT_TOKENS).map(|n| n.to_string());
            }
            let tokens = auto_compact_threshold(provider, Some(trimmed), context_limit)?;
            Some(tokens.to_string())
        }
    }
}

/// 根据厂商、用户配置策略与当前已确认的上下文窗口上限，推算自动压缩触发水位 token 数。
/// 仅当阈值明确已知且严格小于 `context_limit` 时返回 `Some(tokens)`；`"off"` 或窗口未知时返回 `None`。
pub fn auto_compact_threshold(
    provider: ProviderKind,
    policy: Option<&str>,
    context_limit: u64,
) -> Option<u64> {
    if context_limit == 0 {
        return None;
    }
    if provider == ProviderKind::Agy {
        return (AGY_DEFAULT_AUTO_COMPACT_TOKENS < context_limit)
            .then_some(AGY_DEFAULT_AUTO_COMPACT_TOKENS);
    }
    let trimmed = policy.map(str::trim).filter(|s| !s.is_empty())?;
    if trimmed.eq_ignore_ascii_case("off") {
        return None;
    }
    let min_tokens = match provider {
        ProviderKind::Claude => MIN_CLAUDE_AUTO_COMPACT_TOKENS,
        ProviderKind::Codex | ProviderKind::Mock => MIN_AUTO_COMPACT_TOKENS,
        ProviderKind::Agy => return None,
    };
    let tokens = if let Some(pct) = parse_percent(trimmed) {
        percent_to_tokens(context_limit, pct, min_tokens)?
    } else if trimmed.ends_with('%') {
        return None;
    } else {
        parse_token_count(trimmed, min_tokens)?
    };
    (tokens < context_limit).then_some(tokens)
}

/// Claude 启动自动压缩策略解析结果（由 `auto_compact` 统一拆解，驱动不再二次解析字符串）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum ClaudeAutoCompact {
    Disable,
    Percent(String),
    Tokens(String),
}

/// 拆解传给 Claude 驱动的启动策略，环境变量与 `--autocompact` 的组合由驱动决定：
/// - `"off"` -> `Some(ClaudeAutoCompact::Disable)`；
/// - 合法整数百分比（`1%`–`100%`）-> `Some(ClaudeAutoCompact::Percent("85"))`；
/// - 合法绝对 token（`>= 100K`，含 `K`/`M` 单位归一）-> `Some(ClaudeAutoCompact::Tokens("800000"))`；
/// - 空值、脏值或越界值 -> `None`（回退 Claude 原生默认）。
pub(crate) fn parse_claude_launch_auto_compact(raw: Option<&str>) -> Option<ClaudeAutoCompact> {
    let trimmed = raw.map(str::trim).filter(|s| !s.is_empty())?;
    if trimmed.eq_ignore_ascii_case("off") {
        return Some(ClaudeAutoCompact::Disable);
    }
    if let Some(pct) = parse_percent(trimmed) {
        return Some(ClaudeAutoCompact::Percent(pct.to_string()));
    }
    if trimmed.ends_with('%') {
        return None;
    }
    parse_token_count(trimmed, MIN_CLAUDE_AUTO_COMPACT_TOKENS)
        .map(|tokens| ClaudeAutoCompact::Tokens(tokens.to_string()))
}

/// 将传给 Codex 驱动的启动策略解析为 `model_auto_compact_token_limit` 整数参数：
/// - `"off"` -> `Some(0)`（显式关闭自动压缩）；
/// - 合法绝对 token（`>= 1K`）-> `Some(tokens)`；
/// - 未换算百分比或空值/非法值 -> `None`（回退原生默认，绝不猜测或误传 0 关闭）。
pub(crate) fn parse_codex_launch_auto_compact(raw: Option<&str>) -> Option<u64> {
    let trimmed = raw.map(str::trim).filter(|s| !s.is_empty())?;
    if trimmed.eq_ignore_ascii_case("off") {
        return Some(0);
    }
    if trimmed.ends_with('%') {
        return None;
    }
    parse_token_count(trimmed, MIN_AUTO_COMPACT_TOKENS)
}

fn percent_to_tokens(context_limit: u64, pct: u32, min_tokens: u64) -> Option<u64> {
    if context_limit < min_tokens || !(1..=100).contains(&pct) {
        return None;
    }
    let scaled = ((u128::from(context_limit) * u128::from(pct)) + 50) / 100;
    let tokens = u64::try_from(scaled).ok()?;
    (tokens >= min_tokens && tokens < context_limit).then_some(tokens)
}

fn parse_percent(raw: &str) -> Option<u32> {
    let body = raw.strip_suffix('%')?;
    if body.contains(['\n', '\r']) {
        return None;
    }
    let trimmed = body.trim_matches([' ', '\t']);
    if trimmed.is_empty() || !trimmed.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    let pct: u32 = trimmed.parse().ok()?;
    (1..=100).contains(&pct).then_some(pct)
}

/// 严格校验数字分隔符（禁用首尾/连续 `,`/`_` 及与 `.` 相邻），仅接受纯数字与单小数点。
fn strip_valid_separators(raw: &str, allow_dot: bool) -> Option<String> {
    let bytes = raw.as_bytes();
    if bytes.is_empty() {
        return None;
    }
    let mut out = String::with_capacity(raw.len());
    let mut prev_sep = true;
    let mut seen_dot = false;
    for (idx, &b) in bytes.iter().enumerate() {
        match b {
            b'0'..=b'9' => {
                out.push(char::from(b));
                prev_sep = false;
            }
            b',' | b'_' => {
                if seen_dot || prev_sep || idx + 1 == bytes.len() || bytes[idx + 1] == b'.' {
                    return None;
                }
                prev_sep = true;
            }
            b'.' if allow_dot && !seen_dot && !prev_sep => {
                if idx + 1 == bytes.len() || !bytes[idx + 1].is_ascii_digit() {
                    return None;
                }
                out.push('.');
                seen_dot = true;
                prev_sep = false;
            }
            _ => return None,
        }
    }
    (!out.is_empty()).then_some(out)
}

fn parse_token_count(raw: &str, min_tokens: u64) -> Option<u64> {
    let tokens = if let Some(prefix) = raw.strip_suffix(['k', 'K']) {
        scale_tokens(prefix.trim_matches([' ', '\t']), 1_000.0, min_tokens)?
    } else if let Some(prefix) = raw.strip_suffix(['m', 'M']) {
        scale_tokens(prefix.trim_matches([' ', '\t']), 1_000_000.0, min_tokens)?
    } else {
        let compact = strip_valid_separators(raw, false)?;
        compact.parse::<u64>().ok()?
    };
    (min_tokens..=MAX_AUTO_COMPACT_TOKENS)
        .contains(&tokens)
        .then_some(tokens)
}

fn scale_tokens(prefix: &str, unit: f64, min_tokens: u64) -> Option<u64> {
    let clean = strip_valid_separators(prefix, true)?;
    let val: f64 = clean.parse().ok()?;
    if !val.is_finite() || val <= 0.0 {
        return None;
    }
    let raw_scaled = val * unit;
    if !raw_scaled.is_finite()
        || raw_scaled < min_tokens as f64
        || raw_scaled > MAX_AUTO_COMPACT_TOKENS as f64
    {
        return None;
    }
    let scaled = raw_scaled.round();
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
        let err = normalize_auto_compact(ProviderKind::Codex, "100%")
            .expect_err("不能保存永远不会生效的阈值");
        assert!(err.contains("99%"));
        assert_eq!(
            normalize_auto_compact(ProviderKind::Claude, "100%"),
            Ok(Some("100%".into()))
        );
        assert_eq!(
            normalize_auto_compact(ProviderKind::Codex, "99%"),
            Ok(Some("99%".into()))
        );
        assert_eq!(
            resolve_launch_auto_compact(ProviderKind::Codex, Some("99%"), 200_000).as_deref(),
            Some("198000")
        );
        assert_eq!(
            auto_compact_threshold(ProviderKind::Codex, Some("99%"), 200_000),
            Some(198000)
        );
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
            normalize_auto_compact(ProviderKind::Codex, "85%"),
            Ok(Some("85%".into()))
        );
        assert_eq!(
            normalize_auto_compact(ProviderKind::Codex, "900K"),
            Ok(Some("900000".into()))
        );
        assert!(normalize_auto_compact(ProviderKind::Codex, "0%").is_err());
        assert!(normalize_auto_compact(ProviderKind::Codex, "101%").is_err());
        assert!(normalize_auto_compact(ProviderKind::Codex, "85.5%").is_err());
        assert!(normalize_auto_compact(ProviderKind::Codex, "500").is_err());
    }

    #[test]
    fn resolves_launch_policy_by_provider_and_confirmed_window() {
        // Claude 原生透传百分比与关闭，不依赖会话窗口。
        assert_eq!(
            resolve_launch_auto_compact(ProviderKind::Claude, Some("85%"), 0),
            Some("85%".into())
        );
        assert_eq!(
            resolve_launch_auto_compact(ProviderKind::Claude, Some("off"), 0),
            Some("off".into())
        );

        // Codex 百分比仅在有可靠窗口时换算，窗口未知或过小回退原生默认。
        assert_eq!(
            resolve_launch_auto_compact(ProviderKind::Codex, Some("85%"), 0),
            None
        );
        assert_eq!(
            resolve_launch_auto_compact(ProviderKind::Codex, Some("85%"), 500),
            None
        );
        assert_eq!(
            resolve_launch_auto_compact(ProviderKind::Codex, Some("85%"), 258_400),
            Some("219640".into())
        );
        assert_eq!(
            resolve_launch_auto_compact(ProviderKind::Codex, Some("1%"), 50_000),
            None
        );
        assert_eq!(
            resolve_launch_auto_compact(ProviderKind::Codex, Some("1%"), 100_000),
            Some("1000".into())
        );
        // 保留关闭与旧绝对配置。
        assert_eq!(
            resolve_launch_auto_compact(ProviderKind::Codex, Some("off"), 0),
            Some("off".into())
        );
        assert_eq!(
            resolve_launch_auto_compact(ProviderKind::Codex, Some("900K"), 0),
            Some("900000".into())
        );
        // Agy 不伪造覆盖。
        assert_eq!(
            resolve_launch_auto_compact(ProviderKind::Agy, Some("85%"), 512_000),
            None
        );
    }

    #[test]
    fn parses_codex_launch_tokens_safely() {
        assert_eq!(parse_codex_launch_auto_compact(None), None);
        assert_eq!(parse_codex_launch_auto_compact(Some("  ")), None);
        assert_eq!(parse_codex_launch_auto_compact(Some("OFF")), Some(0));
        assert_eq!(
            parse_codex_launch_auto_compact(Some("219640")),
            Some(219_640)
        );
        assert_eq!(parse_codex_launch_auto_compact(Some("900K")), Some(900_000));
        assert_eq!(parse_codex_launch_auto_compact(Some("85%")), None);
        assert_eq!(parse_codex_launch_auto_compact(Some("0")), None);

        assert_eq!(parse_claude_launch_auto_compact(None), None);
        assert_eq!(parse_claude_launch_auto_compact(Some("  ")), None);
        assert_eq!(
            parse_claude_launch_auto_compact(Some("OFF")),
            Some(ClaudeAutoCompact::Disable)
        );
        assert_eq!(
            parse_claude_launch_auto_compact(Some("85%")),
            Some(ClaudeAutoCompact::Percent("85".into()))
        );
        assert_eq!(
            parse_claude_launch_auto_compact(Some("800000")),
            Some(ClaudeAutoCompact::Tokens("800000".into()))
        );
        assert_eq!(
            parse_claude_launch_auto_compact(Some("800k")),
            Some(ClaudeAutoCompact::Tokens("800000".into()))
        );
        assert_eq!(
            parse_claude_launch_auto_compact(Some("1.5M")),
            Some(ClaudeAutoCompact::Tokens("1500000".into()))
        );
        // 脏值与越界值必须回退 None，与 Codex 启动解析语义对齐。
        for invalid in [
            "0%", "101%", "85.5%", "abc%", "50k", "99999", "0", "200M", "bad",
        ] {
            assert_eq!(
                parse_claude_launch_auto_compact(Some(invalid)),
                None,
                "应拒绝非法值 {invalid}"
            );
        }
    }

    #[test]
    fn computes_auto_compact_threshold_only_when_known_and_below_limit() {
        assert_eq!(
            auto_compact_threshold(ProviderKind::Agy, None, 1_048_576),
            Some(512_000)
        );
        assert_eq!(
            auto_compact_threshold(ProviderKind::Agy, None, 512_000),
            None
        );
        assert_eq!(auto_compact_threshold(ProviderKind::Agy, None, 0), None);
        assert_eq!(
            auto_compact_threshold(ProviderKind::Claude, None, 1_000_000),
            None
        );
        assert_eq!(
            auto_compact_threshold(ProviderKind::Claude, Some("off"), 1_000_000),
            None
        );
        assert_eq!(
            auto_compact_threshold(ProviderKind::Claude, Some("85%"), 1_000_000),
            Some(850_000)
        );
        assert_eq!(
            auto_compact_threshold(ProviderKind::Claude, Some("100%"), 1_000_000),
            None
        );
        assert_eq!(
            auto_compact_threshold(ProviderKind::Codex, Some("900K"), 1_000_000),
            Some(900_000)
        );
        assert_eq!(
            auto_compact_threshold(ProviderKind::Codex, Some("900K"), 258_400),
            None
        );
        // 超大窗口 >100M 时 100% 仍为 None，85% 不得被腰斩至 100M。
        assert_eq!(
            auto_compact_threshold(ProviderKind::Claude, Some("100%"), 200_000_000),
            None
        );
        assert_eq!(
            auto_compact_threshold(ProviderKind::Claude, Some("85%"), 200_000_000),
            Some(170_000_000)
        );
        // 严格拒绝脏语法、舍入越界与 Mock 非法值。
        for bad in [
            ",,,1___000,,,",
            "85\n%",
            "+85%",
            "1e2M",
            "999.6",
            "100000.4K",
        ] {
            assert!(
                normalize_auto_compact(ProviderKind::Codex, bad).is_err(),
                "应拒绝脏值 {bad:?}"
            );
        }
        assert!(normalize_auto_compact(ProviderKind::Mock, "bad").is_err());
        assert_eq!(
            resolve_launch_auto_compact(ProviderKind::Claude, Some("invalid_garbage"), 200_000),
            None
        );
        assert_eq!(
            resolve_launch_auto_compact(ProviderKind::Claude, Some("50k"), 200_000),
            None
        );
        assert_eq!(
            resolve_launch_auto_compact(ProviderKind::Claude, Some("800k"), 1_000_000),
            Some("800000".into())
        );
        // V50-098 / V50-376: 小数点后禁止分隔符；Codex 100% / 越界绝对值及 Claude 低于最小阈值均返回 None。
        assert!(normalize_auto_compact(ProviderKind::Codex, "1.2,3K").is_err());
        assert!(normalize_auto_compact(ProviderKind::Codex, "1.2_3K").is_err());
        assert_eq!(
            resolve_launch_auto_compact(ProviderKind::Codex, Some("100%"), 200_000),
            None
        );
        assert_eq!(
            resolve_launch_auto_compact(ProviderKind::Codex, Some("900K"), 200_000),
            None
        );
        assert_eq!(
            auto_compact_threshold(ProviderKind::Claude, Some("50%"), 10_000),
            None
        );
    }
}
