//! 编译期从根 `Cargo.toml` 读取 `[workspace.metadata.meshagent].version` 并注入 `MESHAGENT_BUILD_VERSION`，
//! 避免生产二进制在运行期依赖 `CARGO_MANIFEST_DIR` 泄漏构建机绝对路径。

use std::io::ErrorKind;
use std::path::PathBuf;

const TARGET_KEY: [&str; 4] = ["workspace", "metadata", "meshagent", "version"];

#[derive(Clone, Copy)]
enum MultiLineQuote {
    Basic,
    Literal,
}

fn main() {
    println!("cargo:rerun-if-changed=build.rs");
    println!("cargo:rerun-if-changed=../../Cargo.toml");

    let root_cargo = std::env::var_os("CARGO_MANIFEST_DIR")
        .map(PathBuf::from)
        .as_deref()
        .and_then(|dir| dir.parent())
        .and_then(|dir| dir.parent())
        .map(|root| root.join("Cargo.toml"));

    let version = match root_cargo.as_deref() {
        Some(path) => match std::fs::read_to_string(path) {
            Ok(manifest) => match parse_workspace_release_version(&manifest) {
                Some(ver) => ver,
                None => {
                    eprintln!(
                        "无法从 {} 解析 [workspace.metadata.meshagent].version",
                        path.display()
                    );
                    std::process::exit(1);
                }
            },
            Err(err) if err.kind() == ErrorKind::NotFound => fallback_pkg_version(),
            Err(err) => {
                eprintln!("读取根 Cargo.toml（{}）失败: {err}", path.display());
                std::process::exit(1);
            }
        },
        None => fallback_pkg_version(),
    };

    println!("cargo:rustc-env=MESHAGENT_BUILD_VERSION={version}");
}

fn fallback_pkg_version() -> String {
    std::env::var("CARGO_PKG_VERSION").unwrap_or_else(|_| "0.0.0".to_owned())
}

fn parse_workspace_release_version(manifest: &str) -> Option<String> {
    let mut current_table: Vec<String> = Vec::new();
    let mut bracket_depth: usize = 0;
    let mut multiline: Option<MultiLineQuote> = None;

    for raw_line in manifest.lines() {
        if multiline.is_some() || bracket_depth > 0 {
            advance_toml_state(raw_line, &mut bracket_depth, &mut multiline);
            continue;
        }
        let line = raw_line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        if line.starts_with('[') {
            let header = strip_toml_comment(line).trim();
            // 始终先重置当前表，避免 `[[array]]` 或非法表头沿用上一个表上下文（V50-174）。
            current_table.clear();
            if !header.starts_with("[[")
                && let Some(body) = header.strip_prefix('[').and_then(|s| s.strip_suffix(']'))
                && let Some(segments) = parse_dotted_key(body)
            {
                current_table = segments;
            }
            continue;
        }
        if let Some((raw_key, raw_val)) = split_key_value(line) {
            if let Some(key_parts) = parse_dotted_key(raw_key)
                && let Some(ver) = extract_target_version(&current_table, &key_parts, raw_val)
            {
                return is_valid_semver(&ver).then_some(ver);
            }
            advance_toml_state(raw_val, &mut bracket_depth, &mut multiline);
        }
    }
    None
}

fn extract_target_version(table: &[String], key: &[String], raw_val: &str) -> Option<String> {
    if matches_target_key(table, key) {
        return parse_toml_string_value(raw_val);
    }
    let prefix_len = table.len() + key.len();
    if prefix_len >= TARGET_KEY.len()
        || !table
            .iter()
            .chain(key.iter())
            .zip(TARGET_KEY)
            .all(|(seg, expected)| seg == expected)
    {
        return None;
    }
    let trimmed = strip_toml_comment(raw_val).trim();
    let inner = trimmed.strip_prefix('{')?.strip_suffix('}')?;
    for entry in split_inline_entries(inner)? {
        let (entry_key, entry_val) = split_key_value(entry)?;
        let entry_parts = parse_dotted_key(entry_key)?;
        let mut next_table = Vec::with_capacity(prefix_len);
        next_table.extend_from_slice(table);
        next_table.extend_from_slice(key);
        if let Some(ver) = extract_target_version(&next_table, &entry_parts, entry_val) {
            return Some(ver);
        }
    }
    None
}

fn split_inline_entries(inner: &str) -> Option<Vec<&str>> {
    let mut parts = Vec::new();
    let mut start = 0usize;
    let mut depth = 0usize;
    let mut in_single = false;
    let mut in_double = false;
    let mut escaped = false;
    for (idx, ch) in inner.char_indices() {
        if in_double {
            if escaped {
                escaped = false;
            } else if ch == '\\' {
                escaped = true;
            } else if ch == '"' {
                in_double = false;
            }
        } else if in_single {
            if ch == '\'' {
                in_single = false;
            }
        } else {
            match ch {
                '"' => in_double = true,
                '\'' => in_single = true,
                '{' | '[' => depth += 1,
                '}' | ']' => depth = depth.checked_sub(1)?,
                ',' if depth == 0 => {
                    let seg = inner[start..idx].trim();
                    if !seg.is_empty() {
                        parts.push(seg);
                    }
                    start = idx + 1;
                }
                _ => {}
            }
        }
    }
    if in_single || in_double || depth != 0 {
        return None;
    }
    let tail = inner[start..].trim();
    if !tail.is_empty() {
        parts.push(tail);
    }
    Some(parts)
}

fn is_valid_semver(version: &str) -> bool {
    let (core_and_pre, build) = match version.split_once('+') {
        Some((left, right)) => (left, Some(right)),
        None => (version, None),
    };
    if let Some(b) = build
        && (b.is_empty()
            || !b.split('.').all(|seg| {
                !seg.is_empty() && seg.bytes().all(|c| c.is_ascii_alphanumeric() || c == b'-')
            }))
    {
        return false;
    }
    let (core, pre) = match core_and_pre.split_once('-') {
        Some((left, right)) => (left, Some(right)),
        None => (core_and_pre, None),
    };
    if let Some(p) = pre
        && (p.is_empty()
            || !p.split('.').all(|seg| {
                !seg.is_empty() && seg.bytes().all(|c| c.is_ascii_alphanumeric() || c == b'-')
            }))
    {
        return false;
    }
    let mut nums = core.split('.');
    let Some(major) = nums.next() else {
        return false;
    };
    let Some(minor) = nums.next() else {
        return false;
    };
    let Some(patch) = nums.next() else {
        return false;
    };
    if nums.next().is_some() {
        return false;
    }
    [major, minor, patch].into_iter().all(|n| {
        !n.is_empty()
            && n.bytes().all(|b| b.is_ascii_digit())
            && (n.len() == 1 || !n.starts_with('0'))
    })
}

fn matches_target_key(table: &[String], key: &[String]) -> bool {
    table.len() + key.len() == TARGET_KEY.len()
        && table
            .iter()
            .chain(key.iter())
            .zip(TARGET_KEY)
            .all(|(seg, expected)| seg == expected)
}

fn strip_toml_comment(line: &str) -> &str {
    let mut in_single = false;
    let mut in_double = false;
    let mut escaped = false;
    for (idx, ch) in line.char_indices() {
        if in_double {
            if escaped {
                escaped = false;
            } else if ch == '\\' {
                escaped = true;
            } else if ch == '"' {
                in_double = false;
            }
        } else if in_single {
            if ch == '\'' {
                in_single = false;
            }
        } else {
            match ch {
                '"' => in_double = true,
                '\'' => in_single = true,
                '#' => return &line[..idx],
                _ => {}
            }
        }
    }
    line
}

fn split_key_value(line: &str) -> Option<(&str, &str)> {
    let mut in_single = false;
    let mut in_double = false;
    let mut escaped = false;
    for (idx, ch) in line.char_indices() {
        if in_double {
            if escaped {
                escaped = false;
            } else if ch == '\\' {
                escaped = true;
            } else if ch == '"' {
                in_double = false;
            }
        } else if in_single {
            if ch == '\'' {
                in_single = false;
            }
        } else {
            match ch {
                '"' => in_double = true,
                '\'' => in_single = true,
                '#' => return None,
                '=' => return Some((&line[..idx], &line[idx + 1..])),
                _ => {}
            }
        }
    }
    None
}

fn parse_dotted_key(raw: &str) -> Option<Vec<String>> {
    let mut segments = Vec::new();
    let mut rest = raw.trim();
    if rest.is_empty() {
        return None;
    }
    loop {
        rest = rest.trim_start();
        let (seg, after) = if let Some(inner) = rest.strip_prefix('"') {
            parse_basic_quoted(inner)?
        } else if let Some(inner) = rest.strip_prefix('\'') {
            let (val, tail) = inner.split_once('\'')?;
            (val.to_owned(), tail)
        } else {
            let end = rest
                .find(|c: char| !(c.is_ascii_alphanumeric() || c == '_' || c == '-'))
                .unwrap_or(rest.len());
            if end == 0 {
                return None;
            }
            (rest[..end].to_owned(), &rest[end..])
        };
        segments.push(seg);
        let tail = after.trim_start();
        if tail.is_empty() {
            return Some(segments);
        }
        rest = tail.strip_prefix('.')?;
    }
}

fn parse_basic_quoted(inner: &str) -> Option<(String, &str)> {
    let mut out = String::new();
    let mut chars = inner.char_indices();
    while let Some((idx, ch)) = chars.next() {
        match ch {
            '"' => return Some((out, &inner[idx + 1..])),
            '\\' => {
                let (_, esc) = chars.next()?;
                let decoded = match esc {
                    'b' => '\u{0008}',
                    't' => '\t',
                    'n' => '\n',
                    'f' => '\u{000C}',
                    'r' => '\r',
                    '"' => '"',
                    '\\' => '\\',
                    'u' => parse_unicode_escape(&mut chars, 4)?,
                    'U' => parse_unicode_escape(&mut chars, 8)?,
                    _ => return None,
                };
                out.push(decoded);
            }
            _ => out.push(ch),
        }
    }
    None
}

fn parse_unicode_escape(chars: &mut std::str::CharIndices<'_>, digits: usize) -> Option<char> {
    let mut value: u32 = 0;
    for _ in 0..digits {
        let (_, ch) = chars.next()?;
        value = value.checked_mul(16)?.checked_add(ch.to_digit(16)?)?;
    }
    char::from_u32(value)
}

fn parse_toml_string_value(raw: &str) -> Option<String> {
    let trimmed = raw.trim_start();
    let (val, tail) = if trimmed.starts_with("\"\"\"") || trimmed.starts_with("'''") {
        return None;
    } else if let Some(inner) = trimmed.strip_prefix('"') {
        parse_basic_quoted(inner)?
    } else {
        let inner = trimmed.strip_prefix('\'')?;
        let (val, tail) = inner.split_once('\'')?;
        (val.to_owned(), tail)
    };
    let tail = tail.trim_start();
    if !tail.is_empty() && !tail.starts_with('#') {
        return None;
    }
    let ver = val.trim();
    (!ver.is_empty()).then(|| ver.to_owned())
}

fn advance_toml_state(
    text: &str,
    bracket_depth: &mut usize,
    multiline: &mut Option<MultiLineQuote>,
) {
    let mut i = 0;
    while i < text.len() {
        let rest = &text[i..];
        match *multiline {
            Some(MultiLineQuote::Basic) => {
                if rest.starts_with("\"\"\"") {
                    let quote_len = rest.bytes().take_while(|&b| b == b'"').count();
                    *multiline = None;
                    i += quote_len;
                } else if rest.starts_with('\\') {
                    i += 1;
                    if let Some(ch) = text[i..].chars().next() {
                        i += ch.len_utf8();
                    }
                } else if let Some(ch) = rest.chars().next() {
                    i += ch.len_utf8();
                } else {
                    break;
                }
            }
            Some(MultiLineQuote::Literal) => {
                if rest.starts_with("'''") {
                    let quote_len = rest.bytes().take_while(|&b| b == b'\'').count();
                    *multiline = None;
                    i += quote_len;
                } else if let Some(ch) = rest.chars().next() {
                    i += ch.len_utf8();
                } else {
                    break;
                }
            }
            None => {
                if rest.starts_with('#') {
                    break;
                }
                if rest.starts_with("\"\"\"") {
                    *multiline = Some(MultiLineQuote::Basic);
                    i += 3;
                } else if rest.starts_with("'''") {
                    *multiline = Some(MultiLineQuote::Literal);
                    i += 3;
                } else if rest.starts_with('"') {
                    i += 1;
                    let mut escaped = false;
                    while i < text.len() {
                        let Some(ch) = text[i..].chars().next() else {
                            break;
                        };
                        i += ch.len_utf8();
                        if escaped {
                            escaped = false;
                        } else if ch == '\\' {
                            escaped = true;
                        } else if ch == '"' {
                            break;
                        }
                    }
                } else if rest.starts_with('\'') {
                    i += 1;
                    while i < text.len() {
                        let Some(ch) = text[i..].chars().next() else {
                            break;
                        };
                        i += ch.len_utf8();
                        if ch == '\'' {
                            break;
                        }
                    }
                } else if let Some(ch) = rest.chars().next() {
                    match ch {
                        '[' | '{' => *bracket_depth = bracket_depth.saturating_add(1),
                        ']' | '}' => *bracket_depth = bracket_depth.saturating_sub(1),
                        _ => {}
                    }
                    i += ch.len_utf8();
                } else {
                    break;
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::parse_workspace_release_version;

    #[test]
    fn v50_174_parses_semver_inline_and_unicode_and_rejects_bad_headers() {
        assert_eq!(
            parse_workspace_release_version(
                "[workspace.metadata.meshagent]\nversion = \"\\u0030.8.53\"\n"
            )
            .as_deref(),
            Some("0.8.53")
        );
        assert_eq!(
            parse_workspace_release_version(
                "[workspace.metadata]\nmeshagent = { version = '0.8.53-rc.1+build.2' }\n"
            )
            .as_deref(),
            Some("0.8.53-rc.1+build.2")
        );
        assert_eq!(
            parse_workspace_release_version(
                "[workspace.metadata.meshagent]\n[[other]]\nversion = \"1.0.0\"\n"
            ),
            None
        );
        assert_eq!(
            parse_workspace_release_version(
                "[workspace.metadata.meshagent]\n[broken\nversion = \"1.0.0\"\n"
            ),
            None
        );
        assert_eq!(
            parse_workspace_release_version(
                "[workspace.metadata.meshagent]\nversion = \"not-semver\"\n"
            ),
            None
        );
    }
}
