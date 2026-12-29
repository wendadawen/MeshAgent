//! 更新下载路由、地址校验与逐源探测状态机：自动模式优先内置加速镜像并回落系统代理/直连，也支持纯直连与自定义 HTTPS 镜像。

#[path = "mirror_url.rs"]
mod url_guard;

use std::path::Path;

use serde::{Deserialize, Serialize};
use url::Url;

pub(crate) use self::url_guard::{github_repo_from_endpoint, normalize_mirror_prefix};
#[cfg(feature = "http")]
pub(crate) use self::url_guard::{has_unsafe_path_str, is_github_host};
use self::url_guard::{
    is_allowed_repo_release_url, is_mirrorable_github_url, resolve_system_proxy,
};
use crate::util::{
    RegularFileError, cleanup_stale_tmps, read_regular_file_bounded, save_json_atomic,
};

/// 内置 GitHub Release 加速镜像（安装包与清单强制验签，不向 UI 暴露具体域名）。
const BUILTIN_MIRRORS: &[&str] = &["https://edgeone.gh-proxy.org/", "https://gh-proxy.org/"];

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
#[cfg(any(feature = "http", test))]
pub(crate) fn is_allowed_release_asset(repo: &str, url: &Url) -> bool {
    is_allowed_repo_release_url(repo, url, false)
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
                        winning_prefix: mirror_candidate.map(|(_, mirror_prefix)| mirror_prefix),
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

/// 统一的镜像与代理尝试序列构造：`(镜像前缀, 是否走系统代理)`。
///
/// `preferred_mirror` 仅用于将检查阶段已验证可用的镜像提前到首位，绝不在 `Auto` / `Custom` 模式下把加速镜像降级到直连之后。
fn build_route_attempts(
    preferred_mirror: Option<&str>,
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
    if let Some(prefix) = preferred_mirror.and_then(normalize_mirror_prefix)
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
/// - 对非可镜像 GitHub 地址直接跳过镜像候选，按代理优先、直连回落返回；
/// - `Auto` / `Custom` 模式下安装包已由清单签名/SHA-256 强绑定，下载始终优先走加速镜像（若 `winning_prefix` 在当前配置内则置顶），代理与直连作回落；
/// - `Direct` 模式仅走代理与官方直连。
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

/// 读取非空的 `NO_PROXY` / `no_proxy` 环境变量值（优先大写，空串继续回落小写）。
#[cfg(feature = "http")]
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

/// 读取常见代理环境变量（仅接受非 `:0` 端口的 `http` / `https` 代理，且高优先级协议不受支持时不静默降级）。
/// `NO_PROXY` 交由 `reqwest::Proxy::no_proxy` 按实际请求目标 URL 逐一判定，避免 `NO_PROXY=github.com` 误关 CDN 代理。
pub fn system_proxy_url() -> Option<Url> {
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
    resolve_system_proxy(&refs)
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
