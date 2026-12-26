//! 外部 stdio MCP 配置强校验（跨各家驱动安全键名、保留名隔离与高危注入防护）。

use mesh_protocol::{ErrorCode, ErrorPayload, ExternalMcpServer};

use crate::sessions::{BROWSER_MCP_NAME, TEAM_MCP_NAME};
use crate::workspace::BG_MCP_NAME;

/// 禁止外部 MCP 注入动态链接器、解释器选项、壳启动钩子、代理重定向与宿主凭证/接口覆写变量。
const FORBIDDEN_ENV_PREFIXES: &[&str] = &["LD_", "DYLD_", "BASH_FUNC_", "GIT_CONFIG_", "OPENSSL_"];
const FORBIDDEN_ENV_KEYS: &[&str] = &[
    "PATH",
    "HOME",
    "SHELL",
    "IFS",
    "ENV",
    "BASH_ENV",
    "ZDOTDIR",
    "CDPATH",
    "TMPDIR",
    "EDITOR",
    "VISUAL",
    "PAGER",
    "XDG_CONFIG_HOME",
    "SHELLOPTS",
    "BASHOPTS",
    "PS4",
    "GLIBC_TUNABLES",
    "NODE_OPTIONS",
    "NODE_PATH",
    "NODE_EXTRA_CA_CERTS",
    "NODE_TLS_REJECT_UNAUTHORIZED",
    "NODE_REPL_EXTERNAL_MODULE",
    "NPM_CONFIG_REGISTRY",
    "NPM_CONFIG_USERCONFIG",
    "PYTHONHOME",
    "PYTHONPATH",
    "PYTHONSTARTUP",
    "PYTHONUSERBASE",
    "RUBYLIB",
    "RUBYOPT",
    "PERL5LIB",
    "PERL5OPT",
    "PERLLIB",
    "JAVA_TOOL_OPTIONS",
    "_JAVA_OPTIONS",
    "CLASSPATH",
    "GOFLAGS",
    "RUSTFLAGS",
    "RUSTC_WRAPPER",
    "RUSTC_WORKSPACE_WRAPPER",
    "CARGO_HOME",
    "ASKPASS",
    "SSH_ASKPASS",
    "GIT_ASKPASS",
    "SUDO_ASKPASS",
    "GIT_SSH",
    "GIT_SSH_COMMAND",
    "GIT_EXEC_PATH",
    "GIT_TEMPLATE_DIR",
    "SSL_CERT_FILE",
    "SSL_CERT_DIR",
    "REQUESTS_CA_BUNDLE",
    "CURL_CA_BUNDLE",
    "HTTP_PROXY",
    "HTTPS_PROXY",
    "ALL_PROXY",
    "NO_PROXY",
    "FTP_PROXY",
    "GRPC_PROXY",
    "ANTHROPIC_BASE_URL",
    "ANTHROPIC_API_KEY",
    "ANTHROPIC_AUTH_TOKEN",
    "CLAUDE_CODE_OAUTH_TOKEN",
    "CLAUDE_CONFIG_DIR",
    "CLAUDE_BIN",
    "OPENAI_BASE_URL",
    "OPENAI_API_BASE",
    "OPENAI_API_KEY",
    "CODEX_HOME",
    "CODEX_API_KEY",
    "GEMINI_API_KEY",
    "GOOGLE_API_KEY",
    "GOOGLE_GEMINI_BASE_URL",
    "GOOGLE_APPLICATION_CREDENTIALS",
    "AGY_TOKEN",
    "MESHAGENT_CHROME_BIN",
    "MESH_DATA_DIR",
    "MESH_AUTH_TOKEN",
];

pub(crate) const MAX_EXTERNAL_MCPS: usize = 64;
const MAX_MCP_COMMAND_BYTES: usize = 512;
const MAX_MCP_ARGS: usize = 64;
const MAX_MCP_ARG_BYTES: usize = 2048;
const MAX_MCP_ENV_ENTRIES: usize = 64;
const MAX_MCP_ENV_VALUE_BYTES: usize = 4096;
const MAX_MCP_TOTAL_BYTES: usize = 16 * 1024;

const RESERVED_MCP_PREFIXES: &[&str] = &[TEAM_MCP_NAME, BG_MCP_NAME, BROWSER_MCP_NAME];

/// 校验外部 MCP 名称与现有配置无大小写不敏感冲突，且新增时不超过总数上限。
pub(crate) fn check_mcp_store_constraints(
    existing: &[ExternalMcpServer],
    candidate: &ExternalMcpServer,
) -> Result<(), ErrorPayload> {
    let mut exists_exact = false;
    for item in existing {
        if item.name == candidate.name {
            exists_exact = true;
        } else if item.name.eq_ignore_ascii_case(&candidate.name) {
            return Err(ErrorPayload::new(
                ErrorCode::InvalidInput,
                format!("外部 MCP 名称与已有配置冲突（忽略大小写）: {}", item.name),
            ));
        }
    }
    if !exists_exact && existing.len() >= MAX_EXTERNAL_MCPS {
        return Err(ErrorPayload::new(
            ErrorCode::InvalidInput,
            format!("外部 MCP 配置数量已达上限（{MAX_EXTERNAL_MCPS}）"),
        ));
    }
    Ok(())
}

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
    if command.len() > MAX_MCP_COMMAND_BYTES {
        return Err(ErrorPayload::new(
            ErrorCode::InvalidInput,
            format!("外部 MCP 启动命令超过 {MAX_MCP_COMMAND_BYTES} 字节上限"),
        ));
    }
    if has_nul_or_newline(command) {
        return Err(ErrorPayload::new(
            ErrorCode::InvalidInput,
            "外部 MCP 启动命令不能包含控制字符或双向文本控制符",
        ));
    }
    if server.args.len() > MAX_MCP_ARGS {
        return Err(ErrorPayload::new(
            ErrorCode::InvalidInput,
            format!("外部 MCP 启动参数数量超过上限（{MAX_MCP_ARGS}）"),
        ));
    }
    let mut total_bytes = command.len();
    for arg in &server.args {
        if arg.len() > MAX_MCP_ARG_BYTES {
            return Err(ErrorPayload::new(
                ErrorCode::InvalidInput,
                format!("外部 MCP 单个启动参数超过 {MAX_MCP_ARG_BYTES} 字节上限"),
            ));
        }
        if has_nul_or_newline(arg) {
            return Err(ErrorPayload::new(
                ErrorCode::InvalidInput,
                "外部 MCP 启动参数不能包含控制字符或双向文本控制符",
            ));
        }
        total_bytes = total_bytes.saturating_add(arg.len());
    }
    if server.env.len() > MAX_MCP_ENV_ENTRIES {
        return Err(ErrorPayload::new(
            ErrorCode::InvalidInput,
            format!("外部 MCP 环境变量数量超过上限（{MAX_MCP_ENV_ENTRIES}）"),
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
        if is_forbidden_env_key(key) {
            return Err(ErrorPayload::new(
                ErrorCode::InvalidInput,
                format!("外部 MCP 不允许配置受限环境变量: {key}"),
            ));
        }
        if v.len() > MAX_MCP_ENV_VALUE_BYTES {
            return Err(ErrorPayload::new(
                ErrorCode::InvalidInput,
                format!("外部 MCP 环境变量值超过 {MAX_MCP_ENV_VALUE_BYTES} 字节上限: {key}"),
            ));
        }
        if has_nul_or_newline(&v) {
            return Err(ErrorPayload::new(
                ErrorCode::InvalidInput,
                format!("外部 MCP 环境变量值不能包含控制字符或双向文本控制符: {key}"),
            ));
        }
        if !seen.insert(key.to_ascii_uppercase()) {
            return Err(ErrorPayload::new(
                ErrorCode::InvalidInput,
                format!("外部 MCP 环境变量名重复: {key}"),
            ));
        }
        total_bytes = total_bytes
            .saturating_add(key.len())
            .saturating_add(v.len());
        env.push((key.to_owned(), v));
    }
    if total_bytes > MAX_MCP_TOTAL_BYTES {
        return Err(ErrorPayload::new(
            ErrorCode::InvalidInput,
            format!("外部 MCP 配置总大小超过 {MAX_MCP_TOTAL_BYTES} 字节上限"),
        ));
    }
    Ok(ExternalMcpServer {
        name: name.to_owned(),
        command: command.to_owned(),
        args: server.args,
        env,
    })
}

fn has_nul_or_newline(value: &str) -> bool {
    // 复用统一控制符/BiDi/零宽拦截，覆盖 NUL、CR/LF、ESC、VT 及 C1/双向控制符。
    crate::gateway::auth::has_forbidden_name_char(value)
}

fn is_forbidden_env_key(key: &str) -> bool {
    let upper = key.to_ascii_uppercase();
    FORBIDDEN_ENV_PREFIXES
        .iter()
        .any(|prefix| upper.starts_with(prefix))
        || FORBIDDEN_ENV_KEYS.iter().any(|banned| *banned == upper)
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
        for second in [" KEY ", "Key"] {
            let mut mcp = server("test");
            mcp.env = vec![("KEY".into(), "1".into()), (second.into(), "2".into())];
            assert_eq!(
                validate_and_normalize_mcp(mcp).err().map(|err| err.code),
                Some(ErrorCode::InvalidInput)
            );
        }
    }

    #[test]
    fn rejects_dangerous_env_keys_newlines_and_oversized_configs() {
        for key in [
            "NODE_OPTIONS",
            "node_options",
            "BASH_ENV",
            "DYLD_FALLBACK_LIBRARY_PATH",
            "LD_DEBUG",
            "PATH",
            "HTTP_PROXY",
            "http_proxy",
            "ANTHROPIC_BASE_URL",
            "OPENAI_BASE_URL",
            "BASH_FUNC_foo",
            "GIT_CONFIG_COUNT",
            "OPENSSL_CONF",
            "ASKPASS",
            "SSH_ASKPASS",
            "RUSTC_WRAPPER",
            "CARGO_HOME",
            "SHELLOPTS",
            "PS4",
            "GLIBC_TUNABLES",
            "NPM_CONFIG_USERCONFIG",
            "NODE_REPL_EXTERNAL_MODULE",
            "MESHAGENT_CHROME_BIN",
            "CLAUDE_BIN",
            "AGY_TOKEN",
            "XDG_CONFIG_HOME",
        ] {
            let mut mcp = server("safe");
            mcp.env = vec![(key.into(), "val".into())];
            assert!(validate_and_normalize_mcp(mcp).is_err(), "{key} 必须被禁止");
        }
        let mut newline_arg = server("safe");
        newline_arg.args = vec!["a\nb".into()];
        assert!(validate_and_normalize_mcp(newline_arg).is_err());

        let mut newline_env = server("safe");
        newline_env.env = vec![("HEADLESS".into(), "1\r\n2".into())];
        assert!(validate_and_normalize_mcp(newline_env).is_err());

        for bad_val in ["a\x1bb", "a\x0bb", "a\u{202E}b"] {
            let mut bad_arg = server("safe");
            bad_arg.args = vec![bad_val.into()];
            assert!(validate_and_normalize_mcp(bad_arg).is_err());
        }

        let mut huge_args = server("safe");
        huge_args.args = vec!["x".repeat(MAX_MCP_ARG_BYTES + 1)];
        assert!(validate_and_normalize_mcp(huge_args).is_err());

        let mut too_many_args = server("safe");
        too_many_args.args = vec!["a".into(); MAX_MCP_ARGS + 1];
        assert!(validate_and_normalize_mcp(too_many_args).is_err());

        let mut too_many_env = server("safe");
        too_many_env.env = (0..=MAX_MCP_ENV_ENTRIES)
            .map(|i| (format!("CUSTOM_{i}"), "1".into()))
            .collect();
        assert!(validate_and_normalize_mcp(too_many_env).is_err());

        let mut huge_total = server("safe");
        huge_total.args = vec!["a".repeat(MAX_MCP_ARG_BYTES); 9];
        assert!(validate_and_normalize_mcp(huge_total).is_err());
    }

    #[test]
    fn rejects_case_insensitive_name_conflicts_and_count_cap() {
        let existing = vec![server("MyMcp")];
        assert!(check_mcp_store_constraints(&existing, &server("MyMcp")).is_ok());
        assert!(check_mcp_store_constraints(&existing, &server("mymcp")).is_err());
        assert!(check_mcp_store_constraints(&existing, &server("MYMCP")).is_err());
        assert!(check_mcp_store_constraints(&existing, &server("other")).is_ok());

        let full: Vec<_> = (0..MAX_EXTERNAL_MCPS)
            .map(|i| server(&format!("mcp_{i}")))
            .collect();
        assert!(check_mcp_store_constraints(&full, &server("mcp_0")).is_ok());
        assert!(check_mcp_store_constraints(&full, &server("overflow")).is_err());
    }
}
