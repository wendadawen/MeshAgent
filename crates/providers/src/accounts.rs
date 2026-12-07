//! 厂商账号环境隔离与本地登录态探测（实现 `AccountProvider`）。
//!
//! 隔离原则：
//! - 账号配置目录独立落盘（Unix 下 `0o700`），避免污染宿主机默认登录目录；
//! - API 密钥不进协议与 SQLite 明文，仅在启动 CLI 瞬间由调用方从私有密钥库注入内存环境变量。

use std::path::{Path, PathBuf};

use async_trait::async_trait;
use mesh_protocol::{AccountProfile, ProviderKind};

use crate::traits::{AccountProvider, ProviderError, QuotaSnapshot};

/// 某厂商「本机默认登录」策略记录的约定账号 ID（例如 `default:claude`）。
pub fn default_account_id(provider: ProviderKind) -> String {
    format!("default:{}", provider.as_str())
}

/// 判断账号 ID 是否对应厂商的「本机默认登录」策略记录。
pub fn is_default_account_id(account_id: &str) -> bool {
    matches!(
        account_id,
        "default:claude" | "default:codex" | "default:cursor" | "default:agy" | "default:mock"
    )
}

/// 通用厂商账号隔离实现。
#[derive(Debug, Clone, Copy)]
pub struct DefaultAccountProvider {
    kind: ProviderKind,
}

impl DefaultAccountProvider {
    pub fn new(kind: ProviderKind) -> Self {
        Self { kind }
    }
}

#[async_trait]
impl AccountProvider for DefaultAccountProvider {
    fn kind(&self) -> ProviderKind {
        self.kind
    }

    async fn build_env(
        &self,
        profile: &AccountProfile,
    ) -> Result<Vec<(String, String)>, ProviderError> {
        build_account_env(profile, None)
    }

    async fn probe_quota(&self, profile: &AccountProfile) -> Result<QuotaSnapshot, ProviderError> {
        let logged_in = check_account_logged_in(profile);
        Ok(QuotaSnapshot {
            plan_label: logged_in.then(|| {
                if profile.api_base_url.is_some() || profile.has_api_key {
                    "API 密钥".to_owned()
                } else {
                    "本机登录".to_owned()
                }
            }),
            remaining_percent: None,
            resets_at: None,
        })
    }
}

/// 生成启动 CLI 子进程所需的隔离环境变量（包含可选 API 中转地址与私有密钥）。
pub fn build_account_env(
    profile: &AccountProfile,
    api_key: Option<&str>,
) -> Result<Vec<(String, String)>, ProviderError> {
    let mut env = Vec::new();
    let home = profile
        .home_dir
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty());

    if let Some(dir) = home {
        let base = Path::new(dir);
        ensure_private_dir(base)?;
        if !is_default_account_id(&profile.id) {
            let xdg_config = base.join("xdg-config");
            let xdg_data = base.join("xdg-data");
            let xdg_cache = base.join("xdg-cache");
            let xdg_state = base.join("xdg-state");
            for sub in [&xdg_config, &xdg_data, &xdg_cache, &xdg_state] {
                ensure_private_dir(sub)?;
            }
            env.push((
                "XDG_CONFIG_HOME".into(),
                xdg_config.to_string_lossy().into_owned(),
            ));
            env.push((
                "XDG_DATA_HOME".into(),
                xdg_data.to_string_lossy().into_owned(),
            ));
            env.push((
                "XDG_CACHE_HOME".into(),
                xdg_cache.to_string_lossy().into_owned(),
            ));
            env.push((
                "XDG_STATE_HOME".into(),
                xdg_state.to_string_lossy().into_owned(),
            ));
        }
    }

    let base_url = profile
        .api_base_url
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty());
    let secret = api_key.map(str::trim).filter(|s| !s.is_empty());

    match profile.provider {
        ProviderKind::Claude => {
            if let Some(dir) = home {
                env.push(("CLAUDE_CONFIG_DIR".into(), dir.to_owned()));
            }
            if let Some(url) = base_url {
                env.push(("ANTHROPIC_BASE_URL".into(), url.to_owned()));
            }
            if let Some(key) = secret {
                env.push(("ANTHROPIC_API_KEY".into(), key.to_owned()));
            }
        }
        ProviderKind::Codex => {
            if let Some(dir) = home {
                env.push(("CODEX_HOME".into(), dir.to_owned()));
            }
            if let Some(url) = base_url {
                env.push(("OPENAI_BASE_URL".into(), url.to_owned()));
            }
            if let Some(key) = secret {
                env.push(("OPENAI_API_KEY".into(), key.to_owned()));
            }
        }
        ProviderKind::Cursor => {
            if let Some(dir) = home {
                env.push(("CURSOR_CONFIG_DIR".into(), dir.to_owned()));
            }
            if let Some(key) = secret {
                env.push(("CURSOR_API_KEY".into(), key.to_owned()));
            }
        }
        ProviderKind::Agy => {
            if let Some(dir) = home {
                env.push(("AGY_CONFIG_DIR".into(), dir.to_owned()));
                env.push(("GEMINI_CLI_HOME".into(), dir.to_owned()));
            }
            if let Some(key) = secret {
                env.push(("GEMINI_API_KEY".into(), key.to_owned()));
            }
        }
        ProviderKind::Mock => {
            env.push(("MESH_ACCOUNT_ID".into(), profile.id.clone()));
            if let Some(dir) = home {
                env.push(("MESH_ACCOUNT_HOME".into(), dir.to_owned()));
            }
            if let Some(url) = base_url {
                env.push(("MESH_API_BASE_URL".into(), url.to_owned()));
            }
            if secret.is_some() {
                env.push(("MESH_HAS_API_KEY".into(), "1".into()));
            }
        }
    }

    Ok(env)
}

/// 生成指向本机安全代理桥的完整环境变量集合（大小写双写并启用 Node/gRPC 代理兼容）。
pub fn proxy_env_vars(local_http_url: &str) -> Vec<(String, String)> {
    vec![
        ("HTTP_PROXY".into(), local_http_url.to_owned()),
        ("HTTPS_PROXY".into(), local_http_url.to_owned()),
        ("ALL_PROXY".into(), local_http_url.to_owned()),
        ("GRPC_PROXY".into(), local_http_url.to_owned()),
        ("http_proxy".into(), local_http_url.to_owned()),
        ("https_proxy".into(), local_http_url.to_owned()),
        ("all_proxy".into(), local_http_url.to_owned()),
        ("grpc_proxy".into(), local_http_url.to_owned()),
        ("NODE_USE_ENV_PROXY".into(), "1".into()),
        ("NO_PROXY".into(), "127.0.0.1,localhost,::1".into()),
        ("no_proxy".into(), "127.0.0.1,localhost,::1".into()),
    ]
}

/// 轻量探测账号在本机是否已具备可用凭证（不拉起外部子进程）。
pub fn check_account_logged_in(profile: &AccountProfile) -> bool {
    if profile.has_api_key {
        return true;
    }
    if profile.provider == ProviderKind::Mock {
        return true;
    }
    let home = profile
        .home_dir
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(PathBuf::from);
    let user_home = std::env::var_os("HOME").map(PathBuf::from);

    match profile.provider {
        ProviderKind::Claude => {
            let is_isolated = home.is_some();
            let dir = home.or_else(|| user_home.as_ref().map(|h| h.join(".claude")));
            dir.is_some_and(|d| {
                d.join(".credentials.json").exists()
                    || d.join("credentials.json").exists()
                    || d.join("settings.json").exists()
            }) || (!is_isolated
                && user_home
                    .as_ref()
                    .is_some_and(|h| h.join(".claude.json").exists()))
        }
        ProviderKind::Codex => {
            let dir = home.or_else(|| user_home.as_ref().map(|h| h.join(".codex")));
            dir.is_some_and(|d| d.join("auth.json").exists() || d.join("config.toml").exists())
        }
        ProviderKind::Cursor => {
            let dir = home.or_else(|| user_home.as_ref().map(|h| h.join(".cursor")));
            dir.is_some_and(|d| d.exists())
        }
        ProviderKind::Agy => {
            let dir = home.or_else(|| user_home.as_ref().map(|h| h.join(".gemini")));
            dir.is_some_and(|d| d.exists())
        }
        ProviderKind::Mock => true,
    }
}

fn ensure_private_dir(path: &Path) -> Result<(), ProviderError> {
    std::fs::create_dir_all(path).map_err(|err| {
        ProviderError::Process(format!("创建账号隔离目录 {} 失败: {err}", path.display()))
    })?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o700)).map_err(|err| {
            ProviderError::Process(format!(
                "设置账号隔离目录 {} 权限为 0o700 失败: {err}",
                path.display()
            ))
        })?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn builds_vendor_specific_isolated_env() {
        let dir = std::env::temp_dir().join(format!("mesh-acct-{}", uuid::Uuid::new_v4()));
        let profile = AccountProfile {
            id: "acc-1".into(),
            provider: ProviderKind::Claude,
            label: "工作号".into(),
            home_dir: Some(dir.to_string_lossy().into_owned()),
            api_base_url: Some("https://relay.example.com".into()),
            has_api_key: true,
            proxy_url: None,
            block_cn_direct: false,
        };
        let env = build_account_env(&profile, Some("sk-secret")).expect("build env");
        assert!(
            env.iter()
                .any(|(k, v)| k == "CLAUDE_CONFIG_DIR" && v == &dir.to_string_lossy())
        );
        assert!(
            env.iter()
                .any(|(k, v)| k == "ANTHROPIC_BASE_URL" && v == "https://relay.example.com")
        );
        assert!(
            env.iter()
                .any(|(k, v)| k == "ANTHROPIC_API_KEY" && v == "sk-secret")
        );
        let _ = std::fs::remove_dir_all(&dir);
    }
}
