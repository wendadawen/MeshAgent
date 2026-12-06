//! 更新下载加速配置与地址重写：默认优先使用内置国内 GitHub 镜像，不通时自动回落至系统代理与直连。

use std::path::PathBuf;

use serde::{Deserialize, Serialize};
use tauri::{AppHandle, Manager, Url};

/// 内置国内 GitHub Release 加速镜像（安装包强制验签，镜像仅转发字节流）。
pub const BUILTIN_MIRRORS: &[&str] = &["https://ghfast.top/", "https://gh-proxy.org/"];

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
pub fn normalize_mirror_prefix(raw: &str) -> Option<String> {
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

/// 仅对 GitHub 域名拼上加速镜像前缀，其余地址保持不变。
pub fn apply_mirror_prefix(prefix: Option<&str>, target: &Url) -> Url {
    let Some(clean) = prefix.and_then(normalize_mirror_prefix) else {
        return target.clone();
    };
    let is_github = target.scheme() == "https"
        && target
            .host_str()
            .is_some_and(|host| GITHUB_HOSTS.iter().any(|g| g.eq_ignore_ascii_case(host)));
    if !is_github {
        return target.clone();
    }
    Url::parse(&format!("{clean}{target}")).unwrap_or_else(|_| target.clone())
}

/// 按当前模式生成「检查更新」的尝试顺序：`(镜像前缀, 是否走系统代理)`。
pub fn build_check_attempts(cfg: &UpdaterConfig, has_proxy: bool) -> Vec<(Option<String>, bool)> {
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
            if has_proxy {
                push((None, true));
            }
            push((None, false));
        }
        MirrorMode::Custom => {
            if let Some(custom) = normalize_mirror_prefix(&cfg.custom_url) {
                push((Some(custom), false));
            }
            for mirror in BUILTIN_MIRRORS {
                push((Some((*mirror).to_owned()), false));
            }
            if has_proxy {
                push((None, true));
            }
            push((None, false));
        }
        MirrorMode::Direct => {
            if has_proxy {
                push((None, true));
            }
            push((None, false));
        }
    }
    attempts
}

/// 生成安装包下载候选地址：优先沿用检查阶段成功的镜像，失败时自动依次回落。
pub fn build_download_urls(
    winning_prefix: Option<&str>,
    cfg: &UpdaterConfig,
    original: &Url,
) -> Vec<Url> {
    let mut urls = Vec::new();
    let mut push = |url: Url| {
        if !urls.contains(&url) {
            urls.push(url);
        }
    };
    if cfg.mode == MirrorMode::Direct {
        push(original.clone());
        return urls;
    }
    push(apply_mirror_prefix(winning_prefix, original));
    if cfg.mode == MirrorMode::Custom
        && let Some(custom) = normalize_mirror_prefix(&cfg.custom_url)
    {
        push(apply_mirror_prefix(Some(&custom), original));
    }
    for mirror in BUILTIN_MIRRORS {
        push(apply_mirror_prefix(Some(mirror), original));
    }
    push(original.clone());
    urls
}

/// 读取常见代理环境变量（仅返回 `http` / `https` 代理供 updater 使用）。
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

fn config_path(app: &AppHandle) -> Option<PathBuf> {
    app.path()
        .app_data_dir()
        .ok()
        .map(|dir| dir.join("updater.json"))
}

pub async fn load_config(app: &AppHandle) -> UpdaterConfig {
    let Some(path) = config_path(app) else {
        return UpdaterConfig::default();
    };
    let Ok(bytes) = tokio::fs::read(path).await else {
        return UpdaterConfig::default();
    };
    let mut cfg: UpdaterConfig = serde_json::from_slice(&bytes).unwrap_or_default();
    cfg.custom_url = normalize_mirror_prefix(&cfg.custom_url).unwrap_or_default();
    cfg
}

pub async fn save_config(app: &AppHandle, cfg: &UpdaterConfig) -> Result<(), String> {
    let path = config_path(app).ok_or_else(|| "无法定位应用配置目录".to_owned())?;
    if let Some(parent) = path.parent() {
        tokio::fs::create_dir_all(parent)
            .await
            .map_err(|err| format!("创建配置目录失败: {err}"))?;
    }
    let body = serde_json::to_string_pretty(cfg).map_err(|err| err.to_string())?;
    tokio::fs::write(path, body)
        .await
        .map_err(|err| format!("保存更新配置失败: {err}"))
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
    fn download_urls_prefer_winning_mirror_and_keep_direct_fallback() {
        let orig = Url::parse(
            "https://github.com/wendadawen/MeshAgent/releases/download/v0.2.0/MeshAgent.app.tar.gz",
        )
        .unwrap();
        let urls = build_download_urls(
            Some("https://gh-proxy.org/"),
            &UpdaterConfig::default(),
            &orig,
        );
        assert_eq!(urls.len(), 3);
        assert!(urls[0].as_str().starts_with("https://gh-proxy.org/"));
        assert!(urls[1].as_str().starts_with("https://ghfast.top/"));
        assert_eq!(urls[2], orig);
    }
}
