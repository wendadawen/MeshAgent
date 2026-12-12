//! 外部 stdio MCP 配置强校验（跨四家驱动安全键名、保留名隔离与高危注入防护）。

use mesh_protocol::{ErrorCode, ErrorPayload, ExternalMcpServer};

/// 禁止外部 MCP 通过环境变量向宿主机子进程注入动态链接器或进程劫持变量。
const FORBIDDEN_ENV_KEYS: &[&str] = &[
    "LD_PRELOAD",
    "LD_LIBRARY_PATH",
    "LD_AUDIT",
    "DYLD_INSERT_LIBRARIES",
    "DYLD_LIBRARY_PATH",
    "DYLD_FRAMEWORK_PATH",
    "DYLD_FORCE_FLAT_NAMESPACE",
    "MESHAGENT_TEAM_TOKEN",
];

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
    if lower == "mesh_history"
        || lower.starts_with("mesh_history_")
        || lower.starts_with("mesh_history-")
    {
        return Err(ErrorPayload::new(
            ErrorCode::InvalidInput,
            "mesh_history 是内置会话查阅服务保留名称",
        ));
    }
    if lower == "mesh_team" || lower.starts_with("mesh_team_") || lower.starts_with("mesh_team-") {
        return Err(ErrorPayload::new(
            ErrorCode::InvalidInput,
            "mesh_team 为内置总控 MCP 保留名称前缀，请更换其它名称",
        ));
    }
    if command.contains('\0') || command.contains('\n') || command.contains('\r') {
        return Err(ErrorPayload::new(
            ErrorCode::InvalidInput,
            "外部 MCP 启动命令不能包含空字节或换行符",
        ));
    }
    let mut args = Vec::with_capacity(server.args.len());
    for arg in server.args {
        if arg.contains('\0') {
            return Err(ErrorPayload::new(
                ErrorCode::InvalidInput,
                "外部 MCP 启动参数不能包含空字节",
            ));
        }
        args.push(arg);
    }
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
        env.push((key.to_owned(), v));
    }
    Ok(ExternalMcpServer {
        name: name.to_owned(),
        command: command.to_owned(),
        args,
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
