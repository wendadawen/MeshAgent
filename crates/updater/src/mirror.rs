//! 更新下载加速配置与地址重写：默认优先使用内置国内 GitHub 镜像，不通时自动回落至系统代理与直连。

use std::path::Path;

use serde::{Deserialize, Serialize};
use url::Url;

use crate::util::{cleanup_stale_tmps, save_json_atomic};

/// 内置国内 GitHub Release 加速镜像（安装包与清单强制验签，镜像仅转发字节流）。
pub const BUILTIN_MIRRORS: &[&str] = &["https://ghfast.top/", "https://gh-proxy.org/"];

/// 允许重写加速与重定向的 GitHub 官方主机白名单。
pub const GITHUB_HOSTS: &[&str] = &[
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

/// 持久化在本地的更新配置。
#[derive(Clone, Debug, Deserialize, Serialize)]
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

/// 推给前端展示的更新配置快照。
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct UpdaterConfigDto {
    pub mode: MirrorMode,
    pub custom_url: String,
    pub auto_check: bool,
    pub builtin_mirrors: &'static [&'static str],
}

impl UpdaterConfigDto {
    pub fn from_config(cfg: &UpdaterConfig) -> Self {
        Self {
            mode: cfg.mode,
            custom_url: cfg.custom_url.clone(),
            auto_check: cfg.auto_check,
            builtin_mirrors: BUILTIN_MIRRORS,
        }
    }
}

/// 规范化自定义镜像前缀：仅接受干净的 HTTPS 前缀（无账号、查询串与片段）。
pub(crate) fn normalize_mirror_prefix(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    let parsed = Url::parse(trimmed).ok()?;
    if parsed.scheme() != "https" || parsed.host_str().is_none_or(|h| h.is_empty()) {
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
pub fn is_github_host(host: &str) -> bool {
    GITHUB_HOSTS.iter().any(|g| g.eq_ignore_ascii_case(host))
}

/// 严格校验 GitHub 官方 `https://github.com` 链接：禁非默认端口、内嵌凭据与降级协议。
fn is_clean_github_url(url: &Url) -> bool {
    url.scheme() == "https"
        && url.port().is_none()
        && url.username().is_empty()
        && url.password().is_none()
        && url
            .host_str()
            .is_some_and(|h| h.eq_ignore_ascii_case("github.com"))
}

/// 拒绝路径穿越与转义分隔符（`%2e%2e`、`%2e.`、`.%2e`、`%2f`、`%5c`、`\` 及 `.`/`..`/空路径段）。
pub(crate) fn has_unsafe_path_str(raw: &str) -> bool {
    let lower = raw.to_ascii_lowercase();
    lower.contains("%2e%2e")
        || lower.contains("%2e.")
        || lower.contains(".%2e")
        || lower.contains("%2f")
        || lower.contains("%5c")
        || raw.contains('\\')
}

fn has_unsafe_release_path(url: &Url) -> bool {
    has_unsafe_path_str(url.as_str())
        || url
            .path_segments()
            .is_none_or(|mut segs| segs.any(|s| s.is_empty() || s == "." || s == ".."))
}

/// 统一校验 `https://github.com/{repo}/releases/...` 下载路径（可选放行 `latest/download/`）。
fn is_allowed_repo_release_url(repo: &str, url: &Url, allow_latest: bool) -> bool {
    if repo.is_empty() || !is_clean_github_url(url) || has_unsafe_release_path(url) {
        return false;
    }
    let path = url.path();
    let download_prefix = format!("/{repo}/releases/download/");
    if let Some(rest) = path.strip_prefix(&download_prefix) {
        // 严格限定 `<tag>/<asset>` 两段，拦截 `v1/%2e%2e/a` 被 Url::parse 折叠后的单段残留。
        return rest.split('/').count() == 2 && !rest.ends_with('/');
    }
    if allow_latest {
        let latest_prefix = format!("/{repo}/releases/latest/download/");
        if let Some(rest) = path.strip_prefix(&latest_prefix) {
            return rest.split('/').count() == 1 && !rest.is_empty();
        }
    }
    false
}

/// 严格锁定发布资产地址必须位于本仓库的 GitHub Releases 下载路径（禁明文凭据、非默认端口与降级协议）。
#[cfg(any(feature = "android", test))]
pub(crate) fn is_allowed_release_asset(repo: &str, url: &Url) -> bool {
    is_allowed_repo_release_url(repo, url, false)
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
/// 仅当官方直连源（`prefix.is_none()`）也确认无更新或全部源结束后才判定已最新（桌面端与移动端共用）。
pub fn should_probe_next_after_non_newer(prefix: Option<&str>) -> bool {
    prefix.is_some()
}

/// 仅对 GitHub 域名拼上加速镜像前缀，其余地址保持不变。
pub fn apply_mirror_prefix(prefix: Option<&str>, target: &Url) -> Url {
    let Some(clean) = prefix.and_then(normalize_mirror_prefix) else {
        return target.clone();
    };
    let is_github = target.scheme() == "https" && target.host_str().is_some_and(is_github_host);
    if !is_github {
        return target.clone();
    }
    Url::parse(&format!("{clean}{target}")).unwrap_or_else(|_| target.clone())
}

/// 统一的镜像与代理尝试序列构造：`(镜像前缀, 是否走系统代理)`。
fn build_route_attempts(
    preferred_prefix: Option<&str>,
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
            // 自定义镜像模式严格只走用户配置的镜像与直连兜底，绝不静默请求第三方内置公共镜像。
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
    // 检查更新后可能已切换镜像，旧优胜者只能调整当前候选的顺序。
    if let Some(prefix) = preferred_prefix.and_then(normalize_mirror_prefix)
        && let Some(pos) = attempts
            .iter()
            .position(|(p, _)| p.as_ref() == Some(&prefix))
    {
        attempts[..=pos].rotate_right(1);
    }
    attempts
}

/// 按当前模式生成「检查更新」的尝试顺序：`(镜像前缀, 是否走系统代理)`。
pub fn build_check_attempts(cfg: &UpdaterConfig, has_proxy: bool) -> Vec<(Option<String>, bool)> {
    build_route_attempts(None, cfg, has_proxy)
}

/// 生成安装包下载候选序列：`(目标 URL, 镜像前缀, 是否走系统代理)`。
///
/// 镜像候选一律直连（`use_proxy = false`），原站 GitHub 候选按系统代理存在情况先代理再直连回落。
pub fn build_download_attempts(
    winning_prefix: Option<&str>,
    cfg: &UpdaterConfig,
    has_proxy: bool,
    original: &Url,
) -> Vec<(Url, Option<String>, bool)> {
    let mut out = Vec::new();
    for (prefix, use_proxy) in build_route_attempts(winning_prefix, cfg, has_proxy) {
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

/// 读取常见代理环境变量（仅返回 `http` / `https` 代理供更新器使用）。
pub fn system_proxy_url() -> Option<Url> {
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
    cfg
}

pub(crate) async fn save_config(path: &Path, cfg: &UpdaterConfig) -> Result<(), String> {
    save_json_atomic(path, cfg, "更新配置").await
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
    }

    #[test]
    fn applies_mirror_only_to_github_hosts() {
        let gh = Url::parse(
            "https://github.com/wendadawen/MeshAgent/releases/latest/download/latest.json",
        )
        .unwrap();
        let rewritten = apply_mirror_prefix(Some("https://ghfast.top"), &gh);
        assert_eq!(
            rewritten.as_str(),
            "https://ghfast.top/https://github.com/wendadawen/MeshAgent/releases/latest/download/latest.json"
        );

        let other = Url::parse("https://example.com/file.tar.gz").unwrap();
        assert_eq!(
            apply_mirror_prefix(Some("https://ghfast.top"), &other),
            other
        );
    }

    #[test]
    fn auto_mode_tries_builtin_mirrors_before_proxy_and_direct() {
        let attempts = build_check_attempts(&UpdaterConfig::default(), true);
        assert_eq!(
            attempts,
            vec![
                (Some("https://ghfast.top/".into()), false),
                (Some("https://gh-proxy.org/".into()), false),
                (None, true),
                (None, false),
            ]
        );
    }

    #[test]
    fn download_attempts_prefer_winning_mirror_and_split_proxy_vs_direct() {
        let orig = Url::parse(
            "https://github.com/wendadawen/MeshAgent/releases/download/v0.2.0/MeshAgent.app.tar.gz",
        )
        .unwrap();
        let attempts = build_download_attempts(
            Some("https://gh-proxy.org/"),
            &UpdaterConfig::default(),
            true,
            &orig,
        );
        assert_eq!(attempts.len(), 4);
        assert!(attempts[0].0.as_str().starts_with("https://gh-proxy.org/"));
        assert!(!attempts[0].2);
        assert!(attempts[1].0.as_str().starts_with("https://ghfast.top/"));
        assert!(!attempts[1].2);
        assert_eq!(attempts[2].0, orig);
        assert!(attempts[2].2);
        assert_eq!(attempts[3].0, orig);
        assert!(!attempts[3].2);
    }

    #[test]
    fn previous_custom_mirror_cannot_reenter_after_config_change() {
        for mode in [MirrorMode::Auto, MirrorMode::Direct, MirrorMode::Custom] {
            let cfg = UpdaterConfig {
                mode,
                custom_url: "https://new.example/".into(),
                ..Default::default()
            };
            assert_eq!(
                build_route_attempts(Some("https://old.example/"), &cfg, true),
                build_check_attempts(&cfg, true)
            );
        }
    }

    #[test]
    fn release_asset_url_must_match_repository() {
        let good = Url::parse(
            "https://github.com/wendadawen/MeshAgent/releases/download/v0.3.14/MeshAgent.apk",
        )
        .unwrap();
        assert!(is_allowed_release_asset("wendadawen/MeshAgent", &good));
        let evil = Url::parse("https://github.com/evil/MeshAgent/releases/download/v0.3.14/a.apk")
            .unwrap();
        assert!(!is_allowed_release_asset("wendadawen/MeshAgent", &evil));
    }

    #[test]
    fn endpoint_download_url_must_match_configured_release_repo() {
        let endpoints = vec![
            Url::parse(
                "https://github.com/wendadawen/MeshAgent/releases/latest/download/latest.json",
            )
            .unwrap(),
        ];
        let tagged = Url::parse(
            "https://github.com/wendadawen/MeshAgent/releases/download/v0.5.32/MeshAgent.app.tar.gz",
        )
        .unwrap();
        let latest = Url::parse(
            "https://github.com/wendadawen/MeshAgent/releases/latest/download/MeshAgent.app.tar.gz",
        )
        .unwrap();
        assert!(is_allowed_endpoint_download(&endpoints, &tagged));
        assert!(is_allowed_endpoint_download(&endpoints, &latest));

        for rejected in [
            "http://github.com/wendadawen/MeshAgent/releases/download/v0.5.32/MeshAgent.app.tar.gz",
            "https://github.com:8443/wendadawen/MeshAgent/releases/download/v0.5.32/MeshAgent.app.tar.gz",
            "http://127.0.0.1:8080/MeshAgent.app.tar.gz",
            "https://evil.example/MeshAgent.app.tar.gz",
            "https://github.com/evil/MeshAgent/releases/download/v0.5.32/MeshAgent.app.tar.gz",
            "https://github.com/wendadawen/MeshAgent/releases/download/../../evil/MeshAgent/a.tar.gz",
            "https://github.com/wendadawen/MeshAgent/releases/download/v0.5.32/%2e%2e/a.tar.gz",
            "https://github.com/wendadawen/MeshAgent/releases/download/v0.5.32/a.tar.gz?next=%2e%2e",
            "https://github.com/wendadawen/MeshAgent/releases/download/v0.5.32/dir%2fa.tar.gz",
            "https://github.com/wendadawen/MeshAgent/releases/download/v0.5.32/dir%5ca.tar.gz",
            r"https://github.com/wendadawen/MeshAgent/releases/download/v0.5.32/dir\a.tar.gz",
            "https://user:pass@github.com/wendadawen/MeshAgent/releases/download/v0.5.32/a.tar.gz",
        ] {
            let url = Url::parse(rejected).unwrap();
            assert!(
                !is_allowed_endpoint_download(&endpoints, &url),
                "应拒绝非法更新下载地址: {rejected}"
            );
            assert!(
                !is_allowed_release_asset("wendadawen/MeshAgent", &url),
                "发布资产校验应拒绝非法地址: {rejected}"
            );
        }
        assert!(
            !is_allowed_release_asset("wendadawen/MeshAgent", &latest),
            "发布资产接口不应放行 latest/download"
        );
        let upper_host = Url::parse(
            "https://GITHUB.COM/wendadawen/MeshAgent/releases/download/v0.5.32/MeshAgent.app.tar.gz",
        )
        .unwrap();
        assert!(is_allowed_release_asset(
            "wendadawen/MeshAgent",
            &upper_host
        ));
        assert!(is_allowed_endpoint_download(&endpoints, &upper_host));
        // 空端点或无效端点必须显式拒绝，绝不静默回落放行默认仓库。
        assert!(!is_allowed_endpoint_download(&[], &tagged));
        let non_gh = vec![Url::parse("https://example.com/latest.json").unwrap()];
        assert!(!is_allowed_endpoint_download(&non_gh, &tagged));
    }

    #[test]
    fn custom_mode_never_falls_back_to_builtin_mirrors_and_probe_policy_matches() {
        let cfg = UpdaterConfig {
            mode: MirrorMode::Custom,
            custom_url: "https://my-mirror.example.com".into(),
            auto_check: true,
        };
        assert_eq!(
            build_check_attempts(&cfg, true),
            vec![
                (Some("https://my-mirror.example.com/".into()), false),
                (None, true),
                (None, false),
            ]
        );
        assert!(should_probe_next_after_non_newer(Some(
            "https://ghfast.top/"
        )));
        assert!(!should_probe_next_after_non_newer(None));
        let ep = crate::desktop_default_endpoint().expect("默认端点有效");
        assert_eq!(
            github_repo_from_endpoint(&ep).as_deref(),
            Some(crate::github_repo())
        );
    }

    #[tokio::test]
    async fn concurrent_save_config_writes_never_race_or_corrupt() {
        let dir = std::env::temp_dir().join(format!(
            "mesh-updater-save-race-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map_or(0, |d| d.as_nanos())
        ));
        let path = dir.join("updater.json");
        let mut set = tokio::task::JoinSet::new();
        for idx in 0..16u32 {
            let p = path.clone();
            set.spawn(async move {
                let cfg = UpdaterConfig {
                    mode: if idx % 2 == 0 {
                        MirrorMode::Auto
                    } else {
                        MirrorMode::Custom
                    },
                    custom_url: format!("https://mirror-{idx}.example.com/"),
                    auto_check: idx % 2 == 0,
                };
                save_config(&p, &cfg).await
            });
        }
        while let Some(res) = set.join_next().await {
            res.unwrap().unwrap();
        }
        let raw = tokio::fs::read(&path).await.unwrap();
        let parsed: UpdaterConfig = serde_json::from_slice(&raw).unwrap();
        assert!(parsed.custom_url.starts_with("https://mirror-"));
        let mut entries = tokio::fs::read_dir(&dir).await.unwrap();
        let mut names = Vec::new();
        while let Some(entry) = entries.next_entry().await.unwrap() {
            names.push(entry.file_name().to_string_lossy().into_owned());
        }
        tokio::fs::remove_dir_all(&dir).await.unwrap();
        assert_eq!(names, vec!["updater.json"]);
    }
}
