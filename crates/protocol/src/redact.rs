//! 协议层含密模型与中继地址的零依赖 `fmt::Debug` 脱敏实现。

use std::fmt;

use crate::model::{ExternalMcpServer, HubSettings};
use crate::workspace::{CdpTargetInfo, WebCdpNavAction};

/// 识别字符串开头的协议头（允许自定义下划线 scheme 如 `my_scheme://`，也兼容畸形单斜杠 `https:/` 与 `\`），
/// 返回协议分隔符后的字节偏移。拒绝含 `:` / `/` / `\` / `@` 的前缀，避免把路径或 userinfo 误判为协议头。
fn leading_scheme_end(s: &str) -> Option<usize> {
    let colon = s.find(':')?;
    let mut bytes = s[..colon].bytes();
    if !bytes.next()?.is_ascii_alphabetic() {
        return None;
    }
    if !bytes.all(|b| b.is_ascii_alphanumeric() || matches!(b, b'+' | b'-' | b'.' | b'_')) {
        return None;
    }
    let after = &s[colon + 1..];
    if after.starts_with('/') || after.starts_with('\\') {
        Some(colon + 1)
    } else {
        None
    }
}

fn is_valid_port(port: &str) -> bool {
    !port.is_empty()
        && port.len() <= 5
        && port.bytes().all(|b| b.is_ascii_digit())
        && port.parse::<u16>().is_ok()
}

/// 判断不含 `@` 的主机名是否形如带点域名、`localhost` 或 `[ipv6]`。
fn is_dotted_localhost_or_ipv6(host: &str) -> bool {
    if let Some(ipv6) = host.strip_prefix('[').and_then(|s| s.strip_suffix(']')) {
        return !ipv6.is_empty();
    }
    host.contains('.') || host.eq_ignore_ascii_case("localhost")
}

/// 判断不含 `@` 的主机片段是否像标准 `host` 或 `host:port`（含点域名、`localhost` 或 `[ipv6]`）。
fn is_standard_host_port(segment: &str) -> bool {
    if segment.is_empty() {
        return false;
    }
    if let Some(ipv6) = segment.strip_prefix('[').and_then(|s| s.strip_suffix(']')) {
        return !ipv6.is_empty();
    }
    if let Some((host, port)) = segment.rsplit_once(':') {
        if let Some(ipv6) = host.strip_prefix('[').and_then(|s| s.strip_suffix(']')) {
            return !ipv6.is_empty() && is_valid_port(port);
        }
        return !host.is_empty()
            && !host.contains(':')
            && is_valid_port(port)
            && is_dotted_localhost_or_ipv6(host);
    }
    is_dotted_localhost_or_ipv6(segment)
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

/// 判断 `@` 后方片段是否像主机名（而非 `@1.2.3` 这类纯版本号或空串）。
fn looks_like_host_after_at(after: &str) -> bool {
    if after.is_empty() {
        return false;
    }
    let bytes = after.as_bytes();
    if bytes[0] == b'[' {
        return after.contains(']');
    }
    after.bytes().any(|b| b.is_ascii_alphabetic())
}

/// 判断 `tail` 是否紧跟单斜杠即出现 `{nonempty}@{host}`（如 `/secret@relay.example.com/ws`），
/// 排除 `/@alice` 路径句柄与 `/users/alice@example.com` 多段路径。
fn tail_starts_with_userinfo_at(tail: &str) -> bool {
    let bytes = tail.as_bytes();
    if bytes.is_empty() || !matches!(bytes[0], b'/' | b'\\') {
        return false;
    }
    if bytes.len() >= 2 && matches!(bytes[1], b'/' | b'\\') {
        return false;
    }
    let inner = &tail[1..];
    let seg_end = inner.find(['/', '\\']).unwrap_or(inner.len());
    let seg = &inner[..seg_end];
    if let Some((before, after)) = seg.rsplit_once('@') {
        !before.is_empty() && looks_like_host_after_at(after)
    } else {
        false
    }
}

/// 预计算 `s` 中最后一个**非路径句柄** `@` 的字节偏移，单次 `O(N)`。
/// 跳过 `wss://myhub:39780/ws/@alice` 这类路径句柄，但保留 `wss://user:pass/@relay.example.com/ws`
/// （首段为被截断的 userinfo 且紧跟 `/@host`）的 `@`。
fn last_non_handle_at(s: &str) -> Option<usize> {
    let first_slash = s.find(['/', '\\']);
    let bytes = s.as_bytes();
    for (idx, &b) in bytes.iter().enumerate().rev() {
        if b != b'@' {
            continue;
        }
        let preceded_by_slash = idx > 0 && matches!(bytes[idx - 1], b'/' | b'\\');
        if !preceded_by_slash {
            return Some(idx);
        }
        if first_slash == Some(idx - 1)
            && looks_like_truncated_userinfo(&s[..idx - 1])
            && looks_like_host_after_at(&s[idx + 1..])
        {
            return Some(idx);
        }
    }
    None
}

/// 判定 `rest` 的首个 `/` 或 `\` 之前是否存在包含未编码 `?` 或 `#` 的 userinfo（如 `user:p?ss@host`），
/// 若存在则直接返回对应 `@` 字节偏移以便整段脱敏。
fn unencoded_qh_userinfo_at(rest: &str) -> Option<usize> {
    let first_slash = rest.find(['/', '\\']).unwrap_or(rest.len());
    let first_seg = &rest[..first_slash];
    let last_at = first_seg.rfind('@')?;
    if last_at == 0 {
        return None;
    }
    let before_at = &first_seg[..last_at];
    let qh = before_at.find(['?', '#'])?;
    let before_qh = &before_at[..qh];
    if !is_standard_host_port(before_qh) {
        Some(last_at)
    } else {
        None
    }
}

/// 判断是否需要继续把 `tail` 中直到 `last_at` 的内容并入 userinfo 脱敏。
fn should_swallow_tail_as_userinfo(
    authority: &str,
    host_after_at: Option<&str>,
    tail: &str,
    tail_has_non_handle_at: bool,
) -> bool {
    if !tail_has_non_handle_at {
        return false;
    }
    let is_backslash_tail = tail.starts_with('\\');
    let first_seg_at = tail_starts_with_userinfo_at(tail);
    let candidate = host_after_at.unwrap_or(authority);

    if host_after_at.is_some() {
        // authority 已含 `@`（如 `user@p@ss/word@relay.example.com/ws`）：
        // 若 `@` 后中段像被截断的凭据、反斜杠路径或首段紧跟 `part@host` 且中段不是标准主机，则继续吞至末个 `@`。
        if looks_like_truncated_userinfo(candidate) {
            return first_seg_at || !tail_is_multi_seg_path(tail);
        }
        if first_seg_at && (is_backslash_tail || !is_standard_host_port(candidate)) {
            return true;
        }
        return false;
    }

    // authority 不含 `@`：
    if is_backslash_tail {
        return true;
    }
    if looks_like_truncated_userinfo(candidate) {
        // 短内网主机 `myhost:8080/users/alice@example.com`：合法端口 + 多段路径时不误脱敏；
        // `user:1234/5678@relay.example.com` 或无效端口 `user:p/ass@relay.example.com` 则脱敏。
        let has_valid_port_short_host = candidate
            .rsplit_once(':')
            .is_some_and(|(h, p)| !h.is_empty() && !h.contains(':') && is_valid_port(p));
        if has_valid_port_short_host {
            return first_seg_at;
        }
        return true;
    }
    // `alice.smith:1234/secret@relay.example.com/ws` 或 `user/pass@relay.example.com/ws`
    if first_seg_at {
        if candidate.contains(':') {
            return true;
        }
        if !is_dotted_localhost_or_ipv6(candidate) {
            return true;
        }
    }
    false
}

/// 判断 `tail` 在首个斜杠之后是否还包含至少一个斜杠，且首个 `@` 不在第一段。
fn tail_is_multi_seg_path(tail: &str) -> bool {
    let inner = match tail.as_bytes().first() {
        Some(b'/' | b'\\') => &tail[1..],
        _ => return false,
    };
    let seg_end = inner.find(['/', '\\']).unwrap_or(inner.len());
    !inner[..seg_end].contains('@') && seg_end < inner.len()
}

/// 对一段处于 authority 起始位置的字符串做一次 `O(1)` 检查 + 单次推进脱敏。
/// `base_offset` 为 `input` 相对 `last_at_global` 所在基串的起始字节偏移。
/// 返回尚未处理的剩余 `(tail, next_offset)`（`None` 表示已输出至末尾）。
fn redact_authority<'a>(
    input: &'a str,
    base_offset: usize,
    last_at_global: Option<usize>,
    out: &mut String,
) -> Option<(&'a str, usize)> {
    let auth_end = input.find(['/', '\\']).unwrap_or(input.len());
    let (authority, tail) = input.split_at(auth_end);
    let tail_offset = base_offset + auth_end;
    let tail_last_at = last_at_global.filter(|&pos| pos >= tail_offset);

    if let Some((_, host_port)) = authority.rsplit_once('@') {
        if let Some(last_at) = tail_last_at
            && should_swallow_tail_as_userinfo(authority, Some(host_port), tail, true)
        {
            out.push_str("[REDACTED]@");
            out.push_str(&input[last_at - base_offset + 1..]);
            return None;
        }
        out.push_str("[REDACTED]@");
        out.push_str(host_port);
        return Some((tail, tail_offset));
    }

    if let Some(last_at) = tail_last_at
        && should_swallow_tail_as_userinfo(authority, None, tail, true)
    {
        out.push_str("[REDACTED]@");
        out.push_str(&input[last_at - base_offset + 1..]);
        return None;
    }

    out.push_str(authority);
    Some((tail, tail_offset))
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

/// 脱敏已剥离 query/hash 的路径尾部（严格 `O(N)`）。
fn redact_path_tail(mut path: &str, mut offset: usize, last_at: Option<usize>, out: &mut String) {
    while !path.is_empty() {
        let Some(target_at) = last_at.filter(|&pos| pos >= offset) else {
            out.push_str(path);
            break;
        };
        if starts_with_double_slash(path) {
            let (slashes, inner) = split_leading_slashes(path);
            out.push_str(slashes);
            match redact_authority(inner, offset + slashes.len(), last_at, out) {
                Some((next, next_offset)) => {
                    path = next;
                    offset = next_offset;
                }
                None => break,
            }
            continue;
        }
        let seg_end = path.find(['/', '\\']).unwrap_or(path.len());
        if seg_end == 0 {
            out.push_str(&path[..1]);
            path = &path[1..];
            offset += 1;
            continue;
        }
        let (seg, tail) = path.split_at(seg_end);
        let tail_offset = offset + seg_end;
        if let Some((userinfo, host)) = seg.rsplit_once('@')
            && userinfo.contains(':')
        {
            out.push_str("[REDACTED]@");
            out.push_str(host);
        } else if !seg.contains('@')
            && target_at >= tail_offset
            && looks_like_truncated_userinfo(seg)
            && tail_starts_with_userinfo_at(tail)
        {
            // 路径内嵌套含 `/` 的 userinfo（如 `.../user:p/ass@evil.com/ws`）
            let rel_at = target_at - offset;
            let next_at = if let Some(after_slash) = tail.get(1..) {
                after_slash
                    .find('@')
                    .map(|p| seg_end + 1 + p)
                    .unwrap_or(rel_at)
            } else {
                rel_at
            };
            out.push_str("[REDACTED]@");
            let remain = &path[next_at + 1..];
            out.push_str(remain);
            break;
        } else {
            out.push_str(seg);
        }
        path = tail;
        offset = tail_offset;
    }
}

/// 零外部依赖脱敏 URL 供 `Debug` 输出（严格线性 `O(N)`）：
/// - 遮蔽 authority（含协议相对 `//`、单斜杠 `https:/`、三斜杠 `wss:///`、密码含 `/`、`\`、`@`、`?`、`#`、`://`）中 `@` 前的 userinfo；
/// - 迭代脱敏路径中嵌套的 `://`、`//`、`user:pass@` 与 `user:p/ass@` 片段，保留普通 `@handle`、短内网主机与含下划线 scheme；
/// - 将 `?` 后的查询串与 `#` 后的片段分别替换为 `?[REDACTED]` / `#[REDACTED]`。
pub(crate) fn redact_url_for_debug(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len() + 24);
    let ws_end = raw.len() - raw.trim_start().len();
    let (leading_ws, trimmed) = raw.split_at(ws_end);
    out.push_str(leading_ws);

    let (prefix, after_prefix) = if let Some(idx) = leading_scheme_end(trimmed) {
        let (scheme, after) = trimmed.split_at(idx);
        out.push_str(scheme);
        split_leading_slashes(after)
    } else if starts_with_double_slash(trimmed) {
        split_leading_slashes(trimmed)
    } else {
        ("", trimmed)
    };
    out.push_str(prefix);

    // 若 authority 中出现未编码 `?`/`#` 且后接 `@`（如 `wss://user:p?ss@relay/ws`），先遮蔽整段 userinfo 再脱敏剩余 query/hash。
    let rest_raw = if let Some(at_pos) = unencoded_qh_userinfo_at(after_prefix) {
        out.push_str("[REDACTED]@");
        &after_prefix[at_pos + 1..]
    } else {
        after_prefix
    };

    let (before_hash, has_hash) = match rest_raw.split_once('#') {
        Some((head, _)) => (head, true),
        None => (rest_raw, false),
    };
    let (base, has_query) = match before_hash.split_once('?') {
        Some((head, _)) => (head, true),
        None => (before_hash, false),
    };

    let last_at = last_non_handle_at(base);
    if last_at.is_none() {
        out.push_str(base);
    } else if let Some((path, offset)) = redact_authority(base, 0, last_at, &mut out) {
        redact_path_tail(path, offset, last_at, &mut out);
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

impl fmt::Debug for CdpTargetInfo {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let url = redact_url_for_debug(&self.url);
        let ws_url = redact_url_for_debug(&self.ws_url);
        f.debug_struct("CdpTargetInfo")
            .field("id", &self.id)
            .field("title", &self.title)
            .field("url", &url)
            .field("ws_url", &ws_url)
            .finish()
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

fn is_sensitive_key(raw_key: &str) -> bool {
    let trimmed = raw_key.trim_start_matches('-').to_ascii_lowercase();
    let parts: Vec<&str> = trimmed
        .split(['-', '_', '.'])
        .filter(|p| !p.is_empty())
        .collect();
    for (idx, &part) in parts.iter().enumerate() {
        let prev = idx.checked_sub(1).map(|i| parts[i]);
        let next = parts.get(idx + 1).copied();
        if matches!(
            part,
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
            (part, next),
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
    matches!(arg, "-H" | "--header")
}

fn redact_header_value(val: &str) -> Option<String> {
    let (name, _) = val.split_once(':')?;
    if is_sensitive_key(name.trim()) {
        Some(format!("{}: [REDACTED]", name.trim()))
    } else {
        None
    }
}

fn redact_arg(arg: &str, prev_sensitive_flag: bool, prev_header_flag: bool) -> String {
    if prev_sensitive_flag {
        return "[REDACTED]".to_owned();
    }
    if prev_header_flag && let Some(redacted) = redact_header_value(arg) {
        return redacted;
    }
    if leading_scheme_end(arg).is_some() || starts_with_double_slash(arg) {
        return redact_url_for_debug(arg);
    }
    if let Some((key, val)) = arg.split_once('=') {
        if is_header_flag(key)
            && let Some(redacted) = redact_header_value(val)
        {
            return format!("{key}={redacted}");
        }
        if is_sensitive_key(key) {
            return format!("{key}=[REDACTED]");
        }
        if leading_scheme_end(val).is_some() || starts_with_double_slash(val) {
            return format!("{key}={}", redact_url_for_debug(val));
        }
        return arg.to_owned();
    }
    arg.to_owned()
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
            } else if !arg.contains('=') {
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
