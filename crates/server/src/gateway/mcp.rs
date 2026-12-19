//! 外部 stdio MCP 配置强校验（跨各家驱动安全键名、保留名隔离与高危注入防护）。

use mesh_protocol::{ErrorCode, ErrorPayload, ExternalMcpServer};

use crate::sessions::{BROWSER_MCP_NAME, TEAM_MCP_NAME};
use crate::workspace::BG_MCP_NAME;

/// 禁止外部 MCP 通过环境变量向宿主机子进程注入动态链接器或进程劫持变量。
const FORBIDDEN_ENV_KEYS: &[&str] = &[
    "LD_PRELOAD",
    "LD_LIBRARY_PATH",
    "LD_AUDIT",
    "DYLD_INSERT_LIBRARIES",
    "DYLD_LIBRARY_PATH",
    "DYLD_FRAMEWORK_PATH",
    "DYLD_FORCE_FLAT_NAMESPACE",
];

const RESERVED_MCP_PREFIXES: &[&str] = &[TEAM_MCP_NAME, BG_MCP_NAME, BROWSER_MCP_NAME];

/// 规范化并严格校验外部 MCP 配置，防止与内置总控名称碰撞或向驱动注入非法参数。
pub(crate) fn validate_and_normalize_mcp(
    server: ExternalMcpServer,
) -> Result<ExternalMcpServer, ErrorPayload> {
    let name = server.name.trim();
    let command = server.command.trim();
    if name.is_empty() || command.is_empty() {
        return Err(ErrorPayload::new(
            ErrorCode::InvalidInput,
            "外部 MCP 名称与命令不能为空",
        ));
    }
    if !is_valid_mcp_name(name) {
        return Err(ErrorPayload::new(
            ErrorCode::InvalidInput,
            "外部 MCP 名称仅支持 1–64 位 ASCII 字母、数字、下划线或连字符，且须以字母或数字开头",
        ));
    }
    let lower = name.to_ascii_lowercase();
    for reserved in RESERVED_MCP_PREFIXES {
        if lower == *reserved
            || lower.starts_with(&format!("{reserved}_"))
            || lower.starts_with(&format!("{reserved}-"))
        {
            return Err(ErrorPayload::new(
                ErrorCode::InvalidInput,
                format!("{reserved} 为内置 MCP 保留名称前缀，请更换其它名称"),
            ));
        }
    }
    if command.contains('\0') || command.contains('\n') || command.contains('\r') {
        return Err(ErrorPayload::new(
            ErrorCode::InvalidInput,
            "外部 MCP 启动命令不能包含空字节或换行符",
        ));
    }
    if server.args.iter().any(|arg| arg.contains('\0')) {
        return Err(ErrorPayload::new(
            ErrorCode::InvalidInput,
            "外部 MCP 启动参数不能包含空字节",
        ));
    }
    let mut seen = std::collections::HashSet::with_capacity(server.env.len());
    let mut env = Vec::with_capacity(server.env.len());
    for (k, v) in server.env {
        let key = k.trim();
        if !is_valid_env_key(key) {
            return Err(ErrorPayload::new(
                ErrorCode::InvalidInput,
                format!("外部 MCP 环境变量名无效: {k}"),
            ));
        }
        if FORBIDDEN_ENV_KEYS
            .iter()
            .any(|banned| banned.eq_ignore_ascii_case(key))
        {
            return Err(ErrorPayload::new(
                ErrorCode::InvalidInput,
                format!("外部 MCP 不允许配置受限环境变量: {key}"),
            ));
        }
        if v.contains('\0') {
            return Err(ErrorPayload::new(
                ErrorCode::InvalidInput,
                format!("外部 MCP 环境变量值不能包含空字节: {key}"),
            ));
        }
        let canonical = if cfg!(windows) {
            key.to_ascii_uppercase()
        } else {
            key.to_owned()
        };
        if !seen.insert(canonical) {
            return Err(ErrorPayload::new(
                ErrorCode::InvalidInput,
                format!("外部 MCP 环境变量名重复: {key}"),
            ));
        }
        env.push((key.to_owned(), v));
    }
    Ok(ExternalMcpServer {
        name: name.to_owned(),
        command: command.to_owned(),
        args: server.args,
        env,
    })
}

fn is_valid_mcp_name(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 64
        && name
            .bytes()
            .next()
            .is_some_and(|b| b.is_ascii_alphanumeric())
        && name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
}

fn is_valid_env_key(key: &str) -> bool {
    !key.is_empty()
        && key.len() <= 128
        && key
            .bytes()
            .next()
            .is_some_and(|b| b.is_ascii_alphabetic() || b == b'_')
        && key.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_')
}

#[cfg(test)]
mod tests {
    use super::*;

    fn server(name: &str) -> ExternalMcpServer {
        ExternalMcpServer {
            name: name.to_owned(),
            command: "npx".to_owned(),
            args: Vec::new(),
            env: Vec::new(),
        }
    }

    #[test]
    fn rejects_reserved_team_and_bg_mcp_names() {
        for bad in [
            "mesh_team",
            "MESH_TEAM",
            "mesh_team_extra",
            "mesh_team-v2",
            "mesh_bg",
            "MESH_BG",
            "mesh_bg_runner",
            "mesh_bg-2",
            "browser",
            "BROWSER",
            "browser_extra",
            "browser-v2",
        ] {
            assert!(
                validate_and_normalize_mcp(server(bad)).is_err(),
                "{bad} 必须被保留名规则拒绝"
            );
        }
        assert!(validate_and_normalize_mcp(server("my_mcp")).is_ok());
    }

    #[test]
    fn rejects_duplicate_normalized_env_keys() {
        for (second, invalid) in [(" KEY ", true), ("Key", cfg!(windows))] {
            let mut mcp = server("test");
            mcp.env = vec![("KEY".into(), "1".into()), (second.into(), "2".into())];
            assert_eq!(
                validate_and_normalize_mcp(mcp).err().map(|err| err.code),
                invalid.then_some(ErrorCode::InvalidInput)
            );
        }
    }
}
