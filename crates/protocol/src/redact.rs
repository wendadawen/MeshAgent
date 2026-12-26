//! 协议层含密模型与中继地址的零依赖 `fmt::Debug` 脱敏实现。

use std::fmt;

use crate::model::{ExternalMcpServer, HubSettings};
use crate::workspace::WebCdpNavAction;

/// 严格按 RFC 3986 判断字符串开头是否为合法 `scheme://`，返回 `://` 后的字节偏移。
/// 避免把无协议路径中的 `foo/https://` 或 userinfo 中的 `user:http://` 误判为协议头。
fn leading_scheme_end(s: &str) -> Option<usize> {
    let idx = s.find("://")?;
    let mut bytes = s[..idx].bytes();
    if !bytes.next()?.is_ascii_alphabetic() {
        return None;
    }
    if !bytes.all(|b| b.is_ascii_alphanumeric() || matches!(b, b'+' | b'-' | b'.')) {
        return None;
    }
    Some(idx + 3)
}

fn is_valid_port(port: &str) -> bool {
    !port.is_empty()
        && port.len() <= 5
        && port.bytes().all(|b| b.is_ascii_digit())
        && port.parse::<u16>().is_ok()
}

/// 判断不含 `@` 的主机片段是否像被 `/` 或 `\` 截断的 userinfo（如 `user:p`、`user:ht:`、`user:1234`）。
fn looks_like_truncated_userinfo(segment: &str) -> bool {
    let Some((host, port)) = segment.rsplit_once(':') else {
        return false;
    };
    if host.is_empty() {
        return true;
    }
    if let Some(ipv6) = host.strip_prefix('[').and_then(|s| s.strip_suffix(']')) {
        return ipv6.is_empty() || !is_valid_port(port);
    }
    if host.contains(':') || !is_valid_port(port) {
        return true;
    }
    // 无点号且非 `localhost` 的 `name:digits` 仍可能是数字密码（如 `user:1234/5678@host`）。
    !host.contains('.') && !host.eq_ignore_ascii_case("localhost")
}

/// 对一段处于 authority 起始位置的字符串做一次脱敏，返回尚未处理的剩余路径（`None` 表示已输出至末尾）。
fn redact_authority<'a>(input: &'a str, out: &mut String) -> Option<&'a str> {
    let auth_end = input.find(['/', '\\']).unwrap_or(input.len());
    let (authority, tail) = input.split_at(auth_end);

    if let Some((_, host_port)) = authority.rsplit_once('@') {
        if tail.contains('@')
            && looks_like_truncated_userinfo(host_port)
            && let Some(last_at) = input.rfind('@')
        {
            out.push_str("[REDACTED]@");
            out.push_str(&input[last_at + 1..]);
            return None;
        }
        out.push_str("[REDACTED]@");
        out.push_str(host_port);
        return Some(tail);
    }

    if tail.contains('@')
        && looks_like_truncated_userinfo(authority)
        && let Some(last_at) = input.rfind('@')
    {
        out.push_str("[REDACTED]@");
        out.push_str(&input[last_at + 1..]);
        return None;
    }

    out.push_str(authority);
    Some(tail)
}

/// 消耗前导连续 `/` 或 `\` 并返回剩余部分。
fn split_leading_slashes(s: &str) -> (&str, &str) {
    let end = s
        .bytes()
        .position(|b| b != b'/' && b != b'\\')
        .unwrap_or(s.len());
    s.split_at(end)
}

/// 判断是否以双斜杠（`//`、`\\`、`/\\`、`\\/`）开头。
fn starts_with_double_slash(s: &str) -> bool {
    let b = s.as_bytes();
    b.len() >= 2 && matches!(b[0], b'/' | b'\\') && matches!(b[1], b'/' | b'\\')
}

/// 零外部依赖脱敏 URL 供 `Debug` 输出：
/// - 遮蔽 authority（含协议相对 `//`、三斜杠 `wss:///`、密码含 `/` 或 `\` 或 `://`）中 `@` 前的 userinfo；
/// - 迭代脱敏路径中嵌套的 `://`、`//` 与 `user:pass@` 片段，保留普通 `@handle`；
/// - 将 `?` 后的查询串与 `#` 后的片段分别替换为 `?[REDACTED]` / `#[REDACTED]`。
pub(crate) fn redact_url_for_debug(raw: &str) -> String {
    let (before_hash, has_hash) = match raw.split_once('#') {
        Some((head, _)) => (head, true),
        None => (raw, false),
    };
    let (base, has_query) = match before_hash.split_once('?') {
        Some((head, _)) => (head, true),
        None => (before_hash, false),
    };

    let mut out = String::with_capacity(raw.len() + 24);
    let ws_end = base.len() - base.trim_start().len();
    let (leading_ws, trimmed) = base.split_at(ws_end);
    out.push_str(leading_ws);

    let (prefix, rest) = if let Some(idx) = leading_scheme_end(trimmed) {
        let (scheme, after) = trimmed.split_at(idx);
        out.push_str(scheme);
        split_leading_slashes(after)
    } else if starts_with_double_slash(trimmed) {
        split_leading_slashes(trimmed)
    } else {
        ("", trimmed)
    };
    out.push_str(prefix);

    if !rest.contains('@') {
        out.push_str(rest);
    } else if let Some(mut path) = redact_authority(rest, &mut out) {
        while !path.is_empty() {
            if !path.contains('@') {
                out.push_str(path);
                break;
            }
            if starts_with_double_slash(path) {
                let (slashes, inner) = split_leading_slashes(path);
                out.push_str(slashes);
                match redact_authority(inner, &mut out) {
                    Some(next) => path = next,
                    None => break,
                }
                continue;
            }
            let seg_end = path.find(['/', '\\']).unwrap_or(path.len());
            if seg_end == 0 {
                out.push_str(&path[..1]);
                path = &path[1..];
                continue;
            }
            let (seg, tail) = path.split_at(seg_end);
            if let Some((userinfo, host)) = seg.rsplit_once('@')
                && userinfo.contains(':')
            {
                out.push_str("[REDACTED]@");
                out.push_str(host);
            } else {
                out.push_str(seg);
            }
            path = tail;
        }
    }

    if has_query {
        out.push_str("?[REDACTED]");
    }
    if has_hash {
        out.push_str("#[REDACTED]");
    }
    out
}

impl fmt::Debug for WebCdpNavAction {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Goto { url } => {
                let url = redact_url_for_debug(url);
                f.debug_struct("Goto").field("url", &url).finish()
            }
            Self::Reload => f.write_str("Reload"),
            Self::Back => f.write_str("Back"),
            Self::Forward => f.write_str("Forward"),
        }
    }
}

impl fmt::Debug for HubSettings {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let relay_url = self.relay_url.as_deref().map(redact_url_for_debug);
        f.debug_struct("HubSettings")
            .field("name", &self.name)
            .field("idle_minutes", &self.idle_minutes)
            .field("delegated_models", &self.delegated_models)
            .field("relay_url", &relay_url)
            .field("auto_compact", &self.auto_compact)
            .field("browser_mcp_enabled", &self.browser_mcp_enabled)
            .field("model_prefs", &self.model_prefs)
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

impl fmt::Debug for ExternalMcpServer {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ExternalMcpServer")
            .field("name", &self.name)
            .field("command", &self.command)
            .field("args", &self.args)
            .field("env", &RedactedEnv(&self.env))
            .finish()
    }
}
