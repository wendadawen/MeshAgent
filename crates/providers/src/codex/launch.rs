//! Codex CLI 启动参数构造（防止本机配置残留；MCP 环境变量可能含密钥，随线程参数下发，不进 `argv`）。

use std::collections::HashSet;

use mesh_protocol::ExternalMcpServer;

use crate::codex::map::is_valid_codex_server_key;

fn push_cfg(args: &mut Vec<String>, key: &str, value: &str) {
    args.push("-c".to_string());
    args.push(format!("{key}={value}"));
}

/// 名称与命令有效、且忽略大小写不重名的服务；启动参数与线程参数必须用同一份清单。
pub(super) fn launchable_servers(
    mcp_servers: &[ExternalMcpServer],
) -> impl Iterator<Item = &ExternalMcpServer> {
    let mut seen = HashSet::new();
    mcp_servers.iter().filter(move |s| {
        let key = s.name.trim();
        is_valid_codex_server_key(key)
            && !s.command.trim().is_empty()
            && seen.insert(key.to_ascii_lowercase())
    })
}

/// 为 `codex app-server --stdio` 构造启动参数：始终显式下发 `args` 与 `enabled=true`，
/// 防止被本机 `~/.codex/config.toml` 字段残留污染。
pub(super) fn build_codex_args(
    mcp_servers: &[ExternalMcpServer],
    auto_compact_tokens: Option<u64>,
) -> Vec<String> {
    let mut args = vec!["app-server".to_string(), "--stdio".to_string()];
    if let Some(limit) = auto_compact_tokens {
        push_cfg(
            &mut args,
            "model_auto_compact_token_limit",
            &limit.to_string(),
        );
    }
    for server in launchable_servers(mcp_servers) {
        let prefix = format!("mcp_servers.{}", server.name.trim());
        if let Ok(cmd_val) = serde_json::to_string(server.command.trim()) {
            push_cfg(&mut args, &format!("{prefix}.command"), &cmd_val);
        }
        if let Ok(args_val) = serde_json::to_string(&server.args) {
            push_cfg(&mut args, &format!("{prefix}.args"), &args_val);
        }
        push_cfg(&mut args, &format!("{prefix}.enabled"), "true");
    }
    args
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn builds_codex_mcp_args_without_env_values_or_duplicate_servers() {
        let server = |name: &str, command: &str| ExternalMcpServer {
            name: name.into(),
            command: command.into(),
            args: vec!["mcp-bridge".into()],
            env: vec![("API_KEY".into(), "secret".into())],
        };
        let args = build_codex_args(
            &[
                server("mesh_team", "/usr/local/bin/mesh-server"),
                server("MESH_TEAM", "/bin/dup"),
                server("mesh team", "/bin/dup"),
            ],
            Some(400_000),
        );
        assert_eq!(
            args,
            [
                "app-server",
                "--stdio",
                "-c",
                "model_auto_compact_token_limit=400000",
                "-c",
                r#"mcp_servers.mesh_team.command="/usr/local/bin/mesh-server""#,
                "-c",
                r#"mcp_servers.mesh_team.args=["mcp-bridge"]"#,
                "-c",
                "mcp_servers.mesh_team.enabled=true",
            ]
        );
    }
}
