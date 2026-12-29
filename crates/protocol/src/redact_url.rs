//! 零外部依赖 URL `Debug` 脱敏（严格线性 `O(N)`）。

#[path = "redact_url_scan.rs"]
mod scan;

use scan::{
    decode_url_base_if_needed, has_valid_port_short_host, is_dotted_localhost_or_ipv6,
    is_known_url_scheme, is_standard_host_or_ipv4_prefix, is_standard_host_port,
    last_non_handle_at, looks_like_host_after_at, looks_like_truncated_userinfo,
    unencoded_qh_userinfo_at,
};
pub(super) use scan::{
    has_single_slash_scheme_userinfo, leading_scheme_end, starts_with_double_slash,
};

/// 判断 `tail` 是否紧跟单斜杠即出现 `{nonempty}@{host}`，或在上一段为截断 userinfo 时紧跟 `/@<standard_host_or_ipv4>`；
/// 排除 `/@alice` 单标签路径句柄与 `/users/alice@example.com` 多段路径。
fn tail_starts_with_userinfo_at(tail: &str, prev_is_truncated_userinfo: bool) -> bool {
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
        if !before.is_empty() {
            return looks_like_host_after_at(after);
        }
        return prev_is_truncated_userinfo && is_standard_host_or_ipv4_prefix(after);
    }
    false
}

/// 在 `tail` 内定位首个 `/@<standard_host_or_ipv4>` 凭据 `@` 偏移（跳过 `/@alice` 单标签句柄）。
fn find_slash_at_standard_host(tail: &str) -> Option<usize> {
    let bytes = tail.as_bytes();
    let mut i = 1;
    while i < bytes.len() {
        if bytes[i] == b'@'
            && matches!(bytes[i - 1], b'/' | b'\\')
            && is_standard_host_or_ipv4_prefix(&tail[i + 1..])
        {
            return Some(i);
        }
        i += 1;
    }
    None
}

/// 从 `tail` 中线性定位首个含合法主机的 `@` 所在段的末个 `@`；
/// 遇到 `@1.2.3`/`@123` 等非主机标记时跳过并继续扫后续段（严格 `O(N)`）。
fn find_nested_userinfo_at(tail: &str) -> Option<usize> {
    let mut cursor = 0;
    while cursor < tail.len() {
        let rel = tail[cursor..].find('@')?;
        let first_at = cursor + rel;
        let seg_end = tail[first_at..]
            .find(['/', '\\'])
            .map_or(tail.len(), |end| first_at + end);
        let last_in_seg = first_at + tail[first_at..seg_end].rfind('@')?;
        let after = &tail[last_in_seg + 1..];
        let preceded_by_slash =
            last_in_seg > 0 && matches!(tail.as_bytes()[last_in_seg - 1], b'/' | b'\\');
        let host_ok = if preceded_by_slash {
            is_standard_host_or_ipv4_prefix(after)
        } else {
            looks_like_host_after_at(after)
        };
        if host_ok {
            return Some(last_in_seg);
        }
        cursor = seg_end;
    }
    None
}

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
    let candidate = host_after_at.unwrap_or(authority);
    let cand_truncated = looks_like_truncated_userinfo(candidate);
    let first_seg_at = tail_starts_with_userinfo_at(tail, cand_truncated);

    if host_after_at.is_some() {
        if cand_truncated {
            return first_seg_at || !tail_is_multi_seg_path(tail);
        }
        return first_seg_at && (is_backslash_tail || !is_standard_host_port(candidate));
    }

    if is_backslash_tail {
        return true;
    }
    if cand_truncated {
        return if has_valid_port_short_host(candidate) {
            first_seg_at
        } else {
            true
        };
    }
    first_seg_at && (candidate.contains(':') || !is_dotted_localhost_or_ipv6(candidate))
}

fn tail_is_multi_seg_path(tail: &str) -> bool {
    let inner = match tail.as_bytes().first() {
        Some(b'/' | b'\\') => &tail[1..],
        _ => return false,
    };
    let seg_end = inner.find(['/', '\\']).unwrap_or(inner.len());
    !inner[..seg_end].contains('@') && seg_end < inner.len()
}

fn redact_authority<'a>(
    input: &'a str,
    base_offset: usize,
    last_at_global: Option<usize>,
    slash_at_exhausted: &mut bool,
    nested_exhausted: &mut bool,
    out: &mut String,
) -> Option<(&'a str, usize)> {
    let auth_end = input.find(['/', '\\']).unwrap_or(input.len());
    let (authority, tail) = input.split_at(auth_end);
    let tail_offset = base_offset + auth_end;
    let tail_last_at = last_at_global.filter(|&pos| pos >= tail_offset);

    if let Some((_, host_port)) = authority.rsplit_once('@') {
        if let Some(last_at) = tail_last_at {
            if !looks_like_host_after_at(host_port) && !*nested_exhausted {
                match find_nested_userinfo_at(tail) {
                    Some(rel) => {
                        out.push_str("[REDACTED]@");
                        return Some((&tail[rel + 1..], tail_offset + rel + 1));
                    }
                    None => *nested_exhausted = true,
                }
            }
            if should_swallow_tail_as_userinfo(authority, Some(host_port), tail, true) {
                out.push_str("[REDACTED]@");
                out.push_str(&input[last_at - base_offset + 1..]);
                return None;
            }
        }
        out.push_str("[REDACTED]@");
        out.push_str(host_port);
        return Some((tail, tail_offset));
    }

    if let Some(last_at) = tail_last_at {
        if should_swallow_tail_as_userinfo(authority, None, tail, true) {
            out.push_str("[REDACTED]@");
            out.push_str(&input[last_at - base_offset + 1..]);
            return None;
        }
        // 处理 `wss://user:1234/secret/@evil.com/ws` 与 `wss://user/pass/@evil.com/ws` 多段 `/@host`。
        let auth_maybe_userinfo = looks_like_truncated_userinfo(authority)
            || (!authority.contains('.') && !is_dotted_localhost_or_ipv6(authority));
        if auth_maybe_userinfo && !*slash_at_exhausted {
            match find_slash_at_standard_host(tail) {
                Some(rel) => {
                    out.push_str("[REDACTED]@");
                    return Some((&tail[rel + 1..], tail_offset + rel + 1));
                }
                None => *slash_at_exhausted = true,
            }
        }
    }

    out.push_str(authority);
    Some((tail, tail_offset))
}

fn split_leading_slashes(s: &str) -> (&str, &str) {
    let end = s
        .bytes()
        .position(|b| b != b'/' && b != b'\\')
        .unwrap_or(s.len());
    s.split_at(end)
}

/// 脱敏已剥离 query/hash 的路径尾部（严格 `O(N)`，遇多处嵌套凭据与 `@1.2.3` 非主机标记持续推进游标）。
fn redact_path_tail(
    mut path: &str,
    mut offset: usize,
    last_at: Option<usize>,
    slash_at_exhausted: &mut bool,
    nested_exhausted: &mut bool,
    out: &mut String,
) {
    while !path.is_empty() {
        let Some(target_at) = last_at.filter(|&pos| pos >= offset) else {
            out.push_str(path);
            break;
        };
        if starts_with_double_slash(path) {
            let (slashes, inner) = split_leading_slashes(path);
            out.push_str(slashes);
            match redact_authority(
                inner,
                offset + slashes.len(),
                last_at,
                slash_at_exhausted,
                nested_exhausted,
                out,
            ) {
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
            if !looks_like_host_after_at(host) && target_at >= tail_offset && !*nested_exhausted {
                match find_nested_userinfo_at(tail) {
                    Some(rel) => {
                        out.push_str("[REDACTED]@");
                        path = &tail[rel + 1..];
                        offset = tail_offset + rel + 1;
                        continue;
                    }
                    None => *nested_exhausted = true,
                }
            }
            out.push_str("[REDACTED]@");
            out.push_str(host);
        } else if !seg.contains('@')
            && target_at >= tail_offset
            && looks_like_truncated_userinfo(seg)
        {
            let matched_at = if tail_starts_with_userinfo_at(tail, true) {
                tail.get(1..).and_then(|after_slash| {
                    let first_seg_len = after_slash.find(['/', '\\']).unwrap_or(after_slash.len());
                    after_slash[..first_seg_len]
                        .rfind('@')
                        .map(|p| seg_end + 1 + p)
                })
            } else if has_valid_port_short_host(seg) {
                if !*slash_at_exhausted {
                    match find_slash_at_standard_host(tail) {
                        Some(rel) => Some(seg_end + rel),
                        None => {
                            *slash_at_exhausted = true;
                            None
                        }
                    }
                } else {
                    None
                }
            } else if !(starts_with_double_slash(tail)
                && seg.strip_suffix(':').is_some_and(is_known_url_scheme))
                && !*nested_exhausted
            {
                match find_nested_userinfo_at(tail) {
                    Some(rel) => Some(seg_end + rel),
                    None => {
                        *nested_exhausted = true;
                        None
                    }
                }
            } else {
                None
            };
            if let Some(next_at) = matched_at {
                out.push_str("[REDACTED]@");
                path = &path[next_at + 1..];
                offset += next_at + 1;
                continue;
            }
            out.push_str(seg);
        } else {
            out.push_str(seg);
        }
        path = tail;
        offset = tail_offset;
    }
}

fn redact_url_inner(raw: &str) -> String {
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
    let mut slash_at_exhausted = false;
    let mut nested_exhausted = false;
    if last_at.is_none() {
        out.push_str(base);
    } else if let Some((path, offset)) = redact_authority(
        base,
        0,
        last_at,
        &mut slash_at_exhausted,
        &mut nested_exhausted,
        &mut out,
    ) {
        redact_path_tail(
            path,
            offset,
            last_at,
            &mut slash_at_exhausted,
            &mut nested_exhausted,
            &mut out,
        );
    }

    if has_query {
        out.push_str("?[REDACTED]");
    }
    if has_hash {
        out.push_str("#[REDACTED]");
    }
    out
}

/// 零外部依赖脱敏 URL 供 `Debug` 输出（严格线性 `O(N)`）：
/// - 仅在原始 `?`/`#` 之前的 `base` 段存在编码凭据或编码嵌套 `scheme%3A%2F%2F...%3F/%23` 时解码脱敏，不破坏无关 `%2F`/`%40`；
/// - 遮蔽 authority 与路径内嵌套凭据（含 IPv4、`/@host`、多段截断 userinfo、`@1.2.3` 非主机跳过），保留 `@handle` 与正常 `#fragment@top`。
pub(crate) fn redact_url_for_debug(raw: &str) -> String {
    let qh_pos = raw.find(['?', '#']).unwrap_or(raw.len());
    let (base_raw, raw_tail) = raw.split_at(qh_pos);
    if let Some((decoded_base, has_nested_enc_scheme, has_enc_qh)) =
        decode_url_base_if_needed(base_raw)
    {
        let mut redacted = redact_url_inner(&decoded_base);
        let hit_cred = redacted.contains("[REDACTED]@");
        let hit_enc_qh =
            has_enc_qh && (redacted.contains("?[REDACTED]") || redacted.contains("#[REDACTED]"));
        if hit_cred || hit_enc_qh || (has_nested_enc_scheme && redacted != decoded_base) {
            if let Some(ch) = raw_tail.chars().next() {
                if ch == '?'
                    && !redacted.contains("?[REDACTED]")
                    && !redacted.contains("#[REDACTED]")
                {
                    redacted.push_str("?[REDACTED]");
                } else if ch == '#' && !redacted.contains("#[REDACTED]") {
                    redacted.push_str("#[REDACTED]");
                }
            }
            return redacted;
        }
    }
    redact_url_inner(raw)
}
