//! 更新镜像前缀、GitHub 发布地址路径安全校验与 `NO_PROXY` / 系统代理环境变量解析。

use std::net::Ipv4Addr;

use url::{Host, Url};

/// 允许重写加速与重定向的 GitHub 官方主机白名单。
const GITHUB_HOSTS: &[&str] = &[
    "github.com",
    "objects.githubusercontent.com",
    "release-assets.githubusercontent.com",
    "uploads.github.com",
    "raw.githubusercontent.com",
];

/// 自定义镜像前缀最大长度上限（防止无界配置膨胀写入 `updater.json`）。
const MAX_MIRROR_URL_LEN: usize = 512;

/// 百分号多层嵌套解码最大轮次。
const MAX_PERCENT_DECODE_PASSES: usize = 8;

/// 规范化自定义镜像前缀：仅接受干净、公网可达且无路径穿越/控制字符的 HTTPS 前缀（无账号、查询串与片段）。
pub(crate) fn normalize_mirror_prefix(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed.len() > MAX_MIRROR_URL_LEN || has_unsafe_path_str(trimmed) {
        return None;
    }
    let parsed = Url::parse(trimmed).ok()?;
    if parsed.scheme() != "https"
        || parsed.port() == Some(0)
        || is_forbidden_mirror_host(parsed.host())
    {
        return None;
    }
    if !parsed.username().is_empty()
        || parsed.password().is_some()
        || parsed.query().is_some()
        || parsed.fragment().is_some()
        || has_unsafe_path_str(parsed.as_str())
    {
        return None;
    }
    if let Some(segs) = parsed.path_segments() {
        let parts: Vec<&str> = segs.collect();
        for (idx, seg) in parts.iter().enumerate() {
            let is_trailing_empty = seg.is_empty() && idx + 1 == parts.len();
            if !is_trailing_empty && has_unsafe_release_segment(seg) {
                return None;
            }
        }
    }
    let base = parsed.as_str().trim_end_matches('/');
    Some(format!("{base}/"))
}

fn is_forbidden_ipv4(ip: Ipv4Addr) -> bool {
    let octets = ip.octets();
    let is_cgnat = octets[0] == 100 && (64..=127).contains(&octets[1]);
    ip.is_loopback()
        || ip.is_unspecified()
        || ip.is_link_local()
        || ip.is_private()
        || ip.is_broadcast()
        || ip.is_multicast()
        || is_cgnat
}

fn is_forbidden_mirror_host(host: Option<Host<&str>>) -> bool {
    match host {
        None => true,
        Some(Host::Ipv4(ip)) => is_forbidden_ipv4(ip),
        Some(Host::Ipv6(ip)) => {
            if ip.to_ipv4_mapped().is_some_and(is_forbidden_ipv4)
                || ip.to_ipv4().is_some_and(is_forbidden_ipv4)
            {
                return true;
            }
            ip.is_loopback()
                || ip.is_unspecified()
                || ip.is_unicast_link_local()
                || ip.is_unique_local()
                || ip.is_multicast()
        }
        Some(Host::Domain(domain)) => {
            let d = domain.trim_end_matches('.').to_ascii_lowercase();
            d.is_empty()
                || d == "localhost"
                || d.ends_with(".localhost")
                || d == "metadata"
                || d == "metadata.google.internal"
        }
    }
}

/// 判断主机是否属于受信任的 GitHub 官方主机白名单。
pub(crate) fn is_github_host(host: &str) -> bool {
    GITHUB_HOSTS.iter().any(|g| g.eq_ignore_ascii_case(host))
}

/// 判断地址是否为可安全重写加速镜像的 GitHub 官方 HTTPS 地址（禁非默认端口与内嵌凭据）。
pub(crate) fn is_mirrorable_github_url(url: &Url) -> bool {
    url.scheme() == "https"
        && url.port().is_none()
        && url.username().is_empty()
        && url.password().is_none()
        && url.host_str().is_some_and(is_github_host)
}

/// 严格校验 GitHub 官方 `https://github.com` 链接：禁非默认端口、内嵌凭据、查询串、片段与降级协议。
pub(crate) fn is_clean_github_url(url: &Url) -> bool {
    url.scheme() == "https"
        && url.port().is_none()
        && url.username().is_empty()
        && url.password().is_none()
        && url.query().is_none()
        && url.fragment().is_none()
        && url
            .host_str()
            .is_some_and(|h| h.eq_ignore_ascii_case("github.com"))
}

fn hex_val(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

/// 单层百分号解码：无有效 `%XX` 序列时返回 `Ok(None)`；解码结果含非法/超长 UTF-8 时返回 `Err(())`。
fn decode_percent_once(input: &str) -> Result<Option<String>, ()> {
    let bytes = input.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    let mut changed = false;
    while i < bytes.len() {
        if bytes[i] == b'%'
            && i + 2 < bytes.len()
            && let (Some(hi), Some(lo)) = (hex_val(bytes[i + 1]), hex_val(bytes[i + 2]))
        {
            out.push((hi << 4) | lo);
            i += 3;
            changed = true;
        } else {
            out.push(bytes[i]);
            i += 1;
        }
    }
    if !changed {
        return Ok(None);
    }
    String::from_utf8(out).map(Some).map_err(|_| ())
}

fn is_bidi_or_control(c: char) -> bool {
    c.is_control()
        || matches!(
            c,
            '\u{061c}' | '\u{200e}' | '\u{200f}' | '\u{202a}'..='\u{202e}' | '\u{2066}'..='\u{2069}'
        )
}

fn contains_unsafe_path_token(raw: &str) -> bool {
    if raw
        .chars()
        .any(|c| is_bidi_or_control(c) || matches!(c, '\\' | '?' | '#'))
    {
        return true;
    }
    let lower = raw.to_ascii_lowercase();
    for pat in [
        "%2e%2e",
        "%2e.",
        ".%2e",
        "%2f",
        "%5c",
        "%00",
        "%0d",
        "%0a",
        "%7f",
        "%3f",
        "%23",
        "%c0%",
        "%c1%",
        "%e0%80",
        "%e2%80%ae",
    ] {
        if lower.contains(pat) {
            return true;
        }
    }
    false
}

/// 拒绝路径穿越、空字节、控制/BiDi 字符、编码分隔符/查询锚点、非法超长 UTF-8 及多重百分号嵌套伪装。
pub(crate) fn has_unsafe_path_str(raw: &str) -> bool {
    if contains_unsafe_path_token(raw) {
        return true;
    }
    let mut cur = raw.to_owned();
    for _ in 0..MAX_PERCENT_DECODE_PASSES {
        match decode_percent_once(&cur) {
            Err(()) => return true,
            Ok(None) => return false,
            Ok(Some(next)) => {
                if contains_unsafe_path_token(&next) {
                    return true;
                }
                cur = next;
            }
        }
    }
    // 超过解码轮次上限仍可继续展开或解码失败，视为恶意嵌套编码。
    !matches!(decode_percent_once(&cur), Ok(None))
}

fn is_windows_reserved_name(seg: &str) -> bool {
    let stem = seg
        .split('.')
        .next()
        .unwrap_or(seg)
        .trim_end_matches(' ')
        .to_ascii_uppercase();
    matches!(
        stem.as_str(),
        "CON"
            | "PRN"
            | "AUX"
            | "NUL"
            | "COM1"
            | "COM2"
            | "COM3"
            | "COM4"
            | "COM5"
            | "COM6"
            | "COM7"
            | "COM8"
            | "COM9"
            | "LPT1"
            | "LPT2"
            | "LPT3"
            | "LPT4"
            | "LPT5"
            | "LPT6"
            | "LPT7"
            | "LPT8"
            | "LPT9"
    )
}

fn is_unsafe_decoded_segment(seg: &str) -> bool {
    seg.is_empty()
        || seg == "."
        || seg == ".."
        || seg.ends_with('.')
        || seg.ends_with(' ')
        || seg.contains('/')
        || contains_unsafe_path_token(seg)
        || is_windows_reserved_name(seg)
}

fn has_unsafe_release_segment(seg: &str) -> bool {
    if is_unsafe_decoded_segment(seg) {
        return true;
    }
    let mut cur = seg.to_owned();
    for _ in 0..MAX_PERCENT_DECODE_PASSES {
        match decode_percent_once(&cur) {
            Err(()) => return true,
            Ok(None) => return false,
            Ok(Some(next)) => {
                if is_unsafe_decoded_segment(&next) {
                    return true;
                }
                cur = next;
            }
        }
    }
    !matches!(decode_percent_once(&cur), Ok(None))
}

pub(crate) fn has_unsafe_release_path(url: &Url) -> bool {
    has_unsafe_path_str(url.as_str())
        || url
            .path_segments()
            .is_none_or(|mut segs| segs.any(has_unsafe_release_segment))
}

/// 按 ASCII 大小写不敏感匹配前缀（用于 GitHub `owner/repo` 路径段），返回原始切片剩余部分。
fn strip_prefix_ignore_ascii_case<'a>(input: &'a str, prefix: &str) -> Option<&'a str> {
    let head = input.get(..prefix.len())?;
    head.eq_ignore_ascii_case(prefix)
        .then_some(&input[prefix.len()..])
}

/// 统一校验 `https://github.com/{repo}/releases/...` 下载路径（`owner/repo` 按 GitHub 规则大小写不敏感，可选放行 `latest/download/`）。
pub(crate) fn is_allowed_repo_release_url(repo: &str, url: &Url, allow_latest: bool) -> bool {
    if repo.is_empty() || !is_clean_github_url(url) || has_unsafe_release_path(url) {
        return false;
    }
    let repo_prefix = format!("/{repo}/");
    let Some(after_repo) = strip_prefix_ignore_ascii_case(url.path(), &repo_prefix) else {
        return false;
    };
    if let Some(rest) = after_repo.strip_prefix("releases/download/") {
        // 严格限定 `<tag>/<asset>` 两段，拦截 `v1/%2e%2e/a` 被 Url::parse 折叠后的单段残留。
        return rest.split('/').count() == 2 && !rest.ends_with('/');
    }
    if allow_latest && let Some(rest) = after_repo.strip_prefix("releases/latest/download/") {
        return rest.split('/').count() == 1 && !rest.is_empty();
    }
    false
}

/// 从 GitHub Releases 更新端点提取 `owner/repo` 仓库名，严格限定 `/releases/download/<tag>/<asset>` 或 `/releases/latest/download/<asset>` 路径形状。
pub(crate) fn github_repo_from_endpoint(endpoint: &Url) -> Option<String> {
    if !is_clean_github_url(endpoint) || has_unsafe_release_path(endpoint) {
        return None;
    }
    let parts: Vec<&str> = endpoint.path_segments()?.collect();
    match parts.as_slice() {
        [owner, repo, "releases", "latest", "download", asset]
            if !owner.is_empty() && !repo.is_empty() && !asset.is_empty() =>
        {
            Some(format!("{owner}/{repo}"))
        }
        [owner, repo, "releases", "download", tag, asset]
            if !owner.is_empty() && !repo.is_empty() && !tag.is_empty() && !asset.is_empty() =>
        {
            Some(format!("{owner}/{repo}"))
        }
        _ => None,
    }
}

fn split_no_proxy_entry(entry: &str) -> (&str, Option<u16>) {
    if let Some(rest) = entry.strip_prefix('[')
        && let Some((host, tail)) = rest.split_once(']')
    {
        let port = tail.strip_prefix(':').and_then(|p| p.parse::<u16>().ok());
        if tail.is_empty() || port.is_some() {
            return (host, port);
        }
        return ("", None);
    }
    if entry.matches(':').count() == 1
        && let Some((host, port_str)) = entry.rsplit_once(':')
    {
        if let Ok(port) = port_str.parse::<u16>() {
            return (host, Some(port));
        }
        return ("", None);
    }
    (entry, None)
}

/// 判断 `NO_PROXY` 列表是否匹配给定目标主机与端口（支持 `*`、域名、`.域名`、`*.域名`、`host:port` 与 `[ipv6]:port`）。
pub(crate) fn no_proxy_matches(no_proxy_raw: &str, target_host: &str, target_port: u16) -> bool {
    let host_lower = target_host.trim_end_matches('.').to_ascii_lowercase();
    for raw_item in no_proxy_raw.split(',') {
        let item = raw_item.trim();
        if item.is_empty() {
            continue;
        }
        if item == "*" {
            return true;
        }
        let (entry_host, entry_port) = split_no_proxy_entry(item);
        if entry_host.is_empty() {
            continue;
        }
        if let Some(port) = entry_port
            && port != target_port
        {
            continue;
        }
        let pat = entry_host
            .trim_start_matches("*.")
            .trim_start_matches('.')
            .trim_end_matches('.')
            .to_ascii_lowercase();
        if !pat.is_empty() && (host_lower == pat || host_lower.ends_with(&format!(".{pat}"))) {
            return true;
        }
    }
    false
}

/// 按优先级解析系统代理候选（仅接受非 `:0` 端口的 `http` / `https` 代理；首个非空候选协议不受支持或非法时直接返回 `None`，避免静默降级至 `HTTP_PROXY`）。
pub(crate) fn resolve_system_proxy(
    no_proxy_raw: Option<&str>,
    candidates: &[Option<&str>],
) -> Option<Url> {
    if no_proxy_raw.is_some_and(|raw| no_proxy_matches(raw, "github.com", 443)) {
        return None;
    }
    for candidate in candidates {
        let Some(raw) = candidate else {
            continue;
        };
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            continue;
        }
        let with_scheme = if trimmed.contains("://") {
            trimmed.to_owned()
        } else {
            format!("http://{trimmed}")
        };
        let Ok(url) = Url::parse(&with_scheme) else {
            tracing::debug!(proxy = %trimmed, "系统代理地址解析失败，停止回落至低优先级代理");
            return None;
        };
        if !matches!(url.scheme(), "http" | "https")
            || url.port() == Some(0)
            || url.host_str().is_none_or(|h| h.is_empty())
        {
            tracing::debug!(scheme = %url.scheme(), "系统代理协议不受支持或端口无效，拒绝降级至低优先级代理");
            return None;
        }
        return Some(url);
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn normalizes_valid_https_mirror_and_rejects_invalid() {
        assert_eq!(
            normalize_mirror_prefix(" https://mirror.example.com "),
            Some("https://mirror.example.com/".into())
        );
        assert_eq!(normalize_mirror_prefix("http://insecure.example.com"), None);
        assert_eq!(normalize_mirror_prefix("https://user:pw@example.com"), None);
        assert_eq!(normalize_mirror_prefix("https://example.com?a=1"), None);
        assert_eq!(
            normalize_mirror_prefix("https://mirror.example.com:0/"),
            None
        );
        assert_eq!(
            normalize_mirror_prefix("https://mirror.example.com:0/prefix"),
            None
        );
        assert_eq!(
            normalize_mirror_prefix("https://mirror.example.com:8443"),
            Some("https://mirror.example.com:8443/".into())
        );
        // V50-190 & V50-657：拒绝路径穿越、双层编码、控制字符、回环/内网/云元数据/IPv6 映射及超长 URL。
        let huge_url = format!("https://mirror.example.com/{}", "a".repeat(256 * 1024));
        for rejected in [
            "https://mirror.example.com/%2e%2e/",
            "https://mirror.example.com/%252e%252e/",
            "https://mirror.example.com/a%252fb/",
            "https://mirror.example.com/a%255cb/",
            "https://mirror.example.com/a%0d%0ab/",
            "https://mirror.example.com/a%00b/",
            "https://mirror.example.com/a%3fb/",
            "https://mirror.example.com/a%23b/",
            "https://mirror.example.com/a%7fb/",
            "https://mirror.example.com/a%e2%80%aeb/",
            "https://mirror.example.com/a%c0%afb/",
            "https://mirror.example.com/a//b/",
            "https://mirror.example.com/CON/",
            "https://mirror.example.com/foo./",
            "https://127.0.0.1/",
            "https://localhost/",
            "https://sub.localhost/",
            "https://[::1]/",
            "https://2130706433/",
            "https://0x7f000001/",
            "https://0.0.0.0/",
            "https://[::]/",
            "https://[::ffff:127.0.0.1]/",
            "https://[::127.0.0.1]/",
            "https://[::ffff:169.254.169.254]/",
            "https://169.254.169.254/",
            "https://metadata.google.internal/",
            "https://10.0.0.1/",
            "https://192.168.1.1/",
            "https://100.100.100.200/",
            "https://[fe80::1]/",
            "https://[fc00::1]/",
            huge_url.as_str(),
        ] {
            assert_eq!(
                normalize_mirror_prefix(rejected),
                None,
                "必须拒绝不安全镜像前缀: {}",
                &rejected[..rejected.len().min(120)]
            );
        }
    }

    #[test]
    fn system_proxy_respects_no_proxy_rejects_port_zero_and_refuses_socks_downgrade() {
        assert!(no_proxy_matches("*", "github.com", 443));
        assert!(no_proxy_matches("github.com", "github.com", 443));
        assert!(no_proxy_matches(".github.com", "api.github.com", 443));
        assert!(no_proxy_matches("*.github.com", "github.com", 443));
        assert!(no_proxy_matches("github.com:443", "github.com", 443));
        assert!(!no_proxy_matches("github.com:8443", "github.com", 443));
        assert!(no_proxy_matches("127.0.0.1:8080", "127.0.0.1", 8080));
        assert!(!no_proxy_matches("127.0.0.1:8080", "127.0.0.1", 9090));
        assert!(no_proxy_matches("[::1]:8080", "::1", 8080));
        assert!(!no_proxy_matches("localhost,127.0.0.1", "github.com", 443));

        // NO_PROXY 列出 github.com 或 github.com:443 时停用代理；仅列本地回环时保留代理。
        assert_eq!(
            resolve_system_proxy(Some("github.com"), &[Some("http://127.0.0.1:7890")]),
            None
        );
        assert_eq!(
            resolve_system_proxy(Some("github.com:443"), &[Some("http://127.0.0.1:7890")]),
            None
        );
        assert_eq!(
            resolve_system_proxy(
                Some("localhost,127.0.0.1"),
                &[Some("http://127.0.0.1:7890")],
            ),
            Some(Url::parse("http://127.0.0.1:7890").unwrap())
        );
        // 拒绝 :0 端口代理。
        assert_eq!(
            resolve_system_proxy(None, &[Some("http://127.0.0.1:0")]),
            None
        );
        // HTTPS_PROXY=socks5:// 时严禁静默降级至 HTTP_PROXY。
        assert_eq!(
            resolve_system_proxy(
                None,
                &[
                    Some("socks5://127.0.0.1:1080"),
                    Some("http://127.0.0.1:8080"),
                ],
            ),
            None
        );
        // 高优先级为空时仍正常读取低优先级 HTTP_PROXY。
        assert_eq!(
            resolve_system_proxy(None, &[None, Some("   "), Some("http://127.0.0.1:8080")]),
            Some(Url::parse("http://127.0.0.1:8080").unwrap())
        );
    }
}
