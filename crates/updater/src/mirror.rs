//! 更新下载路由、地址校验与逐源探测状态机：自动模式优先内置加速镜像并回落系统代理/直连，也支持纯直连与自定义 HTTPS 镜像。

#[path = "mirror_url.rs"]
mod url_guard;

use std::path::Path;

use serde::{Deserialize, Serialize};
use url::Url;

#[cfg(feature = "android")]
pub(crate) use self::url_guard::is_github_host;
pub(crate) use self::url_guard::{
    github_repo_from_endpoint, has_unsafe_path_str, normalize_mirror_prefix,
};
#[cfg(feature = "android")]
use self::url_guard::{has_unsafe_release_path, is_clean_github_url};
use self::url_guard::{
    is_allowed_repo_release_url, is_mirrorable_github_url, resolve_system_proxy,
};
use crate::util::{
    RegularFileError, cleanup_stale_tmps, read_regular_file_bounded, save_json_atomic,
};

/// 内置 GitHub Release 加速镜像（安装包与清单强制验签，不向 UI 暴露具体域名）。
const BUILTIN_MIRRORS: &[&str] = &["https://ghfast.top/", "https://gh-proxy.org/"];

/// `updater.json` 配置文件最大读取字节上限。
const MAX_CONFIG_BYTES: u64 = 16 * 1024;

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
/// - 官方源返回经校验的新版本（`Ok(Some(release))`）立即胜出；
/// - 镜像源返回新版本时暂存为候选，仍继续探测官方源以防陈旧/恶意镜像重放历史合法签名中间版；仅当全部官方源失败时回落该镜像候选；
/// - 官方源确认无更新时立即返回 `UpToDate { official_error: None }`；
/// - 若仅镜像返回无更新且未获官方源确认（失败或无官方候选），通过 `UpToDate { official_error: Some(err) }` 显式传递原因；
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
    let mut mirror_candidate: Option<(T, String)> = None;
    let mut last_error: Option<String> = None;
    let mut last_official_error: Option<String> = None;

    for (prefix, use_proxy) in attempts {
        let is_official = !should_probe_next_after_non_newer(prefix.as_deref());
        // 已有经校验的镜像候选时跳过其余镜像，直接询问官方源以防重放同时降低等待耗时。
        if !is_official && mirror_candidate.is_some() {
            continue;
        }
        match probe(prefix.clone(), use_proxy).await {
            Ok(Some(release)) => {
                if is_official {
                    return Ok(ProbeOutcome::Found {
                        release,
                        winning_prefix: None,
                    });
                }
                if let Some(mirror_prefix) = prefix {
                    tracing::debug!(
                        prefix = %mirror_prefix,
                        "镜像源发现候选更新，继续向官方源核验以防重放陈旧中间版本"
                    );
                    mirror_candidate = Some((release, mirror_prefix));
                }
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

    if let Some((release, winning_prefix)) = mirror_candidate {
        tracing::warn!(
            prefix = %winning_prefix,
            error = ?last_official_error,
            "官方源不可达，回落使用经校验的镜像候选更新"
        );
        return Ok(ProbeOutcome::Found {
            release,
            winning_prefix: Some(winning_prefix),
        });
    }

    if saw_mirror_up_to_date {
        let official_error = last_official_error
            .unwrap_or_else(|| "未配置或未探测到官方更新源，无法排除镜像缓存滞后".into());
        tracing::warn!(
            error = %official_error,
            "镜像源报告已是最新，但官方源未确认，无法排除镜像缓存滞后"
        );
        return Ok(ProbeOutcome::UpToDate {
            official_error: Some(official_error),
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

/// 读取常见代理环境变量（仅接受非 `:0` 端口的 `http` / `https` 代理，尊重 `NO_PROXY`，且高优先级协议不受支持时不静默降级）。
pub fn system_proxy_url() -> Option<Url> {
    let no_proxy = env_no_proxy();
    let keys = [
        "HTTPS_PROXY",
        "https_proxy",
        "ALL_PROXY",
        "all_proxy",
        "HTTP_PROXY",
        "http_proxy",
    ];
    let values: Vec<Option<String>> = keys.iter().map(|k| std::env::var(k).ok()).collect();
    let refs: Vec<Option<&str>> = values.iter().map(|v| v.as_deref()).collect();
    resolve_system_proxy(no_proxy.as_deref(), &refs)
}

pub(crate) async fn load_config(path: &Path) -> UpdaterConfig {
    cleanup_stale_tmps(path).await;
    let bytes = match read_regular_file_bounded(path, MAX_CONFIG_BYTES).await {
        Ok(bytes) => bytes,
        Err(RegularFileError::NotFound) => return UpdaterConfig::default(),
        Err(RegularFileError::Unsafe(reason)) => {
            tracing::warn!(path = %path.display(), reason = %reason, "拒绝读取不安全的更新配置文件，回落默认配置");
            return UpdaterConfig::default();
        }
        Err(RegularFileError::Io(err)) => {
            tracing::warn!(path = %path.display(), error = %err, "读取更新配置文件失败，回落默认配置");
            return UpdaterConfig::default();
        }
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
