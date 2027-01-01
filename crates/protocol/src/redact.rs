//! 协议层含密模型与远程浏览器快照的零依赖 `fmt::Debug` 脱敏实现。

#[path = "redact_url.rs"]
mod url;

use std::fmt;

use crate::model::{ExternalMcpServer, HubSettings};
use crate::workspace::{RemoteBrowserSnapshot, RemoteBrowserTab};

pub(crate) use url::redact_url_for_debug;
use url::{has_single_slash_scheme_userinfo, leading_scheme_end, starts_with_double_slash};

impl fmt::Debug for HubSettings {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let relay_url = self.relay_url.as_deref().map(redact_url_for_debug);
        f.debug_struct("HubSettings")
            .field("name", &self.name)
            .field("idle_minutes", &self.idle_minutes)
            .field("delegated_models", &self.delegated_models)
            .field("max_running_children", &self.max_running_children)
            .field("relay_url", &relay_url)
            .field("auto_compact", &self.auto_compact)
            .field("claude_cache_ttl", &self.claude_cache_ttl)
            .field("browser_mcp_enabled", &self.browser_mcp_enabled)
            .field("model_prefs", &self.model_prefs)
            .finish()
    }
}

impl fmt::Debug for RemoteBrowserTab {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("RemoteBrowserTab")
            .field("id", &self.id)
            .field("title", &self.title)
            .field("url", &redact_url_for_debug(&self.url))
            .field("active", &self.active)
            .finish()
    }
}

impl fmt::Debug for RemoteBrowserSnapshot {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("RemoteBrowserSnapshot")
            .field("available", &self.available)
            .field("tabs", &self.tabs)
            .field("active_tab_id", &self.active_tab_id)
            .field("title", &self.title)
            .field("url", &redact_url_for_debug(&self.url))
            .field("mime_type", &self.mime_type)
            .field("image_base64_len", &self.image_base64.len())
            .field("width", &self.width)
            .field("height", &self.height)
            .field("captured_at", &self.captured_at)
            .finish()
    }
}

struct RedactedEnv<'a>(&'a [(String, String)]);

impl fmt::Debug for RedactedEnv<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_list()
            .entries(self.0.iter().map(|(k, _)| (k.as_str(), "[REDACTED]")))
            .finish()
    }
}

/// 拆分 `-`/`_`/`.`/空白及 camelCase/缩写词边界并统一小写，用于识别 `--accessToken`、`APIKey` 等键名。
fn split_key_words(raw_key: &str) -> Vec<String> {
    let mut words = Vec::new();
    for seg in raw_key.trim_start_matches('-').split(['-', '_', '.', ' ']) {
        if seg.is_empty() {
            continue;
        }
        let bytes = seg.as_bytes();
        let mut start = 0;
        for i in 1..bytes.len() {
            let prev = bytes[i - 1];
            let cur = bytes[i];
            let next = bytes.get(i + 1).copied();
            let lower_to_upper =
                (prev.is_ascii_lowercase() || prev.is_ascii_digit()) && cur.is_ascii_uppercase();
            let acronym_end = prev.is_ascii_uppercase()
                && cur.is_ascii_uppercase()
                && next.is_some_and(|n| n.is_ascii_lowercase());
            if lower_to_upper || acronym_end {
                words.push(seg[start..i].to_ascii_lowercase());
                start = i;
            }
        }
        words.push(seg[start..].to_ascii_lowercase());
    }
    words
}

fn is_sensitive_key(raw_key: &str) -> bool {
    let parts = split_key_words(raw_key);
    for (idx, part) in parts.iter().enumerate() {
        let prev = idx.checked_sub(1).map(|i| parts[i].as_str());
        let next = parts.get(idx + 1).map(String::as_str);
        if matches!(
            part.as_str(),
            "secret"
                | "password"
                | "passwd"
                | "passphrase"
                | "apikey"
                | "authorization"
                | "auth"
                | "bearer"
                | "cookie"
                | "credential"
                | "credentials"
                | "privatekey"
                | "accesskey"
                | "signature"
                | "sig"
        ) {
            return true;
        }
        if part == "token" && prev != Some("max") {
            return true;
        }
        if matches!(
            (part.as_str(), next),
            ("api", Some("key"))
                | ("access", Some("key"))
                | ("private", Some("key"))
                | ("session", Some("key"))
                | ("secret", Some("key"))
                | ("signing", Some("key"))
                | ("master", Some("key"))
                | ("auth", Some("key"))
                | ("api", Some("secret"))
                | ("client", Some("secret"))
        ) {
            return true;
        }
    }
    false
}

fn is_header_flag(arg: &str) -> bool {
    matches!(arg, "-H" | "--header" | "--headers")
}

fn redact_header_value(val: &str) -> Option<String> {
    let (name, _) = val.split_once(':')?;
    if is_sensitive_key(name.trim()) {
        Some(format!("{}: [REDACTED]", name.trim()))
    } else {
        None
    }
}

fn is_secret_delim(b: u8) -> bool {
    b.is_ascii_whitespace() || matches!(b, b'"' | b'\'' | b',' | b';' | b')' | b']' | b'}')
}

fn is_scheme_byte(b: u8) -> bool {
    b.is_ascii_alphanumeric() || matches!(b, b'+' | b'-' | b'.' | b'_')
}

fn find_scheme_start(s: &str, colon: usize) -> Option<usize> {
    let bytes = s.as_bytes();
    let mut start = colon;
    while start > 0 && is_scheme_byte(bytes[start - 1]) {
        start -= 1;
    }
    (start < colon && bytes[start].is_ascii_alphabetic()).then_some(start)
}

fn starts_with_bearer_ci(s: &str) -> Option<usize> {
    let bytes = s.as_bytes();
    if bytes.len() < 7 || !bytes[..6].eq_ignore_ascii_case(b"bearer") {
        return None;
    }
    if !matches!(bytes[6], b' ' | b'\t') {
        return None;
    }
    let mut ws_end = 6;
    while ws_end < bytes.len() && matches!(bytes[ws_end], b' ' | b'\t') {
        ws_end += 1;
    }
    (ws_end < bytes.len() && !is_secret_delim(bytes[ws_end])).then_some(ws_end)
}

/// 按标准 JSON 转义层级判断 `bs_run` 个前导反斜杠后的引号是否闭合 `open_bs` 层开引号：
/// - `0`（`"`）：偶数闭合（`bs_run % 2 == 0`）；
/// - `2^k - 1`（如 `1`=`\"`、`3`=`\\\"`）：模 `2 * (open_bs + 1)` 闭合（值内 `\\\"` 的 `3 % 4 != 1` 不提前截断）；
/// - 非 `2^k - 1`（如双反斜杠 `2`=`\\"`）：按 `next_power_of_two(open_bs + 1)` 步进闭合，保证值内转义不截断。
fn is_closing_quote(open_bs: usize, bs_run: usize) -> bool {
    if open_bs == 0 {
        return bs_run.is_multiple_of(2);
    }
    let base = open_bs.saturating_add(1);
    let step = if base.is_power_of_two() {
        base.checked_mul(2)
    } else {
        base.checked_next_power_of_two()
    };
    match step {
        Some(m) => bs_run >= open_bs && (bs_run - open_bs).is_multiple_of(m),
        None => bs_run == open_bs,
    }
}

fn scan_closing_quote(bytes: &[u8], open_pos: usize, open_bs: usize) -> Option<usize> {
    let mut bs_run = 0usize;
    let mut idx = open_pos + 1;
    while idx < bytes.len() {
        match bytes[idx] {
            b'\\' => bs_run += 1,
            b'"' => {
                if is_closing_quote(open_bs, bs_run) {
                    return Some(idx);
                }
                bs_run = 0;
            }
            _ => bs_run = 0,
        }
        idx += 1;
    }
    None
}

#[derive(Clone, Copy)]
struct CachedClose {
    open_bs: usize,
    from: usize,
    close: Option<usize>,
}

/// 固定栈槽惰性单调闭合游标：`O(1)` 额外堆内存，避免重复引号与未闭合字符串上的 Θ(N²) 回扫。
struct QuoteCursor {
    slots: [Option<CachedClose>; 5],
}

impl QuoteCursor {
    fn new() -> Self {
        Self { slots: [None; 5] }
    }

    fn next_close(&mut self, bytes: &[u8], open_pos: usize, open_bs: usize) -> Option<usize> {
        let slot_idx = open_bs.min(4);
        if let Some(c) = self.slots[slot_idx]
            && c.open_bs == open_bs
            && open_pos >= c.from
            && c.close.is_none_or(|close_pos| open_pos < close_pos)
        {
            return c.close;
        }
        let close = scan_closing_quote(bytes, open_pos, open_bs);
        self.slots[slot_idx] = Some(CachedClose {
            open_bs,
            from: open_pos,
            close,
        });
        close
    }
}

fn count_trailing_backslashes(bytes: &[u8], start: usize, end: usize) -> usize {
    let mut count = 0;
    let mut idx = end;
    while idx > start && bytes[idx - 1] == b'\\' {
        count += 1;
        idx -= 1;
    }
    count
}

/// 线性脱敏参数值中的内嵌 URL（`scheme://...`）、大小写不敏感 `Bearer <tok>` 及 JSON 凭据键
/// （支持多层转义键名与值内转义引号；`O(1)` 额外堆内存；敏感字符串值未闭合时 fail-closed 遮蔽至末尾）。
fn redact_embedded_secrets(input: &str) -> String {
    let bytes = input.as_bytes();
    let mut quotes = QuoteCursor::new();
    let mut out = String::with_capacity(input.len() + 16);
    let mut i = 0;
    let mut bs_run = 0usize;
    while i < bytes.len() {
        if bytes[i] == b'"'
            && let Some(key_end) = quotes.next_close(bytes, i, bs_run)
        {
            let key = input[i + 1..key_end].trim_end_matches('\\');
            let mut j = key_end + 1;
            while j < bytes.len() && bytes[j].is_ascii_whitespace() {
                j += 1;
            }
            if j < bytes.len() && bytes[j] == b':' {
                j += 1;
                while j < bytes.len() && bytes[j].is_ascii_whitespace() {
                    j += 1;
                }
                if is_sensitive_key(key) && j < bytes.len() {
                    let mut val_open = j;
                    while val_open < bytes.len() && bytes[val_open] == b'\\' {
                        val_open += 1;
                    }
                    if val_open < bytes.len() && bytes[val_open] == b'"' {
                        let val_open_bs = val_open - j;
                        let maybe_val_end = quotes.next_close(bytes, val_open, val_open_bs);
                        out.push_str(&input[i..=val_open]);
                        out.push_str("[REDACTED]");
                        if let Some(val_end) = maybe_val_end {
                            let keep = count_trailing_backslashes(bytes, val_open + 1, val_end)
                                .min(val_open_bs);
                            out.push_str(&input[val_end - keep..=val_end]);
                            i = val_end + 1;
                            bs_run = 0;
                            continue;
                        }
                        break;
                    } else if !matches!(bytes[j], b'{' | b'[' | b'}' | b']' | b',') {
                        let mut val_end = j;
                        while val_end < bytes.len() && !is_secret_delim(bytes[val_end]) {
                            val_end += 1;
                        }
                        if val_end > j {
                            out.push_str(&input[i..j]);
                            out.push_str("[REDACTED]");
                            bs_run = count_trailing_backslashes(bytes, j, val_end);
                            i = val_end;
                            continue;
                        }
                    }
                }
                // 确认为 JSON 键后再跳过键名，继续扫描值以脱敏嵌套对象或内嵌 URL。
                out.push_str(&input[i..=key_end]);
                i = key_end + 1;
                bs_run = 0;
                continue;
            }
        }
        if bytes[i] == b':'
            && input[i..].starts_with("://")
            && let Some(start) = find_scheme_start(input, i)
            && out.ends_with(&input[start..i])
        {
            out.truncate(out.len() - (i - start));
            let mut end = i + 3;
            while end < bytes.len() && !is_secret_delim(bytes[end]) {
                end += 1;
            }
            out.push_str(&redact_url_for_debug(&input[start..end]));
            bs_run = count_trailing_backslashes(bytes, start, end);
            i = end;
            continue;
        }
        let at_word_boundary = i == 0 || !bytes[i - 1].is_ascii_alphanumeric();
        if at_word_boundary && let Some(tok_start) = starts_with_bearer_ci(&input[i..]) {
            let abs_tok_start = i + tok_start;
            let mut tok_end = abs_tok_start;
            while tok_end < bytes.len() && !is_secret_delim(bytes[tok_end]) {
                tok_end += 1;
            }
            out.push_str(&input[i..abs_tok_start]);
            out.push_str("[REDACTED]");
            bs_run = count_trailing_backslashes(bytes, abs_tok_start, tok_end);
            i = tok_end;
            continue;
        }
        let Some(ch) = input[i..].chars().next() else {
            break;
        };
        if ch == '\\' {
            bs_run += 1;
        } else {
            bs_run = 0;
        }
        out.push(ch);
        i += ch.len_utf8();
    }
    out
}

fn is_standalone_url(s: &str) -> bool {
    leading_scheme_end(s).is_some()
        || starts_with_double_slash(s)
        || has_single_slash_scheme_userinfo(s)
}

fn redact_arg(arg: &str, prev_sensitive_flag: bool, prev_header_flag: bool) -> String {
    if prev_sensitive_flag {
        return "[REDACTED]".to_owned();
    }
    if prev_header_flag {
        return redact_header_value(arg).unwrap_or_else(|| redact_embedded_secrets(arg));
    }
    if let Some(attached) = arg.strip_prefix("-H")
        && !attached.is_empty()
        && !attached.starts_with('=')
    {
        let redacted =
            redact_header_value(attached).unwrap_or_else(|| redact_embedded_secrets(attached));
        return format!("-H{redacted}");
    }
    if is_standalone_url(arg) {
        return redact_url_for_debug(arg);
    }
    if let Some((key, val)) = arg.split_once('=')
        && !key.bytes().any(|b| b.is_ascii_whitespace())
        && !key.contains(['"', '{', '?', '#'])
        && !key.contains("://")
    {
        if is_header_flag(key) {
            let redacted = redact_header_value(val).unwrap_or_else(|| redact_embedded_secrets(val));
            return format!("{key}={redacted}");
        }
        if is_sensitive_key(key) {
            return format!("{key}=[REDACTED]");
        }
        if is_standalone_url(val) {
            return format!("{key}={}", redact_url_for_debug(val));
        }
        return format!("{key}={}", redact_embedded_secrets(val));
    }
    redact_embedded_secrets(arg)
}

struct RedactedArgs<'a>(&'a [String]);

impl fmt::Debug for RedactedArgs<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let mut list = f.debug_list();
        let mut prev_sensitive = false;
        let mut prev_header = false;
        for arg in self.0 {
            let shown = redact_arg(arg, prev_sensitive, prev_header);
            list.entry(&shown);
            if prev_sensitive || prev_header {
                prev_sensitive = false;
                prev_header = false;
            } else if !arg.contains(['=', ':']) && !arg.bytes().any(|b| b.is_ascii_whitespace()) {
                prev_header = is_header_flag(arg);
                prev_sensitive = !prev_header && arg.starts_with('-') && is_sensitive_key(arg);
            }
        }
        list.finish()
    }
}

impl fmt::Debug for ExternalMcpServer {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ExternalMcpServer")
            .field("name", &self.name)
            .field("command", &self.command)
            .field("args", &RedactedArgs(&self.args))
            .field("env", &RedactedEnv(&self.env))
            .finish()
    }
}

#[cfg(test)]
#[path = "redact_tests.rs"]
mod tests;
#[cfg(test)]
#[path = "redact_url_tests.rs"]
mod url_tests;
