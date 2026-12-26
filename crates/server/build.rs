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
            let inner = header
                .strip_prefix("[[")
                .and_then(|s| s.strip_suffix("]]"))
                .or_else(|| header.strip_prefix('[').and_then(|s| s.strip_suffix(']')));
            if let Some(body) = inner
                && let Some(segments) = parse_dotted_key(body)
            {
                current_table = segments;
            }
            continue;
        }
        if let Some((raw_key, raw_val)) = split_key_value(line) {
            if let Some(key_parts) = parse_dotted_key(raw_key)
                && matches_target_key(&current_table, &key_parts)
                && let Some(ver) = parse_toml_string_value(raw_val)
            {
                return Some(ver);
            }
            advance_toml_state(raw_val, &mut bracket_depth, &mut multiline);
        }
    }
    None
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
    let mut escaped = false;
    for (idx, ch) in inner.char_indices() {
        if escaped {
            out.push(ch);
            escaped = false;
        } else if ch == '\\' {
            escaped = true;
        } else if ch == '"' {
            return Some((out, &inner[idx + 1..]));
        } else {
            out.push(ch);
        }
    }
    None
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
