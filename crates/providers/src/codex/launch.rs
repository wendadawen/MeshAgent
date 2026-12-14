//! Codex CLI 启动参数与私有环境变量构造（防止配置残留与密钥暴露到 `argv`）。

use std::collections::{HashMap, HashSet};

use mesh_protocol::ExternalMcpServer;

use crate::codex::map::{is_valid_codex_server_key, is_valid_env_key};

/// MCP 配置不能修改宿主 CLI 的查找路径、动态加载器、运行时或账号配置，也不把这些值降级写入 argv。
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
                | "BASH_ENV"
                | "ENV"
                | "PYTHONPATH"
                | "PYTHONHOME"
        )
        && !["LD_", "DYLD_", "OPENAI_", "CODEX_"]
            .iter()
            .any(|prefix| upper.starts_with(prefix))
}

fn push_cfg(args: &mut Vec<String>, key: &str, value: &str) {
    args.push("-c".to_string());
    args.push(format!("{key}={value}"));
}

/// 为 `codex app-server --stdio` 构造启动参数与私有环境变量：
/// - 校验合法裸键避免不同服务名碰撞覆写；
/// - 始终显式下发 `args` 与 `enabled=true`，防止被本机 `~/.codex/config.toml` 字段残留污染；
/// - 优先经 `env_vars` + 子进程私有环境传递无冲突密钥，避免经 CLI `argv` 明文暴露给 `ps`。
pub(super) fn build_codex_launch(
    mcp_servers: &[ExternalMcpServer],
    auto_compact_tokens: Option<u64>,
) -> (Vec<String>, Vec<(String, String)>) {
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
    let mut env_owners: HashMap<&str, Option<&str>> = HashMap::new();
    for server in &servers {
        for (k, v) in &server.env {
            let key = k.trim();
            if !forwardable_env(key) {
                continue;
            }
            env_owners
                .entry(key)
                .and_modify(|existing| {
                    if *existing != Some(v.as_str()) {
                        *existing = None;
                    }
                })
                .or_insert(Some(v.as_str()));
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
            if env_owners.get(env_key).copied().flatten().is_some() {
                forwarded_vars.push(env_key.to_string());
                if extra_env_added.insert(env_key.to_string()) {
                    extra_env.push((env_key.to_string(), v.clone()));
                }
            } else if let Ok(qv) = serde_json::to_string(v) {
                push_cfg(&mut args, &format!("{prefix}.env.{env_key}"), &qv);
            }
        }
        if !forwarded_vars.is_empty()
            && let Ok(vars_val) = serde_json::to_string(&forwarded_vars)
        {
            push_cfg(&mut args, &format!("{prefix}.env_vars"), &vars_val);
        }
    }
    (args, extra_env)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn builds_safe_codex_mcp_args_and_private_env_vars() {
        let (args, extra_env) = build_codex_launch(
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
        );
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
}
