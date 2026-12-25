//! 出站错误与日志脱敏：按长度降序去重替换 MCP 密钥（含 JSON 转义形态），并脱敏常见 Bearer 与 API Key。

use std::sync::Arc;

use mesh_protocol::ExternalMcpServer;

/// 可复用的脱敏函数句柄（供 `JsonRpcClient` 等底层传输层长期持有，避免重复排序与克隆配置）。
pub(crate) type SecretRedactor = Arc<dyn Fn(&str) -> String + Send + Sync>;

/// 脱敏文本中的外部 MCP 环境变量密钥（含 JSON 字符串转义形态）及常见通用令牌。
pub(crate) fn redact_mcp_secrets(text: &str, mcp_servers: &[ExternalMcpServer]) -> String {
    let needles = collect_secret_needles(mcp_servers);
    redact_with_needles(text, &needles)
}

/// 预编译 MCP 密钥列表并返回脱敏闭包；即使无 MCP 密钥也会脱敏通用 Bearer 与 API Key。
pub(crate) fn build_mcp_redactor(servers: &[ExternalMcpServer]) -> SecretRedactor {
    let needles = collect_secret_needles(servers);
    if needles.is_empty() {
        Arc::new(redact_common_tokens)
    } else {
        Arc::new(move |text: &str| redact_with_needles(text, &needles))
    }
}

/// 常见非敏感配置字面值（布尔/日志级别/输出格式/协议/环境名等），跳过脱敏以免污染全局错误文案。
const NON_SENSITIVE_ENV_VALUES: &[&str] = &[
    "true",
    "false",
    "null",
    "none",
    "default",
    "auto",
    "always",
    "never",
    "enabled",
    "disabled",
    "info",
    "warn",
    "warning",
    "debug",
    "error",
    "trace",
    "fatal",
    "silent",
    "quiet",
    "verbose",
    "json",
    "text",
    "plain",
    "yaml",
    "toml",
    "html",
    "stdio",
    "http",
    "https",
    "utf8",
    "utf-8",
    "local",
    "localhost",
    "127.0.0.1",
    "0.0.0.0",
    "prod",
    "production",
    "dev",
    "development",
    "staging",
    "test",
    "testing",
];

fn should_skip_env_value(val: &str) -> bool {
    if val.len() < 4 {
        return true;
    }
    if val.len() <= 5 && val.bytes().all(|b| b.is_ascii_digit()) {
        return true;
    }
    NON_SENSITIVE_ENV_VALUES
        .iter()
        .any(|word| val.eq_ignore_ascii_case(word))
}

fn collect_secret_needles(mcp_servers: &[ExternalMcpServer]) -> Vec<String> {
    let mut needles = Vec::new();
    for server in mcp_servers {
        for (_, val) in &server.env {
            let trimmed = val.trim();
            if should_skip_env_value(trimmed) {
                continue;
            }
            needles.push(trimmed.to_owned());
            if let Ok(escaped) = serde_json::to_string(trimmed)
                && escaped.len() >= 2
            {
                let inner = &escaped[1..escaped.len() - 1];
                if inner != trimmed && !should_skip_env_value(inner) {
                    needles.push(inner.to_owned());
                }
            }
        }
    }
    // 长度降序排列并去重，杜绝短密钥先替换截断长密钥导致后缀明文泄露。
    needles.sort_by(|a, b| b.len().cmp(&a.len()).then_with(|| a.cmp(b)));
    needles.dedup();
    needles
}

fn redact_with_needles(text: &str, needles: &[String]) -> String {
    let mut out = text.to_owned();
    for needle in needles {
        out = out.replace(needle.as_str(), "***");
    }
    redact_common_tokens(&out)
}

/// 脱敏 `Authorization: Bearer <token>` 与常见 API Key 前缀，不误伤普通自然语言正文。
pub(crate) fn redact_common_tokens(text: &str) -> String {
    let bytes = text.as_bytes();
    let mut out = String::with_capacity(text.len());
    let mut i = 0;
    let mut copied = 0;

    while i < bytes.len() {
        // 1) `Authorization: Bearer <token>`（允许 JSON 引号与 `=`/`：` 分隔）
        if is_boundary(bytes, i)
            && starts_with_ignore_case(&bytes[i..], b"authorization")
            && let Some((token_start, token_end)) = match_auth_bearer_token(bytes, i)
        {
            out.push_str(&text[copied..token_start]);
            out.push_str("***");
            copied = token_end;
            i = token_end;
            continue;
        }
        // 2) 独立 `Bearer <token>`（要求长度 >= 16 且含数字或令牌标点，避免误伤正文）
        if is_boundary(bytes, i)
            && starts_with_ignore_case(&bytes[i..], b"bearer")
            && let Some((token_start, token_end)) = match_standalone_bearer(bytes, i)
        {
            out.push_str(&text[copied..token_start]);
            out.push_str("***");
            copied = token_end;
            i = token_end;
            continue;
        }
        // 3) 常见 API Key 前缀
        if is_boundary(bytes, i)
            && let Some(token_end) = match_api_key(bytes, i)
        {
            out.push_str(&text[copied..i]);
            out.push_str("***");
            copied = token_end;
            i = token_end;
            continue;
        }
        i += 1;
    }

    if copied == 0 {
        return text.to_owned();
    }
    out.push_str(&text[copied..]);
    out
}

fn is_boundary(bytes: &[u8], pos: usize) -> bool {
    pos == 0 || !bytes[pos - 1].is_ascii_alphanumeric() && bytes[pos - 1] != b'_'
}

fn starts_with_ignore_case(haystack: &[u8], needle_lower: &[u8]) -> bool {
    haystack.len() >= needle_lower.len()
        && haystack[..needle_lower.len()]
            .iter()
            .zip(needle_lower)
            .all(|(a, b)| a.to_ascii_lowercase() == *b)
}

fn is_token_char(b: u8) -> bool {
    b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'~' | b'+' | b'/' | b'=' | b'-')
}

fn is_key_char(b: u8) -> bool {
    b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-')
}

fn skip_hws(bytes: &[u8], mut pos: usize) -> usize {
    while pos < bytes.len() && matches!(bytes[pos], b' ' | b'\t') {
        pos += 1;
    }
    pos
}

fn skip_optional_quote(bytes: &[u8], pos: usize) -> usize {
    if pos + 1 < bytes.len() && bytes[pos] == b'\\' && matches!(bytes[pos + 1], b'"' | b'\'') {
        pos + 2
    } else if pos < bytes.len() && matches!(bytes[pos], b'"' | b'\'') {
        pos + 1
    } else {
        pos
    }
}

fn match_auth_bearer_token(bytes: &[u8], start: usize) -> Option<(usize, usize)> {
    let mut pos = skip_optional_quote(bytes, start + b"authorization".len());
    pos = skip_hws(bytes, pos);
    if pos >= bytes.len() || !matches!(bytes[pos], b':' | b'=') {
        return None;
    }
    pos = skip_hws(bytes, pos + 1);
    pos = skip_hws(bytes, skip_optional_quote(bytes, pos));
    if !starts_with_ignore_case(&bytes[pos..], b"bearer") {
        return None;
    }
    pos += b"bearer".len();
    let token_start = skip_hws(bytes, pos);
    if token_start == pos {
        return None;
    }
    let mut token_end = token_start;
    while token_end < bytes.len() && is_token_char(bytes[token_end]) {
        token_end += 1;
    }
    (token_end - token_start >= 4).then_some((token_start, token_end))
}

fn match_standalone_bearer(bytes: &[u8], start: usize) -> Option<(usize, usize)> {
    let after = start + b"bearer".len();
    let token_start = skip_hws(bytes, after);
    if token_start == after {
        return None;
    }
    let mut token_end = token_start;
    let mut has_secret_shape = false;
    while token_end < bytes.len() && is_token_char(bytes[token_end]) {
        let b = bytes[token_end];
        if b.is_ascii_digit() || matches!(b, b'.' | b'_' | b'-' | b'+' | b'/' | b'=') {
            has_secret_shape = true;
        }
        token_end += 1;
    }
    (token_end - token_start >= 16 && has_secret_shape).then_some((token_start, token_end))
}

struct KeyRule {
    prefix: &'static [u8],
    min_len: usize,
    valid: fn(u8) -> bool,
    forbid_hyphen_before: bool,
    require_digit_or_upper: bool,
}

fn match_api_key(bytes: &[u8], start: usize) -> Option<usize> {
    const fn rule(prefix: &'static [u8], min_len: usize, valid: fn(u8) -> bool) -> KeyRule {
        KeyRule {
            prefix,
            min_len,
            valid,
            forbid_hyphen_before: false,
            require_digit_or_upper: false,
        }
    }
    let rest = &bytes[start..];
    let rules: &[KeyRule] = &[
        rule(b"sk-svcacct-", 20, is_key_char),
        rule(b"sk-proj-", 20, is_key_char),
        rule(b"sk-ant-", 20, is_key_char),
        // 通用 `sk-` 禁止 `-` 作为左边界且要求主体含数字或大写字母，避免误伤普通 kebab-case 路径/标识。
        KeyRule {
            prefix: b"sk-",
            min_len: 16,
            valid: is_key_char,
            forbid_hyphen_before: true,
            require_digit_or_upper: true,
        },
        rule(b"github_pat_", 25, is_key_char),
        rule(b"ghp_", 20, |b| b.is_ascii_alphanumeric()),
        rule(b"gho_", 20, |b| b.is_ascii_alphanumeric()),
        rule(b"ghu_", 20, |b| b.is_ascii_alphanumeric()),
        rule(b"ghs_", 20, |b| b.is_ascii_alphanumeric()),
        rule(b"ghr_", 20, |b| b.is_ascii_alphanumeric()),
        rule(b"AKIA", 20, |b| {
            b.is_ascii_uppercase() || b.is_ascii_digit()
        }),
        rule(b"ASIA", 20, |b| {
            b.is_ascii_uppercase() || b.is_ascii_digit()
        }),
        rule(b"AIza", 24, is_key_char),
        rule(b"xoxb-", 16, |b| b.is_ascii_alphanumeric() || b == b'-'),
        rule(b"xoxp-", 16, |b| b.is_ascii_alphanumeric() || b == b'-'),
        rule(b"xoxs-", 16, |b| b.is_ascii_alphanumeric() || b == b'-'),
        rule(b"xapp-", 16, |b| b.is_ascii_alphanumeric() || b == b'-'),
        rule(b"glpat-", 20, is_key_char),
        rule(b"hf_", 20, |b| b.is_ascii_alphanumeric()),
    ];
    for rule in rules {
        if rest.starts_with(rule.prefix) {
            if rule.forbid_hyphen_before && start > 0 && bytes[start - 1] == b'-' {
                continue;
            }
            let body_start = start + rule.prefix.len();
            let mut end = body_start;
            while end < bytes.len() && (rule.valid)(bytes[end]) {
                end += 1;
            }
            if end - start >= rule.min_len
                && (!rule.require_digit_or_upper
                    || bytes[body_start..end]
                        .iter()
                        .any(|b| b.is_ascii_digit() || b.is_ascii_uppercase()))
            {
                return Some(end);
            }
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    fn server_with_env(env: Vec<(&str, &str)>) -> ExternalMcpServer {
        ExternalMcpServer {
            name: "s".into(),
            command: "cmd".into(),
            args: vec![],
            env: env.into_iter().map(|(k, v)| (k.into(), v.into())).collect(),
        }
    }

    #[test]
    fn redacts_longer_secret_before_shorter_prefix_and_json_escaped_form() {
        let servers = vec![server_with_env(vec![
            ("SHORT", "abcd"),
            ("LONG", "abcd-real-suffix"),
            ("QUOTED", r#"tok"en\val"#),
        ])];
        let raw = r#"err=abcd-real-suffix json={"k":"tok\"en\\val"} plain=tok"en\val"#;
        let out = redact_mcp_secrets(raw, &servers);
        assert!(!out.contains("real-suffix"), "长密钥后缀不得泄露: {out}");
        assert!(
            !out.contains(r#"tok\"en\\val"#),
            "JSON 转义密钥不得泄露: {out}"
        );
        assert!(!out.contains(r#"tok"en\val"#), "原始密钥不得泄露: {out}");
        assert_eq!(out, r#"err=*** json={"k":"***"} plain=***"#);
    }

    #[test]
    fn redacts_bearer_and_api_keys_without_mangling_normal_text() {
        let redactor = build_mcp_redactor(&[]);
        let input = "Authorization: Bearer my-secret-jwt.12345 failed; key=sk-test-1234567890abcd; gh=ghp_1234567890abcdef1234";
        let out = redactor(input);
        assert!(!out.contains("my-secret-jwt.12345"));
        assert!(!out.contains("sk-test-1234567890abcd"));
        assert!(!out.contains("ghp_1234567890abcdef1234"));
        assert!(out.contains("Authorization: Bearer ***"));

        let prose = "The bearer authentication check passed for session claude-sonnet-4-5.";
        assert_eq!(redactor(prose), prose);
    }

    #[test]
    fn redacts_escaped_and_single_quoted_bearer_and_avoids_kebab_sk_false_positives() {
        let escaped = r#"{\"Authorization\": \"Bearer tok_12345\"}"#;
        assert_eq!(
            redact_common_tokens(escaped),
            r#"{\"Authorization\": \"Bearer ***\"}"#
        );

        let single = "headers={'Authorization': 'Bearer shorttok'}";
        assert_eq!(
            redact_common_tokens(single),
            "headers={'Authorization': 'Bearer ***'}"
        );

        // 普通 kebab-case 路径与全小写标识符不得被 `sk-` 规则误脱敏。
        let safe_paths = "/workspace/my-sk-project-config/index.ts sk-learn-pipeline sk-loading-spinner /tmp/my-sk-1234567890abcd";
        assert_eq!(redact_common_tokens(safe_paths), safe_paths);

        // 真实通用 `sk-` 与明确前缀密钥仍正常脱敏。
        let real_keys =
            "a=sk-AbCdEfGhIjKlMnOp b=sk-proj-abcdefghijklmnop c=sk-ant-abcdefghijklmnop";
        assert_eq!(redact_common_tokens(real_keys), "a=*** b=*** c=***");
    }

    #[test]
    fn skips_generic_non_sensitive_env_values_while_redacting_real_secrets() {
        let servers = vec![server_with_env(vec![
            ("HEADLESS", "true"),
            ("DEBUG", "false"),
            ("LOG_LEVEL", "info"),
            ("FORMAT", "json"),
            ("PORT", "8080"),
            ("API_SECRET", "super-secret-value-42"),
        ])];
        let msg = "json parse info failed: ok=true retry=false port=8080 tok=super-secret-value-42";
        assert_eq!(
            redact_mcp_secrets(msg, &servers),
            "json parse info failed: ok=true retry=false port=8080 tok=***"
        );
    }
}
