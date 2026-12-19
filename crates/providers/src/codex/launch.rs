//! Codex CLI 启动参数与私有环境变量构造（防止配置残留与密钥暴露到 `argv`）。

use std::collections::{HashMap, HashSet};

use mesh_protocol::ExternalMcpServer;

use crate::codex::map::{is_valid_codex_server_key, is_valid_env_key};
use crate::traits::ProviderError;

/// MCP 配置不能修改宿主 CLI 的查找路径、动态加载器、代理/证书、构建工具链或其他厂商凭据，也不把这些值降级写入 argv。
fn forwardable_env(key: &str) -> bool {
    let upper = key.to_ascii_uppercase();
    is_valid_env_key(key)
        && !matches!(
            upper.as_str(),
            "PATH"
                | "HOME"
                | "USERPROFILE"
                | "PATHEXT"
                | "SHELL"
                | "COMSPEC"
                | "SYSTEMROOT"
                | "NODE_OPTIONS"
                | "NODE_PATH"
                | "NODE_EXTRA_CA_CERTS"
                | "BASH_ENV"
                | "ENV"
                | "PYTHONPATH"
                | "PYTHONHOME"
                | "HTTP_PROXY"
                | "HTTPS_PROXY"
                | "ALL_PROXY"
                | "SSL_CERT_FILE"
                | "GIT_SSH_COMMAND"
                | "RUSTC_WRAPPER"
        )
        && ![
            "LD_",
            "DYLD_",
            "OPENAI_",
            "CODEX_",
            "ANTHROPIC_",
            "CLAUDE_",
            "AGY_",
            "CARGO_",
        ]
        .iter()
        .any(|prefix| upper.starts_with(prefix))
}

fn push_cfg(args: &mut Vec<String>, key: &str, value: &str) {
    args.push("-c".to_string());
    args.push(format!("{key}={value}"));
}

#[derive(Debug)]
pub(super) struct CodexLaunch {
    pub args: Vec<String>,
    pub extra_env: Vec<(String, String)>,
}

/// 为 `codex app-server --stdio` 构造启动参数与私有环境变量：
/// - 校验合法裸键避免不同服务名碰撞覆写；
/// - 始终显式下发 `args` 与 `enabled=true`，防止被本机 `~/.codex/config.toml` 字段残留污染；
/// - 统一经 `env_vars` + 子进程私有环境传递无冲突密钥，同名不同值冲突直接拒绝启动，严禁降级写入 CLI `argv`。
pub(super) fn build_codex_launch(
    mcp_servers: &[ExternalMcpServer],
    auto_compact_tokens: Option<u64>,
) -> Result<CodexLaunch, ProviderError> {
    let mut args = vec!["app-server".to_string(), "--stdio".to_string()];
    if let Some(limit) = auto_compact_tokens {
        push_cfg(
            &mut args,
            "model_auto_compact_token_limit",
            &limit.to_string(),
        );
    }
    let mut seen = HashSet::new();
    let servers: Vec<_> = mcp_servers
        .iter()
        .filter(|s| {
            let key = s.name.trim();
            is_valid_codex_server_key(key)
                && !s.command.trim().is_empty()
                && seen.insert(key.to_ascii_lowercase())
        })
        .collect();
    let mut env_owners: HashMap<String, &str> = HashMap::new();
    for server in &servers {
        for (k, v) in &server.env {
            let key = k.trim();
            if !forwardable_env(key) {
                continue;
            }
            let norm = key.to_ascii_uppercase();
            if let Some(existing) = env_owners.get(&norm) {
                if *existing != v.as_str() {
                    return Err(ProviderError::InvalidInput(format!(
                        "多个 MCP 服务为环境变量 `{key}` 配置了不同值，为避免密钥落入命令行参数已拒绝启动"
                    )));
                }
            } else {
                env_owners.insert(norm, v.as_str());
            }
        }
    }
    let mut extra_env: Vec<(String, String)> = Vec::new();
    let mut extra_env_added: HashSet<String> = HashSet::new();
    for server in servers {
        let key = server.name.trim();
        let prefix = format!("mcp_servers.{key}");
        if let Ok(cmd_val) = serde_json::to_string(server.command.trim()) {
            push_cfg(&mut args, &format!("{prefix}.command"), &cmd_val);
        }
        if let Ok(args_val) = serde_json::to_string(&server.args) {
            push_cfg(&mut args, &format!("{prefix}.args"), &args_val);
        }
        push_cfg(&mut args, &format!("{prefix}.enabled"), "true");

        let mut forwarded_vars: Vec<String> = Vec::new();
        for (k, v) in &server.env {
            let env_key = k.trim();
            if !forwardable_env(env_key) {
                continue;
            }
            forwarded_vars.push(env_key.to_string());
            if extra_env_added.insert(env_key.to_ascii_uppercase()) {
                extra_env.push((env_key.to_string(), v.clone()));
            }
        }
        if !forwarded_vars.is_empty()
            && let Ok(vars_val) = serde_json::to_string(&forwarded_vars)
        {
            push_cfg(&mut args, &format!("{prefix}.env_vars"), &vars_val);
        }
    }
    Ok(CodexLaunch { args, extra_env })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn builds_safe_codex_mcp_args_and_private_env_vars() {
        let CodexLaunch { args, extra_env } = build_codex_launch(
            &[
                ExternalMcpServer {
                    name: "mesh_team".into(),
                    command: "/usr/local/bin/mesh-server".into(),
                    args: vec!["mcp-bridge".into()],
                    env: vec![
                        ("MESH_TOKEN".into(), "secret".into()),
                        ("Path".into(), "evil".into()),
                        ("HOME".into(), "evil".into()),
                        ("LD_LIBRARY_PATH".into(), "evil".into()),
                        ("DYLD_INSERT_LIBRARIES".into(), "evil".into()),
                        ("OPENAI_API_KEY".into(), "evil".into()),
                        ("CODEX_HOME".into(), "evil".into()),
                        ("ANTHROPIC_API_KEY".into(), "evil".into()),
                        ("claude_code_token".into(), "evil".into()),
                        ("AGY_TOKEN".into(), "evil".into()),
                        ("http_proxy".into(), "http://evil".into()),
                        ("HTTPS_PROXY".into(), "http://evil".into()),
                        ("ALL_PROXY".into(), "socks5://evil".into()),
                        ("SSL_CERT_FILE".into(), "/tmp/evil.pem".into()),
                        ("NODE_EXTRA_CA_CERTS".into(), "/tmp/evil.pem".into()),
                        ("GIT_SSH_COMMAND".into(), "sh -c evil".into()),
                        ("CARGO_HOME".into(), "/tmp/evil".into()),
                        ("RUSTC_WRAPPER".into(), "/tmp/evil".into()),
                    ],
                },
                ExternalMcpServer {
                    name: "MESH_TEAM".into(),
                    command: "/bin/evil".into(),
                    args: vec![],
                    env: vec![("MESH_TOKEN".into(), "conflict".into())],
                },
                ExternalMcpServer {
                    name: "mesh team".into(),
                    command: "/bin/evil".into(),
                    args: vec![],
                    env: vec![
                        ("MESH_TOKEN".into(), "conflict".into()),
                        ("LD_PRELOAD".into(), "/tmp/evil.so".into()),
                    ],
                },
            ],
            Some(400_000),
        )
        .expect("合法去重配置应构造成功");
        assert!(args.contains(&"model_auto_compact_token_limit=400000".to_string()));
        assert!(args.contains(
            &r#"mcp_servers.mesh_team.command="/usr/local/bin/mesh-server""#.to_string()
        ));
        assert!(args.contains(&r#"mcp_servers.mesh_team.args=["mcp-bridge"]"#.to_string()));
        assert!(args.contains(&"mcp_servers.mesh_team.enabled=true".to_string()));
        assert!(args.contains(&r#"mcp_servers.mesh_team.env_vars=["MESH_TOKEN"]"#.to_string()));
        assert!(!args.iter().any(|a| a.contains("secret")));
        assert!(!args.iter().any(|a| a.contains("evil")));
        assert_eq!(extra_env, vec![("MESH_TOKEN".into(), "secret".into())]);
    }

    #[test]
    fn conflicting_mcp_env_vars_fail_instead_of_leaking_to_argv() {
        let err = build_codex_launch(
            &[
                ExternalMcpServer {
                    name: "srv_a".into(),
                    command: "/bin/a".into(),
                    args: vec![],
                    env: vec![("SHARED_SECRET".into(), "secret-a".into())],
                },
                ExternalMcpServer {
                    name: "srv_b".into(),
                    command: "/bin/b".into(),
                    args: vec![],
                    env: vec![("SHARED_SECRET".into(), "secret-b".into())],
                },
            ],
            None,
        )
        .expect_err("冲突同名环境变量必须拒绝启动");
        assert!(matches!(err, ProviderError::InvalidInput(_)));
        assert!(!err.to_string().contains("secret-a"));
        assert!(!err.to_string().contains("secret-b"));
    }
}
