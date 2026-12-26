//! 更新下载路由、地址校验与逐源探测状态机：自动模式优先内置加速镜像并回落系统代理/直连，也支持纯直连与自定义 HTTPS 镜像。

use std::path::Path;

use serde::{Deserialize, Serialize};
use url::Url;

use crate::util::{cleanup_stale_tmps, save_json_atomic};

/// 内置 GitHub Release 加速镜像（安装包与清单强制验签，不向 UI 暴露具体域名）。
const BUILTIN_MIRRORS: &[&str] = &["https://ghfast.top/", "https://gh-proxy.org/"];

/// 允许重写加速与重定向的 GitHub 官方主机白名单。
const GITHUB_HOSTS: &[&str] = &[
    "github.com",
    "objects.githubusercontent.com",
    "release-assets.githubusercontent.com",
    "uploads.github.com",
    "raw.githubusercontent.com",
];

/// 下载加速模式。
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum MirrorMode {
    #[default]
    Auto,
    Direct,
    Custom,
}

/// 持久化在本地并直接序列化给前端展示的更新配置。
#[derive(Clone, Debug, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct UpdaterConfig {
    #[serde(default)]
    pub mode: MirrorMode,
    #[serde(default)]
    pub custom_url: String,
    #[serde(default = "default_auto_check")]
    pub auto_check: bool,
}

fn default_auto_check() -> bool {
    true
}

impl Default for UpdaterConfig {
    fn default() -> Self {
        Self {
            mode: MirrorMode::Auto,
            custom_url: String::new(),
            auto_check: true,
        }
    }
}

/// 逐源探测更新清单的统一结果（桌面端与移动端共用）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ProbeOutcome<T> {
    /// 发现经校验的新版本及其优胜源前缀（`None` 表示官方直连或系统代理）。
    Found {
        release: T,
        winning_prefix: Option<String>,
    },
    /// 未发现新版本；若仅镜像确认无更新但全部官方源探测失败，通过 `official_error` 保留官方源最后一次失败原因。
    UpToDate { official_error: Option<String> },
}

/// 规范化自定义镜像前缀：仅接受干净的 HTTPS 前缀（无账号、查询串与片段）。
pub(crate) fn normalize_mirror_prefix(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    let parsed = Url::parse(trimmed).ok()?;
    if parsed.scheme() != "https"
        || parsed.port() == Some(0)
        || parsed.host_str().is_none_or(|h| h.is_empty())
    {
        return None;
    }
    if !parsed.username().is_empty()
        || parsed.password().is_some()
        || parsed.query().is_some()
        || parsed.fragment().is_some()
    {
        return None;
    }
    let base = parsed.as_str().trim_end_matches('/');
    Some(format!("{base}/"))
}

/// 判断主机是否属于受信任的 GitHub 官方主机白名单。
pub(crate) fn is_github_host(host: &str) -> bool {
    GITHUB_HOSTS.iter().any(|g| g.eq_ignore_ascii_case(host))
}

/// 判断地址是否为可安全重写加速镜像的 GitHub 官方 HTTPS 地址（禁非默认端口与内嵌凭据）。
fn is_mirrorable_github_url(url: &Url) -> bool {
    url.scheme() == "https"
        && url.port().is_none()
        && url.username().is_empty()
        && url.password().is_none()
        && url.host_str().is_some_and(is_github_host)
}

/// 严格校验 GitHub 官方 `https://github.com` 链接：禁非默认端口、内嵌凭据、查询串、片段与降级协议。
fn is_clean_github_url(url: &Url) -> bool {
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

/// 单层百分号解码：无有效 `%XX` 序列时返回 `None`。
fn decode_percent_once(input: &str) -> Option<String> {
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
    changed.then(|| String::from_utf8_lossy(&out).into_owned())
}

const MAX_PERCENT_DECODE_PASSES: usize = 8;

fn contains_unsafe_path_token(raw: &str) -> bool {
    let lower = raw.to_ascii_lowercase();
    lower.contains("%2e%2e")
        || lower.contains("%2e.")
        || lower.contains(".%2e")
        || lower.contains("%2f")
        || lower.contains("%5c")
        || lower.contains("%00")
        || raw.contains('\\')
        || raw.contains('\0')
}

/// 拒绝路径穿越、空字节、转义分隔符及多重百分号编码伪装（含 `%252e%252e`、`%252f`、`%255c`、`%2500`）。
pub(crate) fn has_unsafe_path_str(raw: &str) -> bool {
    if contains_unsafe_path_token(raw) {
        return true;
    }
    let mut cur = raw.to_owned();
    for _ in 0..MAX_PERCENT_DECODE_PASSES {
        let Some(next) = decode_percent_once(&cur) else {
            return false;
        };
        if contains_unsafe_path_token(&next) {
            return true;
        }
        cur = next;
    }
    // 超过解码轮次上限仍可继续展开，视为恶意嵌套编码。
    decode_percent_once(&cur).is_some()
}

fn has_unsafe_release_segment(seg: &str) -> bool {
    if seg.is_empty() || seg == "." || seg == ".." || seg.contains('/') || seg.contains('\\') {
        return true;
    }
    let mut cur = seg.to_owned();
    for _ in 0..MAX_PERCENT_DECODE_PASSES {
        let Some(next) = decode_percent_once(&cur) else {
            return false;
        };
        if next.is_empty()
            || next == "."
            || next == ".."
            || next.contains('/')
            || next.contains('\\')
            || next.contains('\0')
        {
            return true;
        }
        cur = next;
    }
    decode_percent_once(&cur).is_some()
}

fn has_unsafe_release_path(url: &Url) -> bool {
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
fn is_allowed_repo_release_url(repo: &str, url: &Url, allow_latest: bool) -> bool {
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

/// 严格锁定发布资产地址必须位于本仓库的 GitHub Releases 下载路径（禁明文凭据、非默认端口与降级协议）。
#[cfg(any(feature = "android", test))]
pub(crate) fn is_allowed_release_asset(repo: &str, url: &Url) -> bool {
    is_allowed_repo_release_url(repo, url, false)
}

/// 校验发布资产 URL 必须为干净的 `https://github.com/<owner>/<repo>/releases/download/<tag>/<asset>`。
#[cfg(feature = "android")]
pub(crate) fn is_allowed_any_repo_release_asset(url: &Url) -> bool {
    if !is_clean_github_url(url) || has_unsafe_release_path(url) {
        return false;
    }
    let Some(segs) = url.path_segments() else {
        return false;
    };
    let parts: Vec<&str> = segs.collect();
    parts.len() == 6
        && parts[2] == "releases"
        && parts[3] == "download"
        && parts.iter().all(|s| !s.is_empty())
}

/// 从 GitHub Releases 更新端点提取 `owner/repo` 仓库名。
pub(crate) fn github_repo_from_endpoint(endpoint: &Url) -> Option<String> {
    if !is_clean_github_url(endpoint) || has_unsafe_release_path(endpoint) {
        return None;
    }
    let mut segs = endpoint.path_segments()?;
    let owner = segs.next().filter(|s| !s.is_empty())?;
    let repo = segs.next().filter(|s| !s.is_empty())?;
    if segs.next() != Some("releases") {
        return None;
    }
    Some(format!("{owner}/{repo}"))
}

/// 校验更新清单返回的下载地址是否严格归属已配置端点的官方 GitHub 发布仓库（含 `latest/download`）。
///
/// 若 `endpoints` 为空或不包含合法 GitHub Releases 仓库地址，直接返回 `false` 拒绝放行。
pub fn is_allowed_endpoint_download(endpoints: &[Url], download_url: &Url) -> bool {
    let repos: Vec<String> = endpoints
        .iter()
        .filter_map(github_repo_from_endpoint)
        .collect();
    if repos.is_empty() {
        return false;
    }
    repos
        .iter()
        .any(|repo| is_allowed_repo_release_url(repo, download_url, true))
}

/// 第三方镜像可能缓存旧版有效签名清单：返回非更新版本（`<= current`）时必须继续探测后续源或直连，
/// 仅当官方直连/代理源（`prefix.is_none()`）也确认无更新或全部源结束后才判定已最新。
pub(crate) fn should_probe_next_after_non_newer(prefix: Option<&str>) -> bool {
    prefix.is_some()
}

/// 逐源探测更新清单（桌面端与移动端共用同一探测状态机）：
/// - 任一源返回经校验的新版本（`Ok(Some(release))`）立即胜出；
/// - 镜像源返回非更新版本（`Ok(None)`）时继续探测后续镜像与官方直连/代理源，防止陈旧镜像缓存冻结更新；
/// - 官方源确认无更新时立即返回 `UpToDate { official_error: None }`；
/// - 若仅镜像返回无更新且所有官方源探测失败，记录告警日志并在 `UpToDate { official_error: Some(err) }` 中显式传递失败原因，绝不静默吞错；
/// - 若全部源均失败，返回最后一次错误。
pub async fn probe_check_attempts<T, F, Fut>(
    attempts: Vec<(Option<String>, bool)>,
    mut probe: F,
) -> Result<ProbeOutcome<T>, String>
where
    F: FnMut(Option<String>, bool) -> Fut,
    Fut: Future<Output = Result<Option<T>, String>>,
{
    let mut saw_mirror_up_to_date = false;
    let mut last_error: Option<String> = None;
    let mut last_official_error: Option<String> = None;

    for (prefix, use_proxy) in attempts {
        let is_official = !should_probe_next_after_non_newer(prefix.as_deref());
        match probe(prefix.clone(), use_proxy).await {
            Ok(Some(release)) => {
                return Ok(ProbeOutcome::Found {
                    release,
                    winning_prefix: prefix,
                });
            }
            Ok(None) => {
                if is_official {
                    return Ok(ProbeOutcome::UpToDate {
                        official_error: None,
                    });
                }
                saw_mirror_up_to_date = true;
                tracing::debug!(
                    prefix = ?prefix,
                    "镜像源未返回更新版本，继续探测后续源或官方直连以防陈旧缓存滞后"
                );
            }
            Err(err) => {
                tracing::debug!(
                    prefix = ?prefix,
                    use_proxy,
                    error = %err,
                    "检查更新源探测失败"
                );
                if is_official {
                    last_official_error = Some(err.clone());
                }
                last_error = Some(err);
            }
        }
    }

    if saw_mirror_up_to_date {
        if let Some(ref err) = last_official_error {
            tracing::warn!(
                error = %err,
                "镜像源报告已是最新，但官方源探测失败，无法排除镜像缓存滞后"
            );
        }
        return Ok(ProbeOutcome::UpToDate {
            official_error: last_official_error,
        });
    }

    Err(last_error.unwrap_or_else(|| "无法连接到更新服务".into()))
}

/// 仅对无凭据、默认端口的 GitHub HTTPS 域名拼上加速镜像前缀，其余地址保持不变。
pub fn apply_mirror_prefix(prefix: Option<&str>, target: &Url) -> Url {
    let Some(clean) = prefix.and_then(normalize_mirror_prefix) else {
        return target.clone();
    };
    if !is_mirrorable_github_url(target) {
        return target.clone();
    }
    Url::parse(&format!("{clean}{target}")).unwrap_or_else(|_| target.clone())
}

/// 路由候选偏好：显式区分「尚未探测（检查阶段）」「官方源胜出」「指定镜像胜出」。
enum RoutePreference<'a> {
    None,
    Official,
    Mirror(&'a str),
}

/// 统一的镜像与代理尝试序列构造：`(镜像前缀, 是否走系统代理)`。
fn build_route_attempts(
    preference: RoutePreference<'_>,
    cfg: &UpdaterConfig,
    has_proxy: bool,
) -> Vec<(Option<String>, bool)> {
    let mut attempts = Vec::new();
    let mut push = |item: (Option<String>, bool)| {
        if !attempts.contains(&item) {
            attempts.push(item);
        }
    };
    match cfg.mode {
        MirrorMode::Auto => {
            for mirror in BUILTIN_MIRRORS {
                push((Some((*mirror).to_owned()), false));
            }
        }
        MirrorMode::Custom => {
            if let Some(custom) = normalize_mirror_prefix(&cfg.custom_url) {
                push((Some(custom), false));
            }
        }
        MirrorMode::Direct => {}
    }
    if has_proxy {
        push((None, true));
    }
    push((None, false));
    match preference {
        RoutePreference::None => {}
        RoutePreference::Official => {
            // 官方源已在检查阶段胜出：将代理/直连前置，镜像仅作下载失败时的回落。
            attempts.sort_by_key(|(prefix, _)| prefix.is_some());
        }
        RoutePreference::Mirror(raw) => {
            // 检查更新后可能已切换镜像，旧优胜者只能调整当前候选的顺序。
            if let Some(prefix) = normalize_mirror_prefix(raw)
                && let Some(pos) = attempts
                    .iter()
                    .position(|(p, _)| p.as_ref() == Some(&prefix))
            {
                attempts[..=pos].rotate_right(1);
            }
        }
    }
    attempts
}

/// 按当前模式生成「检查更新」的尝试顺序：`(镜像前缀, 是否走系统代理)`。
pub fn build_check_attempts(cfg: &UpdaterConfig, has_proxy: bool) -> Vec<(Option<String>, bool)> {
    build_route_attempts(RoutePreference::None, cfg, has_proxy)
}

/// 生成安装包下载候选序列：`(目标 URL, 镜像前缀, 是否走系统代理)`。
///
/// - 对非可镜像 GitHub 地址直接跳过镜像候选，按代理优先、直连回落返回；
/// - `winning_prefix` 为 `Some(p)` 表示镜像 `p` 在检查阶段胜出；为 `None` 表示官方源胜出
///   （优先官方代理/直连，配置的镜像仅作回落）。
pub fn build_download_attempts(
    winning_prefix: Option<&str>,
    cfg: &UpdaterConfig,
    has_proxy: bool,
    original: &Url,
) -> Vec<(Url, Option<String>, bool)> {
    if !is_mirrorable_github_url(original) {
        let mut out = Vec::new();
        if has_proxy {
            out.push((original.clone(), None, true));
        }
        out.push((original.clone(), None, false));
        return out;
    }
    let preference = match winning_prefix {
        Some(prefix) => RoutePreference::Mirror(prefix),
        None => RoutePreference::Official,
    };
    let mut out = Vec::new();
    for (prefix, use_proxy) in build_route_attempts(preference, cfg, has_proxy) {
        let url = apply_mirror_prefix(prefix.as_deref(), original);
        if !out
            .iter()
            .any(|(u, _, p): &(Url, Option<String>, bool)| u == &url && *p == use_proxy)
        {
            out.push((url, prefix, use_proxy));
        }
    }
    out
}

/// 读取非空的 `NO_PROXY` / `no_proxy` 环境变量值（优先大写，空串继续回落小写）。
pub(crate) fn env_no_proxy() -> Option<String> {
    for key in ["NO_PROXY", "no_proxy"] {
        if let Ok(raw) = std::env::var(key) {
            let trimmed = raw.trim();
            if !trimmed.is_empty() {
                return Some(trimmed.to_owned());
            }
        }
    }
    None
}

/// 读取常见代理环境变量（仅返回 `http` / `https` 代理供更新器使用；`NO_PROXY=*` 时直接返回 `None`）。
pub fn system_proxy_url() -> Option<Url> {
    if env_no_proxy().is_some_and(|raw| raw.split(',').any(|item| item.trim() == "*")) {
        return None;
    }
    for key in [
        "HTTPS_PROXY",
        "https_proxy",
        "ALL_PROXY",
        "all_proxy",
        "HTTP_PROXY",
        "http_proxy",
    ] {
        if let Ok(raw) = std::env::var(key) {
            let trimmed = raw.trim();
            if trimmed.is_empty() {
                continue;
            }
            let with_scheme = if trimmed.contains("://") {
                trimmed.to_owned()
            } else {
                format!("http://{trimmed}")
            };
            if let Ok(url) = Url::parse(&with_scheme)
                && matches!(url.scheme(), "http" | "https")
            {
                return Some(url);
            }
        }
    }
    None
}

pub(crate) async fn load_config(path: &Path) -> UpdaterConfig {
    cleanup_stale_tmps(path).await;
    let Ok(bytes) = tokio::fs::read(path).await else {
        return UpdaterConfig::default();
    };
    let mut cfg: UpdaterConfig = serde_json::from_slice(&bytes).unwrap_or_default();
    cfg.custom_url = normalize_mirror_prefix(&cfg.custom_url).unwrap_or_default();
    if cfg.mode == MirrorMode::Custom && cfg.custom_url.is_empty() {
        cfg.mode = MirrorMode::Auto;
    }
    cfg
}

pub(crate) async fn save_config(path: &Path, cfg: &UpdaterConfig) -> Result<(), String> {
    save_json_atomic(path, cfg, "更新配置").await
}

#[cfg(test)]
#[path = "mirror_tests.rs"]
mod tests;
