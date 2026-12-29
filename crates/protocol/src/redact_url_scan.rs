//! `redact_url` 扫描与主机校验辅助：百分号编码检测、IPv4/IPv6 主机口径、`last_non_handle_at` 与 `unencoded_qh_userinfo_at`。

use core::net::{Ipv4Addr, Ipv6Addr};

/// 常见明确 URL 协议头：仅在这些协议下允许单斜杠畸形写法 `https:/user:pass@host` 保留协议前缀。
pub(super) fn is_known_url_scheme(scheme: &str) -> bool {
    matches!(
        scheme.to_ascii_lowercase().as_str(),
        "ws" | "wss" | "http" | "https" | "ftp" | "ftps" | "socks" | "socks4" | "socks5"
    )
}

pub(crate) fn starts_with_double_slash(s: &str) -> bool {
    let b = s.as_bytes();
    b.len() >= 2 && matches!(b[0], b'/' | b'\\') && matches!(b[1], b'/' | b'\\')
}

fn decode_delim_hex(hi: u8, lo: u8) -> Option<u8> {
    let pair = [hi.to_ascii_lowercase(), lo.to_ascii_lowercase()];
    match &pair {
        b"3a" => Some(b':'),
        b"2f" => Some(b'/'),
        b"40" => Some(b'@'),
        b"5c" => Some(b'\\'),
        b"3f" => Some(b'?'),
        b"23" => Some(b'#'),
        _ => None,
    }
}

/// 仅扫描原始 `?`/`#` 之前的 `base` 段：
/// - 含 `%40` 或 `@` 搭配 `%3A`/`%2F`/`%5C`，或外层 `scheme://` 之后含 `%3A%2F%2F` 时解码全部 6 类分隔符；
/// - 仅含 `%3F`/`%23` 时只解码 `%3F`/`%23`（绝不破坏正常路径里的 `%2F`/`%20`）。
pub(super) fn decode_url_base_if_needed(base: &str) -> Option<(String, bool, bool)> {
    let bytes = base.as_bytes();
    let mut has_raw_at = false;
    let mut has_enc_at = false;
    let mut has_enc_sep = false;
    let mut has_enc_qh = false;
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'@' {
            has_raw_at = true;
        } else if bytes[i] == b'%'
            && i + 2 < bytes.len()
            && let Some(ch) = decode_delim_hex(bytes[i + 1], bytes[i + 2])
        {
            match ch {
                b'@' => has_enc_at = true,
                b'?' | b'#' => has_enc_qh = true,
                _ => has_enc_sep = true,
            }
            i += 3;
            continue;
        }
        i += 1;
    }
    let has_enc_cred = has_enc_at || (has_raw_at && has_enc_sep);
    if !has_enc_cred && !has_enc_qh {
        return None;
    }
    let has_nested_enc_scheme = has_nested_encoded_scheme(base);
    let decode_all = has_enc_cred || has_nested_enc_scheme;
    let mut out = String::with_capacity(base.len());
    let mut pos = 0;
    while pos < bytes.len() {
        if bytes[pos] == b'%'
            && pos + 2 < bytes.len()
            && let Some(ch) = decode_delim_hex(bytes[pos + 1], bytes[pos + 2])
            && (decode_all || matches!(ch, b'?' | b'#'))
        {
            out.push(ch as char);
            pos += 3;
            continue;
        }
        let Some(ch) = base[pos..].chars().next() else {
            break;
        };
        out.push(ch);
        pos += ch.len_utf8();
    }
    Some((out, has_nested_enc_scheme, has_enc_qh))
}

/// 跳过外层 `scheme://` 后检测是否出现编码嵌套协议 `%3A%2F%2F`（不区分大小写）。
fn has_nested_encoded_scheme(base: &str) -> bool {
    let tail = match leading_scheme_end(base) {
        Some(idx) => {
            let after = &base[idx..];
            let end = after
                .bytes()
                .position(|b| !matches!(b, b'/' | b'\\'))
                .unwrap_or(after.len());
            &after[end..]
        }
        None => base,
    };
    let bytes = tail.as_bytes();
    if bytes.len() < 9 {
        return false;
    }
    bytes
        .windows(9)
        .any(|w| w.eq_ignore_ascii_case(b"%3a%2f%2f"))
}

fn has_single_slash_at_host(after: &str) -> bool {
    last_non_handle_at(after).is_some()
        || after
            .find('@')
            .is_some_and(|pos| looks_like_host_after_at(&after[pos + 1..]))
}

pub(crate) fn leading_scheme_end(s: &str) -> Option<usize> {
    let colon = s.find(':')?;
    let scheme = &s[..colon];
    let mut bytes = scheme.bytes();
    if !bytes.next()?.is_ascii_alphabetic() {
        return None;
    }
    if !bytes.all(|b| b.is_ascii_alphanumeric() || matches!(b, b'+' | b'-' | b'.' | b'_')) {
        return None;
    }
    let after = &s[colon + 1..];
    if !after.starts_with('/') && !after.starts_with('\\') {
        return None;
    }
    if !starts_with_double_slash(after)
        && !is_known_url_scheme(scheme)
        && has_single_slash_at_host(after)
    {
        return None;
    }
    Some(colon + 1)
}

pub(crate) fn has_single_slash_scheme_userinfo(s: &str) -> bool {
    let Some(colon) = s.find(':') else {
        return false;
    };
    let scheme = &s[..colon];
    let mut bytes = scheme.bytes();
    if !bytes.next().is_some_and(|b| b.is_ascii_alphabetic()) {
        return false;
    }
    if !bytes.all(|b| b.is_ascii_alphanumeric() || matches!(b, b'+' | b'-' | b'.' | b'_')) {
        return false;
    }
    let after = &s[colon + 1..];
    (after.starts_with('/') || after.starts_with('\\'))
        && !starts_with_double_slash(after)
        && !is_known_url_scheme(scheme)
        && has_single_slash_at_host(after)
}

fn is_valid_port(port: &str) -> bool {
    !port.is_empty()
        && port.len() <= 5
        && port.bytes().all(|b| b.is_ascii_digit())
        && port.parse::<u16>().is_ok()
}

fn is_valid_ipv6_bracketed(s: &str) -> bool {
    s.strip_prefix('[')
        .and_then(|rest| rest.strip_suffix(']'))
        .is_some_and(|inner| inner.parse::<Ipv6Addr>().is_ok())
}

fn has_non_ipv6_colon(auth_host: &str) -> bool {
    if let Some(rest) = auth_host.strip_prefix('[') {
        let Some((v6, after)) = rest.split_once(']') else {
            return true;
        };
        if v6.parse::<Ipv6Addr>().is_err() {
            return true;
        }
        return !after.is_empty() && !after.strip_prefix(':').is_some_and(is_valid_port);
    }
    auth_host.contains(':')
}

pub(super) fn is_dotted_localhost_or_ipv6(host: &str) -> bool {
    if host.starts_with('[') {
        return is_valid_ipv6_bracketed(host);
    }
    if host.eq_ignore_ascii_case("localhost") {
        return true;
    }
    if !host.contains('.') {
        return false;
    }
    if host.bytes().all(|b| b.is_ascii_digit() || b == b'.') {
        return host.parse::<Ipv4Addr>().is_ok();
    }
    true
}

pub(super) fn is_standard_host_port(segment: &str) -> bool {
    if segment.is_empty() {
        return false;
    }
    if segment.starts_with('[') {
        if is_valid_ipv6_bracketed(segment) {
            return true;
        }
        return segment
            .rsplit_once(':')
            .is_some_and(|(host, port)| is_valid_ipv6_bracketed(host) && is_valid_port(port));
    }
    if let Some((host, port)) = segment.rsplit_once(':') {
        return !host.is_empty()
            && !host.contains(':')
            && is_valid_port(port)
            && is_dotted_localhost_or_ipv6(host);
    }
    is_dotted_localhost_or_ipv6(segment)
}

pub(super) fn is_standard_host_or_ipv4_prefix(after: &str) -> bool {
    let seg_end = after.find(['/', '\\', '?', '#']).unwrap_or(after.len());
    is_standard_host_port(&after[..seg_end])
}

pub(super) fn has_valid_port_short_host(segment: &str) -> bool {
    segment
        .rsplit_once(':')
        .is_some_and(|(h, p)| !h.is_empty() && !h.contains(':') && is_valid_port(p))
}

pub(super) fn looks_like_truncated_userinfo(segment: &str) -> bool {
    if is_valid_ipv6_bracketed(segment) {
        return false;
    }
    let Some((host, port)) = segment.rsplit_once(':') else {
        return false;
    };
    if host.is_empty() {
        return true;
    }
    if host.starts_with('[') {
        return !is_valid_ipv6_bracketed(host) || !is_valid_port(port);
    }
    if host.contains(':') || !is_valid_port(port) {
        return true;
    }
    !host.contains('.') && !host.eq_ignore_ascii_case("localhost")
}

/// 判断 `@` 后方片段是否像主机名（与 `is_standard_host_port` 同口径校验 `[ipv6]` 及可选 `:port`，支持 IPv4，拒绝 `[]`/`]junk`/`@1.2.3`）。
pub(super) fn looks_like_host_after_at(after: &str) -> bool {
    let seg_end = after.find(['/', '\\', '?', '#']).unwrap_or(after.len());
    let host_port = &after[..seg_end];
    if host_port.is_empty() {
        return false;
    }
    if host_port.starts_with('[') {
        return is_standard_host_port(host_port);
    }
    let host = match host_port.rsplit_once(':') {
        Some((h, port)) if is_valid_port(port) => h,
        _ => host_port,
    };
    host.parse::<Ipv4Addr>().is_ok() || host.bytes().any(|b| b.is_ascii_alphabetic())
}

/// 单遍线性追踪前序多段截断 userinfo（含 `user:1234`、`///`、`\` 与 `wss://user/pass/@evil.com`），
/// 跳过 `/@alice` 单标签路径句柄，返回最后一个非句柄 `@` 的字节偏移。
pub(super) fn last_non_handle_at(s: &str) -> Option<usize> {
    let mut last = None;
    let mut seen_truncated_userinfo = false;
    let mut seg_idx = 0usize;
    let mut pos = 0usize;
    let bytes = s.as_bytes();
    while pos < bytes.len() {
        while pos < bytes.len() && matches!(bytes[pos], b'/' | b'\\') {
            pos += 1;
        }
        if pos >= bytes.len() {
            break;
        }
        let seg_start = pos;
        while pos < bytes.len() && !matches!(bytes[pos], b'/' | b'\\') {
            pos += 1;
        }
        let seg = &s[seg_start..pos];
        let preceded_by_slash = seg_start > 0 && matches!(bytes[seg_start - 1], b'/' | b'\\');
        if let Some(rel_at) = seg.rfind('@') {
            let at_pos = seg_start + rel_at;
            if rel_at > 0
                || !preceded_by_slash
                || (seen_truncated_userinfo && is_standard_host_or_ipv4_prefix(&s[at_pos + 1..]))
            {
                last = Some(at_pos);
            }
        }
        if looks_like_truncated_userinfo(seg)
            || (seg_idx == 0
                && !seg.contains('@')
                && !is_dotted_localhost_or_ipv6(seg)
                && !has_valid_port_short_host(seg))
        {
            seen_truncated_userinfo = true;
        }
        seg_idx += 1;
    }
    last
}

fn is_query_kv_prefix(after_q: &str) -> bool {
    let up_to_delim = after_q
        .find(['#', '@'])
        .map_or(after_q, |pos| &after_q[..pos]);
    up_to_delim
        .split_once('=')
        .is_some_and(|(k, _)| !k.is_empty() && !k.contains('?'))
}

/// 判定 `rest` 中未编码 `?`/`#` 后是否仍存在归属 userinfo 的 `@`：
/// 正常 `host[:port]/path#section@top`（含 `[ipv6]`）与 `host/path?debug#section@top` 返回 `None` 交由 `#`/`?` 脱敏，不倒吞域名；
/// 遇 `@1.2.3`/`@[]` 等非主机标记时跳过 `/` 或 `\` 继续向后扫描。
pub(super) fn unencoded_qh_userinfo_at(rest: &str) -> Option<usize> {
    let qh = rest.find(['?', '#'])?;
    let before_qh = &rest[..qh];
    let after_qh = &rest[qh + 1..];
    let rel_first_at = after_qh.find('@')?;
    let first_at = qh + 1 + rel_first_at;
    let is_hash = rest.as_bytes()[qh] == b'#';
    let has_slash = before_qh.contains(['/', '\\']);
    let auth_part = before_qh.split(['/', '\\']).next().unwrap_or(before_qh);
    let auth_host = auth_part.rsplit_once('@').map_or(auth_part, |(_, h)| h);
    let auth_safe_hash = auth_part.contains('@')
        || (has_slash
            && (!has_non_ipv6_colon(auth_host)
                || !is_standard_host_or_ipv4_prefix(&rest[first_at + 1..])));
    let hash_before_at = after_qh.find('#').is_some_and(|h| h < rel_first_at);
    let keep_normal_hash = is_hash && is_standard_host_port(auth_host) && auth_safe_hash;
    let keep_normal_query = !is_hash
        && is_standard_host_port(auth_host)
        && (is_query_kv_prefix(after_qh) || (hash_before_at && auth_safe_hash));
    if keep_normal_query || keep_normal_hash {
        return None;
    }
    let mut cur_at = first_at;
    loop {
        let after_cur = &rest[cur_at + 1..];
        let seg_len = after_cur
            .find(['/', '\\', '?', '#'])
            .unwrap_or(after_cur.len());
        let seg_after = &after_cur[..seg_len];
        if let Some(rel) = seg_after.rfind('@') {
            cur_at += 1 + rel;
            continue;
        }
        let delim_pos = cur_at + 1 + seg_len;
        if delim_pos < rest.len() {
            let delim = rest.as_bytes()[delim_pos];
            let after_delim = &rest[delim_pos + 1..];
            if matches!(delim, b'?' | b'#') {
                let keep_standard_query = delim == b'?'
                    && is_query_kv_prefix(after_delim)
                    && is_standard_host_port(seg_after);
                if !keep_standard_query && let Some(next_rel) = after_delim.find('@') {
                    cur_at = delim_pos + 1 + next_rel;
                    continue;
                }
            } else if !looks_like_host_after_at(seg_after)
                && let Some(next_rel) = after_delim.find('@')
            {
                cur_at = delim_pos + 1 + next_rel;
                continue;
            }
        }
        break;
    }
    Some(cur_at)
}
