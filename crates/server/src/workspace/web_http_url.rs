//! 浏览器导航与请求改写 URL 安全校验：仅放行 `http://`、`https://`、`about:blank`，
//! 彻底禁绝 `file://` 等本地/脚本协议，并拦截云元数据地址与 Hub 内部调试回环端口。

use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};

use tokio_tungstenite::tungstenite::http::Uri;

use crate::workspace::traits::WorkspaceError;

pub(super) fn has_forbidden_ctrl_or_ws(s: &str) -> bool {
    s.bytes().any(|b| b <= 0x20 || b == 0x7f)
}

/// 按 WHATWG URL §3.5 规则解析十进制、八进制、十六进制与缩写形式 IPv4（含 `0x` -> `0`、`2852039166`、`0x7f.1`、`0177.0.0.1`）。
fn parse_whatwg_ipv4(host: &str) -> Option<Ipv4Addr> {
    if host.is_empty() {
        return None;
    }
    let parts: Vec<&str> = host.split('.').collect();
    if parts.is_empty() || parts.len() > 4 || parts.iter().any(|p| p.is_empty()) {
        return None;
    }
    let mut nums = Vec::with_capacity(parts.len());
    for part in &parts {
        let val = if let Some(hex) = part.strip_prefix("0x").or_else(|| part.strip_prefix("0X")) {
            if !hex.bytes().all(|b| b.is_ascii_hexdigit()) {
                return None;
            }
            let digits = hex.trim_start_matches('0');
            if digits.is_empty() {
                0
            } else {
                u64::from_str_radix(digits, 16).ok()?
            }
        } else if part.len() > 1 && part.starts_with('0') {
            if !part.bytes().all(|b| matches!(b, b'0'..=b'7')) {
                return None;
            }
            let digits = part.trim_start_matches('0');
            if digits.is_empty() {
                0
            } else {
                u64::from_str_radix(digits, 8).ok()?
            }
        } else {
            if !part.bytes().all(|b| b.is_ascii_digit()) {
                return None;
            }
            let digits = part.trim_start_matches('0');
            if digits.is_empty() {
                0
            } else {
                digits.parse::<u64>().ok()?
            }
        };
        nums.push(val);
    }
    let last = *nums.last()?;
    let leading = &nums[..nums.len() - 1];
    if leading.iter().any(|&n| n >= 256) {
        return None;
    }
    let max_last = 1u64 << (8 * (5 - nums.len()));
    if last >= max_last {
        return None;
    }
    let mut addr = last;
    for (idx, &octet) in leading.iter().enumerate() {
        addr |= octet << (8 * (3 - idx));
    }
    Some(Ipv4Addr::from(addr as u32))
}

fn is_ipv6_link_local(v6: Ipv6Addr) -> bool {
    (v6.segments()[0] & 0xffc0) == 0xfe80
}

fn check_ipv4_host(v4: Ipv4Addr) -> Result<bool, WorkspaceError> {
    // 阿里云实例元数据地址 100.100.100.200 与 RFC3927 链路本地 / 云元数据段 169.254.0.0/16。
    if v4.is_link_local() || v4 == Ipv4Addr::new(100, 100, 100, 200) {
        return Err(WorkspaceError::InvalidPath(
            "安全限制：禁止访问云元数据或链路本地地址".into(),
        ));
    }
    Ok(v4.is_loopback() || v4.is_unspecified())
}

/// 提取各类 IPv6 过渡/转换机制中内嵌的 IPv4 地址（IPv4-mapped/compatible、IPv4-translated、NAT64、6to4、Teredo）。
fn extract_embedded_ipv4(v6: Ipv6Addr) -> Option<Ipv4Addr> {
    if let Some(v4) = v6.to_ipv4_mapped().or_else(|| v6.to_ipv4()) {
        return Some(v4);
    }
    let s = v6.segments();
    // IPv4-translated: ::ffff:0:a.b.c.d
    if s[0] == 0 && s[1] == 0 && s[2] == 0 && s[3] == 0 && s[4] == 0xffff && s[5] == 0 {
        return Some(Ipv4Addr::from(((u32::from(s[6])) << 16) | u32::from(s[7])));
    }
    // NAT64 well-known (64:ff9b::/96) 与 local-use (64:ff9b:1::/48)
    if s[0] == 0x0064
        && s[1] == 0xff9b
        && ((s[2] == 0 && s[3] == 0 && s[4] == 0 && s[5] == 0) || s[2] == 0x0001)
    {
        return Some(Ipv4Addr::from(((u32::from(s[6])) << 16) | u32::from(s[7])));
    }
    // 6to4: 2002::/16 (bits 16..48)
    if s[0] == 0x2002 {
        return Some(Ipv4Addr::from(((u32::from(s[1])) << 16) | u32::from(s[2])));
    }
    // Teredo: 2001:0000::/32 (last 32 bits inverted)
    if s[0] == 0x2001 && s[1] == 0x0000 {
        return Some(Ipv4Addr::from(
            ((u32::from(!s[6])) << 16) | u32::from(!s[7]),
        ));
    }
    None
}

fn check_ipv6_host(v6: Ipv6Addr) -> Result<bool, WorkspaceError> {
    if is_ipv6_link_local(v6) {
        return Err(WorkspaceError::InvalidPath(
            "安全限制：禁止访问链路本地地址".into(),
        ));
    }
    // 拦截 AWS EC2 IPv6 实例元数据段（fd00:ec2::254）。
    let segs = v6.segments();
    if segs[0] == 0xfd00 && segs[1] == 0x0ec2 {
        return Err(WorkspaceError::InvalidPath(
            "安全限制：禁止访问云元数据地址".into(),
        ));
    }
    if v6.is_loopback() || v6.is_unspecified() {
        return Ok(true);
    }
    if let Some(v4) = extract_embedded_ipv4(v6) {
        return check_ipv4_host(v4);
    }
    Ok(false)
}

/// 识别常见回环/通配符 DNS 别名域名（`localtest.me`、`lvh.me`、`vcap.me` 及 `<ip>.nip.io`/`sslip.io`/`xip.io`）。
fn classify_dns_alias_loopback(bare: &str) -> Result<Option<bool>, WorkspaceError> {
    for alias in ["localtest.me", "lvh.me", "vcap.me"] {
        if bare == alias || bare.ends_with(&format!(".{alias}")) {
            return Ok(Some(true));
        }
    }
    for suffix in [".nip.io", ".sslip.io", ".xip.io"] {
        if let Some(prefix) = bare.strip_suffix(suffix) {
            if let Some(v4) = extract_wildcard_dns_ipv4(prefix) {
                return check_ipv4_host(v4).map(Some);
            }
            // 无法解析的通配符 DNS 子域保守按回环风险拦截元数据/内部端口。
            return Ok(Some(true));
        }
    }
    Ok(None)
}

fn extract_wildcard_dns_ipv4(prefix: &str) -> Option<Ipv4Addr> {
    let labels: Vec<&str> = prefix.split('.').collect();
    if labels.len() >= 4 {
        let tail = labels[labels.len() - 4..].join(".");
        if let Some(v4) = parse_whatwg_ipv4(&tail) {
            return Some(v4);
        }
    }
    let last = labels.last()?;
    if let Some(v4) = parse_whatwg_ipv4(last) {
        return Some(v4);
    }
    let dashed = last.replace('-', ".");
    if dashed != *last
        && let Some(v4) = parse_whatwg_ipv4(&dashed)
    {
        return Some(v4);
    }
    if last.len() == 8 && last.bytes().all(|b| b.is_ascii_hexdigit()) {
        return u32::from_str_radix(last, 16).ok().map(Ipv4Addr::from);
    }
    None
}

fn classify_host_loopback(raw_host: &str) -> Result<bool, WorkspaceError> {
    let unbracketed = raw_host
        .strip_prefix('[')
        .and_then(|s| s.strip_suffix(']'))
        .unwrap_or(raw_host);
    let no_zone = unbracketed.split('%').next().unwrap_or("");
    let bare = no_zone.trim_end_matches('.').to_ascii_lowercase();
    if bare.is_empty() {
        return Err(WorkspaceError::InvalidPath("导航地址缺少有效主机名".into()));
    }
    if bare == "metadata.google.internal" || bare.ends_with(".metadata.google.internal") {
        return Err(WorkspaceError::InvalidPath(
            "安全限制：禁止访问云元数据服务地址".into(),
        ));
    }
    if let Ok(ip) = bare.parse::<IpAddr>() {
        return match ip {
            IpAddr::V4(v4) => check_ipv4_host(v4),
            IpAddr::V6(v6) => check_ipv6_host(v6),
        };
    }
    if let Some(v4) = parse_whatwg_ipv4(&bare) {
        return check_ipv4_host(v4);
    }
    if let Some(is_loopback) = classify_dns_alias_loopback(&bare)? {
        return Ok(is_loopback);
    }
    Ok(bare == "localhost" || bare.ends_with(".localhost"))
}

pub(in crate::workspace) fn collect_blocked_ports(
    chrome: u16,
    proxy: u16,
    extra: &std::sync::Mutex<Vec<u16>>,
) -> Vec<u16> {
    let mut ports = vec![39771];
    for p in [chrome, proxy] {
        if p > 0 && !ports.contains(&p) {
            ports.push(p);
        }
    }
    let guard = crate::util::lock_unpoisoned(extra);
    for &p in guard.iter() {
        if p > 0 && !ports.contains(&p) {
            ports.push(p);
        }
    }
    ports
}

fn validate_uri_ssrf(uri: &Uri, blocked_loopback_ports: &[u16]) -> Result<(), WorkspaceError> {
    let raw_host = uri
        .host()
        .filter(|h| !h.is_empty())
        .ok_or_else(|| WorkspaceError::InvalidPath("导航地址缺少有效主机名".into()))?;
    let is_loopback = classify_host_loopback(raw_host)?;
    if is_loopback {
        let default_port = if uri
            .scheme_str()
            .is_some_and(|s| s.eq_ignore_ascii_case("https"))
        {
            443
        } else {
            80
        };
        let port = uri.port_u16().unwrap_or(default_port);
        if port != 0 && blocked_loopback_ports.contains(&port) {
            return Err(WorkspaceError::InvalidPath(
                "安全限制：禁止访问 Hub 内部调试端口".into(),
            ));
        }
    }
    Ok(())
}

/// 解析、规范化并校验浏览器导航/请求改写地址：
/// - 仅允许 `http://`、`https://`、`about:blank` 及裸域名/本机地址自动补全；
/// - 彻底禁止 `file://`、裸路径、脚本/内部协议；
/// - 拒绝云元数据（`169.254.0.0/16`、`fe80::/10`、`metadata.google.internal`）及内部回环调试端口。
pub(in crate::workspace) fn parse_cdp_navigate_url(
    raw: &str,
    blocked_loopback_ports: &[u16],
) -> Result<String, WorkspaceError> {
    let trimmed = raw.trim();
    if trimmed.is_empty()
        || trimmed.len() > 4096
        || has_forbidden_ctrl_or_ws(trimmed)
        || trimmed.starts_with('/')
        || trimmed.starts_with('\\')
    {
        return Err(WorkspaceError::InvalidPath("导航地址无效".into()));
    }
    if trimmed.eq_ignore_ascii_case("about:blank") {
        return Ok("about:blank".to_owned());
    }
    let before_delim = trimmed.split(['/', '?', '#']).next().unwrap_or("");
    let has_explicit_scheme = if let Some((scheme, rest)) = before_delim.split_once(':') {
        let valid_scheme = !scheme.is_empty()
            && scheme.as_bytes()[0].is_ascii_alphabetic()
            && scheme
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'+' | b'-' | b'.'));
        let is_port = !rest.is_empty()
            && rest.parse::<u16>().is_ok()
            && !matches!(
                scheme.to_ascii_lowercase().as_str(),
                "javascript" | "data" | "file" | "chrome" | "about" | "blob" | "vbscript"
            );
        valid_scheme && !is_port
    } else {
        false
    };
    if has_explicit_scheme {
        let uri = trimmed
            .parse::<Uri>()
            .map_err(|_| WorkspaceError::InvalidPath("导航地址格式无效".into()))?;
        let scheme = uri.scheme_str().unwrap_or("");
        if !scheme.eq_ignore_ascii_case("http") && !scheme.eq_ignore_ascii_case("https") {
            return Err(WorkspaceError::InvalidPath(
                "仅支持访问 http://、https:// 或 about:blank 网址".into(),
            ));
        }
        validate_uri_ssrf(&uri, blocked_loopback_ports)?;
        return Ok(trimmed.to_owned());
    }
    let probe = format!("https://{trimmed}");
    let uri = probe
        .parse::<Uri>()
        .map_err(|_| WorkspaceError::InvalidPath("导航地址格式无效".into()))?;
    let raw_host = uri
        .host()
        .filter(|h| !h.is_empty())
        .ok_or_else(|| WorkspaceError::InvalidPath("导航地址缺少有效主机名".into()))?;
    let is_loopback = classify_host_loopback(raw_host)?;
    let normalized = if is_loopback {
        format!("http://{trimmed}")
    } else {
        probe
    };
    let final_uri = normalized
        .parse::<Uri>()
        .map_err(|_| WorkspaceError::InvalidPath("导航地址格式无效".into()))?;
    validate_uri_ssrf(&final_uri, blocked_loopback_ports)?;
    Ok(normalized)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn allows_http_https_about_blank_and_user_loopback_ports() {
        let blocked = [9222, 41234];
        assert_eq!(
            parse_cdp_navigate_url("github.com/example", &blocked).ok(),
            Some("https://github.com/example".to_owned())
        );
        assert_eq!(
            parse_cdp_navigate_url("localhost:5173", &blocked).ok(),
            Some("http://localhost:5173".to_owned())
        );
        assert_eq!(
            parse_cdp_navigate_url("http://127.0.0.1:3000/app", &blocked).ok(),
            Some("http://127.0.0.1:3000/app".to_owned())
        );
        assert_eq!(
            parse_cdp_navigate_url("http://[::1]:5173/", &blocked).ok(),
            Some("http://[::1]:5173/".to_owned())
        );
        assert_eq!(
            parse_cdp_navigate_url("localhost.attacker.com/login", &blocked).ok(),
            Some("https://localhost.attacker.com/login".to_owned())
        );
        assert_eq!(
            parse_cdp_navigate_url("example.com/?next=https://foo.test", &blocked).ok(),
            Some("https://example.com/?next=https://foo.test".to_owned())
        );
        assert_eq!(
            parse_cdp_navigate_url("about:blank", &blocked).ok(),
            Some("about:blank".to_owned())
        );
    }

    #[test]
    fn rejects_file_protocol_and_local_paths_unconditionally() {
        for bad in [
            "file:///Users/alice/demo.html",
            "FILE:///etc/passwd",
            "file://localhost/Users/alice/demo.html",
            "file:///C|/Windows/win.ini",
            "file:///C:/Windows/win.ini",
            "file://evil.example/share/a.html",
            "file://",
            "/Users/alice/demo.html",
            "//evil.example/share/a.html",
            r"\\server\share\a.html",
            r"C:\Users\alice\a.html",
            "javascript:alert(1)",
            "javascript:123",
            "data:text/html,<h1>hi</h1>",
            "chrome://settings",
            "blob:https://example.com/1",
        ] {
            assert!(
                parse_cdp_navigate_url(bad, &[9222]).is_err(),
                "必须拒绝 {bad}"
            );
        }
    }

    #[test]
    fn rejects_cloud_metadata_and_internal_loopback_ports() {
        let blocked = [9222, 41234];
        for bad in [
            "http://169.254.169.254/latest/meta-data/",
            "https://169.254.0.1/",
            "169.254.169.254/latest/meta-data/",
            "http://2852039166/latest/meta-data/",
            "http://0xa9fea9fe/latest/meta-data/",
            "http://0251.0376.0251.0376/latest/meta-data/",
            "http://[::ffff:169.254.169.254]/latest/meta-data/",
            "http://[fe80::1]/",
            "http://[fe80::1%25en0]/",
            "http://[febf::1]/",
            "http://[fd00:ec2::254]/latest/meta-data/",
            "http://[FD00:EC2::0254]/",
            "http://[fd00:ec2::254%25eth0]/",
            "http://metadata.google.internal/computeMetadata/v1/",
            "http://metadata.google.internal./computeMetadata/v1/",
            "http://sub.metadata.google.internal/",
            "http://good.com@169.254.169.254/",
            "http://127.0.0.1:9222/json/list",
            "http://localhost:9222/json/close/t1",
            "http://foo.localhost:9222/json/list",
            "http://[::1]:9222/json/list",
            "http://[::ffff:127.0.0.1]:9222/json/list",
            "http://0.0.0.0:9222/json/list",
            "http://127.1:9222/json/list",
            "http://2130706433:9222/json/list",
            "http://0x7f000001:9222/json/list",
            "http://0177.0.0.1:9222/json/list",
            "http://0x:9222/json/list",
            "http://0X:9222/json/list",
            "http://0x7f.0x.0x.1:9222/json/list",
            "http://169.254.0x.1/latest/meta-data/",
            "http://100.100.100.200/latest/meta-data/",
            "http://[::ffff:0:127.0.0.1]:9222/json/list",
            "http://[::ffff:0:169.254.169.254]/latest/meta-data/",
            "http://[64:ff9b::127.0.0.1]:9222/json/list",
            "http://[64:ff9b::169.254.169.254]/latest/meta-data/",
            "http://[64:ff9b:1::169.254.169.254]/latest/meta-data/",
            "http://[2002:7f00:0001::]:9222/json/list",
            "http://[2002:a9fe:a9fe::]/latest/meta-data/",
            "http://[2001:0000:4136:e378:8000:63bf:5601:5601]/latest/meta-data/",
            "http://[2001:0000::80ff:fffe]:9222/json/list",
            "http://127.0.0.1.nip.io:9222/json/list",
            "http://127-0-0-1.nip.io:9222/json/list",
            "http://localtest.me:9222/json/list",
            "http://169.254.169.254.nip.io/latest/meta-data/",
            "http://user@127.0.0.1:41234/tok/json/list",
            "localhost:41234/tok/json/list",
        ] {
            assert!(
                parse_cdp_navigate_url(bad, &blocked).is_err(),
                "SSRF 必须拦截 {bad}"
            );
        }
    }

    #[test]
    fn v50_946_collect_blocked_ports_deduplicates_dynamic_ports() {
        let extra = std::sync::Mutex::new(vec![0, 41001, 41002, 41001, 39771]);
        let ports = collect_blocked_ports(9222, 41234, &extra);
        assert_eq!(ports, vec![39771, 9222, 41234, 41001, 41002]);
    }
}
